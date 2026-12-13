//! Release-gated Done: which repositories are gated on release, and which
//! merged pull requests a live release has been verified to contain.
//!
//! Runtime-checked queries (no `query!` macros) so the offline sqlx cache is
//! unaffected.

use std::collections::HashSet;

use api_types::PullRequest;
use sqlx::{Executor, Postgres, Row};
use thiserror::Error;
use uuid::Uuid;

use crate::release_tracking::identity::github_repo_from_url;

#[derive(Debug, Error)]
pub enum ReleaseError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// A merged PR in a tracked repository that no live release has been
/// verified to contain yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPullRequest {
    pub id: Uuid,
    pub url: String,
    pub number: i32,
    pub merge_commit_sha: Option<String>,
}

pub struct ReleaseRepository;

impl ReleaseRepository {
    /// Make `repository` the only gated repository, at `release_sha`, not yet
    /// live. A deployment releases one repository; a stale row for another
    /// would hold its issues with nothing left to release them.
    pub async fn replace_tracked(
        conn: &mut sqlx::PgConnection,
        repository: &str,
        release_sha: &str,
    ) -> Result<(), ReleaseError> {
        sqlx::query("DELETE FROM release_tracked_repositories WHERE repository <> $1")
            .bind(repository)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            r#"INSERT INTO release_tracked_repositories (repository, release_sha, live_at, updated_at)
               VALUES ($1, $2, NULL, NOW())
               ON CONFLICT (repository) DO UPDATE
               SET release_sha = EXCLUDED.release_sha, live_at = NULL, updated_at = NOW()"#,
        )
        .bind(repository)
        .bind(release_sha)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Record that the release has settled. Scoped to the sha so a newer
    /// release that already replaced the row is not marked by an old process.
    pub async fn mark_live<'e, E>(
        executor: E,
        repository: &str,
        release_sha: &str,
    ) -> Result<bool, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let result = sqlx::query(
            r#"UPDATE release_tracked_repositories SET live_at = NOW(), updated_at = NOW()
               WHERE repository = $1 AND release_sha = $2"#,
        )
        .bind(repository)
        .bind(release_sha)
        .execute(executor)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Turn gating off entirely (no release identity in this deployment).
    pub async fn clear_tracked<'e, E>(executor: E) -> Result<u64, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let result = sqlx::query("DELETE FROM release_tracked_repositories")
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }

    pub async fn tracked_repositories<'e, E>(executor: E) -> Result<HashSet<String>, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let rows = sqlx::query("SELECT repository FROM release_tracked_repositories")
            .fetch_all(executor)
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| row.get::<String, _>("repository"))
            .collect())
    }

    /// Merged PRs of `repository` (lowercase owner/repo) with no release row.
    /// The repository match uses the same URL parser as the merge gate, so a
    /// PR the gate holds is always one this list can release.
    pub async fn list_unreleased_merged<'e, E>(
        executor: E,
        repository: &str,
    ) -> Result<Vec<PendingPullRequest>, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let rows = sqlx::query(
            r#"SELECT p.id, p.url, p.number, p.merge_commit_sha
               FROM pull_requests p
               LEFT JOIN pull_request_releases r ON r.pull_request_id = p.id
               WHERE p.status = 'merged'
                 AND (r.pull_request_id IS NULL OR NOT (r.merge_commit_sha IS NULL OR NOT COALESCE(btrim(p.merge_commit_sha) ~* '^[0-9a-f]{40}$', FALSE) OR lower(btrim(p.merge_commit_sha)) = lower(r.merge_commit_sha)))
                 AND p.url ILIKE '%github.com%'
               ORDER BY p.merged_at DESC NULLS LAST, p.id"#,
        )
        .fetch_all(executor)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| PendingPullRequest {
                id: row.get("id"),
                url: row.get("url"),
                number: row.get("number"),
                merge_commit_sha: row.get("merge_commit_sha"),
            })
            .filter(|pr| github_repo_from_url(&pr.url).as_deref() == Some(repository))
            .collect())
    }

    /// Record that a live release contains the PR. Returns false if it was
    /// already recorded.
    /// `verified_merge_sha` is the merge commit GitHub confirmed is in the
    /// release. The row is written only if the PR is still merged and its
    /// stored merge sha (if any) is still that commit, so a sha corrected
    /// while the check was in flight is re-verified instead of trusted.
    pub async fn mark_released<'e, E>(
        executor: E,
        pull_request_id: Uuid,
        release_sha: &str,
        verified_merge_sha: Option<&str>,
    ) -> Result<bool, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let result = sqlx::query(
            r#"INSERT INTO pull_request_releases
                   (pull_request_id, release_sha, merge_commit_sha, released_at)
               SELECT p.id, $2, lower($3), NOW()
               FROM pull_requests p
               WHERE p.id = $1
                 AND p.status = 'merged'
                 AND ($3::text IS NULL
                      -- a stored value that is not a full sha is no
                      -- evidence of which commit merged; the verified one is
                      OR NOT COALESCE(btrim(p.merge_commit_sha) ~* '^[0-9a-f]{40}$', FALSE)
                      OR lower(btrim(p.merge_commit_sha)) = lower($3))
               ON CONFLICT (pull_request_id) DO UPDATE
               SET release_sha = EXCLUDED.release_sha,
                   merge_commit_sha = EXCLUDED.merge_commit_sha,
                   released_at = EXCLUDED.released_at
               -- only replace evidence for a different (corrected) commit
               WHERE pull_request_releases.merge_commit_sha IS DISTINCT FROM EXCLUDED.merge_commit_sha
                 AND pull_request_releases.merge_commit_sha IS NOT NULL"#,
        )
        .bind(pull_request_id)
        .bind(release_sha)
        .bind(verified_merge_sha)
        .execute(executor)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn issue_ids_for_pull_request<'e, E>(
        executor: E,
        pull_request_id: Uuid,
    ) -> Result<Vec<Uuid>, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let rows = sqlx::query(
            "SELECT issue_id FROM pull_request_issues WHERE pull_request_id = $1 ORDER BY issue_id",
        )
        .bind(pull_request_id)
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|row| row.get("issue_id")).collect())
    }

    /// Evaluate the release gate for an issue's PRs. Callers have already
    /// checked that every PR is merged.
    pub async fn gate(
        conn: &mut sqlx::PgConnection,
        prs: &[PullRequest],
    ) -> Result<ReleaseGate, ReleaseError> {
        let tracked = Self::tracked_repositories(&mut *conn).await?;
        let gated: Vec<Uuid> = gated_pull_request_ids(&tracked, prs);
        if gated.is_empty() {
            return Ok(ReleaseGate {
                gated: false,
                all_released: true,
            });
        }
        let released: HashSet<Uuid> = sqlx::query(
            r#"SELECT r.pull_request_id
               FROM pull_request_releases r
               JOIN pull_requests p ON p.id = r.pull_request_id
               WHERE r.pull_request_id = ANY($1)
                 AND (r.merge_commit_sha IS NULL OR NOT COALESCE(btrim(p.merge_commit_sha) ~* '^[0-9a-f]{40}$', FALSE) OR lower(btrim(p.merge_commit_sha)) = lower(r.merge_commit_sha))"#,
        )
        .bind(&gated)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|row| row.get("pull_request_id"))
        .collect();
        Ok(ReleaseGate {
            gated: true,
            all_released: gated.iter().all(|id| released.contains(id)),
        })
    }

    pub async fn hold_issue<'e, E>(executor: E, issue_id: Uuid) -> Result<(), ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        sqlx::query(
            "INSERT INTO issue_release_holds (issue_id) VALUES ($1) ON CONFLICT (issue_id) DO NOTHING",
        )
        .bind(issue_id)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// Clear an issue's hold. Takes the issue lock first, in its own
    /// statement, so the delete runs with a snapshot taken after the lock and
    /// sees any hold committed meanwhile; and so clearing cannot interleave
    /// with the release sweep, which holds the same lock.
    pub async fn clear_issue_hold(
        conn: &mut sqlx::PgConnection,
        issue_id: Uuid,
    ) -> Result<(), ReleaseError> {
        sqlx::query("SELECT id FROM issues WHERE id = $1 FOR NO KEY UPDATE")
            .bind(issue_id)
            .fetch_optional(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM issue_release_holds WHERE issue_id = $1")
            .bind(issue_id)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    /// Drop the holds of every issue linked to any of these PRs (used when
    /// the PR monitor withholds issue sync). All affected issues are locked
    /// in one id-ordered statement, matching the merge path's order, then
    /// the holds are deleted in a separate statement (see `clear_issue_hold`).
    pub async fn clear_holds_for_pull_requests(
        conn: &mut sqlx::PgConnection,
        pull_request_ids: &[Uuid],
    ) -> Result<(), ReleaseError> {
        sqlx::query(
            r#"SELECT i.id FROM issues i
               WHERE i.id IN (SELECT issue_id FROM pull_request_issues
                              WHERE pull_request_id = ANY($1))
               ORDER BY i.id
               FOR NO KEY UPDATE"#,
        )
        .bind(pull_request_ids)
        .fetch_all(&mut *conn)
        .await?;
        sqlx::query(
            r#"DELETE FROM issue_release_holds
               WHERE issue_id IN (SELECT issue_id FROM pull_request_issues
                                  WHERE pull_request_id = ANY($1))"#,
        )
        .bind(pull_request_ids)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    pub async fn is_held<'e, E>(executor: E, issue_id: Uuid) -> Result<bool, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        Ok(
            sqlx::query("SELECT 1 FROM issue_release_holds WHERE issue_id = $1")
                .bind(issue_id)
                .fetch_optional(executor)
                .await?
                .is_some(),
        )
    }

    pub async fn held_issue_ids<'e, E>(executor: E) -> Result<Vec<Uuid>, ReleaseError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let rows = sqlx::query("SELECT issue_id FROM issue_release_holds ORDER BY held_at")
            .fetch_all(executor)
            .await?;
        Ok(rows.into_iter().map(|row| row.get("issue_id")).collect())
    }
}

/// Outcome of the release gate for one issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseGate {
    /// Some PR is in a release-tracked repository.
    pub gated: bool,
    /// Every such PR is contained in a live release.
    pub all_released: bool,
}

/// PRs whose GitHub repository is release-tracked.
fn gated_pull_request_ids(tracked: &HashSet<String>, prs: &[PullRequest]) -> Vec<Uuid> {
    if tracked.is_empty() {
        return Vec::new();
    }
    prs.iter()
        .filter(|pr| github_repo_from_url(&pr.url).is_some_and(|repo| tracked.contains(&repo)))
        .map(|pr| pr.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use api_types::PullRequestStatus;
    use sqlx::PgPool;

    use super::*;
    use crate::{db::issues::IssueRepository, release_tracking::apply_release};

    const RELEASE: &str = "1111111111111111111111111111111111111111";

    struct Fixture {
        project: Uuid,
        issue: Uuid,
        in_review: Uuid,
        done: Uuid,
        cancelled: Uuid,
        workspace: Uuid,
    }

    /// Apply the real migrations to this test's database. `#[sqlx::test]`'s
    /// migrator cannot be used: the Electric migration creates a cluster-wide
    /// role and grants on the `remote` database, which collide across the
    /// per-test databases (and race when tests run concurrently). Both are
    /// cluster-level and irrelevant here, so the role is created tolerantly
    /// and the database grant is skipped.
    async fn apply_schema(pool: &PgPool) {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
            .collect();
        files.sort();
        for file in files {
            let sql = std::fs::read_to_string(&file)
                .unwrap()
                .replace(
                    "CREATE ROLE electric_sync WITH LOGIN REPLICATION;",
                    "DO $$ BEGIN CREATE ROLE electric_sync WITH LOGIN REPLICATION; \
                     EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;",
                )
                .replace("GRANT CONNECT ON DATABASE remote TO electric_sync;", "");
            sqlx::raw_sql(&sql)
                .execute(pool)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        }
    }

    async fn fixture(pool: &PgPool) -> Fixture {
        apply_schema(pool).await;
        let org: Uuid = sqlx::query_scalar(
            "INSERT INTO organizations (name, slug) VALUES ('o', $1) RETURNING id",
        )
        .bind(Uuid::new_v4().to_string())
        .fetch_one(pool)
        .await
        .unwrap();
        let project: Uuid = sqlx::query_scalar(
            "INSERT INTO projects (organization_id, name) VALUES ($1, 'p') RETURNING id",
        )
        .bind(org)
        .fetch_one(pool)
        .await
        .unwrap();
        let mut ids = Vec::new();
        for (name, order) in [("In review", 3), ("Done", 4), ("Cancelled", 5)] {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO project_statuses (project_id, name, color, sort_order)
                 VALUES ($1, $2, '0 0% 0%', $3) RETURNING id",
            )
            .bind(project)
            .bind(name)
            .bind(order)
            .fetch_one(pool)
            .await
            .unwrap();
            ids.push(id);
        }
        let issue: Uuid = sqlx::query_scalar(
            "INSERT INTO issues (project_id, issue_number, simple_id, status_id, title)
             VALUES ($1, 1, 'T-1', $2, 't') RETURNING id",
        )
        .bind(project)
        .bind(ids[0])
        .fetch_one(pool)
        .await
        .unwrap();
        let user: Uuid = sqlx::query_scalar("INSERT INTO users (email) VALUES ($1) RETURNING id")
            .bind(format!("{}@example.com", Uuid::new_v4()))
            .fetch_one(pool)
            .await
            .unwrap();
        let workspace: Uuid = sqlx::query_scalar(
            "INSERT INTO workspaces (project_id, owner_user_id, issue_id, archived)
             VALUES ($1, $2, $3, FALSE) RETURNING id",
        )
        .bind(project)
        .bind(user)
        .bind(issue)
        .fetch_one(pool)
        .await
        .unwrap();
        Fixture {
            project,
            issue,
            in_review: ids[0],
            done: ids[1],
            cancelled: ids[2],
            workspace,
        }
    }

    async fn merged_pr(pool: &PgPool, f: &Fixture, url: &str) -> Uuid {
        let pr: Uuid = sqlx::query_scalar(
            "INSERT INTO pull_requests
                 (url, number, status, merged_at, merge_commit_sha, target_branch_name,
                  issue_id, project_id)
             VALUES ($1, 1, 'merged', NOW(), $2, 'main', $3, $4) RETURNING id",
        )
        .bind(url)
        .bind("2222222222222222222222222222222222222222")
        .bind(f.issue)
        .bind(f.project)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO pull_request_issues (pull_request_id, issue_id) VALUES ($1, $2)")
            .bind(pr)
            .bind(f.issue)
            .execute(pool)
            .await
            .unwrap();
        pr
    }

    async fn track(pool: &PgPool, repo: &str) {
        let mut conn = pool.acquire().await.unwrap();
        ReleaseRepository::replace_tracked(&mut conn, repo, RELEASE)
            .await
            .unwrap();
    }

    async fn merge_sync(pool: &PgPool, issue: Uuid) {
        let mut conn = pool.acquire().await.unwrap();
        IssueRepository::sync_status_from_pull_request(&mut conn, issue, PullRequestStatus::Merged)
            .await
            .unwrap();
    }

    async fn status(pool: &PgPool, issue: Uuid) -> Uuid {
        sqlx::query_scalar("SELECT status_id FROM issues WHERE id = $1")
            .bind(issue)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn archived(pool: &PgPool, workspace: Uuid) -> bool {
        sqlx::query_scalar("SELECT archived FROM workspaces WHERE id = $1")
            .bind(workspace)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = false)]
    async fn tracked_merge_waits_for_release_then_completes(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        let pr = merged_pr(&pool, &f, "https://github.com/Owner/Repo/pull/1").await;

        merge_sync(&pool, f.issue).await;
        assert_eq!(
            status(&pool, f.issue).await,
            f.in_review,
            "merge alone is not Done"
        );
        assert!(!archived(&pool, f.workspace).await);

        let pending = ReleaseRepository::list_unreleased_merged(&pool, "owner/repo")
            .await
            .unwrap();
        assert_eq!(pending.iter().map(|p| p.id).collect::<Vec<_>>(), vec![pr]);

        let issues = apply_release(&pool, pr, RELEASE, None).await.unwrap();
        assert_eq!(issues, vec![f.issue]);
        assert_eq!(status(&pool, f.issue).await, f.done);
        assert!(
            archived(&pool, f.workspace).await,
            "Done archives workspaces"
        );

        // Idempotent: a second apply is a no-op.
        assert!(
            apply_release(&pool, pr, RELEASE, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            ReleaseRepository::list_unreleased_merged(&pool, "owner/repo")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[sqlx::test(migrations = false)]
    async fn untracked_repository_completes_on_merge(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        merged_pr(&pool, &f, "https://github.com/owner/homelab/pull/9").await;
        merge_sync(&pool, f.issue).await;
        assert_eq!(status(&pool, f.issue).await, f.done);
    }

    #[sqlx::test(migrations = false)]
    async fn no_tracking_completes_on_merge(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        assert_eq!(ReleaseRepository::clear_tracked(&pool).await.unwrap(), 1);
        merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        merge_sync(&pool, f.issue).await;
        assert_eq!(status(&pool, f.issue).await, f.done);
    }

    #[sqlx::test(migrations = false)]
    async fn mixed_issue_waits_for_tracked_pr(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        merged_pr(&pool, &f, "https://github.com/owner/homelab/pull/9").await;
        let tracked = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/2").await;
        merge_sync(&pool, f.issue).await;
        assert_eq!(status(&pool, f.issue).await, f.in_review);
        apply_release(&pool, tracked, RELEASE, None).await.unwrap();
        assert_eq!(status(&pool, f.issue).await, f.done);
    }

    #[sqlx::test(migrations = false)]
    async fn release_does_not_override_cancelled(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        let pr = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        merge_sync(&pool, f.issue).await;
        sqlx::query("UPDATE issues SET status_id = $1 WHERE id = $2")
            .bind(f.cancelled)
            .bind(f.issue)
            .execute(&pool)
            .await
            .unwrap();
        apply_release(&pool, pr, RELEASE, None).await.unwrap();
        assert_eq!(status(&pool, f.issue).await, f.cancelled);
        assert!(!archived(&pool, f.workspace).await);
    }

    #[sqlx::test(migrations = false)]
    async fn pending_list_matches_repository_exactly(pool: PgPool) {
        let f = fixture(&pool).await;
        let ours = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        merged_pr(&pool, &f, "https://github.com/owner/repo-other/pull/1").await;
        merged_pr(&pool, &f, "https://gitlab.com/owner/repo/pull/1").await;
        let with_port = merged_pr(&pool, &f, "https://GitHub.com:443/Owner/Repo/pull/3").await;
        let pending = ReleaseRepository::list_unreleased_merged(&pool, "owner/repo")
            .await
            .unwrap();
        let mut ids: Vec<_> = pending.iter().map(|p| p.id).collect();
        ids.sort();
        let mut expected = vec![ours, with_port];
        expected.sort();
        assert_eq!(ids, expected);
    }

    #[sqlx::test(migrations = false)]
    async fn tracking_is_replaced_and_live_is_sha_scoped(pool: PgPool) {
        apply_schema(&pool).await;
        track(&pool, "owner/old").await;
        track(&pool, "owner/repo").await;
        let tracked = ReleaseRepository::tracked_repositories(&pool)
            .await
            .unwrap();
        assert_eq!(tracked, HashSet::from(["owner/repo".to_string()]));
        assert!(
            !ReleaseRepository::mark_live(&pool, "owner/repo", "f".repeat(40).as_str())
                .await
                .unwrap()
        );
        assert!(
            ReleaseRepository::mark_live(&pool, "owner/repo", RELEASE)
                .await
                .unwrap()
        );
    }

    #[sqlx::test(migrations = false)]
    async fn migration_backfills_merged_pull_requests(pool: PgPool) {
        let f = fixture(&pool).await;
        let merged = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        sqlx::query(
            "INSERT INTO pull_requests (url, number, status, target_branch_name, issue_id, project_id)
             VALUES ('https://github.com/owner/repo/pull/2', 2, 'open', 'main', $1, $2)",
        )
        .bind(f.issue)
        .bind(f.project)
        .execute(&pool)
        .await
        .unwrap();
        let migration = include_str!("../../migrations/20261213000000_release_gated_done.sql");
        let backfill = &migration[migration.find("INSERT INTO pull_request_releases").unwrap()..];
        sqlx::raw_sql(backfill).execute(&pool).await.unwrap();
        let released: Vec<Uuid> =
            sqlx::query_scalar("SELECT pull_request_id FROM pull_request_releases")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(released, vec![merged]);
    }

    #[sqlx::test(migrations = false)]
    async fn withheld_merge_sync_is_not_completed_by_release(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        // The PR monitor recorded the merge with skip_issue_sync: no merge
        // sync ran, so there is no hold.
        let pr = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        apply_release(&pool, pr, RELEASE, None).await.unwrap();
        assert_eq!(status(&pool, f.issue).await, f.in_review);

        // A hold that the monitor later withdraws (skip_issue_sync on a new,
        // still-unreleased PR) is cleared, so that release does not complete
        // the issue either.
        let pr2 = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/2").await;
        merge_sync(&pool, f.issue).await;
        assert!(ReleaseRepository::is_held(&pool, f.issue).await.unwrap());
        let mut conn = pool.acquire().await.unwrap();
        ReleaseRepository::clear_holds_for_pull_requests(&mut conn, &[pr2])
            .await
            .unwrap();
        drop(conn);
        apply_release(&pool, pr2, RELEASE, None).await.unwrap();
        assert_eq!(status(&pool, f.issue).await, f.in_review);
    }

    #[sqlx::test(migrations = false)]
    async fn held_issue_sweep_completes_after_late_link(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        let pr = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        // Release recorded first (worker missed the issue), then the merge
        // sync holds it.
        ReleaseRepository::mark_released(&pool, pr, RELEASE, None)
            .await
            .unwrap();
        ReleaseRepository::hold_issue(&pool, f.issue).await.unwrap();
        assert_eq!(
            ReleaseRepository::held_issue_ids(&pool).await.unwrap(),
            vec![f.issue]
        );
        let mut conn = pool.acquire().await.unwrap();
        IssueRepository::sync_status_after_release(&mut conn, f.issue)
            .await
            .unwrap();
        assert_eq!(status(&pool, f.issue).await, f.done);
        assert!(
            ReleaseRepository::held_issue_ids(&pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[sqlx::test(migrations = false)]
    async fn later_merge_does_not_override_cancelled_gated_issue(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        let tracked = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        ReleaseRepository::mark_released(&pool, tracked, RELEASE, None)
            .await
            .unwrap();
        sqlx::query("UPDATE issues SET status_id = $1 WHERE id = $2")
            .bind(f.cancelled)
            .bind(f.issue)
            .execute(&pool)
            .await
            .unwrap();
        // The last (untracked) PR merges after the cancel.
        merged_pr(&pool, &f, "https://github.com/owner/homelab/pull/9").await;
        merge_sync(&pool, f.issue).await;
        assert_eq!(status(&pool, f.issue).await, f.cancelled);
    }

    #[sqlx::test(migrations = false)]
    async fn unlinked_held_issue_is_not_completed(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        merge_sync(&pool, f.issue).await;
        assert!(ReleaseRepository::is_held(&pool, f.issue).await.unwrap());
        sqlx::query("DELETE FROM pull_request_issues WHERE issue_id = $1")
            .bind(f.issue)
            .execute(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        IssueRepository::sync_status_after_release(&mut conn, f.issue)
            .await
            .unwrap();
        assert_eq!(status(&pool, f.issue).await, f.in_review);
        assert!(!ReleaseRepository::is_held(&pool, f.issue).await.unwrap());
    }

    #[sqlx::test(migrations = false)]
    async fn cancelled_held_issue_stays_cancelled_after_tracked_pr_unlinked(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        let tracked = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        merged_pr(&pool, &f, "https://github.com/owner/homelab/pull/9").await;
        merge_sync(&pool, f.issue).await;
        assert!(ReleaseRepository::is_held(&pool, f.issue).await.unwrap());
        sqlx::query("UPDATE issues SET status_id = $1 WHERE id = $2")
            .bind(f.cancelled)
            .bind(f.issue)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM pull_request_issues WHERE pull_request_id = $1")
            .bind(tracked)
            .execute(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        IssueRepository::sync_status_after_release(&mut conn, f.issue)
            .await
            .unwrap();
        assert_eq!(status(&pool, f.issue).await, f.cancelled);
        assert!(!archived(&pool, f.workspace).await);
    }

    #[sqlx::test(migrations = false)]
    async fn release_is_not_recorded_for_a_corrected_merge_sha(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        // merged_pr stores merge sha 2222…; GitHub verified a different one.
        let pr = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        let stale = "3333333333333333333333333333333333333333";
        assert!(
            !ReleaseRepository::mark_released(&pool, pr, RELEASE, Some(stale))
                .await
                .unwrap()
        );
        assert!(
            ReleaseRepository::mark_released(
                &pool,
                pr,
                RELEASE,
                Some("2222222222222222222222222222222222222222")
            )
            .await
            .unwrap()
        );
    }

    #[sqlx::test(migrations = false)]
    async fn corrected_merge_sha_invalidates_release_evidence(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        let pr = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        let verified = "2222222222222222222222222222222222222222";
        assert!(
            ReleaseRepository::mark_released(&pool, pr, RELEASE, Some(verified))
                .await
                .unwrap()
        );
        assert!(
            ReleaseRepository::list_unreleased_merged(&pool, "owner/repo")
                .await
                .unwrap()
                .is_empty()
        );
        // The PR's merge commit is corrected: the old evidence no longer
        // counts and the PR is pending again.
        sqlx::query("UPDATE pull_requests SET merge_commit_sha = $1 WHERE id = $2")
            .bind("4444444444444444444444444444444444444444")
            .bind(pr)
            .execute(&pool)
            .await
            .unwrap();
        let pending = ReleaseRepository::list_unreleased_merged(&pool, "owner/repo")
            .await
            .unwrap();
        assert_eq!(pending.iter().map(|p| p.id).collect::<Vec<_>>(), vec![pr]);
        merge_sync(&pool, f.issue).await;
        assert_eq!(status(&pool, f.issue).await, f.in_review);
        // Verifying the corrected commit replaces the evidence.
        assert!(
            ReleaseRepository::mark_released(
                &pool,
                pr,
                RELEASE,
                Some("4444444444444444444444444444444444444444")
            )
            .await
            .unwrap()
        );
        merge_sync(&pool, f.issue).await;
        assert_eq!(status(&pool, f.issue).await, f.done);
    }

    #[sqlx::test(migrations = false)]
    async fn merge_after_unlinking_tracked_pr_keeps_cancelled(pool: PgPool) {
        let f = fixture(&pool).await;
        track(&pool, "owner/repo").await;
        let tracked = merged_pr(&pool, &f, "https://github.com/owner/repo/pull/1").await;
        merged_pr(&pool, &f, "https://github.com/owner/homelab/pull/9").await;
        merge_sync(&pool, f.issue).await;
        sqlx::query("UPDATE issues SET status_id = $1 WHERE id = $2")
            .bind(f.cancelled)
            .bind(f.issue)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM pull_request_issues WHERE pull_request_id = $1")
            .bind(tracked)
            .execute(&pool)
            .await
            .unwrap();
        // An update to the remaining (untracked) PR re-runs the merge rule.
        merge_sync(&pool, f.issue).await;
        assert_eq!(status(&pool, f.issue).await, f.cancelled);
    }
}
