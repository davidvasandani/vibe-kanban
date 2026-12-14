//! Persistence for discovering pull requests opened outside the app.
//!
//! Provider calls happen elsewhere; this module only decides what to write and
//! writes it in one SQLite transaction per workspace, together with the archive
//! intent a merged PR implies. All SQL is dynamic (`sqlx::query`), so no
//! offline query cache changes.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::{
    execution_process::ExecutionProcessStatus, merge::MergeStatus, pull_request::PullRequest,
    workspace::Workspace,
};

/// A `(workspace, repo)` pair that discovery may look up.
#[derive(Debug, Clone, FromRow)]
pub struct EligibleRepo {
    pub workspace_id: Uuid,
    pub workspace_branch: String,
    pub workspace_created_at: DateTime<Utc>,
    pub repo_id: Uuid,
    pub repo_path: String,
    pub target_branch: String,
}

/// Active workspaces with a worktree. Repositories that already have a tracked
/// PR are deliberately included: a side PR must not hide the workspace PR.
pub async fn eligible_repos(pool: &SqlitePool) -> Result<Vec<EligibleRepo>, sqlx::Error> {
    sqlx::query_as::<_, EligibleRepo>(
        r#"SELECT w.id AS workspace_id,
                  w.branch AS workspace_branch,
                  w.created_at AS workspace_created_at,
                  wr.repo_id AS repo_id,
                  r.path AS repo_path,
                  wr.target_branch AS target_branch
           FROM workspaces w
           JOIN workspace_repos wr ON wr.workspace_id = w.id
           JOIN repos r ON r.id = wr.repo_id
           WHERE w.archived = FALSE
             AND w.worktree_deleted = FALSE
             AND w.container_ref IS NOT NULL
             AND w.creation_status = 'ready'
           ORDER BY w.created_at, wr.repo_id"#,
    )
    .fetch_all(pool)
    .await
}

/// Activity of an active workspace, to pace its PR discovery.
#[derive(Debug, Clone, FromRow)]
pub struct WorkspaceActivity {
    pub workspace_id: Uuid,
    pub updated_at: DateTime<Utc>,
    pub latest_status: Option<ExecutionProcessStatus>,
    pub latest_completed_at: Option<DateTime<Utc>>,
}

/// `updated_at` and the latest coding-agent process of every non-archived
/// workspace, in one read.
pub async fn workspace_activity(pool: &SqlitePool) -> Result<Vec<WorkspaceActivity>, sqlx::Error> {
    sqlx::query_as::<_, WorkspaceActivity>(
        r#"SELECT w.id AS workspace_id,
                  w.updated_at AS updated_at,
                  lp.status AS latest_status,
                  lp.completed_at AS latest_completed_at
           FROM workspaces w
           LEFT JOIN (
               SELECT workspace_id, status, completed_at FROM (
                   SELECT s.workspace_id AS workspace_id,
                          ep.status AS status,
                          ep.completed_at AS completed_at,
                          ROW_NUMBER() OVER (
                              PARTITION BY s.workspace_id
                              ORDER BY ep.created_at DESC
                          ) AS rn
                   FROM execution_processes ep
                   JOIN sessions s ON ep.session_id = s.id
                   JOIN workspaces sw ON sw.id = s.workspace_id
                   WHERE sw.archived = FALSE
                     AND ep.run_reason IN ('codingagent', 'setupscript', 'cleanupscript')
                     AND ep.dropped = FALSE
               )
               WHERE rn = 1
           ) lp ON lp.workspace_id = w.id
           WHERE w.archived = FALSE"#,
    )
    .fetch_all(pool)
    .await
}

/// A repo of a workspace discovery no longer looks up (archived, worktree
/// removed), with the last moment it could have opened a PR.
#[derive(Debug, Clone, FromRow)]
pub struct HistoricalRepo {
    #[sqlx(flatten)]
    pub repo: EligibleRepo,
    pub ended_at: DateTime<Utc>,
}

/// Repos of inactive workspaces that share a branch name with an active one:
/// the only ones that can matter for ownership. They are never looked up or
/// attached to; they only tell whether a PR on a branch could be theirs.
/// `updated_at` is when the workspace was archived or its worktree removed (or
/// any later change), which only widens the window and so errs toward "shared".
/// Workspaces that never became ready never had a branch to push.
pub async fn historical_repos(pool: &SqlitePool) -> Result<Vec<HistoricalRepo>, sqlx::Error> {
    sqlx::query_as::<_, HistoricalRepo>(
        r#"SELECT w.id AS workspace_id,
                  w.branch AS workspace_branch,
                  w.created_at AS workspace_created_at,
                  wr.repo_id AS repo_id,
                  r.path AS repo_path,
                  wr.target_branch AS target_branch,
                  w.updated_at AS ended_at
           FROM workspaces w
           JOIN workspace_repos wr ON wr.workspace_id = w.id
           JOIN repos r ON r.id = wr.repo_id
           WHERE w.creation_status = 'ready'
             AND NOT (w.archived = FALSE
                      AND w.worktree_deleted = FALSE
                      AND w.container_ref IS NOT NULL)
             AND w.branch IN (
                 SELECT a.branch FROM workspaces a
                 WHERE a.archived = FALSE
                   AND a.worktree_deleted = FALSE
                   AND a.container_ref IS NOT NULL
                   AND a.creation_status = 'ready')
           ORDER BY w.created_at, wr.repo_id"#,
    )
    .fetch_all(pool)
    .await
}

/// `(branch, workspace)` for every ready workspace, active or not, on a branch
/// an active workspace uses: everything that can own a PR on those branches.
/// Read at the start of a pass and again before recording, so a workspace that
/// joins a branch and goes inactive in between is noticed.
pub async fn branch_owners(pool: &SqlitePool) -> Result<Vec<(String, Uuid)>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT w.branch, w.id FROM workspaces w
           WHERE w.creation_status = 'ready'
             AND w.branch IN (
                 SELECT a.branch FROM workspaces a
                 WHERE a.archived = FALSE
                   AND a.worktree_deleted = FALSE
                   AND a.container_ref IS NOT NULL
                   AND a.creation_status = 'ready')
           ORDER BY w.branch, w.id"#,
    )
    .fetch_all(pool)
    .await
}

/// Result of recording one discovered PR.
#[derive(Debug, Clone)]
pub enum InsertOutcome {
    /// A new row was written by this call.
    Inserted(PullRequest),
    /// The row already existed for this `(workspace, repo)`; nothing changed.
    Existing(PullRequest),
    /// The URL is recorded for another workspace or repo; nothing attached.
    OwnedElsewhere,
}

/// A PR chosen for a repository, with its provider state.
#[derive(Debug, Clone)]
pub struct DiscoveredPr {
    pub number: i64,
    pub url: String,
    pub status: MergeStatus,
    pub merged_at: Option<DateTime<Utc>>,
    pub merge_commit_sha: Option<String>,
    /// The branch the PR actually targets, which can differ from the
    /// workspace's configured target branch.
    pub base_branch: String,
}

/// True when no repo's lookup is unknown, i.e. nothing may be hiding an open PR.
pub fn all_known(items: &[RepoDiscovery]) -> bool {
    items
        .iter()
        .all(|item| !matches!(item.lookup, RepoLookup::Unknown))
}

fn status_str(status: &MergeStatus) -> &'static str {
    match status {
        MergeStatus::Open => "open",
        MergeStatus::Merged => "merged",
        MergeStatus::Closed => "closed",
        MergeStatus::Unknown => "unknown",
    }
}

/// A merge found by discovery starts held; the same transaction then decides it.
fn initial_hold(status: &MergeStatus) -> Option<&'static str> {
    matches!(status, MergeStatus::Merged).then_some(HOLD_PENDING)
}

/// Waiting for a complete discovery; may still trigger archival. The remote is
/// told the merge meanwhile, without evaluating its issue; clearing the hold
/// sends it again, evaluated.
const HOLD_PENDING: &str = "pending";
/// An open PR for the branch is not linked here. Terminal: this merge never
/// triggers archival and is never sent for the remote to evaluate (it would
/// mark the issue Done and archive on it), even after that PR closes: the
/// remote only records its state. Only a linked open PR in the workspace
/// releases it.
const HOLD_OPEN_SIBLING: &str = "open_sibling";

/// Insert a discovered PR with its real status in one statement. An existing
/// row is never rewritten or re-parented.
pub async fn insert_discovered(
    conn: &mut SqliteConnection,
    workspace_id: Uuid,
    repo_id: Uuid,
    pr: &DiscoveredPr,
) -> Result<InsertOutcome, sqlx::Error> {
    let now = Utc::now();
    let result = sqlx::query(
        "INSERT INTO pull_requests (id, workspace_id, repo_id, pr_url, pr_number, pr_status, target_branch_name, merged_at, merge_commit_sha, created_at, archive_hold)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(pr_url) DO NOTHING",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(workspace_id)
    .bind(repo_id)
    .bind(&pr.url)
    .bind(pr.number)
    .bind(status_str(&pr.status))
    .bind(&pr.base_branch)
    .bind(pr.merged_at)
    .bind(&pr.merge_commit_sha)
    .bind(now)
    .bind(initial_hold(&pr.status))
    .execute(&mut *conn)
    .await?;
    let row = sqlx::query_as::<_, PullRequest>("SELECT * FROM pull_requests WHERE pr_url = ?")
        .bind(&pr.url)
        .fetch_one(&mut *conn)
        .await?;
    if row.workspace_id != Some(workspace_id) || row.repo_id != Some(repo_id) {
        return Ok(InsertOutcome::OwnedElsewhere);
    }
    Ok(if result.rows_affected() == 1 {
        InsertOutcome::Inserted(row)
    } else {
        InsertOutcome::Existing(row)
    })
}

/// What the provider lookup said about one repository of a workspace.
#[derive(Debug, Clone)]
pub enum RepoLookup {
    /// The lookup failed or was not made. The repo may hold a PR we cannot see,
    /// so a merge stays held and the lookup is retried.
    Unknown,
    /// Looked up; an open PR matches the branch but cannot be attached (several
    /// candidates). It is a confirmed sibling, not a failed lookup.
    OpenSibling,
    /// The repo is outside discovery's scope (no GitHub remote, another
    /// provider). It can never hold a discoverable PR, so it does not block.
    Unsupported,
    /// Looked up; no PR to attach.
    NoMatch,
    /// Looked up; exactly one PR to attach.
    Attach(DiscoveredPr),
    /// Looked up; the one matching PR is already tracked for this repo. Its
    /// provider state refreshes a locally closed row (reopened, or reopened
    /// and merged between two ticks).
    Tracked(DiscoveredPr),
}

#[derive(Debug, Clone)]
pub struct RepoDiscovery {
    pub repo_id: Uuid,
    pub lookup: RepoLookup,
}

/// Move a locally closed, tracked row to the provider's open or merged state.
/// A merge is held, to be decided in the caller's transaction. Returns whether
/// this call changed the row, so a repeat is a no-op. Other local states are
/// owned by the tracked-PR poll and are never rewritten here.
async fn refresh_closed(
    conn: &mut SqliteConnection,
    workspace_id: Uuid,
    repo_id: Uuid,
    pr: &DiscoveredPr,
) -> Result<bool, sqlx::Error> {
    let merged_at =
        matches!(pr.status, MergeStatus::Merged).then(|| pr.merged_at.unwrap_or_else(Utc::now));
    let result = sqlx::query(&format!(
        "UPDATE pull_requests SET pr_status = ?, merged_at = ?, merge_commit_sha = ?, updated_at = {}, archive_hold = ?,
             target_branch_name = coalesce(nullif(?, ''), target_branch_name)
         WHERE pr_url = ? AND workspace_id = ? AND repo_id = ? AND pr_status = 'closed'",
        PullRequest::NEXT_VERSION,
    ))
    .bind(status_str(&pr.status))
    .bind(merged_at)
    .bind(&pr.merge_commit_sha)
    .bind(initial_hold(&pr.status))
    .bind(&pr.base_branch)
    .bind(&pr.url)
    .bind(workspace_id)
    .bind(repo_id)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// A merge whose hold was cleared into an archive intent by this call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeIntent {
    pub pr_number: i64,
    pub pr_url: String,
}

#[derive(Debug, Clone, Default)]
pub struct ApplyReport {
    pub inserted: usize,
    /// Locally closed rows moved back to open or on to merged.
    pub refreshed: usize,
    pub merge_intents: Vec<MergeIntent>,
}

/// Workspaces with a merge that still waits on discovery (`open_sibling` is
/// settled and needs no lookups).
pub async fn held_workspaces(pool: &SqlitePool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT workspace_id FROM pull_requests
         WHERE pr_status = 'merged' AND archive_hold = 'pending' AND workspace_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await
}

/// URLs of the workspace's merges waiting on discovery. Read before the provider is queried:
/// only a merge held before the lookups started may be decided by them.
pub async fn held_urls(pool: &SqlitePool, workspace_id: Uuid) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT pr_url FROM pull_requests
         WHERE workspace_id = ? AND pr_status = 'merged' AND archive_hold = 'pending'",
    )
    .bind(workspace_id)
    .fetch_all(pool)
    .await
}

/// Record every attachable PR of one workspace and settle its held merges, in a
/// single transaction.
///
/// A discovered merge is recorded held. A held merge in `held_before` (or
/// recorded by this call) is decided from this call's lookups:
/// * another PR of the workspace is open: released, never archives;
/// * an open PR is confirmed but not linked: `open_sibling`, never archives,
///   never evaluated by the remote;
/// * a lookup is unknown: stays held, retried by the next call;
/// * `open_sibling` stays held, whatever later lookups say; only a linked open
///   PR in the workspace releases it (no intent);
/// * otherwise: released and, for a `pending` merge, its archive intent is
///   written in this transaction (so a crash leaves either the hold or the
///   intent, never neither).
///
/// Any hold that changes also gives the workspace's rows a new version in the
/// same transaction, so the remote is told again under the new state and an
/// acknowledgement of a send made under the old one cannot consume it.
///
/// A tracked row that is closed locally follows its PR when the provider
/// reports it open or merged.
pub async fn apply_discoveries(
    pool: &SqlitePool,
    workspace_id: Uuid,
    items: &[RepoDiscovery],
    held_before: &[String],
) -> Result<ApplyReport, sqlx::Error> {
    let all_known = all_known(items);
    let mut open_elsewhere = items
        .iter()
        .any(|item| matches!(item.lookup, RepoLookup::OpenSibling));
    let mut report = ApplyReport::default();
    let mut tx = crate::begin_immediate(pool).await?;
    let mut decidable: Vec<&str> = held_before.iter().map(String::as_str).collect();

    for item in items {
        let (RepoLookup::Attach(pr) | RepoLookup::Tracked(pr)) = &item.lookup else {
            continue;
        };
        if matches!(pr.status, MergeStatus::Unknown) {
            continue;
        }
        let changed = if matches!(item.lookup, RepoLookup::Tracked(_)) {
            if matches!(pr.status, MergeStatus::Closed) {
                false
            } else if refresh_closed(&mut tx, workspace_id, item.repo_id, pr).await? {
                report.refreshed += 1;
                true
            } else {
                false
            }
        } else {
            match insert_discovered(&mut tx, workspace_id, item.repo_id, pr).await? {
                InsertOutcome::Inserted(_) => {
                    report.inserted += 1;
                    true
                }
                // An open PR another workspace owns is not attached (one
                // owner), but it is still a live PR for this branch.
                InsertOutcome::OwnedElsewhere if matches!(pr.status, MergeStatus::Open) => {
                    open_elsewhere = true;
                    false
                }
                _ => false,
            }
        };
        if changed && matches!(pr.status, MergeStatus::Merged) {
            decidable.push(&pr.url);
            // Recorded held: the workspace's other merges now go out
            // unevaluated, so a send of one read before this is stale.
            PullRequest::bump_version_for_workspace(&mut tx, workspace_id).await?;
        }
    }

    let local_open: i64 = sqlx::query_scalar(
        "SELECT COUNT(1) FROM pull_requests WHERE workspace_id = ? AND pr_status = 'open'",
    )
    .bind(workspace_id)
    .fetch_one(&mut *tx)
    .await?;
    let archived: bool = sqlx::query_scalar("SELECT archived FROM workspaces WHERE id = ?")
        .bind(workspace_id)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(true);
    let held: Vec<(String, i64, Option<DateTime<Utc>>, String)> = sqlx::query_as(
        "SELECT pr_url, pr_number, merged_at, archive_hold FROM pull_requests
         WHERE workspace_id = ? AND pr_status = 'merged' AND archive_hold IS NOT NULL
         ORDER BY merged_at",
    )
    .bind(workspace_id)
    .fetch_all(&mut *tx)
    .await?;
    for (url, number, merged_at, hold) in held {
        let pending = hold == HOLD_PENDING;
        if pending && !decidable.contains(&url.as_str()) {
            continue;
        }
        let (next, archive) = if local_open > 0 {
            (None, false)
        } else if !pending {
            (Some(hold.as_str()), false)
        } else if open_elsewhere {
            (Some(HOLD_OPEN_SIBLING), false)
        } else if !all_known {
            (Some(hold.as_str()), false)
        } else {
            (None, !archived)
        };
        let moved = sqlx::query(
            "UPDATE pull_requests SET archive_hold = ? WHERE pr_url = ? AND archive_hold = ?",
        )
        .bind(next)
        .bind(&url)
        .bind(&hold)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        // What the remote is told depends on the hold (a pending merge is sent
        // without evaluating its issue). Moving it gives the workspace's rows a
        // new version, in this transaction: a send read earlier cannot be
        // acknowledged, and every row is sent again under the new state. The
        // archive intent below is in the same transaction.
        if moved && next != Some(hold.as_str()) {
            PullRequest::bump_version_for_workspace(&mut tx, workspace_id).await?;
        }
        if archive {
            Workspace::record_archive_intent_in(
                &mut tx,
                workspace_id,
                &format!("pr:{url}"),
                "pr_merged",
                merged_at.unwrap_or_else(Utc::now),
            )
            .await?;
            report.merge_intents.push(MergeIntent {
                pr_number: number,
                pr_url: url,
            });
        }
    }
    tx.commit().await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One monitor pass: snapshot the holds, then apply the lookups.
    async fn apply(
        pool: &SqlitePool,
        ws: Uuid,
        items: &[RepoDiscovery],
    ) -> Result<ApplyReport, sqlx::Error> {
        let held = held_urls(pool, ws).await?;
        apply_discoveries(pool, ws, items, &held).await
    }

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    async fn workspace_with_repos(pool: &SqlitePool, n: usize) -> (Uuid, Vec<Uuid>) {
        let ws = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO workspaces (id, branch, container_ref) VALUES (?, 'feat', '/tmp/wt')",
        )
        .bind(ws)
        .execute(pool)
        .await
        .unwrap();
        let mut repos = Vec::new();
        for i in 0..n {
            let repo = Uuid::new_v4();
            sqlx::query("INSERT INTO repos (id, path, name, display_name) VALUES (?, ?, 'r', 'r')")
                .bind(repo)
                .bind(format!("/repos/{i}-{repo}"))
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO workspace_repos (id, workspace_id, repo_id, target_branch) VALUES (?, ?, ?, 'main')")
                .bind(Uuid::new_v4())
                .bind(ws)
                .bind(repo)
                .execute(pool)
                .await
                .unwrap();
            repos.push(repo);
        }
        (ws, repos)
    }

    fn pr(n: i64, status: MergeStatus) -> DiscoveredPr {
        let merged_at = matches!(status, MergeStatus::Merged).then(Utc::now);
        DiscoveredPr {
            number: n,
            url: format!("https://github.com/o/r/pull/{n}"),
            status,
            merged_at,
            merge_commit_sha: None,
            base_branch: "main".into(),
        }
    }

    fn attach(repo: Uuid, p: DiscoveredPr) -> RepoDiscovery {
        RepoDiscovery {
            repo_id: repo,
            lookup: RepoLookup::Attach(p),
        }
    }

    async fn intents(pool: &SqlitePool, ws: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(1) FROM workspace_archive_intents WHERE workspace_id = ?")
            .bind(ws)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn open_pr_is_recorded_pending_sync_and_open() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        let report = apply(&pool, ws, &[attach(repos[0], pr(1, MergeStatus::Open))])
            .await
            .unwrap();
        assert_eq!(report.inserted, 1);
        assert!(report.merge_intents.is_empty());
        assert_eq!(PullRequest::get_open(&pool).await.unwrap().len(), 1);
        assert_eq!(PullRequest::get_pending_sync(&pool).await.unwrap().len(), 1);
        assert_eq!(intents(&pool, ws).await, 0);
    }

    #[tokio::test]
    async fn merged_pr_records_row_and_one_intent_once() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        let items = [attach(repos[0], pr(2, MergeStatus::Merged))];
        let first = apply(&pool, ws, &items).await.unwrap();
        assert_eq!(first.merge_intents.len(), 1);
        let second = apply(&pool, ws, &items).await.unwrap();
        assert_eq!(second.inserted, 0);
        assert!(second.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 1);
        let rows = PullRequest::find_by_workspace_id(&pool, ws).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].pr_status, MergeStatus::Merged));
        assert!(rows[0].merged_at.is_some());
    }

    #[tokio::test]
    async fn closed_pr_has_no_intent() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        let report = apply(&pool, ws, &[attach(repos[0], pr(3, MergeStatus::Closed))])
            .await
            .unwrap();
        assert_eq!(report.inserted, 1);
        assert_eq!(intents(&pool, ws).await, 0);
    }

    #[tokio::test]
    async fn merged_with_sibling_open_pr_records_no_intent() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        let report = apply(
            &pool,
            ws,
            &[
                attach(repos[0], pr(5, MergeStatus::Merged)),
                attach(repos[1], pr(6, MergeStatus::Open)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(report.inserted, 2);
        assert!(report.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 0);
    }

    #[tokio::test]
    async fn url_owned_elsewhere_is_untouched() {
        let pool = pool().await;
        let (ws_a, repos_a) = workspace_with_repos(&pool, 1).await;
        let (ws_b, repos_b) = workspace_with_repos(&pool, 1).await;
        apply(&pool, ws_a, &[attach(repos_a[0], pr(7, MergeStatus::Open))])
            .await
            .unwrap();
        let report = apply(
            &pool,
            ws_b,
            &[attach(repos_b[0], pr(7, MergeStatus::Merged))],
        )
        .await
        .unwrap();
        assert_eq!(report.inserted, 0);
        assert!(report.merge_intents.is_empty());
        let row = PullRequest::find_by_url(&pool, &pr(7, MergeStatus::Open).url)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.workspace_id, Some(ws_a));
        assert!(matches!(row.pr_status, MergeStatus::Open));
    }

    fn tracked(repo: Uuid, p: DiscoveredPr) -> RepoDiscovery {
        RepoDiscovery {
            repo_id: repo,
            lookup: RepoLookup::Tracked(p),
        }
    }

    fn lookup_only(repo: Uuid, lookup: RepoLookup) -> RepoDiscovery {
        RepoDiscovery {
            repo_id: repo,
            lookup,
        }
    }

    async fn status_of(pool: &SqlitePool, n: i64) -> MergeStatus {
        PullRequest::find_by_url(pool, &pr(n, MergeStatus::Open).url)
            .await
            .unwrap()
            .unwrap()
            .pr_status
    }

    #[tokio::test]
    async fn closed_discovered_pr_reopens_without_a_second_row() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply(&pool, ws, &[attach(repos[0], pr(10, MergeStatus::Closed))])
            .await
            .unwrap();
        assert!(PullRequest::get_open(&pool).await.unwrap().is_empty());
        let items = [tracked(repos[0], pr(10, MergeStatus::Open))];
        let report = apply(&pool, ws, &items).await.unwrap();
        assert_eq!((report.inserted, report.refreshed), (0, 1));
        assert!(matches!(status_of(&pool, 10).await, MergeStatus::Open));
        assert_eq!(PullRequest::get_open(&pool).await.unwrap().len(), 1);
        assert_eq!(
            PullRequest::find_by_workspace_id(&pool, ws)
                .await
                .unwrap()
                .len(),
            1
        );
        // Repeating changes nothing.
        let again = apply(&pool, ws, &items).await.unwrap();
        assert_eq!(again.refreshed, 0);
    }

    #[tokio::test]
    async fn closed_then_reopened_and_merged_between_ticks_archives_once() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply(&pool, ws, &[attach(repos[0], pr(11, MergeStatus::Closed))])
            .await
            .unwrap();
        let mut merged = pr(11, MergeStatus::Merged);
        merged.base_branch = "release".into();
        let items = [tracked(repos[0], merged)];
        let first = apply(&pool, ws, &items).await.unwrap();
        assert_eq!(first.refreshed, 1);
        assert_eq!(first.merge_intents.len(), 1);
        assert!(matches!(status_of(&pool, 11).await, MergeStatus::Merged));
        let row = PullRequest::find_by_url(&pool, &pr(11, MergeStatus::Open).url)
            .await
            .unwrap()
            .unwrap();
        assert!(row.merged_at.is_some());
        assert_eq!(row.target_branch_name, "release");
        let second = apply(&pool, ws, &items).await.unwrap();
        assert_eq!(second.refreshed, 0);
        assert!(second.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 1);
    }

    #[tokio::test]
    async fn refresh_only_touches_closed_rows() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply(&pool, ws, &[attach(repos[0], pr(12, MergeStatus::Open))])
            .await
            .unwrap();
        let report = apply(&pool, ws, &[tracked(repos[0], pr(12, MergeStatus::Merged))])
            .await
            .unwrap();
        assert_eq!(report.refreshed, 0);
        assert!(matches!(status_of(&pool, 12).await, MergeStatus::Open));
    }

    #[tokio::test]
    async fn merged_refresh_respects_sibling_open_and_unknown() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        apply(
            &pool,
            ws,
            &[
                attach(repos[0], pr(13, MergeStatus::Closed)),
                attach(repos[1], pr(14, MergeStatus::Open)),
            ],
        )
        .await
        .unwrap();
        let merged = tracked(repos[0], pr(13, MergeStatus::Merged));
        let report = apply(
            &pool,
            ws,
            &[merged.clone(), tracked(repos[1], pr(14, MergeStatus::Open))],
        )
        .await
        .unwrap();
        assert_eq!(report.refreshed, 1);
        assert!(report.merge_intents.is_empty(), "sibling PR is still open");
        // An unknown sibling holds the refreshed merge: no intent yet.
        let (ws2, repos2) = workspace_with_repos(&pool, 2).await;
        let closed = PullRequest::create_for_workspace(
            &pool,
            ws2,
            repos2[0],
            "main",
            20,
            "https://github.com/o/r/pull/20",
        )
        .await
        .unwrap();
        PullRequest::update_status(&pool, &closed.pr_url, &MergeStatus::Closed, None, None)
            .await
            .unwrap();
        let report = apply(
            &pool,
            ws2,
            &[
                tracked(repos2[0], pr(20, MergeStatus::Merged)),
                lookup_only(repos2[1], RepoLookup::Unknown),
            ],
        )
        .await
        .unwrap();
        assert_eq!(report.refreshed, 1);
        assert!(report.merge_intents.is_empty());
        assert!(matches!(status_of(&pool, 20).await, MergeStatus::Merged));
        assert_eq!(hold_of(&pool, 20).await.as_deref(), Some("pending"));
    }

    #[tokio::test]
    async fn unsupported_sibling_does_not_hold_the_merge_but_unknown_does() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        let merged = attach(repos[0], pr(15, MergeStatus::Merged));
        let blocked = apply(
            &pool,
            ws,
            &[merged.clone(), lookup_only(repos[1], RepoLookup::Unknown)],
        )
        .await
        .unwrap();
        assert_eq!(blocked.inserted, 1);
        assert!(blocked.merge_intents.is_empty());
        let report = apply(
            &pool,
            ws,
            &[merged, lookup_only(repos[1], RepoLookup::Unsupported)],
        )
        .await
        .unwrap();
        assert_eq!(report.inserted, 0, "already recorded while held");
        assert_eq!(report.merge_intents.len(), 1);
    }

    #[tokio::test]
    async fn status_update_keeps_registration_marker_but_stays_pending() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply(&pool, ws, &[attach(repos[0], pr(16, MergeStatus::Open))])
            .await
            .unwrap();
        let row = PullRequest::find_by_workspace_id(&pool, ws)
            .await
            .unwrap()
            .remove(0);
        assert!(
            row.synced_at.is_none(),
            "discovered rows start unregistered"
        );
        PullRequest::update_status(&pool, &row.pr_url, &MergeStatus::Closed, None, None)
            .await
            .unwrap();
        let row = PullRequest::find_by_url(&pool, &row.pr_url)
            .await
            .unwrap()
            .unwrap();
        assert!(
            row.synced_at.is_none(),
            "an update must not look like a first sync"
        );
        PullRequest::mark_synced(&pool, &row.id).await.unwrap();
        assert!(
            PullRequest::get_pending_sync(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        PullRequest::update_status(&pool, &row.pr_url, &MergeStatus::Open, None, None)
            .await
            .unwrap();
        let row = PullRequest::find_by_url(&pool, &row.pr_url)
            .await
            .unwrap()
            .unwrap();
        assert!(row.synced_at.is_some(), "registered rows stay registered");
        assert_eq!(PullRequest::get_pending_sync(&pool).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn eligibility_includes_repo_with_tracked_pr_and_skips_archived() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        PullRequest::create_for_workspace(
            &pool,
            ws,
            repos[0],
            "main",
            9,
            "https://github.com/o/r/pull/9",
        )
        .await
        .unwrap();
        let (archived, _) = workspace_with_repos(&pool, 1).await;
        sqlx::query("UPDATE workspaces SET archived = TRUE WHERE id = ?")
            .bind(archived)
            .execute(&pool)
            .await
            .unwrap();
        let eligible = eligible_repos(&pool).await.unwrap();
        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].workspace_id, ws);
    }

    #[tokio::test]
    async fn historical_repos_are_inactive_ready_workspaces_on_an_active_branch() {
        let pool = pool().await;
        let (live, _) = workspace_with_repos(&pool, 1).await;
        let (archived, _) = workspace_with_repos(&pool, 1).await;
        let (deleted, _) = workspace_with_repos(&pool, 1).await;
        let (other_branch, _) = workspace_with_repos(&pool, 1).await;
        let (failed, _) = workspace_with_repos(&pool, 1).await;
        for (id, sql) in [
            (
                archived,
                "UPDATE workspaces SET archived = TRUE WHERE id = ?",
            ),
            (
                deleted,
                "UPDATE workspaces SET worktree_deleted = TRUE WHERE id = ?",
            ),
            (
                other_branch,
                "UPDATE workspaces SET archived = TRUE, branch = 'unrelated' WHERE id = ?",
            ),
            (
                failed,
                "UPDATE workspaces SET archived = TRUE, creation_status = 'failed' WHERE id = ?",
            ),
        ] {
            sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
        }
        // `deleted` is not eligible either, so with `live` the only active
        // workspace, history is every other ready workspace on its branch.
        let mut ids: Vec<Uuid> = historical_repos(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|h| h.repo.workspace_id)
            .collect();
        ids.sort();
        let mut expected = vec![archived, deleted];
        expected.sort();
        assert_eq!(ids, expected);
        assert!(!ids.contains(&live));
        // The archived one stays out of the lookup set.
        assert_eq!(eligible_repos(&pool).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_workspace_that_joins_a_branch_and_goes_inactive_changes_the_owners() {
        let pool = pool().await;
        let (a, _) = workspace_with_repos(&pool, 1).await;
        let (b, _) = workspace_with_repos(&pool, 1).await;
        sqlx::query("UPDATE workspaces SET branch = 'other' WHERE id = ?")
            .bind(b)
            .execute(&pool)
            .await
            .unwrap();
        let before = branch_owners(&pool).await.unwrap();
        assert!(!before.contains(&("feat".to_string(), b)));
        // B moves onto A's branch and is archived while a lookup is in flight:
        // it is no longer eligible, but it must still be seen as an owner.
        sqlx::query("UPDATE workspaces SET branch = 'feat', archived = TRUE WHERE id = ?")
            .bind(b)
            .execute(&pool)
            .await
            .unwrap();
        let after = branch_owners(&pool).await.unwrap();
        assert_ne!(before, after);
        assert!(after.contains(&("feat".to_string(), b)));
        assert!(after.contains(&("feat".to_string(), a)));
    }

    #[tokio::test]
    async fn discovered_pr_keeps_its_own_base_branch() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        let mut release = pr(30, MergeStatus::Open);
        release.base_branch = "release".into();
        apply(&pool, ws, &[attach(repos[0], release)])
            .await
            .unwrap();
        let row = PullRequest::find_by_workspace_id(&pool, ws)
            .await
            .unwrap()
            .remove(0);
        // The workspace's configured target is `main`; the PR targets `release`.
        assert_eq!(row.target_branch_name, "release");
    }

    /// Existing rule, kept on purpose: archival is triggered by a merge, never
    /// by a sibling PR closing without one. A merge recorded while a sibling is
    /// open leaves no intent, and neither a later close nor later discovery
    /// passes create one.
    #[tokio::test]
    async fn sibling_closing_without_merge_is_never_an_archive_trigger() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        let report = apply(
            &pool,
            ws,
            &[
                attach(repos[0], pr(31, MergeStatus::Merged)),
                attach(repos[1], pr(32, MergeStatus::Open)),
            ],
        )
        .await
        .unwrap();
        assert!(report.merge_intents.is_empty());
        PullRequest::update_status(
            &pool,
            &pr(32, MergeStatus::Open).url,
            &MergeStatus::Closed,
            None,
            None,
        )
        .await
        .unwrap();
        let later = apply(
            &pool,
            ws,
            &[
                tracked(repos[0], pr(31, MergeStatus::Merged)),
                tracked(repos[1], pr(32, MergeStatus::Closed)),
            ],
        )
        .await
        .unwrap();
        assert!(later.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 0);
    }

    #[test]
    fn all_known_is_false_only_for_unknown_lookups() {
        let r = Uuid::new_v4();
        let item = |lookup| RepoDiscovery { repo_id: r, lookup };
        assert!(all_known(&[
            item(RepoLookup::NoMatch),
            item(RepoLookup::Unsupported)
        ]));
        assert!(!all_known(&[
            item(RepoLookup::NoMatch),
            item(RepoLookup::Unknown)
        ]));
    }

    #[tokio::test]
    async fn direct_registration_marks_the_row_synced_by_url() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply(&pool, ws, &[attach(repos[0], pr(9, MergeStatus::Open))])
            .await
            .unwrap();
        assert_eq!(PullRequest::get_pending_sync(&pool).await.unwrap().len(), 1);
        let url = "https://github.com/o/r/pull/9";
        // A state that changed after the request was built stays pending.
        let observed = PullRequest::get_pending_sync(&pool).await.unwrap()[0].updated_at;
        PullRequest::mark_synced_by_url(&pool, url, observed - chrono::Duration::seconds(5))
            .await
            .unwrap();
        assert_eq!(PullRequest::get_pending_sync(&pool).await.unwrap().len(), 1);
        PullRequest::mark_synced_by_url(&pool, url, observed)
            .await
            .unwrap();
        assert!(
            PullRequest::get_pending_sync(&pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    async fn hold_of(pool: &SqlitePool, n: i64) -> Option<String> {
        sqlx::query_scalar("SELECT archive_hold FROM pull_requests WHERE pr_url = ?")
            .bind(pr(n, MergeStatus::Open).url)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn pending_sync_urls(pool: &SqlitePool) -> Vec<String> {
        PullRequest::get_pending_sync(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.pr.pr_url)
            .collect()
    }

    /// Whether the sweep would send PR `n` without evaluating its issue;
    /// `None` when it would not send it at all.
    async fn skip_of(pool: &SqlitePool, n: i64) -> Option<bool> {
        let url = pr(n, MergeStatus::Open).url;
        PullRequest::get_pending_sync(pool)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.pr.pr_url == url)
            .map(|p| p.skip_issue_sync)
    }

    fn unknown(repo: Uuid) -> RepoDiscovery {
        lookup_only(repo, RepoLookup::Unknown)
    }

    fn healthy(repo: Uuid) -> RepoDiscovery {
        lookup_only(repo, RepoLookup::NoMatch)
    }

    fn open_sibling(repo: Uuid) -> RepoDiscovery {
        lookup_only(repo, RepoLookup::OpenSibling)
    }

    /// A tracked open PR that the poll then sees merged.
    async fn tracked_merge(pool: &SqlitePool, ws: Uuid, repo: Uuid, n: i64) {
        let url = pr(n, MergeStatus::Open).url;
        PullRequest::create_for_workspace(pool, ws, repo, "main", n, &url)
            .await
            .unwrap();
        PullRequest::record_merge(pool, &url, Utc::now(), None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn tracked_merge_is_held_atomically_and_excluded_from_sync() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        tracked_merge(&pool, ws, repos[0], 30).await;
        assert_eq!(hold_of(&pool, 30).await.as_deref(), Some("pending"));
        // The remote learns the merge now, but must not evaluate its issue.
        assert_eq!(skip_of(&pool, 30).await, Some(true));
        // Recording the same merge again never resets or re-opens a decision.
        let report = apply(&pool, ws, &[healthy(repos[0])]).await.unwrap();
        assert_eq!(report.merge_intents.len(), 1);
        PullRequest::record_merge(&pool, &pr(30, MergeStatus::Open).url, Utc::now(), None)
            .await
            .unwrap();
        assert_eq!(hold_of(&pool, 30).await, None);
        // Cleared with its intent: sent evaluated.
        assert_eq!(skip_of(&pool, 30).await, Some(false));
    }

    #[tokio::test]
    async fn open_sibling_hold_holds_only_its_own_merge_and_later_merges_pass() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        tracked_merge(&pool, ws, repos[0], 39).await;
        // Pending: sent, but without evaluating the issue.
        assert_eq!(skip_of(&pool, 39).await, Some(true));
        apply(&pool, ws, &[healthy(repos[0]), open_sibling(repos[1])])
            .await
            .unwrap();
        assert_eq!(hold_of(&pool, 39).await.as_deref(), Some("open_sibling"));
        // Decided: it is sent (the sweep asks the remote not to re-evaluate
        // the issue) and never archives.
        assert_eq!(
            pending_sync_urls(&pool).await,
            vec![pr(39, MergeStatus::Open).url]
        );
        // The sibling shows up merged; a later merge decides on its own.
        tracked_merge(&pool, ws, repos[1], 40).await;
        assert_eq!(skip_of(&pool, 39).await, Some(true));
        assert_eq!(skip_of(&pool, 40).await, Some(true), "pending #40");
        let report = apply(&pool, ws, &[healthy(repos[0]), healthy(repos[1])])
            .await
            .unwrap();
        assert_eq!(report.merge_intents.len(), 1, "only #40 archives");
        assert_eq!(
            report.merge_intents[0].pr_url,
            pr(40, MergeStatus::Open).url
        );
        let mut sent = pending_sync_urls(&pool).await;
        sent.sort();
        assert_eq!(
            sent,
            vec![pr(39, MergeStatus::Open).url, pr(40, MergeStatus::Open).url]
        );
        // #39 is never evaluated (its unlinked open PR was confirmed). #40 was
        // merged later and decided with nothing open anywhere: it is evaluated,
        // so the issue can still close.
        assert_eq!(skip_of(&pool, 39).await, Some(true));
        assert_eq!(skip_of(&pool, 40).await, Some(false));
    }

    #[tokio::test]
    async fn merge_beside_a_known_open_pr_never_holds_or_archives() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        PullRequest::create_for_workspace(
            &pool,
            ws,
            repos[1],
            "main",
            31,
            &pr(31, MergeStatus::Open).url,
        )
        .await
        .unwrap();
        tracked_merge(&pool, ws, repos[0], 32).await;
        assert_eq!(hold_of(&pool, 32).await, None);
        // The sibling closing without a merge later cannot archive on #32.
        PullRequest::update_status(
            &pool,
            &pr(31, MergeStatus::Open).url,
            &MergeStatus::Closed,
            None,
            None,
        )
        .await
        .unwrap();
        let report = apply(&pool, ws, &[healthy(repos[0]), healthy(repos[1])])
            .await
            .unwrap();
        assert!(report.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 0);
    }

    #[tokio::test]
    async fn unknown_lookups_keep_the_hold_until_complete_then_decide_once() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        tracked_merge(&pool, ws, repos[0], 33).await;
        for _ in 0..3 {
            let report = apply(&pool, ws, &[healthy(repos[0]), unknown(repos[1])])
                .await
                .unwrap();
            assert!(report.merge_intents.is_empty());
            assert_eq!(hold_of(&pool, 33).await.as_deref(), Some("pending"));
            assert_eq!(skip_of(&pool, 33).await, Some(true));
        }
        let done = apply(&pool, ws, &[healthy(repos[0]), healthy(repos[1])])
            .await
            .unwrap();
        assert_eq!(done.merge_intents.len(), 1);
        assert_eq!(hold_of(&pool, 33).await, None);
        let again = apply(&pool, ws, &[healthy(repos[0]), healthy(repos[1])])
            .await
            .unwrap();
        assert!(again.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 1);
        assert_eq!(skip_of(&pool, 33).await, Some(false));
    }

    #[tokio::test]
    async fn confirmed_open_sibling_never_archives_even_after_an_unmerged_close() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        tracked_merge(&pool, ws, repos[0], 34).await;
        // Open and unlinked (several candidates): distinct from a failed lookup.
        let report = apply(&pool, ws, &[healthy(repos[0]), open_sibling(repos[1])])
            .await
            .unwrap();
        assert!(report.merge_intents.is_empty());
        assert_eq!(hold_of(&pool, 34).await.as_deref(), Some("open_sibling"));
        assert_eq!(pending_sync_urls(&pool).await.len(), 1, "sent, flagged");
        // A failed lookup does not downgrade it back to retryable.
        apply(&pool, ws, &[healthy(repos[0]), unknown(repos[1])])
            .await
            .unwrap();
        assert_eq!(hold_of(&pool, 34).await.as_deref(), Some("open_sibling"));
        // The candidate closes unmerged: nothing matches any more. The merge
        // never archives locally; the remote records it without marking the issue
        // Done (and so without archiving on it), now or on any later pass.
        for _ in 0..2 {
            let after = apply(&pool, ws, &[healthy(repos[0]), healthy(repos[1])])
                .await
                .unwrap();
            assert!(after.merge_intents.is_empty());
            assert_eq!(intents(&pool, ws).await, 0);
            assert_eq!(hold_of(&pool, 34).await.as_deref(), Some("open_sibling"));
            assert_eq!(pending_sync_urls(&pool).await.len(), 1);
        }
        assert!(
            held_workspaces(&pool).await.unwrap().is_empty(),
            "no lookups needed"
        );
        // A linked open PR in the workspace is the one thing that releases it.
        PullRequest::create_for_workspace(
            &pool,
            ws,
            repos[1],
            "main",
            38,
            &pr(38, MergeStatus::Open).url,
        )
        .await
        .unwrap();
        let released = apply(&pool, ws, &[healthy(repos[0]), healthy(repos[1])])
            .await
            .unwrap();
        assert!(released.merge_intents.is_empty());
        assert_eq!(hold_of(&pool, 34).await, None);
    }

    #[tokio::test]
    async fn merge_found_beside_open_pr_owned_elsewhere_never_archives() {
        let pool = pool().await;
        let (other, other_repos) = workspace_with_repos(&pool, 1).await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        apply(
            &pool,
            other,
            &[attach(other_repos[0], pr(20, MergeStatus::Open))],
        )
        .await
        .unwrap();
        let report = apply(
            &pool,
            ws,
            &[
                attach(repos[0], pr(21, MergeStatus::Merged)),
                attach(repos[1], pr(20, MergeStatus::Open)),
            ],
        )
        .await
        .unwrap();
        assert!(report.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 0);
        assert_eq!(hold_of(&pool, 21).await.as_deref(), Some("open_sibling"));
        assert!(
            pending_sync_urls(&pool)
                .await
                .contains(&pr(21, MergeStatus::Open).url)
        );
    }

    #[tokio::test]
    async fn merge_held_after_the_snapshot_waits_for_the_next_pass() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        // The lookups began before the merge was recorded.
        let snapshot = held_urls(&pool, ws).await.unwrap();
        tracked_merge(&pool, ws, repos[0], 35).await;
        let stale = apply_discoveries(&pool, ws, &[healthy(repos[0])], &snapshot)
            .await
            .unwrap();
        assert!(stale.merge_intents.is_empty());
        assert_eq!(hold_of(&pool, 35).await.as_deref(), Some("pending"));
        let fresh = apply(&pool, ws, &[healthy(repos[0])]).await.unwrap();
        assert_eq!(fresh.merge_intents.len(), 1);
    }

    #[tokio::test]
    async fn archived_workspace_clears_the_hold_without_an_intent() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        tracked_merge(&pool, ws, repos[0], 36).await;
        sqlx::query("UPDATE workspaces SET archived = TRUE WHERE id = ?")
            .bind(ws)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(held_workspaces(&pool).await.unwrap(), vec![ws]);
        let report = apply(&pool, ws, &[]).await.unwrap();
        assert!(report.merge_intents.is_empty());
        assert_eq!(hold_of(&pool, 36).await, None);
        assert!(held_workspaces(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn hold_and_intent_survive_a_restart_with_the_crash_window_covered() {
        let file = std::env::temp_dir().join(format!("pr-hold-{}.sqlite", Uuid::new_v4()));
        let file_for_cleanup = file.clone();
        let connect = |file: std::path::PathBuf| async move {
            sqlx::sqlite::SqlitePoolOptions::new()
                .connect_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(file)
                        .create_if_missing(true),
                )
                .await
                .unwrap()
        };
        // Process 1: the poll records the merge; it dies before discovery runs.
        let pool = connect(file.clone()).await;
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        tracked_merge(&pool, ws, repos[0], 37).await;
        pool.close().await;

        // Process 2: hold is still there, so the merge is sent unevaluated and
        // not archived; a failed lookup keeps it that way.
        let pool = connect(file.clone()).await;
        assert_eq!(skip_of(&pool, 37).await, Some(true));
        assert_eq!(held_workspaces(&pool).await.unwrap(), vec![ws]);
        apply(&pool, ws, &[healthy(repos[0]), unknown(repos[1])])
            .await
            .unwrap();
        assert_eq!(intents(&pool, ws).await, 0);
        pool.close().await;

        // Process 3: discovery completes. Hold and intent change in one
        // transaction; the archive itself has not happened yet (crash window),
        // and the durable intent is what the monitor loop retries.
        let pool = connect(file.clone()).await;
        let report = apply(&pool, ws, &[healthy(repos[0]), healthy(repos[1])])
            .await
            .unwrap();
        assert_eq!(report.merge_intents.len(), 1);
        assert_eq!(hold_of(&pool, 37).await, None);
        assert_eq!(
            Workspace::pending_archive_workspaces(&pool).await.unwrap(),
            vec![ws]
        );
        assert!(held_workspaces(&pool).await.unwrap().is_empty());
        assert_eq!(skip_of(&pool, 37).await, Some(false));
        pool.close().await;
        let _ = std::fs::remove_file(&file_for_cleanup);
    }
}
