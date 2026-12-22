pub mod client;
pub mod config;
pub mod demand;
pub mod metrics;
pub mod reconcile;
pub mod registry;
pub mod scheduler;

pub use client::{WorkerClient, WorkerClientError};
pub use config::{ClusterConfig, ClusterConfigError, SchedulingWeights};
pub use demand::PlacementDemand;
pub use metrics::{
    COORDINATOR_NAMESPACE, ClusterMetricsError, ClusterMetricsService, ClusterMetricsSnapshot,
    MetricsFetchError, MetricsNode, MetricsSubscription, NodeHealth, WorkerMetricsSource,
    display_health,
};
pub use reconcile::{ExecutionReconciler, ReconciliationError, ReconciliationReport};
pub use registry::{
    MountChallenge, MountEvidenceError, WorkerRegistry, WorkerRegistryError,
    validate_mount_evidence,
};
pub use scheduler::{
    IneligibleReason, PlacementDecision, SchedulingError, WorkerScheduler, WorkerUnavailable,
    WorkerUnavailableReason, dispatch_liveness, eligibility,
};

/// Serializes automatic placement on this coordinator. Counting the heavy
/// workspaces already on each worker, choosing a worker and reserving the
/// placement must not interleave with another placement, or two workspaces
/// created at the same instant would both see an empty node (VAS-1460).
/// Held only across those short DB steps, never across dispatch.
pub static PLACEMENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
