use std::collections::HashMap;

use chrono::{DateTime, Utc};
use db::models::worker_node::{WorkerMountStatus, WorkerNode, WorkerNodeStatus};
use thiserror::Error;
use uuid::Uuid;

use super::{
    ClusterConfig, SchedulingWeights,
    demand::{GIB, HEAVY_MEMORY_BUDGET_FRACTION, PlacementDemand, format_gib},
};

/// Added to the score of a worker that reports `admission_refusing`.
const ADMISSION_REFUSING_PENALTY: f64 = 1_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IneligibleReason {
    NotOnline,
    UnhealthyMount,
    MissingOrExpiredLease,
    MissingExecutor,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SchedulingError {
    #[error("no eligible worker supports executor profile {executor_profile:?}")]
    NoEligibleWorkers { executor_profile: String },
    #[error("requested worker {worker_node_id} was not found")]
    RequestedWorkerNotFound { worker_node_id: Uuid },
    #[error("requested worker {worker_node_id} is ineligible: {reason:?}")]
    RequestedWorkerIneligible {
        worker_node_id: Uuid,
        reason: IneligibleReason,
    },
}

pub const MANUAL_SELECTION_REASON: &str = "manual worker selection";
pub const AUTOMATIC_SELECTION_REASON: &str = "automatic scheduler selection";

/// The worker chosen for a workspace and a human-readable account of why,
/// persisted as `placement_reason` so a surprising placement explains itself.
#[derive(Debug, Clone)]
pub struct PlacementDecision<'a> {
    pub worker: &'a WorkerNode,
    pub reason: String,
}

/// How a heavy workspace would sit on one worker.
#[derive(Debug, Clone, Copy)]
struct HeavyFit {
    /// Heavy workspaces already counted against the worker.
    existing: u32,
    total_memory_bytes: Option<f64>,
    /// `(existing + 1) × peak` fits in the heavy budget. Always true when the
    /// worker's total memory is unknown: unknown is not zero (an older worker
    /// that does not report it skips the admission check).
    fits: bool,
    /// Projected memory headroom after placing this workspace, in bytes.
    /// Negative when over-committed. Zero (neutral) when nothing is known.
    headroom_bytes: f64,
    /// Whether any memory reading backs `headroom_bytes`.
    headroom_measured: bool,
}

impl HeavyFit {
    /// The memory evidence behind a decision, for its placement reason.
    /// Unknown readings are said to be unknown, never shown as numbers.
    fn describe(&self) -> String {
        let headroom = if self.headroom_measured {
            format!(
                "{} GiB headroom after placement",
                format_gib(self.headroom_bytes)
            )
        } else {
            "no memory reading".to_owned()
        };
        let budget = match self.total_memory_bytes {
            Some(total) => format!("{} GiB total", format_gib(total)),
            None => "total memory unknown, budget check skipped".to_owned(),
        };
        format!("{headroom}, {budget}, {} heavy already", self.existing)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WorkerScheduler {
    weights: SchedulingWeights,
}

impl WorkerScheduler {
    pub fn new(config: &ClusterConfig) -> Self {
        Self {
            weights: config.scheduling_weights,
        }
    }

    pub fn with_weights(weights: SchedulingWeights) -> Self {
        Self { weights }
    }

    /// Select a worker for normal demand. Kept for callers that have no
    /// declared demand; identical to [`Self::place`] with
    /// [`PlacementDemand::Normal`].
    pub fn select<'a>(
        &self,
        workers: &'a [WorkerNode],
        executor_profile: &str,
        requested_worker_id: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<&'a WorkerNode, SchedulingError> {
        self.place(
            workers,
            executor_profile,
            requested_worker_id,
            PlacementDemand::Normal,
            &HashMap::new(),
            now,
        )
        .map(|decision| decision.worker)
    }

    /// Place a workspace with the given declared demand.
    ///
    /// `heavy_load` counts, per worker, the heavy workspaces already placed
    /// there that are still active (see `HEAVY_ACTIVITY_WINDOW`). Placement
    /// fails only on hard eligibility; memory rules rank and filter but never
    /// refuse, because placement is sticky and a constrained node beats a
    /// failed workspace (constitution LXIII).
    pub fn place<'a>(
        &self,
        workers: &'a [WorkerNode],
        executor_profile: &str,
        requested_worker_id: Option<Uuid>,
        demand: PlacementDemand,
        heavy_load: &HashMap<Uuid, u32>,
        now: DateTime<Utc>,
    ) -> Result<PlacementDecision<'a>, SchedulingError> {
        if let Some(worker_node_id) = requested_worker_id {
            let worker = workers
                .iter()
                .find(|worker| worker.id == worker_node_id)
                .ok_or(SchedulingError::RequestedWorkerNotFound { worker_node_id })?;

            return match eligibility(worker, executor_profile, now) {
                Ok(()) => Ok(PlacementDecision {
                    worker,
                    reason: MANUAL_SELECTION_REASON.to_owned(),
                }),
                Err(reason) => Err(SchedulingError::RequestedWorkerIneligible {
                    worker_node_id,
                    reason,
                }),
            };
        }

        let eligible: Vec<&WorkerNode> = workers
            .iter()
            .filter(|worker| eligibility(worker, executor_profile, now).is_ok())
            .collect();
        if eligible.is_empty() {
            return Err(SchedulingError::NoEligibleWorkers {
                executor_profile: executor_profile.to_owned(),
            });
        }

        let PlacementDemand::Heavy { peak_bytes } = demand else {
            let worker = eligible
                .into_iter()
                .min_by(|left, right| {
                    self.score(left)
                        .total_cmp(&self.score(right))
                        .then_with(|| left.id.cmp(&right.id))
                })
                .expect("eligible is non-empty");
            return Ok(PlacementDecision {
                worker,
                reason: AUTOMATIC_SELECTION_REASON.to_owned(),
            });
        };

        let peak = peak_bytes as f64;
        // A worker refusing admission would reject the first dispatch. Rank
        // memory only among accepting workers when any exist, so a refusing
        // node cannot win just because it is the only one with headroom; keep
        // it as a last resort so placement still never fails.
        let accepting: Vec<&WorkerNode> = eligible
            .iter()
            .copied()
            .filter(|worker| !refusing_admission(worker))
            .collect();
        let skipped_refusing = !accepting.is_empty() && accepting.len() < eligible.len();
        let pool = if accepting.is_empty() {
            eligible.clone()
        } else {
            accepting
        };
        let candidates: Vec<(&WorkerNode, HeavyFit, f64)> = pool
            .into_iter()
            .map(|worker| {
                let fit = heavy_fit(worker, peak, heavy_load);
                (worker, fit, self.heavy_score(worker, &fit))
            })
            .collect();

        if let Some((worker, fit, _)) = candidates.iter().filter(|(_, fit, _)| fit.fits).min_by(
            |(left, _, left_score), (right, _, right_score)| {
                left_score
                    .total_cmp(right_score)
                    .then_with(|| left.id.cmp(&right.id))
            },
        ) {
            return Ok(PlacementDecision {
                worker,
                reason: format!(
                    "heavy workspace (peak {} GiB): placed on {}, the best memory-weighted score among workers with heavy headroom ({})",
                    format_gib(peak),
                    worker.hostname,
                    fit.describe(),
                ),
            });
        }

        // Nothing fits. Never refuse: take the most headroom (the least
        // over-committed worker), then the largest known total memory. When
        // refusing workers were set aside, say so: one of them may have had
        // headroom.
        let scope = if skipped_refusing {
            let refusing_fit = eligible.iter().any(|worker| {
                refusing_admission(worker) && heavy_fit(worker, peak, heavy_load).fits
            });
            if refusing_fit {
                "no accepting worker had heavy headroom (workers refusing admission were skipped)"
            } else {
                "no accepting worker had heavy headroom"
            }
        } else {
            "no worker had heavy headroom"
        };
        let (worker, fit, _) = candidates
            .iter()
            .min_by(
                |(left, left_fit, left_score), (right, right_fit, right_score)| {
                    right_fit
                        .headroom_bytes
                        .total_cmp(&left_fit.headroom_bytes)
                        .then_with(|| {
                            right_fit
                                .total_memory_bytes
                                .unwrap_or(0.0)
                                .total_cmp(&left_fit.total_memory_bytes.unwrap_or(0.0))
                        })
                        .then_with(|| left_score.total_cmp(right_score))
                        .then_with(|| left.id.cmp(&right.id))
                },
            )
            .expect("candidates is non-empty");
        Ok(PlacementDecision {
            worker,
            reason: format!(
                "{scope}; placed on {}, the least over-committed ({}, peak {} GiB)",
                worker.hostname,
                fit.describe(),
                format_gib(peak),
            ),
        })
    }

    /// The normal score, minus a reward for projected memory headroom, plus
    /// memory pressure (percent of wall time stalled). The headroom term is
    /// what lets a busier large-memory worker beat an idle small one.
    fn heavy_score(&self, worker: &WorkerNode, fit: &HeavyFit) -> f64 {
        let pressure = metric(worker, "memory_pressure_full_avg60").unwrap_or(0.0);
        self.score(worker) - self.weights.memory * (fit.headroom_bytes / GIB as f64) + pressure
    }

    fn score(&self, worker: &WorkerNode) -> f64 {
        let load = metric(worker, "load_1m");
        let active_executions = metric(worker, "active_execution_count");

        // A worker refusing admission under memory/IO pressure would fail
        // the workspace's first dispatch; rank it after every other eligible
        // worker, but keep it eligible so placement never fails merely
        // because every node is busy.
        let penalty = if refusing_admission(worker) {
            ADMISSION_REFUSING_PENALTY
        } else {
            0.0
        };

        match (load, active_executions) {
            (Some(load), Some(active_executions)) => {
                self.weights.load * load
                    + self.weights.active_executions * active_executions
                    + penalty
            }
            _ => f64::INFINITY,
        }
    }
}

fn refusing_admission(worker: &WorkerNode) -> bool {
    worker
        .resource_snapshot
        .get("admission_refusing")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn heavy_fit(worker: &WorkerNode, peak: f64, heavy_load: &HashMap<Uuid, u32>) -> HeavyFit {
    let existing = heavy_load.get(&worker.id).copied().unwrap_or(0);
    // A reported zero is not a measurement; treat it as unknown.
    let total = metric(worker, "total_memory_bytes").filter(|total| *total > 0.0);
    let available = metric(worker, "available_memory_bytes").filter(|bytes| *bytes > 0.0);
    let claimed = f64::from(existing + 1) * peak;
    let budget_headroom = total.map(|total| total * HEAVY_MEMORY_BUDGET_FRACTION - claimed);
    // Live available memory catches what the budget cannot see (normal
    // workspaces, the worker itself), but not a heavy workspace reserved
    // moments ago whose build has not started, so it only ever lowers the
    // budget's estimate.
    let available_headroom = available.map(|available| available - peak);
    let headroom_bytes = match (budget_headroom, available_headroom) {
        (Some(budget), Some(available)) => budget.min(available),
        (Some(budget), None) => budget,
        (None, Some(available)) => available,
        (None, None) => 0.0,
    };
    HeavyFit {
        existing,
        total_memory_bytes: total,
        fits: budget_headroom.is_none_or(|headroom| headroom >= 0.0),
        headroom_bytes,
        headroom_measured: budget_headroom.is_some() || available_headroom.is_some(),
    }
}

pub fn eligibility(
    worker: &WorkerNode,
    executor_profile: &str,
    now: DateTime<Utc>,
) -> Result<(), IneligibleReason> {
    if worker.status != WorkerNodeStatus::Online {
        return Err(IneligibleReason::NotOnline);
    }
    if worker.mount_status != WorkerMountStatus::Healthy {
        return Err(IneligibleReason::UnhealthyMount);
    }
    if worker
        .lease_expires_at
        .is_none_or(|lease_expires_at| lease_expires_at <= now)
    {
        return Err(IneligibleReason::MissingOrExpiredLease);
    }
    if !worker
        .capabilities
        .get("executor_profiles")
        .and_then(|profiles| profiles.as_array())
        .is_some_and(|profiles| {
            profiles
                .iter()
                .filter_map(|profile| profile.as_str())
                .any(|advertised| advertises_executor_profile(advertised, executor_profile))
        })
    {
        return Err(IneligibleReason::MissingExecutor);
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerUnavailableReason {
    NotRegistered,
    Offline,
    LeaseExpired,
    /// The worker is live but answered the dispatch with 503: it is under
    /// memory/IO pressure or draining. `detail` is the worker's own reason.
    Refusing {
        detail: String,
    },
}

/// The assigned worker of a sticky workspace cannot take a dispatch. The
/// message is shown to the user, so it names the host and says what to do.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{}", self.message())]
pub struct WorkerUnavailable {
    pub worker: String,
    /// Known whenever the workspace's placement names the worker, which is
    /// every dispatch; lets a client offer to move the workspace elsewhere.
    pub worker_node_id: Option<Uuid>,
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    pub reason: WorkerUnavailableReason,
}

impl WorkerUnavailable {
    fn message(&self) -> String {
        let last_seen = self
            .last_heartbeat_at
            .map(|at| at.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| "never".into());
        let state = match &self.reason {
            WorkerUnavailableReason::NotRegistered => {
                format!(
                    "Execution server {} is not registered with this coordinator.",
                    self.worker
                )
            }
            WorkerUnavailableReason::Offline => format!(
                "Execution server {} is offline (last heartbeat {last_seen}).",
                self.worker
            ),
            WorkerUnavailableReason::LeaseExpired => format!(
                "Execution server {} has stopped responding (last heartbeat {last_seen}).",
                self.worker
            ),
            WorkerUnavailableReason::Refusing { detail } => format!(
                "Execution server {} is not accepting new executions: {detail}",
                self.worker
            ),
        };
        format!(
            "{state} Move this workspace to another execution server, or retry once {} recovers.",
            self.worker
        )
    }
}

/// Liveness gate for dispatching to a workspace's *assigned* worker.
///
/// Deliberately narrower than [`eligibility`]: affinity is sticky, so mount
/// health and executor capability stay placement rules. What this refuses is
/// a worker the registry has already written off. Dispatching there only
/// waits out transport timeouts and then reports an opaque error.
/// A draining worker with a live lease is still dispatched to, as before.
pub fn dispatch_liveness(
    worker_node_id: Uuid,
    worker: Option<&WorkerNode>,
    now: DateTime<Utc>,
) -> Result<(), WorkerUnavailable> {
    let Some(worker) = worker else {
        return Err(WorkerUnavailable {
            worker: worker_node_id.to_string(),
            worker_node_id: Some(worker_node_id),
            last_heartbeat_at: None,
            reason: WorkerUnavailableReason::NotRegistered,
        });
    };
    let reason = if worker.status == WorkerNodeStatus::Offline {
        WorkerUnavailableReason::Offline
    } else if worker
        .lease_expires_at
        .is_none_or(|lease_expires_at| lease_expires_at <= now)
    {
        WorkerUnavailableReason::LeaseExpired
    } else {
        return Ok(());
    };
    Err(WorkerUnavailable {
        worker: worker.hostname.clone(),
        worker_node_id: Some(worker_node_id),
        last_heartbeat_at: worker.last_heartbeat_at,
        reason,
    })
}

/// Whether a worker advertising `advertised` can run `requested`.
///
/// `ExecutorProfileId` renders as `EXECUTOR:VARIANT` whenever a variant is set,
/// and the UI always sends one ("DEFAULT"), so a requested profile is almost
/// always qualified. A variant selects a mode of the same agent — the type's own
/// examples are "PLAN" and "ROUTER" — so a worker that can run the executor can
/// run every variant of it. Capability is therefore an executor-level property,
/// and an operator advertising the bare executor name means "any variant".
///
/// Matching on the full string alone made that configuration unschedulable:
/// workers advertising ["CLAUDE_CODE"] were rejected as MissingExecutor for
/// every request the UI produced, so a cluster could register healthy workers
/// that silently never received work.
///
/// A qualified advertisement still pins exactly one variant, so an operator who
/// wants that can keep expressing it.
fn advertises_executor_profile(advertised: &str, requested: &str) -> bool {
    if advertised == requested {
        return true;
    }
    // Bare executor advertisement matches any variant of that executor.
    !advertised.contains(':')
        && requested
            .split_once(':')
            .is_some_and(|(executor, _variant)| executor == advertised)
}

fn metric(worker: &WorkerNode, name: &str) -> Option<f64> {
    worker
        .resource_snapshot
        .get(name)
        .and_then(|value| value.as_f64())
        .filter(|value| value.is_finite() && *value >= 0.0)
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use serde_json::{Value, json};
    use sqlx::types::Json;

    use super::*;
    use crate::services::cluster::demand::GIB;

    fn worker(id: u128, now: DateTime<Utc>) -> WorkerNode {
        WorkerNode {
            id: Uuid::from_u128(id),
            hostname: format!("think{id}"),
            status: WorkerNodeStatus::Online,
            worker_version: "1".into(),
            vibe_version: "1".into(),
            capabilities: Json(json!({"executor_profiles": ["codex", "claude"]})),
            resource_snapshot: Json(json!({
                "load_1m": 1.0,
                "active_execution_count": 0
            })),
            labels: Json(Value::Object(Default::default())),
            mount_status: WorkerMountStatus::Healthy,
            mount_message: None,
            last_heartbeat_at: Some(now),
            lease_expires_at: Some(now + Duration::seconds(30)),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn eligibility_rejects_each_unschedulable_state() {
        let now = Utc::now();

        let mut candidate = worker(1, now);
        candidate.status = WorkerNodeStatus::Draining;
        assert_eq!(
            eligibility(&candidate, "codex", now),
            Err(IneligibleReason::NotOnline)
        );

        candidate = worker(1, now);
        candidate.mount_status = WorkerMountStatus::ReadOnly;
        assert_eq!(
            eligibility(&candidate, "codex", now),
            Err(IneligibleReason::UnhealthyMount)
        );

        candidate = worker(1, now);
        candidate.lease_expires_at = Some(now);
        assert_eq!(
            eligibility(&candidate, "codex", now),
            Err(IneligibleReason::MissingOrExpiredLease)
        );

        candidate = worker(1, now);
        assert_eq!(
            eligibility(&candidate, "gemini", now),
            Err(IneligibleReason::MissingExecutor)
        );
    }

    #[test]
    fn bare_executor_advertisement_accepts_any_variant() {
        // The UI always sends a variant, so requests arrive qualified while
        // operators configure the bare executor name. Rejecting that made
        // healthy workers permanently unschedulable in production.
        let now = Utc::now();
        let candidate = worker(1, now);

        assert_eq!(eligibility(&candidate, "codex:DEFAULT", now), Ok(()));
        assert_eq!(eligibility(&candidate, "codex:PLAN", now), Ok(()));
        assert_eq!(eligibility(&candidate, "codex", now), Ok(()));
    }

    #[test]
    fn bare_advertisement_does_not_match_a_different_executor() {
        let now = Utc::now();
        let candidate = worker(1, now);

        assert_eq!(
            eligibility(&candidate, "gemini:DEFAULT", now),
            Err(IneligibleReason::MissingExecutor)
        );
        // Prefix overlap must not be mistaken for a match.
        assert_eq!(
            eligibility(&candidate, "codexfoo:DEFAULT", now),
            Err(IneligibleReason::MissingExecutor)
        );
    }

    #[test]
    fn qualified_advertisement_still_pins_one_variant() {
        let now = Utc::now();
        let mut candidate = worker(1, now);
        candidate.capabilities = Json(json!({"executor_profiles": ["codex:PLAN"]}));

        assert_eq!(eligibility(&candidate, "codex:PLAN", now), Ok(()));
        assert_eq!(
            eligibility(&candidate, "codex:DEFAULT", now),
            Err(IneligibleReason::MissingExecutor)
        );
        // A bare request must not widen a deliberately pinned advertisement.
        assert_eq!(
            eligibility(&candidate, "codex", now),
            Err(IneligibleReason::MissingExecutor)
        );
    }

    #[test]
    fn valid_manual_selection_wins_and_invalid_selection_is_specific() {
        let now = Utc::now();
        let workers = vec![worker(1, now), worker(2, now)];
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());

        assert_eq!(
            scheduler
                .select(&workers, "codex", Some(workers[1].id), now)
                .unwrap()
                .id,
            workers[1].id
        );
        assert_eq!(
            scheduler
                .select(&workers, "codex", Some(Uuid::from_u128(9)), now)
                .unwrap_err(),
            SchedulingError::RequestedWorkerNotFound {
                worker_node_id: Uuid::from_u128(9)
            }
        );

        let mut draining = workers;
        draining[1].status = WorkerNodeStatus::Draining;
        assert_eq!(
            scheduler
                .select(&draining, "codex", Some(draining[1].id), now)
                .unwrap_err(),
            SchedulingError::RequestedWorkerIneligible {
                worker_node_id: draining[1].id,
                reason: IneligibleReason::NotOnline,
            }
        );
    }

    #[test]
    fn weighted_score_can_prefer_load_or_execution_count() {
        let now = Utc::now();
        let mut low_load = worker(1, now);
        low_load.resource_snapshot = Json(json!({"load_1m": 0.5, "active_execution_count": 4}));
        let mut few_jobs = worker(2, now);
        few_jobs.resource_snapshot = Json(json!({"load_1m": 3.0, "active_execution_count": 0}));
        let workers = [low_load, few_jobs];

        let load_scheduler = WorkerScheduler::with_weights(SchedulingWeights {
            load: 10.0,
            active_executions: 1.0,
            ..SchedulingWeights::default()
        });
        assert_eq!(
            load_scheduler
                .select(&workers, "codex", None, now)
                .unwrap()
                .id,
            Uuid::from_u128(1)
        );

        let execution_scheduler = WorkerScheduler::with_weights(SchedulingWeights {
            load: 1.0,
            active_executions: 10.0,
            ..SchedulingWeights::default()
        });
        assert_eq!(
            execution_scheduler
                .select(&workers, "codex", None, now)
                .unwrap()
                .id,
            Uuid::from_u128(2)
        );
    }

    #[test]
    fn a_worker_refusing_admission_is_ranked_last_but_stays_eligible() {
        let now = Utc::now();
        let mut thrashing = worker(1, now);
        thrashing.resource_snapshot = Json(json!({
            "load_1m": 0.1,
            "active_execution_count": 0,
            "admission_refusing": true
        }));
        let mut busy = worker(2, now);
        busy.resource_snapshot = Json(json!({"load_1m": 20.0, "active_execution_count": 6}));
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());
        assert_eq!(
            scheduler
                .select(&[thrashing.clone(), busy], "codex", None, now)
                .unwrap()
                .id,
            Uuid::from_u128(2)
        );
        assert_eq!(
            scheduler
                .select(&[thrashing], "codex", None, now)
                .unwrap()
                .id,
            Uuid::from_u128(1)
        );
    }

    #[test]
    fn ties_are_broken_by_worker_id_regardless_of_input_order() {
        let now = Utc::now();
        let workers = [worker(2, now), worker(1, now)];
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());

        assert_eq!(
            scheduler.select(&workers, "codex", None, now).unwrap().id,
            Uuid::from_u128(1)
        );
    }

    #[test]
    fn dispatch_liveness_admits_live_online_and_draining_workers() {
        let now = Utc::now();
        let online = worker(5, now);
        assert_eq!(dispatch_liveness(online.id, Some(&online), now), Ok(()));

        // Drain is an admission policy the worker owns; a live lease keeps
        // the pre-existing dispatch behaviour.
        let mut draining = worker(5, now);
        draining.status = WorkerNodeStatus::Draining;
        assert_eq!(dispatch_liveness(draining.id, Some(&draining), now), Ok(()));
    }

    #[test]
    fn dispatch_liveness_refuses_offline_worker_with_actionable_message() {
        let now = Utc::now();
        let heartbeat = DateTime::parse_from_rfc3339("2026-09-28T17:06:35.807Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut offline = worker(5, now);
        offline.status = WorkerNodeStatus::Offline;
        offline.last_heartbeat_at = Some(heartbeat);
        offline.lease_expires_at = Some(heartbeat + Duration::seconds(30));

        let error = dispatch_liveness(offline.id, Some(&offline), now).unwrap_err();
        assert_eq!(error.reason, WorkerUnavailableReason::Offline);
        assert_eq!(error.worker_node_id, Some(offline.id));
        assert_eq!(
            error.to_string(),
            "Execution server think5 is offline (last heartbeat 2026-09-28 17:06:35 UTC). \
             Move this workspace to another execution server, or retry once think5 recovers."
        );
    }

    #[test]
    fn dispatch_liveness_refuses_expired_or_missing_lease_before_expiry_sweep() {
        // `expire_leases` may not have run yet, so a row can still say
        // `online` after its lease lapsed. The lease is the authority.
        let now = Utc::now();
        let mut expired = worker(5, now);
        expired.lease_expires_at = Some(now);
        let error = dispatch_liveness(expired.id, Some(&expired), now).unwrap_err();
        assert_eq!(error.reason, WorkerUnavailableReason::LeaseExpired);
        assert!(error.to_string().contains("think5 has stopped responding"));

        let mut missing = worker(5, now);
        missing.lease_expires_at = None;
        missing.last_heartbeat_at = None;
        let error = dispatch_liveness(missing.id, Some(&missing), now).unwrap_err();
        assert_eq!(error.reason, WorkerUnavailableReason::LeaseExpired);
        assert!(error.to_string().contains("(last heartbeat never)"));

        // Expired leases on a draining row are not exempt.
        let mut draining = worker(5, now);
        draining.status = WorkerNodeStatus::Draining;
        draining.lease_expires_at = Some(now - Duration::seconds(1));
        assert_eq!(
            dispatch_liveness(draining.id, Some(&draining), now)
                .unwrap_err()
                .reason,
            WorkerUnavailableReason::LeaseExpired
        );
    }

    #[test]
    fn refusing_worker_message_names_server_and_keeps_worker_reason() {
        let error = WorkerUnavailable {
            worker: "think4".into(),
            worker_node_id: Some(Uuid::from_u128(4)),
            last_heartbeat_at: None,
            reason: WorkerUnavailableReason::Refusing {
                detail: "worker is under io pressure (full avg60 58.9% >= 40%); not admitting new executions. Wait for pressure to fall below the threshold, then retry.".into(),
            },
        };
        assert_eq!(
            error.to_string(),
            "Execution server think4 is not accepting new executions: worker is under io \
             pressure (full avg60 58.9% >= 40%); not admitting new executions. Wait for \
             pressure to fall below the threshold, then retry. Move this workspace to \
             another execution server, or retry once think4 recovers."
        );
    }

    #[test]
    fn dispatch_liveness_refuses_unregistered_worker_by_id() {
        let id = Uuid::from_u128(9);
        let error = dispatch_liveness(id, None, Utc::now()).unwrap_err();
        assert_eq!(error.reason, WorkerUnavailableReason::NotRegistered);
        assert!(
            error
                .to_string()
                .starts_with(&format!("Execution server {id} is not registered"))
        );
    }

    // ---- VAS-1460: memory-aware placement for heavy workspaces ----

    const HEAVY: PlacementDemand = PlacementDemand::Heavy {
        peak_bytes: 10 * GIB,
    };

    fn sized(id: u128, now: DateTime<Utc>, snapshot: Value) -> WorkerNode {
        let mut node = worker(id, now);
        node.resource_snapshot = Json(snapshot);
        node
    }

    /// think1: 63 GiB, busier. think5: 15 GiB, idle. The issue's fleet.
    fn fleet(now: DateTime<Utc>) -> [WorkerNode; 2] {
        [
            sized(
                1,
                now,
                json!({
                    "load_1m": 4.0,
                    "active_execution_count": 3,
                    "total_memory_bytes": 63 * GIB,
                    "available_memory_bytes": 50 * GIB,
                }),
            ),
            sized(
                5,
                now,
                json!({
                    "load_1m": 0.1,
                    "active_execution_count": 0,
                    "total_memory_bytes": 15 * GIB,
                    "available_memory_bytes": 13 * GIB,
                }),
            ),
        ]
    }

    #[test]
    fn two_heavy_workspaces_in_a_row_never_share_a_small_worker() {
        let now = Utc::now();
        let workers = fleet(now);
        let think1 = workers[0].id;
        let think5 = workers[1].id;
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());

        // The idle 15 GiB node would win on load alone.
        assert_eq!(
            scheduler.select(&workers, "codex", None, now).unwrap().id,
            think5
        );

        let first = scheduler
            .place(&workers, "codex", None, HEAVY, &HashMap::new(), now)
            .unwrap();
        assert_eq!(first.worker.id, think1, "{}", first.reason);
        assert!(
            first
                .reason
                .starts_with("heavy workspace (peak 10.0 GiB): placed on think1,"),
            "{}",
            first.reason
        );

        let mut load = HashMap::from([(first.worker.id, 1)]);
        let second = scheduler
            .place(&workers, "codex", None, HEAVY, &load, now)
            .unwrap();
        assert_eq!(second.worker.id, think1, "{}", second.reason);

        // Even if the first heavy workspace had landed on think5 (manual
        // affinity, say), the next one must not join it there.
        load = HashMap::from([(think5, 1)]);
        let third = scheduler
            .place(&workers, "codex", None, HEAVY, &load, now)
            .unwrap();
        assert_eq!(third.worker.id, think1, "{}", third.reason);
    }

    #[test]
    fn normal_workspaces_still_balance_by_load_and_executions() {
        let now = Utc::now();
        let workers = fleet(now);
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());
        let heavy_everywhere = HashMap::from([(workers[0].id, 3), (workers[1].id, 3)]);

        let decision = scheduler
            .place(
                &workers,
                "codex",
                None,
                PlacementDemand::Normal,
                &heavy_everywhere,
                now,
            )
            .unwrap();
        assert_eq!(decision.worker.id, workers[1].id);
        assert_eq!(decision.reason, AUTOMATIC_SELECTION_REASON);
    }

    #[test]
    fn when_no_worker_fits_placement_succeeds_on_the_largest_with_a_reason() {
        let now = Utc::now();
        let workers = fleet(now);
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());
        // think1 already carries four heavy workspaces: 5 × 10 GiB > 44.1 GiB.
        let load = HashMap::from([(workers[0].id, 4), (workers[1].id, 1)]);

        let decision = scheduler
            .place(&workers, "codex", None, HEAVY, &load, now)
            .unwrap();
        assert_eq!(decision.worker.id, workers[0].id);
        assert_eq!(
            decision.reason,
            "no worker had heavy headroom; placed on think1, the least over-committed \
             (-5.9 GiB headroom after placement, 63.0 GiB total, 4 heavy already, peak 10.0 GiB)"
        );

        // A peak larger than any node's budget still places.
        let huge = PlacementDemand::Heavy {
            peak_bytes: 100 * GIB,
        };
        let decision = scheduler
            .place(&workers, "codex", None, huge, &HashMap::new(), now)
            .unwrap();
        assert_eq!(decision.worker.id, workers[0].id);
        assert!(decision.reason.starts_with("no worker had heavy headroom"));
    }

    #[test]
    fn unknown_total_memory_skips_the_admission_check_and_is_not_zero() {
        let now = Utc::now();
        // An older worker: no total_memory_bytes at all.
        let old = sized(
            3,
            now,
            json!({"load_1m": 0.2, "active_execution_count": 0, "available_memory_bytes": 12 * GIB}),
        );
        // A small node whose budget is already full.
        let full = sized(
            5,
            now,
            json!({"load_1m": 0.1, "active_execution_count": 0, "total_memory_bytes": 15 * GIB}),
        );
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());
        let load = HashMap::from([(old.id, 2), (full.id, 1)]);

        let pair = [old.clone(), full];
        let decision = scheduler
            .place(&pair, "codex", None, HEAVY, &load, now)
            .unwrap();
        assert_eq!(decision.worker.id, old.id, "{}", decision.reason);
        assert!(decision.reason.starts_with("heavy workspace"));

        // Alone, the older worker is placed as fitting, not as the fallback
        // that a zero total would have produced.
        let decision = scheduler
            .place(
                std::slice::from_ref(&old),
                "codex",
                None,
                HEAVY,
                &HashMap::new(),
                now,
            )
            .unwrap();
        assert!(
            decision.reason.starts_with("heavy workspace"),
            "{}",
            decision.reason
        );

        assert!(
            decision.reason.contains(
                "2.0 GiB headroom after placement, total memory unknown, budget check skipped"
            ),
            "{}",
            decision.reason
        );

        // A null total, as a stored older snapshot may read, is unknown too.
        let null_total = sized(
            4,
            now,
            json!({"load_1m": 0.2, "active_execution_count": 0, "total_memory_bytes": null}),
        );
        let single = [null_total];
        let decision = scheduler
            .place(&single, "codex", None, HEAVY, &HashMap::new(), now)
            .unwrap();
        assert!(
            decision.reason.starts_with("heavy workspace"),
            "{}",
            decision.reason
        );
        assert!(
            decision
                .reason
                .contains("(no memory reading, total memory unknown"),
            "{}",
            decision.reason
        );
    }

    #[test]
    fn manual_selection_overrides_memory_rules() {
        let now = Utc::now();
        let workers = fleet(now);
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());
        let load = HashMap::from([(workers[1].id, 1)]);

        let decision = scheduler
            .place(&workers, "codex", Some(workers[1].id), HEAVY, &load, now)
            .unwrap();
        assert_eq!(decision.worker.id, workers[1].id);
        assert_eq!(decision.reason, MANUAL_SELECTION_REASON);
    }

    #[test]
    fn heavy_placement_still_ranks_a_refusing_worker_last_and_weighs_pressure() {
        let now = Utc::now();
        let mut workers = fleet(now);
        workers[0].resource_snapshot.0["admission_refusing"] = json!(true);
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());

        // think1 refuses admission: think5 still fits one heavy workspace.
        let decision = scheduler
            .place(&workers, "codex", None, HEAVY, &HashMap::new(), now)
            .unwrap();
        assert_eq!(decision.worker.id, workers[1].id, "{}", decision.reason);

        // Even when only the refusing worker has heavy headroom, an accepting
        // worker wins (as the no-fit fallback) over a node that would reject
        // the first dispatch.
        let full = HashMap::from([(workers[1].id, 1)]);
        let decision = scheduler
            .place(&workers, "codex", None, HEAVY, &full, now)
            .unwrap();
        assert_eq!(decision.worker.id, workers[1].id, "{}", decision.reason);
        assert!(
            decision.reason.starts_with(
                "no accepting worker had heavy headroom (workers refusing admission were skipped); placed on think5"
            ),
            "{}",
            decision.reason
        );

        // A refusing worker is still used when it is the only one.
        let only = [workers[0].clone()];
        let decision = scheduler
            .place(&only, "codex", None, HEAVY, &HashMap::new(), now)
            .unwrap();
        assert_eq!(decision.worker.id, workers[0].id);

        // Two equal large nodes: the one under memory pressure loses.
        let calm = sized(
            2,
            now,
            json!({"load_1m": 1.0, "active_execution_count": 0, "total_memory_bytes": 63 * GIB}),
        );
        let stalled = sized(
            1,
            now,
            json!({
                "load_1m": 1.0,
                "active_execution_count": 0,
                "total_memory_bytes": 63 * GIB,
                "memory_pressure_full_avg60": 12.5
            }),
        );
        let pair = [stalled, calm];
        let decision = scheduler
            .place(&pair, "codex", None, HEAVY, &HashMap::new(), now)
            .unwrap();
        assert_eq!(decision.worker.id, Uuid::from_u128(2));
    }

    #[test]
    fn no_eligible_worker_is_reported() {
        let now = Utc::now();
        let mut candidate = worker(1, now);
        candidate.status = WorkerNodeStatus::Offline;
        let scheduler = WorkerScheduler::with_weights(SchedulingWeights::default());

        assert_eq!(
            scheduler
                .select(&[candidate], "codex", None, now)
                .unwrap_err(),
            SchedulingError::NoEligibleWorkers {
                executor_profile: "codex".into()
            }
        );
    }
}
