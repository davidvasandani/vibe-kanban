use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_with::rust::double_option;
use sqlx::{Executor, FromRow, Sqlite, SqlitePool};
use thiserror::Error;
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Serialize, TS)]
pub struct SearchResult {
    pub path: String,
    pub is_file: bool,
    pub match_type: SearchMatchType,
    /// Ranking score based on git history (higher = more recently/frequently edited)
    #[serde(default)]
    pub score: i64,
}

#[derive(Debug, Clone, Serialize, TS)]
pub enum SearchMatchType {
    FileName,
    DirectoryName,
    FullPath,
}

#[derive(Debug, Error)]
pub enum RepoError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("Repository not found")]
    NotFound,
    #[error("{0}")]
    Invalid(String),
}

/// Declared resource demand of a repository's workspaces (VAS-1460).
///
/// Placement happens when a workspace is created, before any build runs, so
/// the scheduler cannot learn what a workspace will need from live load. A
/// `Heavy` repository (a large Rust workspace, for example) makes the scheduler
/// place its workspaces only where memory headroom allows another one.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    TS,
    sqlx::Type,
)]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[ts(use_ts_enum)]
pub enum RepoResourceClass {
    #[default]
    Normal,
    Heavy,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct Repo {
    pub id: Uuid,
    pub path: PathBuf,
    pub name: String,
    pub display_name: String,
    pub setup_script: Option<String>,
    pub cleanup_script: Option<String>,
    pub archive_script: Option<String>,
    pub copy_files: Option<String>,
    pub parallel_setup_script: bool,
    pub dev_server_script: Option<String>,
    pub default_target_branch: Option<String>,
    pub default_working_dir: Option<String>,
    /// Keep pipeline design artifacts (`specs/vk/`) out of git: workspace
    /// setup adds them to the repository's `info/exclude`.
    pub local_pipeline_artifacts: bool,
    /// Declared resource demand used by cluster placement. Defaults when
    /// absent so an MCP client can still read a backend that predates it.
    #[serde(default)]
    pub resource_class: RepoResourceClass,
    /// Expected peak memory of one workspace when `resource_class` is heavy.
    /// `None` means the scheduler default (10 GiB).
    #[serde(default)]
    #[ts(type = "number | null")]
    pub expected_peak_memory_bytes: Option<i64>,
    #[ts(type = "Date")]
    pub created_at: DateTime<Utc>,
    #[ts(type = "Date")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, TS)]
pub struct UpdateRepo {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub display_name: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub setup_script: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub cleanup_script: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub archive_script: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub copy_files: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "boolean | null")]
    pub parallel_setup_script: Option<Option<bool>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub dev_server_script: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub default_target_branch: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "string | null")]
    pub default_working_dir: Option<Option<String>>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "boolean | null")]
    pub local_pipeline_artifacts: Option<Option<bool>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resource_class: Option<RepoResourceClass>,

    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    #[ts(optional, type = "number | null")]
    pub expected_peak_memory_bytes: Option<Option<i64>>,
}

impl UpdateRepo {
    /// An expected peak must be a positive byte count; `null` clears it.
    pub fn validate(&self) -> Result<(), RepoError> {
        if let Some(Some(bytes)) = self.expected_peak_memory_bytes
            && bytes <= 0
        {
            return Err(RepoError::Invalid(format!(
                "expected_peak_memory_bytes must be positive, got {bytes}"
            )));
        }
        Ok(())
    }
}

impl Repo {
    /// Get repos that still have the migration sentinel as their name.
    /// Used by the startup backfill to fix repo names.
    pub async fn list_needing_name_fix(pool: &SqlitePool) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            Repo,
            r#"SELECT id as "id!: Uuid",
                      path,
                      name,
                      display_name,
                      setup_script,
                      cleanup_script,
                      archive_script,
                      copy_files,
                      parallel_setup_script as "parallel_setup_script!: bool",
                      dev_server_script,
                      default_target_branch,
                      default_working_dir,
                      local_pipeline_artifacts as "local_pipeline_artifacts!: bool",
                      resource_class as "resource_class!: RepoResourceClass",
                      expected_peak_memory_bytes,
                      created_at as "created_at!: DateTime<Utc>",
                      updated_at as "updated_at!: DateTime<Utc>"
               FROM repos
               WHERE name = '__NEEDS_BACKFILL__'"#
        )
        .fetch_all(pool)
        .await
    }

    pub async fn update_name(
        pool: &SqlitePool,
        id: Uuid,
        name: &str,
        display_name: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE repos SET name = $1, display_name = $2, updated_at = datetime('now', 'subsec') WHERE id = $3",
            name,
            display_name,
            id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn find_by_id(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Repo,
            r#"SELECT id as "id!: Uuid",
                      path,
                      name,
                      display_name,
                      setup_script,
                      cleanup_script,
                      archive_script,
                      copy_files,
                      parallel_setup_script as "parallel_setup_script!: bool",
                      dev_server_script,
                      default_target_branch,
                      default_working_dir,
                      local_pipeline_artifacts as "local_pipeline_artifacts!: bool",
                      resource_class as "resource_class!: RepoResourceClass",
                      expected_peak_memory_bytes,
                      created_at as "created_at!: DateTime<Utc>",
                      updated_at as "updated_at!: DateTime<Utc>"
               FROM repos
               WHERE id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn find_by_ids(pool: &SqlitePool, ids: &[Uuid]) -> Result<Vec<Self>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        // Fetch each repo individually since SQLite doesn't support array parameters
        let mut repos = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(repo) = Self::find_by_id(pool, *id).await? {
                repos.push(repo);
            }
        }
        Ok(repos)
    }

    pub async fn find_or_create<'e, E>(
        executor: E,
        path: &Path,
        display_name: &str,
    ) -> Result<Self, sqlx::Error>
    where
        E: Executor<'e, Database = Sqlite>,
    {
        let path_str = path.to_string_lossy().to_string();
        let id = Uuid::new_v4();
        let repo_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| id.to_string());

        // Use INSERT OR IGNORE + SELECT to handle race conditions atomically
        sqlx::query_as!(
            Repo,
            r#"INSERT INTO repos (id, path, name, display_name)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT(path) DO UPDATE SET updated_at = updated_at
               RETURNING id as "id!: Uuid",
                         path,
                         name,
                         display_name,
                         setup_script,
                         cleanup_script,
                         archive_script,
                         copy_files,
                         parallel_setup_script as "parallel_setup_script!: bool",
                         dev_server_script,
                         default_target_branch,
                         default_working_dir,
                         local_pipeline_artifacts as "local_pipeline_artifacts!: bool",
                         resource_class as "resource_class!: RepoResourceClass",
                         expected_peak_memory_bytes,
                         created_at as "created_at!: DateTime<Utc>",
                         updated_at as "updated_at!: DateTime<Utc>""#,
            id,
            path_str,
            repo_name,
            display_name,
        )
        .fetch_one(executor)
        .await
    }

    pub async fn list_all(pool: &SqlitePool) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            Repo,
            r#"SELECT id as "id!: Uuid",
                      path,
                      name,
                      display_name,
                      setup_script,
                      cleanup_script,
                      archive_script,
                      copy_files,
                      parallel_setup_script as "parallel_setup_script!: bool",
                      dev_server_script,
                      default_target_branch,
                      default_working_dir,
                      local_pipeline_artifacts as "local_pipeline_artifacts!: bool",
                      resource_class as "resource_class!: RepoResourceClass",
                      expected_peak_memory_bytes,
                      created_at as "created_at!: DateTime<Utc>",
                      updated_at as "updated_at!: DateTime<Utc>"
               FROM repos
               ORDER BY display_name ASC"#
        )
        .fetch_all(pool)
        .await
    }

    pub async fn list_by_recent_workspace_usage(
        pool: &SqlitePool,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            Repo,
            r#"SELECT r.id as "id!: Uuid",
                      r.path,
                      r.name,
                      r.display_name,
                      r.setup_script,
                      r.cleanup_script,
                      r.archive_script,
                      r.copy_files,
                      r.parallel_setup_script as "parallel_setup_script!: bool",
                      r.dev_server_script,
                      r.default_target_branch,
                      r.default_working_dir,
                      r.local_pipeline_artifacts as "local_pipeline_artifacts!: bool",
                      r.resource_class as "resource_class!: RepoResourceClass",
                      r.expected_peak_memory_bytes,
                      r.created_at as "created_at!: DateTime<Utc>",
                      r.updated_at as "updated_at!: DateTime<Utc>"
               FROM repos r
               LEFT JOIN (
                   SELECT repo_id, MAX(updated_at) AS last_used_at
                   FROM workspace_repos
                   GROUP BY repo_id
               ) wr ON wr.repo_id = r.id
               ORDER BY wr.last_used_at DESC, r.display_name ASC"#
        )
        .fetch_all(pool)
        .await
    }

    /// Returns the names of active (non-archived) workspaces that reference this repo.
    pub async fn active_workspace_names(
        pool: &SqlitePool,
        repo_id: Uuid,
    ) -> Result<Vec<String>, sqlx::Error> {
        let rows = sqlx::query_scalar!(
            r#"SELECT w.name AS "name: String"
               FROM workspaces w
               JOIN workspace_repos wr ON wr.workspace_id = w.id
               WHERE wr.repo_id = $1
                 AND w.archived = FALSE"#,
            repo_id
        )
        .fetch_all(pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|name| name.unwrap_or_else(|| "Unnamed workspace".to_string()))
            .collect())
    }

    /// Delete a repo by ID. Relies on ON DELETE CASCADE for workspace_repos / project_repos.
    pub async fn delete(pool: &SqlitePool, id: Uuid) -> Result<u64, sqlx::Error> {
        let result = sqlx::query!("DELETE FROM repos WHERE id = $1", id)
            .execute(pool)
            .await?;
        Ok(result.rows_affected())
    }

    pub async fn update(
        pool: &SqlitePool,
        id: Uuid,
        payload: &UpdateRepo,
    ) -> Result<Self, RepoError> {
        payload.validate()?;
        let existing = Self::find_by_id(pool, id)
            .await?
            .ok_or(RepoError::NotFound)?;

        // None = don't update (use existing)
        // Some(None) = set to NULL
        // Some(Some(v)) = set to v
        let display_name = match &payload.display_name {
            None => existing.display_name,
            Some(v) => v.clone().unwrap_or_default(),
        };
        let setup_script = match &payload.setup_script {
            None => existing.setup_script,
            Some(v) => v.clone(),
        };
        let cleanup_script = match &payload.cleanup_script {
            None => existing.cleanup_script,
            Some(v) => v.clone(),
        };
        let archive_script = match &payload.archive_script {
            None => existing.archive_script,
            Some(v) => v.clone(),
        };
        let copy_files = match &payload.copy_files {
            None => existing.copy_files,
            Some(v) => v.clone(),
        };
        let parallel_setup_script = match &payload.parallel_setup_script {
            None => existing.parallel_setup_script,
            Some(v) => v.unwrap_or(false),
        };
        let dev_server_script = match &payload.dev_server_script {
            None => existing.dev_server_script,
            Some(v) => v.clone(),
        };
        let default_target_branch = match &payload.default_target_branch {
            None => existing.default_target_branch,
            Some(v) => v.clone(),
        };
        let default_working_dir = match &payload.default_working_dir {
            None => existing.default_working_dir,
            Some(v) => v.clone(),
        };
        let local_pipeline_artifacts = match &payload.local_pipeline_artifacts {
            None => existing.local_pipeline_artifacts,
            Some(v) => v.unwrap_or(false),
        };
        // Resource settings are resolved inside the UPDATE rather than from
        // `existing`: an update that omits them (e.g. a script edit) must not
        // revert a class another client saved after `existing` was read.
        let resource_class = payload.resource_class;
        let set_peak = payload.expected_peak_memory_bytes.is_some();
        let expected_peak_memory_bytes = payload.expected_peak_memory_bytes.flatten();

        sqlx::query_as!(
            Repo,
            r#"UPDATE repos
               SET display_name = $1,
                   setup_script = $2,
                   cleanup_script = $3,
                   archive_script = $4,
                   copy_files = $5,
                   parallel_setup_script = $6,
                   dev_server_script = $7,
                   default_target_branch = $8,
                   default_working_dir = $9,
                   local_pipeline_artifacts = $10,
                   resource_class = COALESCE($11, resource_class),
                   expected_peak_memory_bytes = CASE WHEN $12 THEN $13
                                                     ELSE expected_peak_memory_bytes END,
                   updated_at = datetime('now', 'subsec')
               WHERE id = $14
               RETURNING id as "id!: Uuid",
                         path,
                         name,
                         display_name,
                         setup_script,
                         cleanup_script,
                         archive_script,
                         copy_files,
                         parallel_setup_script as "parallel_setup_script!: bool",
                         dev_server_script,
                         default_target_branch,
                         default_working_dir,
                         local_pipeline_artifacts as "local_pipeline_artifacts!: bool",
                         resource_class as "resource_class!: RepoResourceClass",
                         expected_peak_memory_bytes,
                         created_at as "created_at!: DateTime<Utc>",
                         updated_at as "updated_at!: DateTime<Utc>""#,
            display_name,
            setup_script,
            cleanup_script,
            archive_script,
            copy_files,
            parallel_setup_script,
            dev_server_script,
            default_target_branch,
            default_working_dir,
            local_pipeline_artifacts,
            resource_class,
            set_peak,
            expected_peak_memory_bytes,
            id
        )
        .fetch_one(pool)
        .await
        .map_err(RepoError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_peak_must_be_positive_and_null_clears_it() {
        let update =
            |json: serde_json::Value| -> UpdateRepo { serde_json::from_value(json).unwrap() };

        assert!(update(serde_json::json!({})).validate().is_ok());
        assert!(
            update(serde_json::json!({"expected_peak_memory_bytes": null}))
                .validate()
                .is_ok()
        );
        let clear = update(serde_json::json!({"expected_peak_memory_bytes": null}));
        assert_eq!(clear.expected_peak_memory_bytes, Some(None));
        assert!(
            update(serde_json::json!({"expected_peak_memory_bytes": 10_737_418_240i64}))
                .validate()
                .is_ok()
        );
        for invalid in [0i64, -1] {
            assert!(matches!(
                update(serde_json::json!({"expected_peak_memory_bytes": invalid})).validate(),
                Err(RepoError::Invalid(_))
            ));
        }
    }

    #[test]
    fn a_repo_from_an_older_backend_deserializes_as_normal() {
        let repo: Repo = serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "path": "/repo",
            "name": "repo",
            "display_name": "repo",
            "setup_script": null,
            "cleanup_script": null,
            "archive_script": null,
            "copy_files": null,
            "parallel_setup_script": false,
            "dev_server_script": null,
            "default_target_branch": null,
            "default_working_dir": null,
            "local_pipeline_artifacts": false,
            "created_at": "2026-12-22T00:00:00Z",
            "updated_at": "2026-12-22T00:00:00Z"
        }))
        .unwrap();
        assert_eq!(repo.resource_class, RepoResourceClass::Normal);
        assert_eq!(repo.expected_peak_memory_bytes, None);
    }

    #[test]
    fn resource_class_round_trips_lowercase_and_defaults_to_normal() {
        assert_eq!(RepoResourceClass::default(), RepoResourceClass::Normal);
        let update: UpdateRepo = serde_json::from_value(serde_json::json!({
            "resource_class": "heavy"
        }))
        .unwrap();
        assert_eq!(update.resource_class, Some(RepoResourceClass::Heavy));
        assert_eq!(
            serde_json::to_value(RepoResourceClass::Normal).unwrap(),
            serde_json::json!("normal")
        );
    }

    #[tokio::test]
    async fn updates_that_omit_resource_fields_keep_the_saved_ones() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let repo = Repo::find_or_create(&pool, Path::new("/tmp/vk-resource-class"), "repo")
            .await
            .unwrap();
        let update =
            |json: serde_json::Value| -> UpdateRepo { serde_json::from_value(json).unwrap() };

        let saved = Repo::update(
            &pool,
            repo.id,
            &update(serde_json::json!({
                "resource_class": "heavy",
                "expected_peak_memory_bytes": 12i64 << 30
            })),
        )
        .await
        .unwrap();
        assert_eq!(saved.resource_class, RepoResourceClass::Heavy);
        assert_eq!(saved.expected_peak_memory_bytes, Some(12 << 30));

        // A script-only edit leaves both resource fields as saved.
        let saved = Repo::update(
            &pool,
            repo.id,
            &update(serde_json::json!({"setup_script": "x"})),
        )
        .await
        .unwrap();
        assert_eq!(saved.resource_class, RepoResourceClass::Heavy);
        assert_eq!(saved.expected_peak_memory_bytes, Some(12 << 30));

        // An explicit null clears the peak; the class stays.
        let saved = Repo::update(
            &pool,
            repo.id,
            &update(serde_json::json!({"expected_peak_memory_bytes": null})),
        )
        .await
        .unwrap();
        assert_eq!(saved.resource_class, RepoResourceClass::Heavy);
        assert_eq!(saved.expected_peak_memory_bytes, None);
    }
}
