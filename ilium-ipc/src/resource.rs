//! Typed native resource authority requests. Identity proofs are server-owned.
use ilium_core::{
    resource_queue::{
        Reservation, ReservationId, ResourceCatalog, ResourceClock, ResourceCommand,
        ResourceCommandResult, ResourceId,
    },
    NodeId,
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceOperation {
    Snapshot,
    /// Server-to-server fresh fencing proof; never mutates the catalog.
    ValidateInvocation {
        agent: ilium_core::resource_queue::AgentIdentity,
    },
    Mutate(ResourceCommand),
    /// Sent by a launcher already inside its workload unit. The server
    /// identifies that process from the transport before admitting it.
    AdmitWorkload {
        reservation_id: ReservationId,
        ownership_generation: u64,
    },
    Status {
        reservation_id: ReservationId,
    },
    Wait {
        reservation_id: ReservationId,
    },
    RepairInstructions {
        resource_id: ResourceId,
    },
    PrepareRecovery {
        resource_id: ResourceId,
    },
    /// The user overrides safety refusals for one mutation. Appended last so
    /// every earlier variant keeps its wire encoding.
    Force(ResourceCommand),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRequest {
    pub project_id: Option<NodeId>,
    pub pane_id: Option<NodeId>,
    pub external_name: Option<String>,
    pub request_key: Option<String>,
    pub expected_revision: Option<u64>,
    pub recovery_token: Option<String>,
    pub operation: ResourceOperation,
}
impl ResourceRequest {
    pub fn new(project_id: Option<NodeId>, operation: ResourceOperation) -> Self {
        Self {
            project_id,
            pane_id: None,
            external_name: None,
            request_key: None,
            expected_revision: None,
            recovery_token: None,
            operation,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceReply {
    pub active_waits: Vec<(NodeId, ReservationId)>,
    pub wait_revision: u64,
    pub local_invocations: Vec<ilium_core::resource_queue::AgentIdentity>,
    /// Reservation rows whose historical pane is navigable in this session.
    /// This is presentation evidence, never authority for resource mutations.
    pub navigable_reservations: Vec<ReservationId>,
    pub catalog: ResourceCatalog,
    pub clock: ResourceClock,
    pub result: Option<ResourceCommandResult>,
    pub reservation: Option<Reservation>,
    pub recovery_token: Option<String>,
    pub message: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ResourceError {
    pub code: String,
    pub message: String,
}

/// Refusals that guard ownership, custody or stale state, which the user may
/// waive with a forced action. Shared by the command line hint and the
/// terminal dialog so both offer the override for exactly the same refusals.
/// Identity, validation, quota and idempotency refusals are deliberately
/// absent: forcing cannot make those requests meaningful.
pub const FORCEABLE_REFUSALS: &[&str] = &[
    "custody_unresolved",
    "supervised_workload",
    "owner_live",
    "active_claim",
    "not_owned",
    "already_owned",
    "clearance_required",
    "nothing_to_recover",
    "stale_generation",
    "stale_confirmation",
    "revision_conflict",
    "revision_required",
    "stale_invocation",
    "busy",
    "not_linked",
    "project_path_conflict",
    "project_moved",
    "project_identity_conflict",
    "workload_live",
];

/// Whether a refusal code (the text before the first `:`) can be forced.
pub fn is_forceable_refusal(code: &str) -> bool {
    FORCEABLE_REFUSALS.contains(&code.split(':').next().unwrap_or_default())
}

#[cfg(test)]
mod forceable_tests {
    use super::*;

    #[test]
    fn ownership_and_stale_refusals_are_forceable() {
        for code in [
            "custody_unresolved",
            "supervised_workload",
            "active_claim",
            "not_owned",
            "stale_generation",
            "stale_confirmation",
            "project_moved",
        ] {
            assert!(is_forceable_refusal(code), "{code}");
            assert!(
                is_forceable_refusal(&format!("{code}: some message")),
                "{code}"
            );
        }
    }

    #[test]
    fn identity_validation_and_quota_refusals_are_never_forceable() {
        for code in [
            "user_required",
            "agent_required",
            "system_required",
            "quota",
            "invalid_duration",
            "invalid_request_id",
            "idempotency_conflict",
            "unsupported_schema",
            "corrupt_catalog",
            "duplicate_physical_identity",
            "not_found",
            "",
        ] {
            assert!(!is_forceable_refusal(code), "{code}");
        }
    }
}
