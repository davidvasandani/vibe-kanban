//! Shared, single-flight cache for the per-workspace diff stats shown in bulk
//! workspace summaries.
//!
//! Computing one workspace's stats runs four git subprocesses plus blob reads
//! against the worktree, and on the clustered deployment every worktree lives
//! on NFS where each `lstat` of `git status` is a round trip. The summaries
//! endpoint used to recompute every workspace on every poll of every client,
//! which kept the coordinator saturated with NFS waits. This cache makes that
//! work shared and bounded:
//!
//! - **Single-flight per workspace.** Concurrent callers for one workspace
//!   queue on its slot and reuse the leader's result.
//! - **Explicit staleness.** Each caller passes the maximum age it accepts
//!   ([`DiffStatsFreshness`]); within it no git work runs.
//! - **Process-wide bound.** At most [`BULK_DIFF_STATS_CONCURRENCY`]
//!   computations run at once, regardless of how many requests are open.
//! - **Cancellation-safe.** A computation runs in its own task that owns the
//!   slot lock and the permit until its (blocking) git work has finished, so
//!   a dropped request cannot let a duplicate start or exceed the bound.
//! - **Invalidation wins races.** [`DiffStatsCache::invalidate`] bumps a
//!   generation; a computation that started before the bump never publishes.
//! - **Failures are not cached; partial results are retried soon.** A `None`
//!   result is returned but not stored. An incomplete result (a repo was
//!   skipped) is returned and kept for at most [`INCOMPLETE_RETRY_AFTER`].
//! - **Change-driven refresh.** Beyond the time-based `get_*` API, each slot
//!   tracks `dirty`, a stat [`Fingerprint`] and when it was last viewed. The
//!   request path only calls [`DiffStatsCache::plan_for_request`], which returns
//!   the last known stats at once and enqueues a refresh chosen by the pure
//!   [`decide`] policy. Refreshes run on a small prioritized queue
//!   ([`COORDINATOR_REFRESH_CONCURRENCY`] workers): they never run in a request.
//! - **Deadline-bounded reads.** [`DiffStatsCache::get_within`] waits at most
//!   a caller-supplied deadline. When the fresh value is not ready in time it
//!   returns the slot's last known stats (a display fallback, never "fresh"),
//!   while the leader keeps running and publishes for the next caller.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use tokio::{
    sync::{Mutex, Semaphore, broadcast},
    time::Instant,
};
use uuid::Uuid;

use super::{
    diff_stream::{DiffStats, DiffStatsOutcome},
    workspace_fingerprint::Fingerprint,
};

/// Process-wide cap on concurrent bulk diff-stat computations.
pub const BULK_DIFF_STATS_CONCURRENCY: usize = 4;

/// An incomplete result (some repo's git step failed) is served for at most
/// this long before being retried, whatever the tier allows. Short enough that
/// a transient failure clears quickly, long enough that a persistently broken
/// worktree does not re-run git on every poll of every client.
pub const INCOMPLETE_RETRY_AFTER: Duration = Duration::from_secs(60);

/// The longest legacy tier (archived workspaces).
const PRUNE_AFTER: Duration = Duration::from_secs(60 * 60);
/// Slots untouched (neither viewed nor computed) for this long and not in use
/// are dropped. Longer than [`SAFETY_TTL`] so a clean entry is not forgotten
/// (and then recomputed from scratch) before its safety recompute is due.
const SLOT_RETENTION: Duration = Duration::from_secs(8 * 60 * 60);
const PRUNE_EVERY: Duration = Duration::from_secs(60);

/// Concurrent coordinator-side refreshes. This, not any pressure signal, is the
/// real bound on NFS-bound git work (`/proc/pressure/io` misses NFS waits).
pub const COORDINATOR_REFRESH_CONCURRENCY: usize = 2;
/// A workspace is "visible" if a client asked for it this recently.
pub const VISIBLE_WINDOW: Duration = Duration::from_secs(2 * 60);
/// A running, visible workspace is rechecked at most this often.
pub const RUNNING_RECHECK_EVERY: Duration = Duration::from_secs(30);
/// Fingerprint check cadence for visible and for other workspaces.
pub const VISIBLE_FINGERPRINT_EVERY: Duration = Duration::from_secs(2 * 60);
pub const IDLE_FINGERPRINT_EVERY: Duration = Duration::from_secs(60 * 60);
/// Full recompute at most this often even if nothing looks changed.
pub const SAFETY_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// The refresh work for one workspace: fingerprint its worktrees, and compute
/// its diff stats against the target branches.
pub fn refresh_work(
    pool: sqlx::SqlitePool,
    git: git::GitService,
    workspace: db::models::workspace::Workspace,
) -> RefreshWork {
    let fp_pool = pool.clone();
    let fp_workspace = workspace.clone();
    RefreshWork {
        fingerprint: Box::new(move || {
            Box::pin(async move {
                super::workspace_fingerprint::compute_for_workspace(&fp_pool, &fp_workspace).await
            })
        }),
        compute: Box::new(move || {
            Box::pin(async move {
                super::diff_stream::compute_diff_stats_outcome(&pool, &git, &workspace).await
            })
        }),
    }
}

/// A Vibe Kanban event wrote to this workspace's worktree (process exit, git
/// operation, archive): mark its stats dirty and queue a background refresh.
pub fn note_workspace_changed(
    pool: &sqlx::SqlitePool,
    git: &git::GitService,
    workspace: &db::models::workspace::Workspace,
) {
    if workspace.container_ref.is_none() {
        WORKSPACE_DIFF_STATS.invalidate(workspace.id);
        return;
    }
    WORKSPACE_DIFF_STATS.note_changed(
        workspace.id,
        refresh_work(pool.clone(), git.clone(), workspace.clone()),
    );
}

/// Compute a workspace's diff stats once, for a caller that needs the numbers
/// itself (remote sync), and publish them to the cache so the same git work
/// serves the sidebar too. Generation-aware: an invalidation during the
/// computation prevents publication.
pub async fn compute_and_publish(
    pool: &sqlx::SqlitePool,
    git: &git::GitService,
    workspace: &db::models::workspace::Workspace,
) -> Option<DiffStats> {
    let (slot, generation) = WORKSPACE_DIFF_STATS.pin_generation(workspace.id);
    // Remote sync computes on this coordinator too. Serialize it with queued
    // scans so an older read cannot publish after a newer one.
    let _state = slot.state.lock().await;
    let fingerprint = super::workspace_fingerprint::compute_for_workspace(pool, workspace).await;
    let outcome = super::diff_stream::compute_diff_stats_outcome(pool, git, workspace).await?;
    WORKSPACE_DIFF_STATS.store_if_current(workspace.id, generation, &outcome, fingerprint);
    Some(outcome.stats)
}

/// A client opened this workspace (its diff stream): see
/// [`DiffStatsCache::note_opened`].
pub fn note_workspace_opened(
    pool: &sqlx::SqlitePool,
    git: &git::GitService,
    workspace: &db::models::workspace::Workspace,
) {
    if workspace.container_ref.is_some() {
        WORKSPACE_DIFF_STATS.note_opened(workspace.id, || {
            refresh_work(pool.clone(), git.clone(), workspace.clone())
        });
    }
}

pub static WORKSPACE_DIFF_STATS: LazyLock<DiffStatsCache> =
    LazyLock::new(|| DiffStatsCache::new(BULK_DIFF_STATS_CONCURRENCY));

/// How stale bulk diff stats may be, by workspace state.
///
/// Any execution-process exit in the workspace invalidates its entry
/// immediately, so these bounds only apply to changes made outside Vibe Kanban
/// processes (a manual edit, a UI-driven rebase or merge).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatsFreshness {
    /// A process is running in the workspace; its tree may change any moment.
    Running,
    /// Active but idle.
    Idle,
    /// Archived; nothing is expected to change.
    Archived,
}

impl DiffStatsFreshness {
    pub fn for_workspace(archived: bool, latest_running: bool) -> Self {
        if archived {
            Self::Archived
        } else if latest_running {
            Self::Running
        } else {
            Self::Idle
        }
    }

    pub fn max_age(self) -> Duration {
        match self {
            Self::Running => Duration::from_secs(30),
            Self::Idle => Duration::from_secs(5 * 60),
            Self::Archived => PRUNE_AFTER,
        }
    }
}

struct Entry {
    outcome: DiffStatsOutcome,
    computed_at: Instant,
    generation: u64,
}

impl Entry {
    fn is_fresh(&self, generation: u64, max_age: Duration) -> bool {
        let max_age = if self.outcome.complete {
            max_age
        } else {
            max_age.min(INCOMPLETE_RETRY_AFTER)
        };
        self.generation == generation && self.computed_at.elapsed() <= max_age
    }
}

/// Change-tracking state of one slot. Sync mutex: read while a leader holds
/// `state` for a whole computation.
#[derive(Default)]
struct Meta {
    last_known: Option<DiffStats>,
    published_revision: Option<u64>,
    /// An ordinary worker turn will supply a snapshot for this generation.
    worker_turn: Option<(u64, Instant)>,
    /// Something wrote to the worktree since the last published computation.
    dirty: bool,
    /// A refresh job for this slot is running.
    refreshing: bool,
    /// Whether the last published result was partial.
    incomplete: bool,
    /// Fingerprint captured before the last published computation.
    fingerprint: Option<Fingerprint>,
    last_viewed: Option<Instant>,
    last_fp_check: Option<Instant>,
    /// When a computation last published; `None` = never computed.
    last_full: Option<Instant>,
    last_failed: Option<Instant>,
}

#[derive(Default)]
struct Slot {
    state: Arc<Mutex<Option<Entry>>>,
    generation: AtomicU64,
    meta: StdMutex<Meta>,
}

impl Slot {
    fn last_known(&self) -> Option<DiffStats> {
        self.meta().last_known.clone()
    }

    fn meta(&self) -> std::sync::MutexGuard<'_, Meta> {
        self.meta.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn view(&self, now: Instant) -> SlotView {
        let meta = self.meta();
        let since = |at: Option<Instant>| at.map(|at| now.saturating_duration_since(at));
        SlotView {
            never_computed: meta.last_full.is_none(),
            dirty: meta.dirty,
            refreshing: meta.refreshing,
            incomplete: meta.incomplete,
            since_full: since(meta.last_full),
            since_fp_check: since(meta.last_fp_check),
            since_failed: since(meta.last_failed),
            viewed_ago: since(meta.last_viewed),
        }
    }

    /// Serialize the generation check, the sidebar value and freshness. An
    /// older refresh must not replace even the display fallback after a turn.
    fn record_published(
        &self,
        publications: &Publications,
        generation: u64,
        outcome: &DiffStatsOutcome,
        fp: Option<Fingerprint>,
        external: bool,
    ) -> bool {
        let mut meta = self.meta();
        if self.generation.load(Ordering::Acquire) != generation {
            return false;
        }
        if external {
            // Fence refreshes that started or queued before this snapshot.
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        meta.last_known = Some(outcome.stats.clone());
        meta.published_revision = Some(publications.revision.fetch_add(1, Ordering::Release) + 1);
        let now = Instant::now();
        meta.last_full = Some(now);
        meta.last_failed = None;
        meta.incomplete = !outcome.complete;
        meta.dirty = false;
        meta.fingerprint = fp;
        meta.last_fp_check = Some(now);
        true
    }
}

/// Publish under the same short lock as invalidation. Readers subscribe to IDs
/// and pick up the latest value, so a slow socket never holds up a refresh.
struct Publications {
    revision: AtomicU64,
    sender: broadcast::Sender<Uuid>,
}

impl Publications {
    fn notify(&self, workspace_id: Uuid) {
        let _ = self.sender.send(workspace_id);
    }
}

#[derive(Debug, serde::Serialize)]
pub(super) struct PublishedStats {
    pub stats_revision: u64,
    pub stats_stale: bool,
    pub files_changed: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
}

/// Pins the slot across dispatch, even for a workspace never polled before.
/// Dropping the tracker on an error or shutdown restores normal polling.
pub struct WorkerDiffTurn {
    slot: Arc<Slot>,
    pub workspace_id: Uuid,
    pub generation: u64,
}

impl Drop for WorkerDiffTurn {
    fn drop(&mut self) {
        let mut meta = self.slot.meta();
        if meta
            .worker_turn
            .is_some_and(|(generation, _)| generation == self.generation)
        {
            meta.worker_turn = None;
        }
    }
}

/// What the refresh policy sees of one slot, as ages (pure, testable).
#[derive(Debug, Clone, Default)]
pub struct SlotView {
    pub never_computed: bool,
    pub dirty: bool,
    pub refreshing: bool,
    pub incomplete: bool,
    pub since_full: Option<Duration>,
    pub since_fp_check: Option<Duration>,
    pub since_failed: Option<Duration>,
    pub viewed_ago: Option<Duration>,
}

/// Refresh urgency; later variants are served first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    SafetyTtl,
    Dirty,
    VisibleDirty,
    VisibleRunning,
}

/// What to do for one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Skip,
    /// Recompute without consulting the fingerprint.
    Recompute(Priority),
    /// Recompute only if the fingerprint changed since the last computation.
    CheckFingerprint(Priority),
}

/// The refresh policy. `running`: a process is running in the workspace.
/// Callers have already excluded workspaces that are idle > 14 days or have no
/// container.
pub fn decide(view: &SlotView, running: bool) -> Action {
    if view.refreshing {
        return Action::Skip;
    }
    if view
        .since_failed
        .is_some_and(|ago| ago < INCOMPLETE_RETRY_AFTER)
    {
        return Action::Skip;
    }
    let visible = view.viewed_ago.is_some_and(|ago| ago <= VISIBLE_WINDOW);
    let due = |since: Option<Duration>, every: Duration| since.is_none_or(|ago| ago >= every);

    if view.never_computed {
        return Action::Recompute(if visible {
            Priority::VisibleDirty
        } else {
            Priority::Dirty
        });
    }
    // Bounds that hold even for a running workspace: a fingerprint-blind edit
    // is picked up by the safety TTL, and a failed or partial result is retried
    // once its backoff expires (an unchanged fingerprint must not hide it).
    if due(view.since_full, SAFETY_TTL) {
        return Action::Recompute(Priority::SafetyTtl);
    }
    let incomplete_due = view.incomplete && due(view.since_full, INCOMPLETE_RETRY_AFTER);
    if incomplete_due || view.since_failed.is_some() {
        // A partial result is retried even while the workspace runs: with an
        // unchanged fingerprint it would otherwise stay partial until exit.
        return Action::Recompute(if visible {
            Priority::VisibleDirty
        } else {
            Priority::Dirty
        });
    }
    if running {
        // The start event dirties the slot but must not force a recompute: a
        // running workspace is re-checked on a short fingerprint-gated cadence,
        // and the exit event (not running any more) triggers the final one.
        return if visible && due(view.since_fp_check, RUNNING_RECHECK_EVERY) {
            Action::CheckFingerprint(Priority::VisibleRunning)
        } else {
            Action::Skip
        };
    }
    if view.dirty {
        return Action::Recompute(if visible {
            Priority::VisibleDirty
        } else {
            Priority::Dirty
        });
    }
    let every = if visible {
        VISIBLE_FINGERPRINT_EVERY
    } else {
        IDLE_FINGERPRINT_EVERY
    };
    if due(view.since_fp_check, every) {
        return Action::CheckFingerprint(if visible {
            Priority::VisibleDirty
        } else {
            Priority::SafetyTtl
        });
    }
    Action::Skip
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The git-touching work of one refresh, built by the caller so this module
/// stays independent of the database and git service.
pub struct RefreshWork {
    pub fingerprint: Box<dyn FnOnce() -> BoxFuture<Option<Fingerprint>> + Send>,
    pub compute: Box<dyn FnOnce() -> BoxFuture<Option<DiffStatsOutcome>> + Send>,
}

/// What `/summaries` serves for one workspace.
#[derive(Debug, Clone, Default)]
pub struct StatsSnapshot {
    pub revision: u64,
    pub stats: Option<DiffStats>,
    /// A refresh is running or has been queued: the counts may be out of date.
    pub stale: bool,
}

struct Pending {
    slot: Arc<Slot>,
    generation: u64,
    action: Action,
    seq: u64,
    work: RefreshWork,
}

fn priority_of(action: Action) -> Priority {
    match action {
        Action::Recompute(p) | Action::CheckFingerprint(p) => p,
        Action::Skip => Priority::SafetyTtl,
    }
}

impl Pending {
    fn priority(&self) -> Priority {
        priority_of(self.action)
    }
}

/// Worker: take the most urgent queued job (oldest first within a priority)
/// until the queue is empty. The worker count is decremented under the queue
/// lock, so a job enqueued concurrently always finds a worker or starts one.
async fn run_worker(queue: Arc<StdMutex<Queue>>, publications: Arc<Publications>) {
    loop {
        let job = {
            let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
            let next = queue
                .pending
                .iter()
                .filter(|(id, _)| !queue.in_flight.contains(id))
                .max_by_key(|(_, job)| (job.priority(), std::cmp::Reverse(job.seq)))
                .map(|(id, _)| *id);
            match next.and_then(|id| queue.pending.remove(&id).map(|job| (id, job))) {
                Some((id, job)) => {
                    queue.in_flight.insert(id);
                    (id, job)
                }
                None => {
                    queue.workers -= 1;
                    return;
                }
            }
        };
        let (workspace_id, job) = job;
        let published = run_job(workspace_id, job, &publications).await;
        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
            .remove(&workspace_id);
        // Let receivers see the settled queue, including any real follow-up.
        if published {
            publications.notify(workspace_id);
        }
    }
}

/// Execute one refresh. The fingerprint is taken *before* the computation, so
/// a write that lands during it is seen as a change by the next check.
async fn run_job(workspace_id: Uuid, job: Pending, publications: &Publications) -> bool {
    let slot = job.slot;
    let generation = job.generation;
    {
        let mut meta = slot.meta();
        if slot.generation.load(Ordering::Acquire) != generation {
            return false;
        }
        meta.refreshing = true;
    }
    let work = job.work;
    let fingerprint = (work.fingerprint)().await;
    if matches!(job.action, Action::CheckFingerprint(_)) {
        let mut meta = slot.meta();
        meta.last_fp_check = Some(Instant::now());
        // A check is only scheduled for a clean slot or a running workspace
        // (whose start event dirtied it), so `dirty` must not defeat it; a real
        // mutation queues its own recompute.
        let unchanged =
            fingerprint.is_some() && meta.fingerprint == fingerprint && meta.last_full.is_some();
        if unchanged {
            meta.refreshing = false;
            tracing::trace!(%workspace_id, "diff stats fingerprint unchanged; no recompute");
            return false;
        }
    }

    // Single-flight with every other path on this slot.
    let mut state = slot.state.clone().lock_owned().await;
    if slot.generation.load(Ordering::Acquire) != generation {
        slot.meta().refreshing = false;
        return false;
    }
    let result = (work.compute)().await;
    let published = match &result {
        Some(outcome) => {
            let accepted =
                slot.record_published(publications, generation, outcome, fingerprint, false);
            if accepted {
                *state = Some(Entry {
                    outcome: outcome.clone(),
                    computed_at: Instant::now(),
                    generation,
                });
                tracing::debug!(%workspace_id, complete = outcome.complete, "diff stats refreshed");
            }
            accepted
        }
        None => {
            let mut meta = slot.meta();
            if slot.generation.load(Ordering::Acquire) == generation {
                meta.last_known = None;
                meta.published_revision = None;
                meta.last_failed = Some(Instant::now());
                // Retry after the backoff even if the fingerprint is unchanged.
                meta.dirty = true;
            }
            tracing::debug!(%workspace_id, "diff stats refresh failed; not cached");
            false
        }
    };
    slot.meta().refreshing = false;
    published
}

#[derive(Default)]
struct Queue {
    pending: HashMap<Uuid, Pending>,
    /// Workspaces a worker is refreshing now. A follow-up job for one of them
    /// stays queued until it finishes, so two workers never block on one slot.
    in_flight: std::collections::HashSet<Uuid>,
    workers: usize,
    seq: u64,
}

pub struct DiffStatsCache {
    publications: Arc<Publications>,
    slots: Arc<DashMap<Uuid, Arc<Slot>>>,
    permits: Arc<Semaphore>,
    last_prune: StdMutex<Option<Instant>>,
    queue: Arc<StdMutex<Queue>>,
    refresh_concurrency: usize,
}

impl DiffStatsCache {
    pub fn new(concurrency: usize) -> Self {
        Self {
            publications: Arc::new(Publications {
                // Keep a new coordinator ahead of cached client snapshots after
                // a restart. Only the initial seed depends on wall time.
                revision: AtomicU64::new(chrono::Utc::now().timestamp_micros() as u64),
                sender: broadcast::channel(256).0,
            }),
            slots: Arc::new(DashMap::new()),
            permits: Arc::new(Semaphore::new(concurrency)),
            last_prune: StdMutex::new(None),
            queue: Arc::default(),
            refresh_concurrency: COORDINATOR_REFRESH_CONCURRENCY,
        }
    }

    /// Lower bound for a snapshot that intentionally omits counts (idle
    /// workspace or missing container).
    pub fn revision(&self) -> u64 {
        self.publications.revision.load(Ordering::Acquire)
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<Uuid> {
        self.publications.sender.subscribe()
    }

    // Read the counts and revision together. Both transports use the same
    // stale flag for outstanding coordinator refreshes and worker turns.
    fn snapshot(&self, id: Uuid, slot: &Slot) -> StatsSnapshot {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let meta = slot.meta();
        let worker_pending = meta
            .worker_turn
            .is_some_and(|(generation, _)| generation == slot.generation.load(Ordering::Acquire));
        StatsSnapshot {
            revision: meta.published_revision.unwrap_or_else(|| self.revision()),
            stats: meta.last_known.clone(),
            stale: worker_pending
                || queue.pending.contains_key(&id)
                || queue.in_flight.contains(&id),
        }
    }

    pub(super) fn published(&self, id: Uuid) -> Option<PublishedStats> {
        let slot = self.slots.get(&id)?;
        let snapshot = self.snapshot(id, &slot);
        let stats = snapshot.stats?;
        Some(PublishedStats {
            stats_revision: snapshot.revision,
            stats_stale: snapshot.stale,
            files_changed: stats.files_changed,
            lines_added: stats.lines_added,
            lines_removed: stats.lines_removed,
        })
    }

    #[cfg(test)]
    fn with_refresh_concurrency(mut self, n: usize) -> Self {
        self.refresh_concurrency = n;
        self
    }

    /// Return cached stats no older than `max_age`, or compute them once.
    pub async fn get_or_compute<F>(
        &self,
        workspace_id: Uuid,
        max_age: Duration,
        compute: F,
    ) -> Option<DiffStats>
    where
        F: Future<Output = Option<DiffStatsOutcome>> + Send + 'static,
    {
        self.maybe_prune();

        let slot = self.slots.entry(workspace_id).or_default().clone();
        let state = slot.state.clone().lock_owned().await;
        let generation = slot.generation.load(Ordering::Acquire);

        if let Some(entry) = state.as_ref()
            && entry.is_fresh(generation, max_age)
        {
            tracing::trace!(%workspace_id, "diff stats cache hit");
            return Some(entry.outcome.stats.clone());
        }

        // The leader's work outlives this caller: the task owns the slot lock
        // and the permit until the computation (and its blocking git work)
        // has finished and been published.
        let publications = self.publications.clone();
        let permits = self.permits.clone();
        let leader = tokio::spawn(async move {
            let mut state = state;
            // The semaphore is never closed, so acquire cannot fail.
            let _permit = permits.acquire_owned().await.ok()?;
            let result = compute.await;

            match &result {
                Some(outcome)
                    if slot.record_published(&publications, generation, outcome, None, false) =>
                {
                    *state = Some(Entry {
                        outcome: outcome.clone(),
                        computed_at: Instant::now(),
                        generation,
                    });
                    publications.notify(workspace_id);
                    tracing::debug!(
                        %workspace_id,
                        complete = outcome.complete,
                        "diff stats computed and cached"
                    );
                }
                Some(_) => {
                    *state = None;
                    tracing::debug!(
                        %workspace_id,
                        "diff stats invalidated during computation; result not cached"
                    );
                }
                None => {
                    tracing::debug!(%workspace_id, "diff stats computation failed; not cached");
                }
            }
            result.map(|outcome| outcome.stats)
        });

        match leader.await {
            Ok(stats) => stats,
            Err(error) => {
                tracing::warn!(%workspace_id, "diff stats computation panicked: {error}");
                None
            }
        }
    }

    /// Like [`Self::get_or_compute`], but waits at most `deadline`.
    ///
    /// A fresh hit is served even with a zero deadline. If the fresh value is
    /// still being computed when the deadline expires, returns the last known
    /// stats (`None` if never computed). The leader is not cancelled: it
    /// finishes and publishes, so a later call is a cache hit. A computation
    /// that finishes and fails still returns `None`.
    pub async fn get_within<F>(
        &self,
        workspace_id: Uuid,
        max_age: Duration,
        deadline: Duration,
        compute: F,
    ) -> Option<DiffStats>
    where
        F: Future<Output = Option<DiffStatsOutcome>> + Send + 'static,
    {
        // Holding the slot keeps it from being pruned before the fallback read.
        let slot = self.slots.entry(workspace_id).or_default().clone();
        match tokio::time::timeout(
            deadline,
            self.get_or_compute(workspace_id, max_age, compute),
        )
        .await
        {
            Ok(stats) => stats,
            Err(_) => {
                tracing::debug!(%workspace_id, "diff stats missed deadline; serving last known");
                slot.last_known()
            }
        }
    }

    /// Discard the workspace's cached stats and prevent any in-flight
    /// computation from publishing its (older) result.
    pub fn invalidate(&self, workspace_id: Uuid) {
        if let Some(slot) = self.slots.get(&workspace_id) {
            let mut meta = slot.meta();
            slot.generation.fetch_add(1, Ordering::AcqRel);
            meta.dirty = true;
        }
    }

    /// Keep the slot alive during remote sync, even before its first view.
    /// Otherwise pruning could reset the generation during computation.
    fn pin_generation(&self, id: Uuid) -> (Arc<Slot>, u64) {
        let slot = self.slots.entry(id).or_default().clone();
        let generation = slot.generation.load(Ordering::Acquire);
        (slot, generation)
    }

    pub fn generation(&self, workspace_id: Uuid) -> u64 {
        self.pin_generation(workspace_id).1
    }

    pub fn begin_worker_turn(&self, workspace_id: Uuid, ordinary: bool) -> WorkerDiffTurn {
        let slot = self.slots.entry(workspace_id).or_default().clone();
        let mut meta = slot.meta();
        let generation = slot.generation.load(Ordering::Acquire);
        // Persistent servers may never exit, so keep their normal checks.
        if ordinary {
            meta.worker_turn = Some((generation, Instant::now()));
        }
        drop(meta);
        WorkerDiffTurn {
            slot,
            workspace_id,
            generation,
        }
    }

    /// Publish a computation made elsewhere, unless an invalidation landed
    /// since `generation` was read. Returns the new generation on success.
    pub fn store_if_current(
        &self,
        workspace_id: Uuid,
        generation: u64,
        outcome: &DiffStatsOutcome,
        fingerprint: Option<Fingerprint>,
    ) -> Option<u64> {
        let slot = self.slots.entry(workspace_id).or_default().clone();
        if !slot.record_published(&self.publications, generation, outcome, fingerprint, true) {
            return None;
        }
        self.publications.notify(workspace_id);
        Some(generation.wrapping_add(1))
    }

    /// Recheck before using the worker's dirty set, and again after a commit.
    /// An external edit or a commit advancing the target needs a new scan.
    pub fn check_worker_fingerprint(
        &self,
        workspace_id: Uuid,
        generation: u64,
        expected: &[Option<(u64, u64)>],
        current: Option<&Fingerprint>,
        committed: &[bool],
    ) -> bool {
        let Some(slot) = self.slots.get(&workspace_id) else {
            return false;
        };
        let mut meta = slot.meta();
        if slot.generation.load(Ordering::Acquire) != generation {
            return false;
        }
        if let (Some(before), Some(after)) = (&mut meta.fingerprint, current)
            && before.0 == expected
        {
            if !committed.is_empty() {
                before.note_commits(after, committed);
            }
            if before == after {
                return true;
            }
        }
        slot.generation.fetch_add(1, Ordering::AcqRel);
        meta.dirty = true;
        false
    }

    /// Mark every listed workspace dirty (e.g. their diff target moved).
    pub fn invalidate_many(&self, workspace_ids: impl IntoIterator<Item = Uuid>) {
        for id in workspace_ids {
            self.invalidate(id);
        }
    }

    /// Record that a client is looking at this workspace.
    pub fn touch_viewed(&self, workspace_id: Uuid) {
        let slot = self.slots.entry(workspace_id).or_default().clone();
        slot.meta().last_viewed = Some(Instant::now());
    }

    /// An event wrote to the workspace (process exit, VK git op): mark it
    /// dirty and queue a recompute. Does nothing else; never awaits git.
    pub fn note_changed(&self, workspace_id: Uuid, work: RefreshWork) {
        self.invalidate(workspace_id);
        self.queue_dirty(workspace_id, work);
    }

    /// A follow-up can start between invalidation and enqueue. Refresh that
    /// generation without invalidating its worker or a newer publication.
    pub fn queue_dirty(&self, workspace_id: Uuid, work: RefreshWork) {
        let slot = self.slots.entry(workspace_id).or_default().clone();
        let generation = slot.generation.load(Ordering::Acquire);
        let view = slot.view(Instant::now());
        if !view.dirty && !view.never_computed {
            return;
        }
        let visible = view.viewed_ago.is_some_and(|ago| ago <= VISIBLE_WINDOW);
        let priority = if visible {
            Priority::VisibleDirty
        } else {
            Priority::Dirty
        };
        self.enqueue_with(
            workspace_id,
            Action::Recompute(priority),
            work,
            Some(generation),
            false,
        );
    }

    /// A client opened the workspace: mark it viewed and, unless it was
    /// computed in the last 30 s, queue a recompute. Opening is the point where
    /// a fingerprint-blind edit (in place, outside VK) is picked up.
    pub fn note_opened(&self, workspace_id: Uuid, work: impl FnOnce() -> RefreshWork) {
        let slot = self.slots.entry(workspace_id).or_default().clone();
        slot.meta().last_viewed = Some(Instant::now());
        let view = slot.view(Instant::now());
        if !view.refreshing
            && view
                .since_full
                .is_none_or(|ago| ago >= RUNNING_RECHECK_EVERY)
        {
            self.enqueue(
                workspace_id,
                Action::Recompute(Priority::VisibleDirty),
                work(),
            );
        }
    }

    /// The request path. Marks the workspace viewed, returns the last known
    /// stats immediately and queues whatever refresh the policy asks for.
    /// Never awaits git or a slot lock.
    pub fn plan_for_request(
        &self,
        workspace_id: Uuid,
        running: bool,
        work: impl FnOnce() -> RefreshWork,
    ) -> StatsSnapshot {
        self.maybe_prune();
        let slot = self.slots.entry(workspace_id).or_default().clone();
        slot.meta().last_viewed = Some(Instant::now());
        let generation = slot.generation.load(Ordering::Acquire);
        let view = slot.view(Instant::now());
        let action = decide(&view, running);
        // Defer routine running scans and allow the first turn to populate a
        // cold slot. Safety sweeps and failed/partial retries still win.
        let worker_turn = slot.meta().worker_turn;
        if running
            && let Some((expected, started)) = worker_turn
            && expected == generation
            && (matches!(action, Action::CheckFingerprint(_))
                || (view.never_computed
                    && view.since_failed.is_none()
                    && started.elapsed() < SAFETY_TTL))
        {
            return self.snapshot(workspace_id, &slot);
        }
        // A poll never queues a follow-up behind a refresh that is already
        // running (checked under the queue lock, so two racing polls cannot
        // both slip a job in); a genuine mutation does, through `note_changed`.
        if action != Action::Skip {
            self.enqueue_with(workspace_id, action, work(), Some(generation), true);
        }
        self.snapshot(workspace_id, &slot)
    }

    /// Queue a job (one entry per workspace: a repeat keeps the stronger kind
    /// and the higher priority) and start workers up to the bound.
    fn enqueue(&self, workspace_id: Uuid, action: Action, work: RefreshWork) {
        self.enqueue_with(workspace_id, action, work, None, false);
    }

    /// Drop a poll decision superseded by a publication or another refresh.
    /// The closure building the work can race a worker completion.
    fn enqueue_with(
        &self,
        workspace_id: Uuid,
        action: Action,
        work: RefreshWork,
        expected_generation: Option<u64>,
        poll: bool,
    ) {
        let slot = self.slots.entry(workspace_id).or_default().clone();
        let spawn_worker = {
            let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let generation = slot.generation.load(Ordering::Acquire);
            if expected_generation.is_some_and(|expected| expected != generation)
                || (poll && queue.in_flight.contains(&workspace_id))
            {
                return;
            }
            queue.seq += 1;
            let seq = queue.seq;
            match queue.pending.get_mut(&workspace_id) {
                Some(existing) => {
                    let priority = existing.priority().max(priority_of(action));
                    let recompute = matches!(existing.action, Action::Recompute(_))
                        || matches!(action, Action::Recompute(_));
                    existing.action = if recompute {
                        Action::Recompute(priority)
                    } else {
                        Action::CheckFingerprint(priority)
                    };
                    existing.work = work;
                    existing.generation = generation;
                }
                None => {
                    queue.pending.insert(
                        workspace_id,
                        Pending {
                            slot,
                            generation,
                            action,
                            seq,
                            work,
                        },
                    );
                }
            }
            if queue.workers < self.refresh_concurrency {
                queue.workers += 1;
                true
            } else {
                false
            }
        };
        if spawn_worker {
            tokio::spawn(run_worker(self.queue.clone(), self.publications.clone()));
        }
    }

    fn maybe_prune(&self) {
        let now = Instant::now();
        {
            let Ok(mut last) = self.last_prune.lock() else {
                return;
            };
            if last.is_some_and(|at| now.duration_since(at) < PRUNE_EVERY) {
                return;
            }
            *last = Some(now);
        }
        self.slots.retain(|_, slot| {
            // In use: a caller or leader task holds a clone.
            if Arc::strong_count(slot) > 1 {
                return true;
            }
            let meta = slot.meta();
            if meta.refreshing {
                return true;
            }
            let last_touch = [meta.last_full, meta.last_viewed]
                .into_iter()
                .flatten()
                .max();
            last_touch.is_some_and(|at| now.duration_since(at) <= SLOT_RETENTION)
        });
    }

    #[cfg(test)]
    fn slot_count(&self) -> usize {
        self.slots.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn test_fingerprint(n: usize) -> Fingerprint {
        Fingerprint(vec![Some((n as u64, n as u64))])
    }

    fn outcome(files: usize, complete: bool) -> DiffStatsOutcome {
        DiffStatsOutcome {
            stats: DiffStats {
                files_changed: files,
                lines_added: files * 10,
                lines_removed: files,
            },
            complete,
        }
    }

    /// A compute future that counts its runs, optionally takes `delay`, and
    /// yields a complete outcome with `files` changed files.
    fn counted(
        calls: &Arc<AtomicUsize>,
        files: usize,
        delay: Duration,
    ) -> impl Future<Output = Option<DiffStatsOutcome>> + Send + 'static {
        let calls = calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            Some(outcome(files, true))
        }
    }

    const NOW: Duration = Duration::ZERO;

    #[tokio::test(start_paused = true)]
    async fn returns_cached_stats_within_max_age() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let max_age = Duration::from_secs(30);

        let first = cache
            .get_or_compute(id, max_age, counted(&calls, 1, NOW))
            .await;
        tokio::time::advance(Duration::from_secs(29)).await;
        let second = cache
            .get_or_compute(id, max_age, counted(&calls, 2, NOW))
            .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.unwrap().files_changed, 1);
        assert_eq!(second.unwrap().files_changed, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn recomputes_after_max_age() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let max_age = Duration::from_secs(30);

        cache
            .get_or_compute(id, max_age, counted(&calls, 1, NOW))
            .await;
        tokio::time::advance(Duration::from_secs(31)).await;
        let fresh = cache
            .get_or_compute(id, max_age, counted(&calls, 2, NOW))
            .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(fresh.unwrap().files_changed, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shorter_max_age_forces_recompute_of_an_entry_cached_for_longer() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));

        cache
            .get_or_compute(
                id,
                DiffStatsFreshness::Idle.max_age(),
                counted(&calls, 1, NOW),
            )
            .await;
        tokio::time::advance(Duration::from_secs(45)).await;
        cache
            .get_or_compute(
                id,
                DiffStatsFreshness::Running.max_age(),
                counted(&calls, 2, NOW),
            )
            .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_callers_share_one_computation() {
        let cache = Arc::new(DiffStatsCache::new(4));
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let cache = cache.clone();
                let compute = counted(&calls, 3, Duration::from_secs(2));
                tokio::spawn(async move {
                    cache
                        .get_or_compute(id, Duration::from_secs(30), compute)
                        .await
                })
            })
            .collect();

        for handle in handles {
            assert_eq!(handle.await.unwrap().unwrap().files_changed, 3);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_caller_does_not_abandon_the_computation() {
        let cache = Arc::new(DiffStatsCache::new(1));
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let max_age = Duration::from_secs(30);

        let first = {
            let cache = cache.clone();
            let compute = counted(&calls, 5, Duration::from_secs(5));
            tokio::spawn(async move { cache.get_or_compute(id, max_age, compute).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        first.abort();
        let _ = first.await;

        // The leader keeps the slot and the only permit: a second caller for
        // the same workspace joins it instead of starting a duplicate.
        let second = cache
            .get_or_compute(id, max_age, counted(&calls, 6, NOW))
            .await;
        assert_eq!(second.unwrap().files_changed, 5);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn invalidate_forces_recompute() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let max_age = Duration::from_secs(300);

        cache
            .get_or_compute(id, max_age, counted(&calls, 1, NOW))
            .await;
        cache.invalidate(id);
        let fresh = cache
            .get_or_compute(id, max_age, counted(&calls, 2, NOW))
            .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(fresh.unwrap().files_changed, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn invalidation_during_computation_blocks_stale_write_back() {
        let cache = Arc::new(DiffStatsCache::new(4));
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let max_age = Duration::from_secs(300);

        let leader = {
            let cache = cache.clone();
            let compute = counted(&calls, 1, Duration::from_secs(5));
            tokio::spawn(async move { cache.get_or_compute(id, max_age, compute).await })
        };
        // Let the leader start computing, then invalidate mid-flight.
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.invalidate(id);

        // The leader's caller still gets its result...
        assert_eq!(leader.await.unwrap().unwrap().files_changed, 1);
        // ...but it was not stored, so the next reader recomputes.
        let next = cache
            .get_or_compute(id, max_age, counted(&calls, 2, NOW))
            .await;
        assert_eq!(next.unwrap().files_changed, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_are_not_cached() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let max_age = Duration::from_secs(300);

        let failed = {
            let calls = calls.clone();
            cache
                .get_or_compute(id, max_age, async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    None
                })
                .await
        };
        let retried = cache
            .get_or_compute(id, max_age, counted(&calls, 4, NOW))
            .await;

        assert!(failed.is_none());
        assert_eq!(retried.unwrap().files_changed, 4);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_results_are_served_but_retried_after_a_minute() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let max_age = DiffStatsFreshness::Archived.max_age();
        let partial = || {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(outcome(7, false))
            }
        };

        let first = cache.get_or_compute(id, max_age, partial()).await;
        tokio::time::advance(Duration::from_secs(59)).await;
        cache.get_or_compute(id, max_age, partial()).await;
        assert_eq!(first.unwrap().files_changed, 7);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_secs(2)).await;
        cache.get_or_compute(id, max_age, partial()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrency_is_bounded_across_workspaces() {
        let cache = Arc::new(DiffStatsCache::new(2));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..6)
            .map(|_| {
                let cache = cache.clone();
                let running = running.clone();
                let peak = peak.clone();
                tokio::spawn(async move {
                    cache
                        .get_or_compute(Uuid::new_v4(), Duration::from_secs(30), async move {
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            running.fetch_sub(1, Ordering::SeqCst);
                            Some(outcome(1, true))
                        })
                        .await
                })
            })
            .collect();
        for handle in handles {
            handle.await.unwrap();
        }

        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_expired_slots_are_pruned() {
        let cache = DiffStatsCache::new(4);
        let calls = Arc::new(AtomicUsize::new(0));

        cache
            .get_or_compute(
                Uuid::new_v4(),
                Duration::from_secs(30),
                counted(&calls, 1, NOW),
            )
            .await;
        tokio::time::advance(SLOT_RETENTION + PRUNE_EVERY + Duration::from_secs(1)).await;
        cache
            .get_or_compute(
                Uuid::new_v4(),
                Duration::from_secs(30),
                counted(&calls, 1, NOW),
            )
            .await;

        assert_eq!(cache.slot_count(), 1);
    }

    const IDLE: Duration = Duration::from_secs(300);
    const BUDGET: Duration = Duration::from_secs(3);

    /// Seed `id` with a complete result of `files`, then let it go stale.
    async fn seed_stale(cache: &DiffStatsCache, id: Uuid, calls: &Arc<AtomicUsize>, files: usize) {
        cache
            .get_or_compute(id, IDLE, counted(calls, files, NOW))
            .await;
        tokio::time::advance(IDLE + Duration::from_secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn get_within_returns_last_known_when_recompute_exceeds_deadline() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        seed_stale(&cache, id, &calls, 1).await;

        let bounded = cache
            .get_within(
                id,
                IDLE,
                BUDGET,
                counted(&calls, 2, Duration::from_secs(10)),
            )
            .await;
        assert_eq!(bounded.unwrap().files_changed, 1);

        // The leader was not cancelled: it publishes for the next caller.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let next = cache
            .get_within(id, IDLE, Duration::ZERO, counted(&calls, 3, NOW))
            .await;
        assert_eq!(next.unwrap().files_changed, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn get_within_returns_none_for_never_computed_slow_workspace_then_serves_published_value()
    {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));

        let first = cache
            .get_within(
                id,
                IDLE,
                BUDGET,
                counted(&calls, 4, Duration::from_secs(10)),
            )
            .await;
        assert!(first.is_none());

        tokio::time::sleep(Duration::from_secs(10)).await;
        // A zero deadline still serves a fresh hit.
        let second = cache
            .get_within(id, IDLE, Duration::ZERO, counted(&calls, 5, NOW))
            .await;
        assert_eq!(second.unwrap().files_changed, 4);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn invalidated_entry_keeps_last_known_fallback_but_is_not_fresh() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        cache
            .get_or_compute(id, IDLE, counted(&calls, 1, NOW))
            .await;

        // Invalidated stats are never served while a recompute fits the budget.
        cache.invalidate(id);
        let recomputed = cache
            .get_within(id, IDLE, BUDGET, counted(&calls, 2, NOW))
            .await;
        assert_eq!(recomputed.unwrap().files_changed, 2);

        // Invalidation keeps the last known value as a deadline fallback.
        cache.invalidate(id);
        let fallback = cache
            .get_within(
                id,
                IDLE,
                BUDGET,
                counted(&calls, 3, Duration::from_secs(10)),
            )
            .await;
        assert_eq!(fallback.unwrap().files_changed, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn get_within_returns_fresh_result_when_compute_finishes_in_time() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        seed_stale(&cache, id, &calls, 1).await;

        let fresh = cache
            .get_within(id, IDLE, BUDGET, counted(&calls, 2, Duration::from_secs(1)))
            .await;
        assert_eq!(fresh.unwrap().files_changed, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn get_within_reports_none_for_a_finished_failed_compute() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        seed_stale(&cache, id, &calls, 1).await;

        let failed = cache.get_within(id, IDLE, BUDGET, async { None }).await;
        assert!(failed.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_that_misses_the_deadline_behind_a_leader_starts_no_compute() {
        let cache = Arc::new(DiffStatsCache::new(4));
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        seed_stale(&cache, id, &calls, 1).await;

        let leader = cache
            .get_within(
                id,
                IDLE,
                Duration::from_secs(1),
                counted(&calls, 2, Duration::from_secs(10)),
            )
            .await;
        let joiner = cache
            .get_within(id, IDLE, Duration::from_secs(1), counted(&calls, 3, NOW))
            .await;
        assert_eq!(leader.unwrap().files_changed, 1);
        assert_eq!(joiner.unwrap().files_changed, 1);

        tokio::time::sleep(Duration::from_secs(10)).await;
        let published = cache
            .get_or_compute(id, IDLE, counted(&calls, 4, NOW))
            .await;
        assert_eq!(published.unwrap().files_changed, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    // ---- change-driven refresh -------------------------------------------

    fn view() -> SlotView {
        SlotView {
            never_computed: false,
            since_full: Some(Duration::from_secs(10)),
            since_fp_check: Some(Duration::from_secs(10)),
            viewed_ago: Some(Duration::from_secs(5)),
            ..SlotView::default()
        }
    }

    #[test]
    fn decide_never_computed_visible_recomputes_now() {
        let v = SlotView {
            never_computed: true,
            since_full: None,
            since_fp_check: None,
            ..view()
        };
        assert_eq!(decide(&v, false), Action::Recompute(Priority::VisibleDirty));
        let hidden = SlotView {
            viewed_ago: None,
            ..v
        };
        assert_eq!(decide(&hidden, false), Action::Recompute(Priority::Dirty));
    }

    #[test]
    fn decide_dirty_visible_is_urgent_and_dirty_hidden_is_background() {
        let dirty = SlotView {
            dirty: true,
            ..view()
        };
        assert_eq!(
            decide(&dirty, false),
            Action::Recompute(Priority::VisibleDirty)
        );
        let hidden = SlotView {
            viewed_ago: Some(Duration::from_secs(600)),
            ..dirty
        };
        assert_eq!(decide(&hidden, false), Action::Recompute(Priority::Dirty));
    }

    #[test]
    fn decide_running_dirty_is_not_recomputed_by_the_start_event() {
        // The start event marks the slot dirty; a running workspace must still
        // wait for the fingerprint-gated 30s cadence.
        let started = SlotView {
            dirty: true,
            ..view()
        };
        assert_eq!(decide(&started, true), Action::Skip);
        let due = SlotView {
            dirty: true,
            since_fp_check: Some(RUNNING_RECHECK_EVERY),
            ..view()
        };
        assert_eq!(
            decide(&due, true),
            Action::CheckFingerprint(Priority::VisibleRunning)
        );
        // Once it exits (not running) the dirty slot is recomputed.
        assert_eq!(
            decide(&started, false),
            Action::Recompute(Priority::VisibleDirty)
        );
    }

    #[test]
    fn decide_clean_entry_is_checked_by_fingerprint_not_recomputed() {
        let visible = SlotView {
            since_fp_check: Some(VISIBLE_FINGERPRINT_EVERY),
            ..view()
        };
        assert_eq!(
            decide(&visible, false),
            Action::CheckFingerprint(Priority::VisibleDirty)
        );
        let hidden = SlotView {
            viewed_ago: None,
            since_fp_check: Some(IDLE_FINGERPRINT_EVERY),
            ..view()
        };
        assert_eq!(
            decide(&hidden, false),
            Action::CheckFingerprint(Priority::SafetyTtl)
        );
        assert_eq!(decide(&view(), false), Action::Skip);
    }

    #[test]
    fn decide_retries_partial_results_even_while_running() {
        let partial = SlotView {
            incomplete: true,
            since_full: Some(INCOMPLETE_RETRY_AFTER),
            since_fp_check: Some(Duration::from_secs(1)),
            ..view()
        };
        assert_eq!(
            decide(&partial, true),
            Action::Recompute(Priority::VisibleDirty)
        );
        let fresh_partial = SlotView {
            since_full: Some(Duration::from_secs(5)),
            ..partial
        };
        assert_eq!(decide(&fresh_partial, true), Action::Skip);
    }

    #[test]
    fn decide_safety_ttl_and_expired_failures_apply_while_running() {
        let old = SlotView {
            since_full: Some(SAFETY_TTL),
            ..view()
        };
        assert_eq!(decide(&old, true), Action::Recompute(Priority::SafetyTtl));
        let failed = SlotView {
            dirty: true,
            since_failed: Some(INCOMPLETE_RETRY_AFTER),
            ..view()
        };
        assert_eq!(
            decide(&failed, true),
            Action::Recompute(Priority::VisibleDirty)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn opening_a_workspace_refreshes_unless_computed_moments_ago() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::ZERO));
        settle().await;
        cache.note_opened(id, || work(&calls, &fp, 2, Duration::ZERO));
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "just computed");
        tokio::time::advance(Duration::from_secs(31)).await;
        cache.note_opened(id, || work(&calls, &fp, 2, Duration::ZERO));
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn remote_publication_cannot_outlive_its_generation_during_pruning() {
        let cache = DiffStatsCache::new(1);
        let id = Uuid::new_v4();
        let mut updates = cache.subscribe();
        let (_slot, generation) = cache.pin_generation(id);
        cache.maybe_prune();
        assert_eq!(cache.slot_count(), 1);
        cache.invalidate(id);
        cache.store_if_current(id, generation, &outcome(4, true), None);
        assert!(updates.is_empty());
        assert!(cache.published(id).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn summary_transports_agree_during_backoff_and_retry() {
        let cache = DiffStatsCache::new(1);
        let id = Uuid::new_v4();
        cache.store_if_current(id, cache.generation(id), &outcome(3, false), None);
        let snapshot = cache.plan_for_request(id, false, unreachable_work);
        assert!(!snapshot.stale);
        assert_eq!(cache.published(id).unwrap().stats_stale, snapshot.stale);

        tokio::time::advance(INCOMPLETE_RETRY_AFTER).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let snapshot = cache.plan_for_request(id, false, || {
            work(&calls, &calls, 5, Duration::from_secs(1))
        });
        assert!(snapshot.stale);
        assert_eq!(cache.published(id).unwrap().stats_stale, snapshot.stale);
    }

    #[test]
    fn snapshot_pairs_each_workspace_with_its_own_publication() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let publish = |id, files| {
            cache.store_if_current(id, cache.generation(id), &outcome(files, true), None);
            cache.revision()
        };
        let first = publish(id, 1);
        let second = publish(id, 2);
        let third = publish(other, 3);
        let snapshot = cache.plan_for_request(id, false, unreachable_work);
        assert!(first < second && second < third);
        assert_eq!(snapshot.revision, second);
        assert_eq!(snapshot.stats.unwrap().files_changed, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn store_if_current_publishes_unless_invalidated() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let fp = Some(test_fingerprint(1));
        let mut updates = cache.subscribe();
        let generation = cache.generation(id);
        cache.store_if_current(id, generation, &outcome(5, true), fp.clone());
        assert_eq!(updates.try_recv().unwrap(), id);
        let snapshot = cache.plan_for_request(id, false, unreachable_work);
        assert_eq!(snapshot.stats.unwrap().files_changed, 5);
        assert!(!snapshot.stale);

        // An invalidation after the generation was read blocks publication.
        let stale_generation = cache.generation(id);
        cache.invalidate(id);
        cache.store_if_current(id, stale_generation, &outcome(9, true), fp);
        assert!(updates.is_empty());
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let snapshot = cache.plan_for_request(id, false, || work(&calls, &fp, 6, Duration::ZERO));
        assert_eq!(snapshot.stats.unwrap().files_changed, 5);
        assert!(snapshot.stale);
    }

    #[tokio::test(start_paused = true)]
    async fn worker_exit_supersedes_a_running_refresh_and_the_next_poll_needs_no_git() {
        let cache = DiffStatsCache::new(1);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::from_secs(5)));
        settle().await;
        let mut updates = cache.subscribe();
        let turn = cache.begin_worker_turn(id, true);
        assert!(
            cache
                .store_if_current(id, turn.generation, &outcome(7, true), None)
                .is_some()
        );
        assert_eq!(updates.try_recv().unwrap(), id);
        assert_eq!(cache.published(id).unwrap().files_changed, 7);
        assert_eq!(
            cache
                .plan_for_request(id, false, unreachable_work)
                .stats
                .unwrap()
                .files_changed,
            7
        );
        tokio::time::sleep(Duration::from_secs(6)).await;
        let next = cache.plan_for_request(id, false, unreachable_work);
        assert_eq!(next.stats.unwrap().files_changed, 7);
        assert!(!next.stale);
        assert!(updates.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn completion_during_poll_planning_prevents_a_late_scan() {
        let cache = DiffStatsCache::new(1);
        let id = Uuid::new_v4();
        let generation = cache.generation(id);
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.plan_for_request(id, false, || {
            assert!(
                cache
                    .store_if_current(id, generation, &outcome(8, true), None)
                    .is_some()
            );
            work(&calls, &fp, 1, Duration::ZERO)
        });
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            cache
                .plan_for_request(id, false, unreachable_work)
                .stats
                .unwrap()
                .files_changed,
            8
        );
    }

    #[tokio::test(start_paused = true)]
    async fn worker_turn_pins_cold_slot_and_releases_polling_on_fallback() {
        let cache = DiffStatsCache::new(1);
        let id = Uuid::new_v4();
        let turn = cache.begin_worker_turn(id, true);
        tokio::time::advance(PRUNE_EVERY).await;
        assert!(
            cache
                .plan_for_request(id, true, || panic!("duplicate scan"))
                .stale
        );
        tokio::time::advance(SLOT_RETENTION).await;
        cache.maybe_prune();
        cache.invalidate(id);
        assert!(
            cache
                .store_if_current(id, turn.generation, &outcome(7, true), None)
                .is_none()
        );
        drop(turn);
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.note_changed(id, work(&calls, &fp, 4, Duration::ZERO));
        settle().await;
        assert_eq!(
            cache
                .plan_for_request(id, false, unreachable_work)
                .stats
                .unwrap()
                .files_changed,
            4
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn worker_turn_allows_safety_and_partial_retries() {
        for (complete, age) in [(true, SAFETY_TTL), (false, INCOMPLETE_RETRY_AFTER)] {
            let cache = DiffStatsCache::new(1);
            let id = Uuid::new_v4();
            cache.store_if_current(id, cache.generation(id), &outcome(1, complete), None);
            cache.invalidate(id);
            let _turn = cache.begin_worker_turn(id, true);
            tokio::time::advance(RUNNING_RECHECK_EVERY).await;
            cache.plan_for_request(id, true, || panic!("routine running check"));
            tokio::time::advance(age).await;
            let calls = Arc::new(AtomicUsize::new(0));
            let fp = Arc::new(AtomicUsize::new(0));
            cache.plan_for_request(id, true, || work(&calls, &fp, 4, Duration::ZERO));
            settle().await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn worker_commit_hints_expire_on_external_edits_and_target_moves() {
        let cache = DiffStatsCache::new(1);
        let id = Uuid::new_v4();
        let initial = Fingerprint(vec![None; 12]);
        for (changed, commits) in [(0, vec![]), (5, vec![true])] {
            let generation = cache
                .store_if_current(
                    id,
                    cache.generation(id),
                    &outcome(1, true),
                    Some(initial.clone()),
                )
                .unwrap();
            assert!(cache.check_worker_fingerprint(
                id,
                generation,
                &initial.0,
                Some(&initial),
                &[]
            ));
            let mut current = initial.clone();
            current.0[changed] = Some((1, 2));
            assert!(!cache.check_worker_fingerprint(
                id,
                generation,
                &initial.0,
                Some(&current),
                &commits
            ));
            assert_ne!(generation, cache.generation(id));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fallback_after_handoff_preserves_the_follow_up_worker_generation() {
        let cache = DiffStatsCache::new(1);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let first = cache.begin_worker_turn(id, true);
        cache.invalidate(id); // first exit without counts
        cache.invalidate(id); // follow-up starts during handoff
        let next = cache.begin_worker_turn(id, true);
        cache.queue_dirty(id, work(&calls, &fp, 3, Duration::ZERO));
        drop(first);
        settle().await;
        let snapshot = cache.plan_for_request(id, true, unreachable_work);
        assert_eq!(snapshot.stats.unwrap().files_changed, 3);
        assert!(
            cache
                .store_if_current(id, next.generation, &outcome(4, true), None)
                .is_some()
        );
        cache.queue_dirty(id, unreachable_work());
        settle().await;
        let snapshot = cache.plan_for_request(id, false, unreachable_work);
        assert_eq!(snapshot.stats.unwrap().files_changed, 4);
        assert!(!snapshot.stale);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_fallback_survives_pruning_an_unviewed_slot() {
        let cache = DiffStatsCache::new(1).with_refresh_concurrency(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.note_changed(Uuid::new_v4(), work(&calls, &fp, 1, PRUNE_EVERY * 2));
        settle().await;
        let id = Uuid::new_v4();
        let turn = cache.begin_worker_turn(id, true);
        cache.note_changed(id, work(&calls, &fp, 2, Duration::ZERO));
        drop(turn);
        tokio::time::advance(PRUNE_EVERY).await;
        cache.maybe_prune();
        tokio::time::sleep(PRUNE_EVERY * 2).await;
        assert_eq!(
            cache
                .plan_for_request(id, false, unreachable_work)
                .stats
                .unwrap()
                .files_changed,
            2
        );
    }

    fn unreachable_work() -> RefreshWork {
        RefreshWork {
            fingerprint: Box::new(|| Box::pin(async { panic!("no refresh expected") })),
            compute: Box::new(|| Box::pin(async { panic!("no refresh expected") })),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_refresh_is_reported_stale() {
        let cache = DiffStatsCache::new(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let (busy, queued) = (Uuid::new_v4(), Uuid::new_v4());
        cache.note_changed(busy, work(&calls, &fp, 1, Duration::from_secs(60)));
        settle().await;
        cache.plan_for_request(queued, false, || work(&calls, &fp, 1, Duration::ZERO));
        cache.plan_for_request(queued, true, || work(&calls, &fp, 1, Duration::ZERO));
        assert!(
            cache
                .plan_for_request(queued, false, || work(&calls, &fp, 1, Duration::ZERO))
                .stale
        );
    }

    #[test]
    fn decide_safety_ttl_and_failure_backoff() {
        let old = SlotView {
            since_full: Some(SAFETY_TTL),
            ..view()
        };
        assert_eq!(decide(&old, false), Action::Recompute(Priority::SafetyTtl));
        let failed = SlotView {
            dirty: true,
            since_failed: Some(Duration::from_secs(5)),
            ..view()
        };
        assert_eq!(decide(&failed, false), Action::Skip);
        let refreshing = SlotView {
            dirty: true,
            refreshing: true,
            ..view()
        };
        assert_eq!(decide(&refreshing, false), Action::Skip);
    }

    /// Work whose fingerprint is `fp` and whose compute counts runs.
    fn work(
        calls: &Arc<AtomicUsize>,
        fp: &Arc<AtomicUsize>,
        files: usize,
        delay: Duration,
    ) -> RefreshWork {
        let calls = calls.clone();
        let fp = fp.clone();
        RefreshWork {
            fingerprint: Box::new(move || {
                Box::pin(async move {
                    let n = fp.load(Ordering::SeqCst);
                    Some(test_fingerprint(n))
                })
            }),
            compute: Box::new(move || {
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    Some(outcome(files, true))
                })
            }),
        }
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn invalidation_during_fingerprint_only_announces_the_follow_up() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let mut updates = cache.subscribe();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let mut first = work(&calls, &fp, 9, NOW);
        first.fingerprint = Box::new(move || {
            Box::pin(async move {
                started.send(()).unwrap();
                resume.await.unwrap();
                None
            })
        });
        cache.note_changed(id, first);
        waiting.await.unwrap();
        cache.note_changed(id, work(&calls, &fp, 2, NOW));
        release.send(()).unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, id);
        assert_eq!(cache.published(id).unwrap().files_changed, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(updates.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn exit_refresh_notifies_without_a_poll_and_rejects_superseded_work() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let mut updates = cache.subscribe();
        let before = cache.revision();
        cache.note_changed(id, work(&calls, &fp, 9, Duration::from_secs(1)));
        settle().await;
        cache.note_changed(id, work(&calls, &fp, 0, Duration::from_secs(1)));
        let received = tokio::time::timeout(Duration::from_secs(5), updates.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, id);
        assert_eq!(cache.revision(), before + 1);
        let stats = cache.published(id).unwrap();
        assert_eq!(stats.stats_revision, cache.revision());
        assert_eq!(stats.files_changed, 0);
        assert!(!stats.stats_stale);
    }

    #[tokio::test(start_paused = true)]
    async fn the_request_path_never_awaits_git() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));

        // The compute hangs for an hour; the (synchronous) request path must
        // still return at once, flagged stale with no stats yet.
        let snapshot = cache.plan_for_request(id, false, || {
            work(&calls, &fp, 1, Duration::from_secs(3600))
        });
        assert!(snapshot.stats.is_none());
        assert!(snapshot.stale);

        // A second poll while the refresh is in flight does not block or start another.
        settle().await;
        let again = cache.plan_for_request(id, false, || work(&calls, &fp, 9, Duration::ZERO));
        assert!(again.stale);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refresh_publishes_and_clears_stale() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));

        cache.plan_for_request(id, false, || work(&calls, &fp, 3, Duration::from_secs(1)));
        tokio::time::sleep(Duration::from_secs(2)).await;
        let snapshot = cache.plan_for_request(id, false, || work(&calls, &fp, 9, Duration::ZERO));
        assert_eq!(snapshot.stats.unwrap().files_changed, 3);
        assert!(!snapshot.stale);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn events_mark_dirty_and_recompute_each_kind() {
        // Process exit, VK git operation and target-ref move all reach the cache
        // as `note_changed` (exit/git op) or `invalidate_many` (target move).
        let cache = DiffStatsCache::new(4);
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let (exit, git_op, moved) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for id in [exit, git_op, moved] {
            cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::ZERO));
        }
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        cache.note_changed(exit, work(&calls, &fp, 2, Duration::ZERO));
        cache.note_changed(git_op, work(&calls, &fp, 2, Duration::ZERO));
        cache.invalidate_many([moved]);
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 5, "exit and git op recompute");

        let view = |id| cache.slots.get(&id).unwrap().view(Instant::now());
        assert!(view(moved).dirty, "target move marks dirty");
        let snapshot =
            cache.plan_for_request(moved, false, || work(&calls, &fp, 2, Duration::ZERO));
        assert!(snapshot.stale, "dirty entry is served stale and refreshed");
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert!(!view(moved).dirty);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unchanged_fingerprint_is_not_recomputed() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(7));

        cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::ZERO));
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Two fingerprint checks with the same fingerprint: no recompute.
        for _ in 0..2 {
            tokio::time::advance(VISIBLE_FINGERPRINT_EVERY + Duration::from_secs(1)).await;
            cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::ZERO));
            settle().await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The fingerprint changes: the next check recomputes.
        fp.store(8, Ordering::SeqCst);
        tokio::time::advance(VISIBLE_FINGERPRINT_EVERY + Duration::from_secs(1)).await;
        cache.plan_for_request(id, false, || work(&calls, &fp, 5, Duration::ZERO));
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_visible_running_workspace_recomputes_at_most_once_per_30s() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));

        cache.plan_for_request(id, true, || work(&calls, &fp, 1, Duration::ZERO));
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The tree changes on every poll, polled every 5s for 60s.
        for _ in 0..12 {
            fp.fetch_add(1, Ordering::SeqCst);
            tokio::time::advance(Duration::from_secs(5)).await;
            cache.plan_for_request(id, true, || work(&calls, &fp, 1, Duration::ZERO));
            settle().await;
        }
        // 1 initial + at most one per 30s window (2 windows in 60s).
        let total = calls.load(Ordering::SeqCst);
        assert!((2..=3).contains(&total), "got {total}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_event_does_not_defeat_the_running_fingerprint_gate() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::ZERO));
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A read-only turn starts (dirty) and runs for ten minutes, polled every 15s.
        cache.invalidate(id);
        for _ in 0..40 {
            tokio::time::advance(Duration::from_secs(15)).await;
            cache.plan_for_request(id, true, || work(&calls, &fp, 1, Duration::ZERO));
            settle().await;
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "unchanged tree: no recompute"
        );

        // It exits: one recompute.
        cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::ZERO));
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_refresh_is_retried_after_backoff_even_if_the_fingerprint_is_unchanged() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::ZERO));
        settle().await;

        cache.invalidate(id);
        let failing = || RefreshWork {
            fingerprint: Box::new(|| Box::pin(async { Some(test_fingerprint(0)) })),
            compute: Box::new(|| Box::pin(async { None })),
        };
        cache.plan_for_request(id, false, failing);
        settle().await;
        assert!(cache.plan_for_request(id, false, failing).stats.is_none());

        tokio::time::advance(INCOMPLETE_RETRY_AFTER + Duration::from_secs(1)).await;
        let snapshot = cache.plan_for_request(id, false, || work(&calls, &fp, 4, Duration::ZERO));
        assert!(snapshot.stale);
        settle().await;
        let after = cache.plan_for_request(id, false, || work(&calls, &fp, 9, Duration::ZERO));
        assert_eq!(after.stats.unwrap().files_changed, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_follow_up_for_an_in_flight_workspace_does_not_occupy_a_second_worker() {
        let cache = DiffStatsCache::new(4);
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let (busy, other) = (Uuid::new_v4(), Uuid::new_v4());
        cache.note_changed(busy, work(&calls, &fp, 1, Duration::from_secs(10)));
        settle().await;
        // A mutation lands mid-refresh, then an unrelated workspace is queued.
        cache.note_changed(busy, work(&calls, &fp, 2, Duration::ZERO));
        cache.note_changed(other, work(&calls, &fp, 3, Duration::ZERO));
        settle().await;
        let seen = |id| {
            cache
                .slots
                .get(&id)
                .unwrap()
                .last_known()
                .map(|s| s.files_changed)
        };
        assert_eq!(seen(other), Some(3), "the second worker stays free");
        assert_eq!(seen(busy), None, "the first refresh is still running");
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert_eq!(
            seen(busy),
            Some(2),
            "the follow-up ran after the first finished"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn invalidation_mid_refresh_keeps_the_slot_dirty() {
        let cache = DiffStatsCache::new(4);
        let id = Uuid::new_v4();
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        cache.plan_for_request(id, false, || work(&calls, &fp, 1, Duration::from_secs(5)));
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.invalidate(id);
        tokio::time::sleep(Duration::from_secs(10)).await;
        let snapshot = cache.plan_for_request(id, false, || work(&calls, &fp, 2, Duration::ZERO));
        assert!(
            snapshot.stale,
            "the stale result must not be treated as fresh"
        );
        settle().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_concurrency_is_bounded_and_visible_goes_first() {
        let cache = DiffStatsCache::new(4).with_refresh_concurrency(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let fp = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(StdMutex::new(Vec::new()));
        let tagged = |tag: &'static str, delay: Duration| {
            let order = order.clone();
            let calls = calls.clone();
            RefreshWork {
                fingerprint: Box::new(|| Box::pin(async { None })),
                compute: Box::new(move || {
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        order.lock().unwrap().push(tag);
                        tokio::time::sleep(delay).await;
                        Some(outcome(1, true))
                    })
                }),
            }
        };
        let _ = &fp;
        let (first, hidden, visible) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        cache.touch_viewed(visible);
        cache.enqueue(
            first,
            Action::Recompute(Priority::Dirty),
            tagged("first", Duration::from_secs(1)),
        );
        settle().await;
        cache.enqueue(
            hidden,
            Action::Recompute(Priority::Dirty),
            tagged("hidden", Duration::ZERO),
        );
        cache.enqueue(
            visible,
            Action::Recompute(Priority::VisibleDirty),
            tagged("visible", Duration::ZERO),
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(*order.lock().unwrap(), vec!["first", "visible", "hidden"]);
    }

    #[test]
    fn freshness_tiers_follow_workspace_state() {
        assert_eq!(
            DiffStatsFreshness::for_workspace(true, true),
            DiffStatsFreshness::Archived
        );
        assert_eq!(
            DiffStatsFreshness::for_workspace(false, true),
            DiffStatsFreshness::Running
        );
        assert_eq!(
            DiffStatsFreshness::for_workspace(false, false),
            DiffStatsFreshness::Idle
        );
        assert_eq!(
            DiffStatsFreshness::Running.max_age(),
            Duration::from_secs(30)
        );
        assert_eq!(DiffStatsFreshness::Idle.max_age(), Duration::from_secs(300));
        assert_eq!(
            DiffStatsFreshness::Archived.max_age(),
            Duration::from_secs(3600)
        );
    }
}
