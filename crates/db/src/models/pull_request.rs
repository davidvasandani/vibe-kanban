use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::{
    execution_process::ExecutionProcessStatus,
    merge::{Merge, MergeStatus, PrMerge, PullRequestInfo},
};

#[derive(Debug, Clone, FromRow)]
pub struct PullRequest {
    pub id: String,
    pub workspace_id: Option<Uuid>,
    pub repo_id: Option<Uuid>,
    pub pr_url: String,
    pub pr_number: i64,
    pub pr_status: MergeStatus,
    pub target_branch_name: String,
    pub merged_at: Option<DateTime<Utc>>,
    pub merge_commit_sha: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub synced_at: Option<DateTime<Utc>>,
}

/// A monitor candidate with workspace activity for open PRs.
/// The workspace fields are `None` for a PR whose workspace is gone.
#[derive(Debug, Clone, FromRow)]
pub struct MonitoredPullRequest {
    pub closed: bool,
    pub target_branch_name: String,
    pub id: String,
    pub workspace_id: Option<Uuid>,
    pub pr_url: String,
    pub pr_number: i64,
    pub workspace_archived: Option<bool>,
    pub workspace_updated_at: Option<DateTime<Utc>>,
    pub latest_status: Option<ExecutionProcessStatus>,
    pub latest_completed_at: Option<DateTime<Utc>>,
}

/// A row due for the remote, with whether the remote must record its state
/// without re-evaluating the linked issues:
/// * the workspace has a merge confirmed beside an unlinked open PR
///   (`open_sibling`, terminal): every row of the workspace, except a merge
///   decided later (merged after the held one, its own hold cleared), which
///   found nothing open and is evaluated;
/// * the row is a merge while one of the workspace's merges still waits on
///   discovery (`pending`): the remote learns the true state now, and the hold
///   clearing bumps the row version so it is sent again, evaluated.
///
/// A remote that predates `skip_issue_sync` ignores it and evaluates anyway
/// (the pre-hold behaviour); there is no capability handshake to detect that.
#[derive(Debug, Clone, FromRow)]
pub struct PendingPr {
    #[sqlx(flatten)]
    pub pr: PullRequest,
    pub skip_issue_sync: bool,
    pub base_only: bool,
}

impl std::ops::Deref for PendingPr {
    type Target = PullRequest;
    fn deref(&self) -> &PullRequest {
        &self.pr
    }
}

impl PullRequest {
    pub async fn create(
        pool: &SqlitePool,
        workspace_id: Option<Uuid>,
        repo_id: Option<Uuid>,
        pr_url: &str,
        pr_number: i64,
        target_branch_name: &str,
    ) -> Result<PullRequest, sqlx::Error> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now();
        // A local link does not change the outbound PR state. Preserve any
        // pending URL-based PATCH even if the workspace exists only locally.
        // Explicit registration uses reset_sync_for_workspace.
        sqlx::query(
            "INSERT INTO pull_requests (id, workspace_id, repo_id, pr_url, pr_number, pr_status, target_branch_name, created_at)
            VALUES (?, ?, ?, ?, ?, 'open', ?, ?)
            ON CONFLICT(pr_url) DO UPDATE SET
                workspace_id = COALESCE(pull_requests.workspace_id, excluded.workspace_id),
                repo_id = COALESCE(pull_requests.repo_id, excluded.repo_id)",
        )
        .bind(id)
        .bind(workspace_id)
        .bind(repo_id)
        .bind(pr_url)
        .bind(pr_number)
        .bind(target_branch_name)
        .bind(now)
        .execute(pool)
        .await?;

        let pr = Self::find_by_url(pool, pr_url)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        Ok(pr)
    }

    pub async fn create_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
        repo_id: Uuid,
        target_branch_name: &str,
        pr_number: i64,
        pr_url: &str,
    ) -> Result<PullRequest, sqlx::Error> {
        Self::create(
            pool,
            Some(workspace_id),
            Some(repo_id),
            pr_url,
            pr_number,
            target_branch_name,
        )
        .await
    }

    pub async fn get_open(pool: &SqlitePool) -> Result<Vec<PullRequest>, sqlx::Error> {
        sqlx::query_as!(
            PullRequest,
            r#"SELECT
                id,
                workspace_id AS "workspace_id: Uuid",
                repo_id AS "repo_id: Uuid",
                pr_url,
                pr_number,
                pr_status AS "pr_status: MergeStatus",
                target_branch_name,
                merged_at AS "merged_at: DateTime<Utc>",
                merge_commit_sha,
                created_at AS "created_at!: DateTime<Utc>",
                updated_at AS "updated_at!: DateTime<Utc>",
                synced_at AS "synced_at: DateTime<Utc>"
            FROM pull_requests
            WHERE pr_status = 'open'"#,
        )
        .fetch_all(pool)
        .await
    }

    /// Unmerged PRs with what the monitor needs to decide how often to check each:
    /// whether its workspace is archived, when it was last touched and the state
    /// of its latest coding-agent process. One query, no per-PR reads.
    pub async fn monitor_candidates(
        pool: &SqlitePool,
        include_closed: bool,
    ) -> Result<Vec<MonitoredPullRequest>, sqlx::Error> {
        // Runtime query: the process status is decoded by its own `Type`.
        sqlx::query_as::<_, MonitoredPullRequest>(
            r#"SELECT
                pr.id AS id,
                pr.pr_status = 'closed' AS closed,
                pr.target_branch_name,
                pr.workspace_id AS workspace_id,
                pr.pr_url AS pr_url,
                pr.pr_number AS pr_number,
                w.archived AS workspace_archived,
                w.updated_at AS workspace_updated_at,
                lp.status AS latest_status,
                lp.completed_at AS latest_completed_at
            FROM pull_requests pr
            LEFT JOIN workspaces w ON w.id = pr.workspace_id
            LEFT JOIN (
                SELECT workspace_id, status, completed_at FROM (
                    SELECT
                        s.workspace_id AS workspace_id,
                        ep.status AS status,
                        ep.completed_at AS completed_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY s.workspace_id
                            ORDER BY ep.created_at DESC
                        ) AS rn
                    FROM execution_processes ep
                    JOIN sessions s ON ep.session_id = s.id
                    WHERE ep.run_reason IN ('codingagent', 'setupscript', 'cleanupscript')
                      AND ep.dropped = FALSE
                      AND s.workspace_id IN (
                          SELECT workspace_id FROM pull_requests
                          WHERE pr_status = 'open' AND workspace_id IS NOT NULL
                      )
                )
                WHERE rn = 1
            ) lp ON lp.workspace_id = pr.workspace_id
            WHERE pr.pr_status = 'open' OR (? AND pr.pr_status = 'closed')"#,
        )
        .bind(include_closed)
        .fetch_all(pool)
        .await
    }

    pub async fn update_base(pool: &SqlitePool, url: &str, base: &str) -> Result<(), sqlx::Error> {
        // A base edit can combine with a pending status change. Suppress issue
        // evaluation only when this edit (or an earlier edit) is all we owe.
        sqlx::query(&format!(
            "UPDATE pull_requests SET target_branch_name = ?, updated_at = {version},
                 base_only_version = CASE WHEN synced_at >= updated_at OR base_only_version = updated_at
                                          THEN {version} END
             WHERE pr_url = ? AND target_branch_name <> ? AND pr_status <> 'merged'",
            version = Self::NEXT_VERSION,
        ))
        .bind(base)
        .bind(url)
        .bind(base)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn update_status(
        pool: &SqlitePool,
        pr_url: &str,
        status: &MergeStatus,
        merged_at: Option<DateTime<Utc>>,
        merge_commit_sha: Option<String>,
    ) -> Result<(), sqlx::Error> {
        let status_str = match status {
            MergeStatus::Open => "open",
            MergeStatus::Merged => "merged",
            MergeStatus::Closed => "closed",
            MergeStatus::Unknown => "unknown",
        };
        // `synced_at` is left alone: a row is pending while `synced_at < updated_at`,
        // and a NULL `synced_at` still means "never registered on the remote",
        // which the sync sweep needs to pick the workspace-scoped first upsert.
        // Discovery can merge a closed PR while a reopen lookup is in flight.
        // Never roll back that terminal status or orphan its archive hold.
        sqlx::query(&format!(
            "UPDATE pull_requests SET pr_status = ?, merged_at = ?, merge_commit_sha = ?, updated_at = {}
             WHERE pr_url = ? AND (pr_status <> 'merged' OR ? = 'merged')",
            Self::NEXT_VERSION,
        ))
        .bind(status_str)
        .bind(merged_at)
        .bind(merge_commit_sha)
        .bind(pr_url)
        .bind(status_str)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Record that a tracked PR merged, and its archive hold, in one statement.
    /// With another open PR in the workspace the merge can never trigger
    /// archival (no hold: the existing sync order covers a linked open PR).
    /// Otherwise it is held `pending` until a complete discovery decides.
    /// Dynamic SQL, so no offline query cache entry.
    pub async fn record_merge(
        pool: &SqlitePool,
        pr_url: &str,
        merged_at: DateTime<Utc>,
        merge_commit_sha: Option<String>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = crate::begin_immediate(pool).await?;
        let recorded = sqlx::query(&format!(
            "UPDATE pull_requests
             SET pr_status = 'merged', merged_at = ?, merge_commit_sha = ?, updated_at = {},
                 archive_hold = CASE
                     WHEN workspace_id IS NULL
                       OR EXISTS (SELECT 1 FROM pull_requests o
                                  WHERE o.workspace_id = pull_requests.workspace_id
                                    AND o.pr_status = 'open' AND o.id <> pull_requests.id)
                     THEN NULL ELSE 'pending' END
             WHERE pr_url = ? AND pr_status <> 'merged'",
            Self::NEXT_VERSION,
        ))
        .bind(merged_at)
        .bind(merge_commit_sha)
        .bind(pr_url)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // A new pending hold makes the workspace's other merges go out
        // unevaluated: a send of one read before it must not be acknowledged.
        if recorded == 1 {
            let held: Option<(Option<Uuid>, Option<String>)> = sqlx::query_as(
                "SELECT workspace_id, archive_hold FROM pull_requests WHERE pr_url = ?",
            )
            .bind(pr_url)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((Some(workspace_id), Some(_))) = held {
                Self::bump_version_for_workspace(&mut tx, workspace_id).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn find_by_url(
        pool: &SqlitePool,
        pr_url: &str,
    ) -> Result<Option<PullRequest>, sqlx::Error> {
        sqlx::query_as!(
            PullRequest,
            r#"SELECT
                id,
                workspace_id AS "workspace_id: Uuid",
                repo_id AS "repo_id: Uuid",
                pr_url,
                pr_number,
                pr_status AS "pr_status: MergeStatus",
                target_branch_name,
                merged_at AS "merged_at: DateTime<Utc>",
                merge_commit_sha,
                created_at AS "created_at!: DateTime<Utc>",
                updated_at AS "updated_at!: DateTime<Utc>",
                synced_at AS "synced_at: DateTime<Utc>"
            FROM pull_requests
            WHERE pr_url = $1"#,
            pr_url,
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn find_by_workspace_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Vec<PullRequest>, sqlx::Error> {
        sqlx::query_as!(
            PullRequest,
            r#"SELECT
                id,
                workspace_id AS "workspace_id: Uuid",
                repo_id AS "repo_id: Uuid",
                pr_url,
                pr_number,
                pr_status AS "pr_status: MergeStatus",
                target_branch_name,
                merged_at AS "merged_at: DateTime<Utc>",
                merge_commit_sha,
                created_at AS "created_at!: DateTime<Utc>",
                updated_at AS "updated_at!: DateTime<Utc>",
                synced_at AS "synced_at: DateTime<Utc>"
            FROM pull_requests
            WHERE workspace_id = $1
            ORDER BY created_at DESC"#,
            workspace_id,
        )
        .fetch_all(pool)
        .await
    }

    pub async fn find_by_workspace_and_repo_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
        repo_id: Uuid,
    ) -> Result<Vec<PullRequest>, sqlx::Error> {
        sqlx::query_as!(
            PullRequest,
            r#"SELECT
                id,
                workspace_id AS "workspace_id: Uuid",
                repo_id AS "repo_id: Uuid",
                pr_url,
                pr_number,
                pr_status AS "pr_status: MergeStatus",
                target_branch_name,
                merged_at AS "merged_at: DateTime<Utc>",
                merge_commit_sha,
                created_at AS "created_at!: DateTime<Utc>",
                updated_at AS "updated_at!: DateTime<Utc>",
                synced_at AS "synced_at: DateTime<Utc>"
            FROM pull_requests
            WHERE workspace_id = $1 AND repo_id = $2
            ORDER BY created_at DESC"#,
            workspace_id,
            repo_id,
        )
        .fetch_all(pool)
        .await
    }

    pub async fn count_open_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<i64, sqlx::Error> {
        let row = sqlx::query!(
            r#"SELECT COUNT(1) AS "count!: i64" FROM pull_requests WHERE workspace_id = ? AND pr_status = 'open'"#,
            workspace_id,
        )
        .fetch_one(pool)
        .await?;
        Ok(row.count)
    }

    pub async fn get_latest_for_workspaces(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<HashMap<Uuid, PullRequest>, sqlx::Error> {
        let rows = sqlx::query_as!(
            PullRequest,
            r#"SELECT
                t.id,
                t.workspace_id AS "workspace_id: Uuid",
                t.repo_id AS "repo_id: Uuid",
                t.pr_url,
                t.pr_number,
                t.pr_status AS "pr_status: MergeStatus",
                t.target_branch_name,
                t.merged_at AS "merged_at: DateTime<Utc>",
                t.merge_commit_sha,
                t.created_at AS "created_at!: DateTime<Utc>",
                t.updated_at AS "updated_at!: DateTime<Utc>",
                t.synced_at AS "synced_at: DateTime<Utc>"
            FROM pull_requests t
            INNER JOIN (
                SELECT workspace_id, MAX(created_at) as max_created_at
                FROM pull_requests
                WHERE workspace_id IS NOT NULL
                GROUP BY workspace_id
            ) latest ON t.workspace_id = latest.workspace_id AND t.created_at = latest.max_created_at
            INNER JOIN workspaces w ON t.workspace_id = w.id
            WHERE t.workspace_id IS NOT NULL AND w.archived = $1"#,
            archived,
        )
        .fetch_all(pool)
        .await?;

        Ok(rows
            .into_iter()
            .filter_map(|pr| pr.workspace_id.map(|ws_id| (ws_id, pr)))
            .collect())
    }

    pub async fn find_all_with_workspace(
        pool: &SqlitePool,
    ) -> Result<Vec<PullRequest>, sqlx::Error> {
        sqlx::query_as!(
            PullRequest,
            r#"SELECT
                id,
                workspace_id AS "workspace_id: Uuid",
                repo_id AS "repo_id: Uuid",
                pr_url,
                pr_number,
                pr_status AS "pr_status: MergeStatus",
                target_branch_name,
                merged_at AS "merged_at: DateTime<Utc>",
                merge_commit_sha,
                created_at AS "created_at!: DateTime<Utc>",
                updated_at AS "updated_at!: DateTime<Utc>",
                synced_at AS "synced_at: DateTime<Utc>"
            FROM pull_requests
            WHERE workspace_id IS NOT NULL
            ORDER BY created_at ASC"#,
        )
        .fetch_all(pool)
        .await
    }

    /// Rows to send to the remote. Eligibility and `skip_issue_sync` are read
    /// in the same statement, so a hold can never change between them (a later
    /// change bumps `updated_at`, so the acknowledgement of this read misses).
    /// Dynamic SQL, so no offline query cache entry.
    pub async fn get_pending_sync(pool: &SqlitePool) -> Result<Vec<PendingPr>, sqlx::Error> {
        sqlx::query_as::<_, PendingPr>(
            "SELECT p.*,
                 coalesce(p.base_only_version = p.updated_at, 0) AS base_only,
                 (EXISTS (SELECT 1 FROM pull_requests h
                      WHERE h.workspace_id = p.workspace_id AND h.archive_hold = 'open_sibling'
                        AND (p.pr_status <> 'merged' OR p.archive_hold IS NOT NULL
                             OR p.merged_at IS NULL OR h.merged_at IS NULL
                             OR p.merged_at <= h.merged_at))
                  OR (p.pr_status = 'merged'
                      AND EXISTS (SELECT 1 FROM pull_requests h
                          WHERE h.workspace_id = p.workspace_id AND h.pr_status = 'merged'
                            AND h.archive_hold = 'pending')))
                 AS skip_issue_sync
             FROM pull_requests p
             WHERE p.synced_at IS NULL OR p.synced_at < p.updated_at",
        )
        .fetch_all(pool)
        .await
    }

    /// New row version for status, base, or hold changes, `synced_at` untouched:
    /// whatever was read for sending earlier can no longer be acknowledged, and
    /// a synced row becomes pending again. `updated_at` always changes (by at
    /// least 2 ms).
    ///
    /// The version also clears `synced_at` by at least 2 ms: it is a
    /// microsecond timestamp compared as text with a millisecond one, so a
    /// bump within the millisecond of an acknowledgement would otherwise sort
    /// before it and be lost. It is written in the `T…Z` shape chrono binds,
    /// since `synced_at < updated_at` is a text comparison and a
    /// space-separated stamp always sorts before a `T` one.
    pub(super) const NEXT_VERSION: &str = "strftime('%Y-%m-%dT%H:%M:%fZ',
        max(julianday('now'), julianday(updated_at) + 0.000000023,
            coalesce(julianday(synced_at), 0) + 0.000000023))";

    /// Used when a decision changes what the remote should be told for the
    /// workspace's rows (an archive hold changed).
    pub async fn bump_version_for_workspace(
        conn: &mut SqliteConnection,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(&format!(
            "UPDATE pull_requests SET updated_at = {} WHERE workspace_id = ?",
            Self::NEXT_VERSION
        ))
        .bind(workspace_id)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Make every row of a workspace pending again as a first registration
    /// (workspace-scoped PUT), e.g. after the workspace is linked to an issue.
    /// `updated_at` always changes (by at least 2 ms), so an acknowledgement
    /// for a send of the earlier row version can never consume the reset.
    /// Dynamic SQL, so no offline query cache entry.
    pub async fn reset_sync_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(&format!(
            "UPDATE pull_requests SET synced_at = NULL, updated_at = {} WHERE workspace_id = ?",
            Self::NEXT_VERSION
        ))
        .bind(workspace_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn mark_synced(pool: &SqlitePool, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE pull_requests SET synced_at = max(updated_at, ?) WHERE id = ?")
            .bind(Utc::now())
            .bind(id)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// Acknowledge a registration made by URL. Only a row still at the
    /// `updated_at` the sender read is marked: any newer local state (an
    /// update, a reset or a hold change) was not part of what was sent and
    /// stays pending. The versions are compared at full precision (a coarser
    /// comparison would let the acknowledgement of a closed row consume a
    /// reopen written within the same millisecond), then marked
    /// compare-and-set on the exact stored text. A fast response can arrive
    /// before the clock reaches NEXT_VERSION. Cover at least that version,
    /// or the sweep will send the same update again.
    /// Dynamic SQL, so the offline query cache is unchanged.
    pub async fn mark_synced_by_url(
        pool: &SqlitePool,
        url: &str,
        observed_updated_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = crate::begin_immediate(pool).await?;
        let current: Option<(String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT CAST(updated_at AS TEXT), updated_at FROM pull_requests WHERE pr_url = ?",
        )
        .bind(url)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((raw, version)) = current
            && version == observed_updated_at
        {
            sqlx::query(
                "UPDATE pull_requests SET synced_at = max(updated_at, ?)
                 WHERE pr_url = ? AND CAST(updated_at AS TEXT) = ?",
            )
            .bind(Utc::now())
            .bind(url)
            .bind(raw)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub fn to_pr_merge(&self) -> PrMerge {
        PrMerge {
            id: Uuid::parse_str(&self.id).unwrap_or_else(|_| Uuid::nil()),
            workspace_id: self.workspace_id.unwrap_or_else(Uuid::nil),
            repo_id: self.repo_id.unwrap_or_else(Uuid::nil),
            created_at: self.created_at,
            target_branch_name: self.target_branch_name.clone(),
            pr_info: PullRequestInfo {
                number: self.pr_number,
                url: self.pr_url.clone(),
                status: self.pr_status.clone(),
                merged_at: self.merged_at,
                merge_commit_sha: self.merge_commit_sha.clone(),
            },
        }
    }

    pub async fn delete(pool: &SqlitePool, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query!("DELETE FROM pull_requests WHERE id = ?", id)
            .execute(pool)
            .await?;
        Ok(())
    }

    pub fn to_merge(&self) -> Merge {
        Merge::Pr(self.to_pr_merge())
    }
}

#[cfg(test)]
mod open_activity_tests {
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

    async fn workspace(pool: &SqlitePool, archived: bool) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO workspaces (id, branch, archived) VALUES (?, 'b', ?)")
            .bind(id)
            .bind(archived)
            .execute(pool)
            .await
            .unwrap();
        id
    }

    async fn open_pr(pool: &SqlitePool, workspace: Option<Uuid>, n: i64, status: &str) {
        sqlx::query(
            "INSERT INTO pull_requests (id, workspace_id, pr_url, pr_number, pr_status, target_branch_name)
             VALUES (?, ?, ?, ?, ?, 'main')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(workspace)
        .bind(format!("https://github.com/o/r/pull/{n}"))
        .bind(n)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_fast_ack_settles_a_bumped_version_without_hiding_the_next_pr_status() {
        let pool = pool().await;
        open_pr(&pool, None, 1, "open").await;
        let url = "https://github.com/o/r/pull/1";
        // Reproduce a hold release or retarget that advanced the logical
        // version past the clock without depending on request latency.
        sqlx::query("UPDATE pull_requests SET synced_at = '2099-01-01T00:00:00.000Z'")
            .execute(&pool)
            .await
            .unwrap();
        PullRequest::update_base(&pool, url, "release")
            .await
            .unwrap();
        let edit = PullRequest::get_pending_sync(&pool)
            .await
            .unwrap()
            .remove(0);
        assert!(edit.base_only);
        PullRequest::mark_synced_by_url(&pool, url, edit.updated_at)
            .await
            .unwrap();
        assert!(
            PullRequest::get_pending_sync(&pool)
                .await
                .unwrap()
                .is_empty()
        );

        PullRequest::update_status(&pool, url, &MergeStatus::Closed, None, None)
            .await
            .unwrap();
        let close = PullRequest::get_pending_sync(&pool)
            .await
            .unwrap()
            .remove(0);
        assert!(close.updated_at > edit.updated_at);
        assert!(!close.base_only);
        PullRequest::mark_synced_by_url(&pool, url, close.updated_at)
            .await
            .unwrap();
        PullRequest::record_merge(&pool, url, Utc::now(), None)
            .await
            .unwrap();
        let merge = PullRequest::get_pending_sync(&pool)
            .await
            .unwrap()
            .remove(0);
        assert!(merge.updated_at > close.updated_at);
    }

    async fn process(pool: &SqlitePool, workspace: Uuid, status: &str, created: &str) {
        let session = Uuid::new_v4();
        sqlx::query("INSERT INTO sessions (id, workspace_id) VALUES (?, ?)")
            .bind(session)
            .bind(workspace)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO execution_processes (id, session_id, run_reason, status, created_at, completed_at)
             VALUES (?, ?, 'codingagent', ?, ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(session)
        .bind(status)
        .bind(created)
        .bind((status != "running").then_some("2026-12-01 10:00:00"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn open_prs_come_with_their_workspace_activity() {
        let pool = pool().await;
        let running = workspace(&pool, false).await;
        process(&pool, running, "completed", "2026-12-01 09:00:00").await;
        process(&pool, running, "running", "2026-12-02 09:00:00").await;
        let finished = workspace(&pool, false).await;
        process(&pool, finished, "completed", "2026-12-01 09:00:00").await;
        let archived = workspace(&pool, true).await;
        let quiet = workspace(&pool, false).await;
        open_pr(&pool, Some(running), 1, "open").await;
        open_pr(&pool, Some(finished), 2, "open").await;
        open_pr(&pool, Some(archived), 3, "open").await;
        open_pr(&pool, Some(quiet), 4, "open").await;
        open_pr(&pool, None, 5, "open").await;
        open_pr(&pool, Some(quiet), 6, "merged").await;

        open_pr(&pool, None, 7, "closed").await;
        let all = PullRequest::monitor_candidates(&pool, true).await.unwrap();
        assert_eq!(all.len(), 6);
        let closed = all.iter().find(|r| r.closed).unwrap();
        assert_eq!(closed.pr_number, 7);
        PullRequest::update_base(&pool, &closed.pr_url, "next")
            .await
            .unwrap();
        assert_eq!(
            PullRequest::find_by_url(&pool, &closed.pr_url)
                .await
                .unwrap()
                .unwrap()
                .target_branch_name,
            "next"
        );
        let rows = PullRequest::monitor_candidates(&pool, false).await.unwrap();
        assert_eq!(rows.len(), 5, "only open PRs");
        let by_number = |n: i64| rows.iter().find(|r| r.pr_number == n).unwrap();

        // The latest process decides, not an earlier finished one.
        assert_eq!(
            by_number(1).latest_status,
            Some(ExecutionProcessStatus::Running)
        );
        assert_eq!(
            by_number(2).latest_status,
            Some(ExecutionProcessStatus::Completed)
        );
        assert!(by_number(2).latest_completed_at.is_some());
        assert_eq!(by_number(3).workspace_archived, Some(true));
        assert_eq!(by_number(4).workspace_archived, Some(false));
        assert!(by_number(4).latest_status.is_none());
        assert!(by_number(4).workspace_updated_at.is_some());
        // A PR whose workspace is gone.
        assert!(by_number(5).workspace_archived.is_none());
        assert!(by_number(5).workspace_updated_at.is_none());
    }
}
