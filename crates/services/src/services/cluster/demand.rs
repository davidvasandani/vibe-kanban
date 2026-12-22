//! Declared resource demand of a workspace, used by cluster placement.
//!
//! Placement happens when a workspace is created, before any build runs, so
//! live load cannot predict what the workspace will need. Repositories declare
//! a [`RepoResourceClass`]; a workspace's demand is the maximum over its repos
//! and is persisted in `workspaces.placement_constraints` so the decision's
//! input stays visible after the fact (VAS-1460).

use std::time::Duration;

use db::models::repo::{Repo, RepoResourceClass};
use serde_json::{Value, json};

pub const GIB: u64 = 1 << 30;

/// Peak memory assumed for a heavy repository that does not declare one.
pub const DEFAULT_HEAVY_PEAK_BYTES: u64 = 10 * GIB;

/// Share of a worker's total memory that heavy workspaces may claim in sum.
/// The rest is left for the OS, the worker, page cache and normal workspaces.
pub const HEAVY_MEMORY_BUDGET_FRACTION: f64 = 0.70;

/// A heavy workspace counts against its worker while it was placed, or has
/// had execution activity, within this window.
pub const HEAVY_ACTIVITY_WINDOW: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlacementDemand {
    #[default]
    Normal,
    Heavy {
        peak_bytes: u64,
    },
}

impl PlacementDemand {
    /// The workspace's demand is the maximum over its repositories: heavy if
    /// any repository is heavy, with the largest declared heavy peak.
    pub fn from_repos<'a>(repos: impl IntoIterator<Item = &'a Repo>) -> Self {
        repos
            .into_iter()
            .filter(|repo| repo.resource_class == RepoResourceClass::Heavy)
            .map(|repo| {
                repo.expected_peak_memory_bytes
                    .and_then(|bytes| u64::try_from(bytes).ok())
                    .filter(|bytes| *bytes > 0)
                    .unwrap_or(DEFAULT_HEAVY_PEAK_BYTES)
            })
            .max()
            .map_or(Self::Normal, |peak_bytes| Self::Heavy { peak_bytes })
    }

    pub fn is_heavy(&self) -> bool {
        matches!(self, Self::Heavy { .. })
    }

    /// The JSON persisted in `workspaces.placement_constraints`.
    pub fn to_constraints(&self) -> Value {
        match self {
            Self::Normal => json!({ "resource_class": "normal" }),
            Self::Heavy { peak_bytes } => json!({
                "resource_class": "heavy",
                "expected_peak_memory_bytes": peak_bytes,
            }),
        }
    }

    /// Read a stored constraint. `None` means nothing usable was recorded
    /// (placements made before VAS-1460, or a foreign shape), so the caller
    /// can fall back to deriving demand from the repositories.
    pub fn from_constraints(value: &Value) -> Option<Self> {
        match value.get("resource_class")?.as_str()? {
            "normal" => Some(Self::Normal),
            "heavy" => Some(Self::Heavy {
                peak_bytes: value
                    .get("expected_peak_memory_bytes")
                    .and_then(Value::as_u64)
                    .filter(|bytes| *bytes > 0)
                    .unwrap_or(DEFAULT_HEAVY_PEAK_BYTES),
            }),
            _ => None,
        }
    }
}

/// Bytes rendered as GiB with one decimal, for placement reasons.
pub fn format_gib(bytes: f64) -> String {
    format!("{:.1}", bytes / GIB as f64)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use uuid::Uuid;

    use super::*;

    fn repo(class: RepoResourceClass, peak: Option<i64>) -> Repo {
        Repo {
            id: Uuid::new_v4(),
            path: PathBuf::from("/repo"),
            name: "repo".into(),
            display_name: "repo".into(),
            setup_script: None,
            cleanup_script: None,
            archive_script: None,
            copy_files: None,
            parallel_setup_script: false,
            dev_server_script: None,
            default_target_branch: None,
            default_working_dir: None,
            local_pipeline_artifacts: false,
            resource_class: class,
            expected_peak_memory_bytes: peak,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn demand_is_the_maximum_over_repositories() {
        assert_eq!(PlacementDemand::from_repos([]), PlacementDemand::Normal);
        assert_eq!(
            PlacementDemand::from_repos(&[repo(RepoResourceClass::Normal, Some(99))]),
            PlacementDemand::Normal,
            "a peak on a normal repository is ignored"
        );
        assert_eq!(
            PlacementDemand::from_repos(&[
                repo(RepoResourceClass::Normal, None),
                repo(RepoResourceClass::Heavy, None),
            ]),
            PlacementDemand::Heavy {
                peak_bytes: DEFAULT_HEAVY_PEAK_BYTES
            }
        );
        assert_eq!(
            PlacementDemand::from_repos(&[
                repo(RepoResourceClass::Heavy, Some(4 * GIB as i64)),
                repo(RepoResourceClass::Heavy, Some(12 * GIB as i64)),
            ]),
            PlacementDemand::Heavy {
                peak_bytes: 12 * GIB
            }
        );
    }

    #[test]
    fn constraints_round_trip_and_unknown_shapes_are_none() {
        for demand in [
            PlacementDemand::Normal,
            PlacementDemand::Heavy {
                peak_bytes: 12 * GIB,
            },
        ] {
            assert_eq!(
                PlacementDemand::from_constraints(&demand.to_constraints()),
                Some(demand)
            );
        }
        assert_eq!(
            PlacementDemand::from_constraints(&json!({"resource_class": "heavy"})),
            Some(PlacementDemand::Heavy {
                peak_bytes: DEFAULT_HEAVY_PEAK_BYTES
            })
        );
        assert_eq!(PlacementDemand::from_constraints(&json!({})), None);
        assert_eq!(
            PlacementDemand::from_constraints(&json!({"resource_class": "huge"})),
            None
        );
    }
}
