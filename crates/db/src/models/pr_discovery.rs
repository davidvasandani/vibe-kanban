//! Persistence for discovering pull requests opened outside the app.
//!
//! Provider calls happen elsewhere; this module only decides what to write and
//! writes it in one SQLite transaction per workspace, together with the archive
//! intent a merged PR implies. All SQL is dynamic (`sqlx::query`), so no
//! offline query cache changes.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::{merge::MergeStatus, pull_request::PullRequest, workspace::Workspace};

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
        "INSERT INTO pull_requests (id, workspace_id, repo_id, pr_url, pr_number, pr_status, target_branch_name, merged_at, merge_commit_sha, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
    /// The lookup failed, was ambiguous, or was not made. The repo may hold a
    /// PR we cannot see, so it blocks recording a merge.
    Unknown,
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

/// A merged PR that was newly recorded and left the workspace without open PRs.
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
    /// An open PR for this workspace's branch exists but is owned elsewhere:
    /// no archive intent is recorded and the workspace is not clear to archive.
    pub blocked: bool,
}

/// Move a locally closed, tracked row to the provider's open or merged state.
/// Returns whether this call changed the row, so a repeat is a no-op. Other
/// local states are owned by the tracked-PR poll and are never rewritten here.
async fn refresh_closed(
    conn: &mut SqliteConnection,
    workspace_id: Uuid,
    repo_id: Uuid,
    pr: &DiscoveredPr,
) -> Result<bool, sqlx::Error> {
    let merged_at =
        matches!(pr.status, MergeStatus::Merged).then(|| pr.merged_at.unwrap_or_else(Utc::now));
    let result = sqlx::query(
        "UPDATE pull_requests SET pr_status = ?, merged_at = ?, merge_commit_sha = ?, updated_at = ?
         WHERE pr_url = ? AND workspace_id = ? AND repo_id = ? AND pr_status = 'closed'",
    )
    .bind(status_str(&pr.status))
    .bind(merged_at)
    .bind(&pr.merge_commit_sha)
    .bind(Utc::now())
    .bind(&pr.url)
    .bind(workspace_id)
    .bind(repo_id)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Record every attachable PR of one workspace and, when a newly recorded merge
/// leaves no open PR, its archive intent, in a single transaction.
///
/// Open and closed PRs are recorded first. A merged PR is recorded only when
/// every repo of the workspace was looked up (or is outside discovery's scope),
/// because an unknown repo may hold an open PR that must keep the workspace
/// active; it is rediscovered later. A tracked row that is closed locally
/// follows its PR when the provider reports it open or merged.
pub async fn apply_discoveries(
    pool: &SqlitePool,
    workspace_id: Uuid,
    items: &[RepoDiscovery],
) -> Result<ApplyReport, sqlx::Error> {
    let all_known = all_known(items);
    let mut report = ApplyReport::default();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let mut merged_inserted: Vec<(DiscoveredPr, DateTime<Utc>)> = Vec::new();

    for merged_pass in [false, true] {
        for item in items {
            let (RepoLookup::Attach(pr) | RepoLookup::Tracked(pr)) = &item.lookup else {
                continue;
            };
            let is_merged = matches!(pr.status, MergeStatus::Merged);
            if is_merged != merged_pass || (is_merged && !all_known) {
                continue;
            }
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
                let outcome = insert_discovered(&mut tx, workspace_id, item.repo_id, pr).await?;
                match outcome {
                    InsertOutcome::Inserted(_) => {
                        report.inserted += 1;
                        true
                    }
                    // An open PR another workspace owns is not attached (one
                    // owner), but it is still a live PR for this branch.
                    InsertOutcome::OwnedElsewhere if matches!(pr.status, MergeStatus::Open) => {
                        report.blocked = true;
                        false
                    }
                    _ => false,
                }
            };
            if changed && is_merged {
                merged_inserted.push((pr.clone(), pr.merged_at.unwrap_or_else(Utc::now)));
            }
        }
    }

    if !merged_inserted.is_empty() && !report.blocked {
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(1) FROM pull_requests WHERE workspace_id = ? AND pr_status = 'open'",
        )
        .bind(workspace_id)
        .fetch_one(&mut *tx)
        .await?;
        if open == 0 {
            for (pr, at) in merged_inserted {
                Workspace::record_archive_intent_in(
                    &mut tx,
                    workspace_id,
                    &format!("pr:{}", pr.url),
                    "pr_merged",
                    at,
                )
                .await?;
                report.merge_intents.push(MergeIntent {
                    pr_number: pr.number,
                    pr_url: pr.url,
                });
            }
        }
    }
    tx.commit().await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let report = apply_discoveries(&pool, ws, &[attach(repos[0], pr(1, MergeStatus::Open))])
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
        let first = apply_discoveries(&pool, ws, &items).await.unwrap();
        assert_eq!(first.merge_intents.len(), 1);
        let second = apply_discoveries(&pool, ws, &items).await.unwrap();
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
        let report = apply_discoveries(&pool, ws, &[attach(repos[0], pr(3, MergeStatus::Closed))])
            .await
            .unwrap();
        assert_eq!(report.inserted, 1);
        assert_eq!(intents(&pool, ws).await, 0);
    }

    #[tokio::test]
    async fn merged_waits_for_unknown_sibling_then_attaches() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        let failed = RepoDiscovery {
            repo_id: repos[1],
            lookup: RepoLookup::Unknown,
        };
        let merged = attach(repos[0], pr(4, MergeStatus::Merged));
        let report = apply_discoveries(&pool, ws, &[merged.clone(), failed])
            .await
            .unwrap();
        assert_eq!(report.inserted, 0);
        assert_eq!(intents(&pool, ws).await, 0);
        let healthy = RepoDiscovery {
            repo_id: repos[1],
            lookup: RepoLookup::NoMatch,
        };
        let report = apply_discoveries(&pool, ws, &[merged, healthy])
            .await
            .unwrap();
        assert_eq!(report.inserted, 1);
        assert_eq!(report.merge_intents.len(), 1);
    }

    #[tokio::test]
    async fn merged_with_sibling_open_pr_records_no_intent() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        let report = apply_discoveries(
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
        apply_discoveries(&pool, ws_a, &[attach(repos_a[0], pr(7, MergeStatus::Open))])
            .await
            .unwrap();
        let report = apply_discoveries(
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
        apply_discoveries(&pool, ws, &[attach(repos[0], pr(10, MergeStatus::Closed))])
            .await
            .unwrap();
        assert!(PullRequest::get_open(&pool).await.unwrap().is_empty());
        let items = [tracked(repos[0], pr(10, MergeStatus::Open))];
        let report = apply_discoveries(&pool, ws, &items).await.unwrap();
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
        let again = apply_discoveries(&pool, ws, &items).await.unwrap();
        assert_eq!(again.refreshed, 0);
    }

    #[tokio::test]
    async fn closed_then_reopened_and_merged_between_ticks_archives_once() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply_discoveries(&pool, ws, &[attach(repos[0], pr(11, MergeStatus::Closed))])
            .await
            .unwrap();
        let items = [tracked(repos[0], pr(11, MergeStatus::Merged))];
        let first = apply_discoveries(&pool, ws, &items).await.unwrap();
        assert_eq!(first.refreshed, 1);
        assert_eq!(first.merge_intents.len(), 1);
        assert!(matches!(status_of(&pool, 11).await, MergeStatus::Merged));
        let row = PullRequest::find_by_url(&pool, &pr(11, MergeStatus::Open).url)
            .await
            .unwrap()
            .unwrap();
        assert!(row.merged_at.is_some());
        let second = apply_discoveries(&pool, ws, &items).await.unwrap();
        assert_eq!(second.refreshed, 0);
        assert!(second.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 1);
    }

    #[tokio::test]
    async fn refresh_only_touches_closed_rows() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply_discoveries(&pool, ws, &[attach(repos[0], pr(12, MergeStatus::Open))])
            .await
            .unwrap();
        let report =
            apply_discoveries(&pool, ws, &[tracked(repos[0], pr(12, MergeStatus::Merged))])
                .await
                .unwrap();
        assert_eq!(report.refreshed, 0);
        assert!(matches!(status_of(&pool, 12).await, MergeStatus::Open));
    }

    #[tokio::test]
    async fn merged_refresh_respects_sibling_open_and_unknown() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        apply_discoveries(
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
        let report = apply_discoveries(
            &pool,
            ws,
            &[merged.clone(), tracked(repos[1], pr(14, MergeStatus::Open))],
        )
        .await
        .unwrap();
        assert_eq!(report.refreshed, 1);
        assert!(report.merge_intents.is_empty(), "sibling PR is still open");
        // An unknown sibling defers the merged refresh entirely.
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
        let report = apply_discoveries(
            &pool,
            ws2,
            &[
                tracked(repos2[0], pr(20, MergeStatus::Merged)),
                lookup_only(repos2[1], RepoLookup::Unknown),
            ],
        )
        .await
        .unwrap();
        assert_eq!(report.refreshed, 0);
        assert!(matches!(status_of(&pool, 20).await, MergeStatus::Closed));
    }

    #[tokio::test]
    async fn unsupported_sibling_does_not_block_merged_but_unknown_does() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        let merged = attach(repos[0], pr(15, MergeStatus::Merged));
        let blocked = apply_discoveries(
            &pool,
            ws,
            &[merged.clone(), lookup_only(repos[1], RepoLookup::Unknown)],
        )
        .await
        .unwrap();
        assert_eq!(blocked.inserted, 0);
        let report = apply_discoveries(
            &pool,
            ws,
            &[merged, lookup_only(repos[1], RepoLookup::Unsupported)],
        )
        .await
        .unwrap();
        assert_eq!(report.inserted, 1);
        assert_eq!(report.merge_intents.len(), 1);
    }

    #[tokio::test]
    async fn status_update_keeps_registration_marker_but_stays_pending() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        apply_discoveries(&pool, ws, &[attach(repos[0], pr(16, MergeStatus::Open))])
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
    async fn discovered_pr_keeps_its_own_base_branch() {
        let pool = pool().await;
        let (ws, repos) = workspace_with_repos(&pool, 1).await;
        let mut release = pr(30, MergeStatus::Open);
        release.base_branch = "release".into();
        apply_discoveries(&pool, ws, &[attach(repos[0], release)])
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
        let report = apply_discoveries(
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
        let later = apply_discoveries(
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
        apply_discoveries(&pool, ws, &[attach(repos[0], pr(9, MergeStatus::Open))])
            .await
            .unwrap();
        assert_eq!(PullRequest::get_pending_sync(&pool).await.unwrap().len(), 1);
        let url = "https://github.com/o/r/pull/9";
        // A state that changed after the request was built stays pending.
        let before = Utc::now() - chrono::Duration::seconds(5);
        PullRequest::mark_synced_by_url(&pool, url, before)
            .await
            .unwrap();
        assert_eq!(PullRequest::get_pending_sync(&pool).await.unwrap().len(), 1);
        PullRequest::mark_synced_by_url(&pool, url, Utc::now())
            .await
            .unwrap();
        assert!(
            PullRequest::get_pending_sync(&pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn open_pr_owned_elsewhere_blocks_the_merge_intent() {
        let pool = pool().await;
        let (other, other_repos) = workspace_with_repos(&pool, 1).await;
        let (ws, repos) = workspace_with_repos(&pool, 2).await;
        apply_discoveries(
            &pool,
            other,
            &[attach(other_repos[0], pr(20, MergeStatus::Open))],
        )
        .await
        .unwrap();
        let report = apply_discoveries(
            &pool,
            ws,
            &[
                attach(repos[0], pr(21, MergeStatus::Merged)),
                attach(repos[1], pr(20, MergeStatus::Open)),
            ],
        )
        .await
        .unwrap();
        assert!(report.blocked);
        assert!(report.merge_intents.is_empty());
        assert_eq!(intents(&pool, ws).await, 0);
    }
}
