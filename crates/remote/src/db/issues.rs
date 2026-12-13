use api_types::{
    DeleteResponse, Issue, IssuePriority, IssueSortField, ListIssuesResponse, MutationResponse,
    PullRequestStatus, ResolveLowDiskIssueRequest, ResolveLowDiskIssueResponse,
    SearchIssuesRequest, SortDirection,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Executor, PgConnection, PgPool, Postgres};
use thiserror::Error;
use uuid::Uuid;

use super::{
    get_txid, issue_assignees::IssueAssigneeRepository, project_statuses::ProjectStatusRepository,
    pull_requests::PullRequestRepository, releases::ReleaseRepository,
    workspaces::WorkspaceRepository,
};

#[derive(Debug, Error)]
pub enum IssueError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("pull request error: {0}")]
    PullRequest(#[from] super::pull_requests::PullRequestError),
    #[error("project status error: {0}")]
    ProjectStatus(#[from] super::project_statuses::ProjectStatusError),
    #[error("workspace error: {0}")]
    Workspace(#[from] super::workspaces::WorkspaceError),
    #[error("issue assignee error: {0}")]
    IssueAssignee(#[from] super::issue_assignees::IssueAssigneeError),
    #[error("release error: {0}")]
    Release(#[from] super::releases::ReleaseError),
}

pub struct IssueRepository;

fn low_disk_issue_body(request: &ResolveLowDiskIssueRequest) -> String {
    let mut body = format!(
        "## Low-disk observation\n\n- Node: `{}` (`{}`)\n- Observed: `{}`\n\n| Filesystem | Type | Mountpoint | Size (bytes) | Used (bytes) | Avail (bytes) | Use% |\n| --- | --- | --- | ---: | ---: | ---: | ---: |\n",
        request.hostname,
        request.node_id,
        request.observed_at.to_rfc3339()
    );
    for filesystem in &request.filesystems {
        let use_percent = if filesystem.total_bytes == 0 {
            0.0
        } else {
            filesystem.used_bytes as f64 / filesystem.total_bytes as f64 * 100.0
        };
        let safe = |value: &str| value.replace('|', "\\|").replace('`', "\\`");
        body.push_str(&format!(
            "| `{}` | `{}` | `{}` | {} | {} | {} | {:.1}% |\n",
            safe(&filesystem.device),
            safe(&filesystem.fs_type),
            safe(&filesystem.mount_point),
            filesystem.total_bytes,
            filesystem.used_bytes,
            filesystem.available_bytes,
            use_percent
        ));
    }
    body.push_str(
        "\n## Permanent remediation\n\n- [ ] Identify the root consumers (build caches, Nix store generations, old worktrees/workspaces, logs, or another source).\n- [ ] Define safe retention and scheduled garbage collection with monitoring.\n- [ ] Decide whether the volume must be resized to preserve operating headroom.\n- [ ] Verify the fix under normal build/task load; do not close this after one manual cleanup alone.\n",
    );
    body
}

#[cfg(test)]
mod low_disk_tests {
    use api_types::{LowDiskFilesystemObservation, ResolveLowDiskIssueRequest};
    use chrono::Utc;
    use uuid::Uuid;

    use super::low_disk_issue_body;

    #[test]
    fn issue_body_preserves_disk_facts_and_permanent_remediation() {
        let request = ResolveLowDiskIssueRequest {
            project_id: Uuid::nil(),
            node_id: Uuid::from_u128(1),
            hostname: "think4".to_string(),
            observed_at: Utc::now(),
            filesystems: vec![LowDiskFilesystemObservation {
                device: "/dev/mapper/pool-root".to_string(),
                fs_type: "ext4".to_string(),
                mount_point: "/".to_string(),
                total_bytes: 1000,
                used_bytes: 990,
                available_bytes: 10,
            }],
        };
        let body = low_disk_issue_body(&request);
        assert!(body.contains("/dev/mapper/pool-root"));
        assert!(body.contains("| 1000 | 990 | 10 | 99.0% |"));
        assert!(body.contains("Nix store generations"));
        assert!(body.contains("scheduled garbage collection"));
        assert!(body.contains("volume must be resized"));
        assert!(body.contains("manual cleanup alone"));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IssueWorkflowSignal {
    ReviewStarted,
    WorkMerged,
    /// Re-check of a held issue by the release task: the merge rule, except
    /// that an issue with no PRs left is released from its hold, not Done.
    Released,
}

impl IssueRepository {
    pub async fn resolve_low_disk_issue(
        pool: &PgPool,
        request: &ResolveLowDiskIssueRequest,
        creator_user_id: Uuid,
    ) -> Result<ResolveLowDiskIssueResponse, IssueError> {
        let mut tx = super::begin_tx(pool).await?;
        let lock_key = format!("low-disk:{}:{}", request.project_id, request.node_id);
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *tx)
            .await?;

        let existing = sqlx::query_as::<_, Issue>(
            r#"SELECT i.* FROM issues i
               JOIN project_statuses ps ON ps.id = i.status_id
               WHERE i.project_id = $1
                 AND i.extension_metadata->'low_disk'->>'kind' = 'server_low_disk'
                 AND i.extension_metadata->'low_disk'->>'node_id' = $2
                 AND i.completed_at IS NULL
                 AND lower(ps.name) NOT IN ('done', 'cancelled', 'canceled')
               ORDER BY i.created_at DESC LIMIT 1"#,
        )
        .bind(request.project_id)
        .bind(request.node_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(issue) = existing {
            // Emit an observable row version for the caller's Electric shape.
            // A read-only transaction ID never appears in the shape stream,
            // which would make duplicate-safe navigation race synchronization.
            let issue = sqlx::query_as::<_, Issue>(
                "UPDATE issues SET extension_metadata = extension_metadata WHERE id = $1 RETURNING *",
            )
            .bind(issue.id)
            .fetch_one(&mut *tx)
            .await?;
            let txid = get_txid(&mut *tx).await?;
            tx.commit().await?;
            return Ok(ResolveLowDiskIssueResponse {
                issue,
                txid,
                created: false,
            });
        }

        let status_id: Uuid = sqlx::query_scalar(
            "SELECT id FROM project_statuses
             WHERE project_id = $1
               AND hidden = FALSE
               AND lower(name) NOT IN ('done', 'cancelled', 'canceled')
             ORDER BY sort_order ASC LIMIT 1",
        )
        .bind(request.project_id)
        .fetch_one(&mut *tx)
        .await?;
        let sort_order: f64 = sqlx::query_scalar(
            "SELECT COALESCE(MIN(sort_order), 0) - 1 FROM issues WHERE project_id = $1 AND status_id = $2",
        )
        .bind(request.project_id)
        .bind(status_id)
        .fetch_one(&mut *tx)
        .await?;
        let issue_id = Uuid::new_v4();
        let metadata = serde_json::json!({"low_disk": {
            "kind": "server_low_disk", "node_id": request.node_id, "hostname": request.hostname
        }});
        let issue = sqlx::query_as::<_, Issue>(
            r#"INSERT INTO issues
               (id, project_id, status_id, title, description, sort_order, extension_metadata, creator_user_id)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING *"#,
        )
        .bind(issue_id)
        .bind(request.project_id)
        .bind(status_id)
        .bind(format!("Permanently resolve low disk space on {}", request.hostname))
        .bind(low_disk_issue_body(request))
        .bind(sort_order)
        .bind(metadata)
        .bind(creator_user_id)
        .fetch_one(&mut *tx)
        .await?;
        let txid = get_txid(&mut *tx).await?;
        tx.commit().await?;
        Ok(ResolveLowDiskIssueResponse {
            issue,
            txid,
            created: true,
        })
    }

    fn sort_field_key(sort_field: IssueSortField) -> &'static str {
        match sort_field {
            IssueSortField::SortOrder => "sort_order",
            IssueSortField::Priority => "priority",
            IssueSortField::CreatedAt => "created_at",
            IssueSortField::UpdatedAt => "updated_at",
            IssueSortField::Title => "title",
        }
    }

    fn sort_direction_key(sort_direction: SortDirection) -> &'static str {
        match sort_direction {
            SortDirection::Asc => "asc",
            SortDirection::Desc => "desc",
        }
    }

    fn escape_like_pattern(value: &str) -> String {
        value
            .replace('\\', r"\\")
            .replace('%', r"\%")
            .replace('_', r"\_")
    }

    pub async fn search(
        pool: &PgPool,
        query: &SearchIssuesRequest,
    ) -> Result<ListIssuesResponse, IssueError> {
        let status_ids = query.status_ids.as_deref();
        let search_pattern = query
            .search
            .as_deref()
            .map(Self::escape_like_pattern)
            .map(|search| format!("%{search}%"));
        let simple_id = query.simple_id.as_deref().map(Self::escape_like_pattern);
        let tag_ids = query.tag_ids.as_deref();
        let sort_field =
            Self::sort_field_key(query.sort_field.unwrap_or(IssueSortField::SortOrder));
        let sort_direction =
            Self::sort_direction_key(query.sort_direction.unwrap_or(SortDirection::Asc));
        let offset = query.offset.unwrap_or(0).max(0) as usize;
        let query_limit = query
            .limit
            .map(|value| value.max(0) as i64)
            .unwrap_or(i64::MAX);

        let total_count = sqlx::query_scalar!(
            r#"
            SELECT COUNT(*)::BIGINT
            FROM issues i
            WHERE i.project_id = $1
              AND ($2::uuid IS NULL OR i.status_id = $2)
              AND ($3::uuid[] IS NULL OR i.status_id = ANY($3))
              AND ($4::issue_priority IS NULL OR i.priority = $4)
              AND ($5::uuid IS NULL OR i.parent_issue_id = $5)
              AND (
                  $6::text IS NULL
                  OR i.title ILIKE $6 ESCAPE '\'
                  OR COALESCE(i.description, '') ILIKE $6 ESCAPE '\'
              )
              AND ($7::text IS NULL OR i.simple_id ILIKE $7 ESCAPE '\')
              AND (
                  $8::uuid IS NULL
                  OR EXISTS (
                      SELECT 1
                      FROM issue_assignees ia
                      WHERE ia.issue_id = i.id AND ia.user_id = $8
                  )
              )
              AND (
                  $9::uuid IS NULL
                  OR EXISTS (
                      SELECT 1
                      FROM issue_tags it
                      WHERE it.issue_id = i.id AND it.tag_id = $9
                  )
              )
              AND (
                  $10::uuid[] IS NULL
                  OR EXISTS (
                      SELECT 1
                      FROM issue_tags it
                      WHERE it.issue_id = i.id AND it.tag_id = ANY($10)
                  )
              )
            "#,
            query.project_id,
            query.status_id,
            status_ids,
            query.priority as Option<IssuePriority>,
            query.parent_issue_id,
            search_pattern.as_deref(),
            simple_id.as_deref(),
            query.assignee_user_id,
            query.tag_id,
            tag_ids,
        )
        .fetch_one(pool)
        .await?
        .unwrap_or(0) as usize;

        let issues = sqlx::query_as!(
            Issue,
            r#"
            SELECT
                i.id                  AS "id!: Uuid",
                i.project_id          AS "project_id!: Uuid",
                i.issue_number        AS "issue_number!",
                i.simple_id           AS "simple_id!",
                i.status_id           AS "status_id!: Uuid",
                i.title               AS "title!",
                i.description         AS "description?",
                i.priority            AS "priority: IssuePriority",
                i.start_date          AS "start_date?: DateTime<Utc>",
                i.target_date         AS "target_date?: DateTime<Utc>",
                i.completed_at        AS "completed_at?: DateTime<Utc>",
                i.sort_order          AS "sort_order!",
                i.parent_issue_id     AS "parent_issue_id?: Uuid",
                i.parent_issue_sort_order AS "parent_issue_sort_order?",
                i.extension_metadata  AS "extension_metadata!: Value",
                i.creator_user_id     AS "creator_user_id?: Uuid",
                i.created_at          AS "created_at!: DateTime<Utc>",
                i.updated_at          AS "updated_at!: DateTime<Utc>"
            FROM issues i
            LEFT JOIN project_statuses ps ON ps.id = i.status_id
            WHERE i.project_id = $1
              AND ($2::uuid IS NULL OR i.status_id = $2)
              AND ($3::uuid[] IS NULL OR i.status_id = ANY($3))
              AND ($4::issue_priority IS NULL OR i.priority = $4)
              AND ($5::uuid IS NULL OR i.parent_issue_id = $5)
              AND (
                  $6::text IS NULL
                  OR i.title ILIKE $6 ESCAPE '\'
                  OR COALESCE(i.description, '') ILIKE $6 ESCAPE '\'
              )
              AND ($7::text IS NULL OR i.simple_id ILIKE $7 ESCAPE '\')
              AND (
                  $8::uuid IS NULL
                  OR EXISTS (
                      SELECT 1
                      FROM issue_assignees ia
                      WHERE ia.issue_id = i.id AND ia.user_id = $8
                  )
              )
              AND (
                  $9::uuid IS NULL
                  OR EXISTS (
                      SELECT 1
                      FROM issue_tags it
                      WHERE it.issue_id = i.id AND it.tag_id = $9
                  )
              )
              AND (
                  $10::uuid[] IS NULL
                  OR EXISTS (
                      SELECT 1
                      FROM issue_tags it
                      WHERE it.issue_id = i.id AND it.tag_id = ANY($10)
                  )
              )
            ORDER BY
                CASE
                    WHEN $11 = 'sort_order' AND $12 = 'asc' THEN ps.sort_order
                END ASC NULLS LAST,
                CASE
                    WHEN $11 = 'sort_order' AND $12 = 'desc' THEN ps.sort_order
                END DESC NULLS LAST,
                CASE
                    WHEN $11 = 'sort_order' AND $12 = 'asc' THEN i.sort_order
                END ASC NULLS LAST,
                CASE
                    WHEN $11 = 'sort_order' AND $12 = 'desc' THEN i.sort_order
                END DESC NULLS LAST,
                CASE
                    WHEN $11 = 'priority' AND $12 = 'asc' THEN i.priority
                END ASC NULLS LAST,
                CASE
                    WHEN $11 = 'priority' AND $12 = 'desc' THEN i.priority
                END DESC NULLS FIRST,
                CASE
                    WHEN $11 = 'created_at' AND $12 = 'asc' THEN i.created_at
                END ASC NULLS LAST,
                CASE
                    WHEN $11 = 'created_at' AND $12 = 'desc' THEN i.created_at
                END DESC NULLS LAST,
                CASE
                    WHEN $11 = 'updated_at' AND $12 = 'asc' THEN i.updated_at
                END ASC NULLS LAST,
                CASE
                    WHEN $11 = 'updated_at' AND $12 = 'desc' THEN i.updated_at
                END DESC NULLS LAST,
                CASE
                    WHEN $11 = 'title' AND $12 = 'asc' THEN i.title
                END ASC NULLS LAST,
                CASE
                    WHEN $11 = 'title' AND $12 = 'desc' THEN i.title
                END DESC NULLS LAST,
                i.issue_number ASC
            LIMIT $13
            OFFSET $14
            "#,
            query.project_id,
            query.status_id,
            status_ids,
            query.priority as Option<IssuePriority>,
            query.parent_issue_id,
            search_pattern.as_deref(),
            simple_id.as_deref(),
            query.assignee_user_id,
            query.tag_id,
            tag_ids,
            sort_field,
            sort_direction,
            query_limit,
            offset as i64,
        )
        .fetch_all(pool)
        .await?;

        let limit = query.limit.unwrap_or(issues.len() as i32).max(0) as usize;

        Ok(ListIssuesResponse {
            issues,
            total_count,
            limit,
            offset,
        })
    }

    pub async fn find_by_id<'e, E>(executor: E, id: Uuid) -> Result<Option<Issue>, IssueError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        let record = sqlx::query_as!(
            Issue,
            r#"
            SELECT
                id                  AS "id!: Uuid",
                project_id          AS "project_id!: Uuid",
                issue_number        AS "issue_number!",
                simple_id           AS "simple_id!",
                status_id           AS "status_id!: Uuid",
                title               AS "title!",
                description         AS "description?",
                priority            AS "priority: IssuePriority",
                start_date          AS "start_date?: DateTime<Utc>",
                target_date         AS "target_date?: DateTime<Utc>",
                completed_at        AS "completed_at?: DateTime<Utc>",
                sort_order          AS "sort_order!",
                parent_issue_id     AS "parent_issue_id?: Uuid",
                parent_issue_sort_order AS "parent_issue_sort_order?",
                extension_metadata  AS "extension_metadata!: Value",
                creator_user_id     AS "creator_user_id?: Uuid",
                created_at          AS "created_at!: DateTime<Utc>",
                updated_at          AS "updated_at!: DateTime<Utc>"
            FROM issues
            WHERE id = $1
            "#,
            id
        )
        .fetch_optional(executor)
        .await?;

        Ok(record)
    }

    pub async fn organization_id(
        pool: &PgPool,
        issue_id: Uuid,
    ) -> Result<Option<Uuid>, IssueError> {
        let record = sqlx::query_scalar!(
            r#"
            SELECT p.organization_id
            FROM issues i
            INNER JOIN projects p ON p.id = i.project_id
            WHERE i.id = $1
            "#,
            issue_id
        )
        .fetch_optional(pool)
        .await?;

        Ok(record)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        pool: &PgPool,
        id: Option<Uuid>,
        project_id: Uuid,
        status_id: Uuid,
        title: String,
        description: Option<String>,
        priority: Option<IssuePriority>,
        start_date: Option<DateTime<Utc>>,
        target_date: Option<DateTime<Utc>>,
        completed_at: Option<DateTime<Utc>>,
        sort_order: f64,
        parent_issue_id: Option<Uuid>,
        parent_issue_sort_order: Option<f64>,
        extension_metadata: Value,
        creator_user_id: Uuid,
    ) -> Result<MutationResponse<Issue>, IssueError> {
        let mut tx = super::begin_tx(pool).await?;

        let id = id.unwrap_or_else(Uuid::new_v4);
        // Note: issue_number and simple_id are auto-generated by the DB trigger
        let data = sqlx::query_as!(
            Issue,
            r#"
            INSERT INTO issues (
                id, project_id, status_id, title, description, priority,
                start_date, target_date, completed_at, sort_order,
                parent_issue_id, parent_issue_sort_order, extension_metadata,
                creator_user_id
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            RETURNING
                id                  AS "id!: Uuid",
                project_id          AS "project_id!: Uuid",
                issue_number        AS "issue_number!",
                simple_id           AS "simple_id!",
                status_id           AS "status_id!: Uuid",
                title               AS "title!",
                description         AS "description?",
                priority            AS "priority: IssuePriority",
                start_date          AS "start_date?: DateTime<Utc>",
                target_date         AS "target_date?: DateTime<Utc>",
                completed_at        AS "completed_at?: DateTime<Utc>",
                sort_order          AS "sort_order!",
                parent_issue_id     AS "parent_issue_id?: Uuid",
                parent_issue_sort_order AS "parent_issue_sort_order?",
                extension_metadata  AS "extension_metadata!: Value",
                creator_user_id     AS "creator_user_id?: Uuid",
                created_at          AS "created_at!: DateTime<Utc>",
                updated_at          AS "updated_at!: DateTime<Utc>"
            "#,
            id,
            project_id,
            status_id,
            title,
            description,
            priority as Option<IssuePriority>,
            start_date,
            target_date,
            completed_at,
            sort_order,
            parent_issue_id,
            parent_issue_sort_order,
            extension_metadata,
            creator_user_id
        )
        .fetch_one(&mut *tx)
        .await?;

        let txid = get_txid(&mut *tx).await?;
        tx.commit().await?;

        Ok(MutationResponse { data, txid })
    }

    /// Update an issue with partial fields.
    ///
    /// For non-nullable fields, uses COALESCE to preserve existing values when None is provided.
    /// For nullable fields (Option<Option<T>>), uses CASE to distinguish between:
    /// - None: don't update the field
    /// - Some(None): set the field to NULL
    /// - Some(Some(value)): set the field to the value
    #[allow(clippy::too_many_arguments)]
    pub async fn update<'e, E>(
        executor: E,
        id: Uuid,
        status_id: Option<Uuid>,
        title: Option<String>,
        description: Option<Option<String>>,
        priority: Option<Option<IssuePriority>>,
        start_date: Option<Option<DateTime<Utc>>>,
        target_date: Option<Option<DateTime<Utc>>>,
        completed_at: Option<Option<DateTime<Utc>>>,
        sort_order: Option<f64>,
        parent_issue_id: Option<Option<Uuid>>,
        parent_issue_sort_order: Option<Option<f64>>,
        extension_metadata: Option<Value>,
    ) -> Result<Issue, IssueError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        // For nullable fields, extract boolean flags and flattened values
        // This preserves the distinction between "don't update" and "set to NULL"
        let update_description = description.is_some();
        let description_value = description.flatten();
        let update_priority = priority.is_some();
        let priority_value = priority.flatten();
        let update_start_date = start_date.is_some();
        let start_date_value = start_date.flatten();
        let update_target_date = target_date.is_some();
        let target_date_value = target_date.flatten();
        let update_completed_at = completed_at.is_some();
        let completed_at_value = completed_at.flatten();
        let update_parent_issue_id = parent_issue_id.is_some();
        let parent_issue_id_value = parent_issue_id.flatten();
        let update_parent_issue_sort_order = parent_issue_sort_order.is_some();
        let parent_issue_sort_order_value = parent_issue_sort_order.flatten();

        let data = sqlx::query_as!(
            Issue,
            r#"
            UPDATE issues
            SET
                status_id = COALESCE($1, status_id),
                title = COALESCE($2, title),
                description = CASE WHEN $3 THEN $4 ELSE description END,
                priority = CASE WHEN $5 THEN $6 ELSE priority END,
                start_date = CASE WHEN $7 THEN $8 ELSE start_date END,
                target_date = CASE WHEN $9 THEN $10 ELSE target_date END,
                completed_at = CASE WHEN $11 THEN $12 ELSE completed_at END,
                sort_order = COALESCE($13, sort_order),
                parent_issue_id = CASE WHEN $14 THEN $15 ELSE parent_issue_id END,
                parent_issue_sort_order = CASE WHEN $16 THEN $17 ELSE parent_issue_sort_order END,
                extension_metadata = COALESCE($18, extension_metadata),
                updated_at = NOW()
            WHERE id = $19
            RETURNING
                id                  AS "id!: Uuid",
                project_id          AS "project_id!: Uuid",
                issue_number        AS "issue_number!",
                simple_id           AS "simple_id!",
                status_id           AS "status_id!: Uuid",
                title               AS "title!",
                description         AS "description?",
                priority            AS "priority: IssuePriority",
                start_date          AS "start_date?: DateTime<Utc>",
                target_date         AS "target_date?: DateTime<Utc>",
                completed_at        AS "completed_at?: DateTime<Utc>",
                sort_order          AS "sort_order!",
                parent_issue_id     AS "parent_issue_id?: Uuid",
                parent_issue_sort_order AS "parent_issue_sort_order?",
                extension_metadata  AS "extension_metadata!: Value",
                creator_user_id     AS "creator_user_id?: Uuid",
                created_at          AS "created_at!: DateTime<Utc>",
                updated_at          AS "updated_at!: DateTime<Utc>"
            "#,
            status_id,
            title,
            update_description,
            description_value,
            update_priority,
            priority_value as Option<IssuePriority>,
            update_start_date,
            start_date_value,
            update_target_date,
            target_date_value,
            update_completed_at,
            completed_at_value,
            sort_order,
            update_parent_issue_id,
            parent_issue_id_value,
            update_parent_issue_sort_order,
            parent_issue_sort_order_value,
            extension_metadata,
            id
        )
        .fetch_one(executor)
        .await?;

        Ok(data)
    }

    pub async fn delete(pool: &PgPool, id: Uuid) -> Result<DeleteResponse, IssueError> {
        let mut tx = super::begin_tx(pool).await?;

        sqlx::query!("DELETE FROM issues WHERE id = $1", id)
            .execute(&mut *tx)
            .await?;

        let txid = get_txid(&mut *tx).await?;
        tx.commit().await?;

        Ok(DeleteResponse { txid })
    }

    /// Syncs issue status based on a workflow signal.
    /// - `ReviewStarted` → move issue to "In review"
    /// - `WorkMerged` → if all linked PRs are merged, and every PR in a
    ///   release-tracked repository is contained in a live release, move
    ///   issue to "Done". Merged-but-unreleased work keeps its status; the
    ///   release-tracking task re-runs this when the release goes live.
    async fn sync_status_from_workflow_signal(
        conn: &mut PgConnection,
        issue_id: Uuid,
        signal: IssueWorkflowSignal,
    ) -> Result<(), IssueError> {
        // PR merges, PR links and release completion can decide the same
        // issue from concurrent transactions; each would read the other's
        // uncommitted state unless they serialize on the issue first. Under
        // READ COMMITTED the reads below then see whichever committed first.
        Self::lock_for_update(&mut *conn, issue_id).await?;
        let Some(issue) = Self::find_by_id(&mut *conn, issue_id).await? else {
            return Ok(());
        };

        let target_status_name = match signal {
            IssueWorkflowSignal::ReviewStarted => "In review",
            IssueWorkflowSignal::WorkMerged | IssueWorkflowSignal::Released => {
                // One read of the links decides everything below (the lock
                // above does not stop an unlink from committing between two
                // reads).
                let prs = PullRequestRepository::list_by_issue(&mut *conn, issue_id).await?;
                if signal == IssueWorkflowSignal::Released && prs.is_empty() {
                    // Every PR was unlinked while held: nothing was released
                    // for it. (An empty list means Done only for a local
                    // merge without a PR.)
                    ReleaseRepository::clear_issue_hold(&mut *conn, issue_id).await?;
                    return Ok(());
                }
                let all_merged = prs.iter().all(|pr| pr.status == PullRequestStatus::Merged);
                if !all_merged {
                    return Ok(());
                }
                let gate = ReleaseRepository::gate(&mut *conn, &prs).await?;
                if !gate.all_released {
                    // Only the release is missing: the release task
                    // completes held issues once a live release contains
                    // their PRs.
                    ReleaseRepository::hold_issue(&mut *conn, issue_id).await?;
                    return Ok(());
                }
                let was_held = ReleaseRepository::is_held(&mut *conn, issue_id).await?;
                ReleaseRepository::clear_issue_hold(&mut *conn, issue_id).await?;
                // Completion of release-gated work arrives late; a cancel
                // made while it waited is the newer decision.
                // A held issue was release-gated even if its tracked PR has
                // since been unlinked.
                let release_gated =
                    gate.gated || was_held || signal == IssueWorkflowSignal::Released;
                if release_gated && Self::is_cancelled(&mut *conn, issue.status_id).await? {
                    return Ok(());
                }
                "Done"
            }
        };

        let Some(target_status) =
            ProjectStatusRepository::find_by_name(&mut *conn, issue.project_id, target_status_name)
                .await?
        else {
            return Ok(());
        };

        if issue.status_id == target_status.id {
            return Ok(());
        }

        Self::update(
            &mut *conn,
            issue_id,
            Some(target_status.id),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await?;

        // When merged work moves the issue to "Done", archive its active
        // workspaces so completed issues don't leave workspaces lingering.
        // All linked PRs are merged in this path, so no warning is needed.
        if signal != IssueWorkflowSignal::ReviewStarted {
            WorkspaceRepository::archive_active_by_issue_id(&mut *conn, issue_id).await?;
        }

        Ok(())
    }

    /// Syncs issue status based on the current pull-request status.
    /// - Open PR => move issue to "In review"
    /// - Merged/closed PR => if all linked PRs are merged, move issue to "Done"
    pub async fn sync_status_from_pull_request(
        conn: &mut PgConnection,
        issue_id: Uuid,
        pr_status: PullRequestStatus,
    ) -> Result<(), IssueError> {
        let signal = if pr_status == PullRequestStatus::Open {
            IssueWorkflowSignal::ReviewStarted
        } else {
            IssueWorkflowSignal::WorkMerged
        };
        Self::sync_status_from_workflow_signal(conn, issue_id, signal).await
    }

    /// Re-evaluates a held issue after a live release was found to contain
    /// one of its PRs (or on the release task's periodic sweep). Issues
    /// without a hold are left alone: their merge sync was never run or was
    /// withheld by the PR monitor (`skip_issue_sync`), and completing them
    /// here would bypass that decision.
    pub async fn sync_status_after_release(
        conn: &mut PgConnection,
        issue_id: Uuid,
    ) -> Result<(), IssueError> {
        Self::lock_for_update(&mut *conn, issue_id).await?;
        if !ReleaseRepository::is_held(&mut *conn, issue_id).await? {
            return Ok(());
        }
        Self::sync_status_from_workflow_signal(conn, issue_id, IssueWorkflowSignal::Released).await
    }

    async fn is_cancelled(conn: &mut PgConnection, status_id: Uuid) -> Result<bool, IssueError> {
        Ok(ProjectStatusRepository::find_by_id(&mut *conn, status_id)
            .await?
            .is_some_and(|status| {
                let name = status.name.trim();
                name.eq_ignore_ascii_case("cancelled") || name.eq_ignore_ascii_case("canceled")
            }))
    }

    async fn lock_for_update(conn: &mut PgConnection, issue_id: Uuid) -> Result<(), IssueError> {
        // NO KEY UPDATE: serializes status decisions (and conflicts with the
        // Done UPDATE) without conflicting with the KEY SHARE locks that
        // concurrent PR-link inserts take through their foreign keys.
        sqlx::query("SELECT id FROM issues WHERE id = $1 FOR NO KEY UPDATE")
            .bind(issue_id)
            .fetch_optional(&mut *conn)
            .await?;
        Ok(())
    }

    /// Syncs issue status when a workspace is merged locally without a PR.
    pub async fn sync_status_from_local_workspace_merge(
        conn: &mut PgConnection,
        issue_id: Uuid,
    ) -> Result<(), IssueError> {
        Self::sync_status_from_workflow_signal(conn, issue_id, IssueWorkflowSignal::WorkMerged)
            .await
    }

    /// Moves an issue to the given target status if its current status is "Backlog" or "To do".
    async fn move_to_status_if_pending(
        conn: &mut PgConnection,
        issue_id: Uuid,
        current_status_id: Uuid,
        target_status_id: Uuid,
    ) -> Result<(), IssueError> {
        let Some(current_status) =
            ProjectStatusRepository::find_by_id(&mut *conn, current_status_id).await?
        else {
            return Ok(());
        };

        let name = current_status.name.to_lowercase();
        if name == "backlog" || name == "to do" {
            Self::update(
                &mut *conn,
                issue_id,
                Some(target_status_id),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
        }

        Ok(())
    }

    /// Syncs issue state when a workspace is created:
    /// - If this is the first workspace and the issue is in "Backlog" or "To do", moves to "In progress"
    /// - If sub-issue, also moves parent issue to "In progress" if pending
    /// - If the issue has no assignees, adds the workspace creator as an assignee
    pub async fn sync_issue_from_workspace_created(
        pool: &PgPool,
        issue_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), IssueError> {
        // Status sync: only on first workspace
        let workspace_count = WorkspaceRepository::count_by_issue_id(pool, issue_id).await?;
        if workspace_count == 1 {
            let Some(issue) = Self::find_by_id(pool, issue_id).await? else {
                return Ok(());
            };

            let Some(in_progress_status) =
                ProjectStatusRepository::find_by_name(pool, issue.project_id, "In progress")
                    .await?
            else {
                return Ok(());
            };

            let mut conn = pool.acquire().await?;

            Self::move_to_status_if_pending(
                &mut conn,
                issue_id,
                issue.status_id,
                in_progress_status.id,
            )
            .await?;

            // If sub-issue, also move parent issue to "In progress"
            if let Some(parent_issue_id) = issue.parent_issue_id
                && let Some(parent_issue) = Self::find_by_id(pool, parent_issue_id).await?
            {
                Self::move_to_status_if_pending(
                    &mut conn,
                    parent_issue_id,
                    parent_issue.status_id,
                    in_progress_status.id,
                )
                .await?;
            }
        }

        // Assignee sync: add creator if no assignees exist
        let assignees = IssueAssigneeRepository::list_by_issue(pool, issue_id).await?;
        if assignees.is_empty() {
            IssueAssigneeRepository::create(pool, None, issue_id, user_id).await?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::IssueRepository;

    #[test]
    fn escapes_like_pattern_special_characters() {
        assert_eq!(
            IssueRepository::escape_like_pattern(r"100%_done\ish"),
            r"100\%\_done\\ish"
        );
    }
}
