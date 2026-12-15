//! Workload custody: server-owned supervision identity, terminal evidence and
//! the transitions that may lift the launch fence on an occupied grant.
use super::*;

/// Server-owned identity of one contained workload unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisedWorkload {
    /// Unique unit name chosen by the authority, never by the requester.
    pub unit: String,
    /// Absent until the authority has observed the unit holding the launcher.
    /// The launcher may not execute the workload before this is durable.
    pub activation: Option<WorkloadActivation>,
}
/// What the authority itself observed when it admitted the workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadActivation {
    pub cgroup_path: String,
    pub boot_id: String,
    pub process_id: u32,
    pub process_started_at: u64,
}
/// Why the whole workload unit can no longer be running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkloadEndProof {
    /// Admission never committed, so the workload was never executed.
    NeverActivated,
    /// The unit exists and holds no process, descendants included.
    UnitEmpty,
    /// The observed unit was removed; the kernel only removes empty units.
    UnitRemoved,
    /// The machine booted again since admission.
    BootChanged,
}
/// Durable proof that one exact workload ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalEvidence {
    pub resource_id: ResourceId,
    pub reservation_id: ReservationId,
    pub ownership_generation: u64,
    pub job_id: String,
    pub stage_id: String,
    pub workload_invocation_id: String,
    pub activation: Option<WorkloadActivation>,
    /// Boot in which the end was observed.
    pub observed_boot_id: String,
    pub observed_at_unix_millis: i64,
    pub proof: WorkloadEndProof,
}
impl TerminalEvidence {
    /// Evidence for exactly this grant and intent.
    pub fn for_intent(
        resource: &ResourceId,
        reservation: &Reservation,
        intent: &CustodyIntent,
        proof: WorkloadEndProof,
        clock: &ResourceClock,
    ) -> Self {
        Self {
            resource_id: resource.clone(),
            reservation_id: reservation.id.clone(),
            ownership_generation: intent.ownership_generation,
            job_id: intent.job_id.clone(),
            stage_id: intent.stage_id.clone(),
            workload_invocation_id: intent.workload_invocation_id.clone(),
            activation: intent
                .supervision
                .as_ref()
                .and_then(|s| s.activation.clone()),
            observed_boot_id: clock.boot_id.clone(),
            observed_at_unix_millis: clock.unix_millis,
            proof,
        }
    }
    /// Every identity must match, and the proof must be possible for the record.
    pub fn matches(
        &self,
        resource: &ResourceId,
        reservation: &Reservation,
        intent: &CustodyIntent,
    ) -> bool {
        let activation = intent
            .supervision
            .as_ref()
            .and_then(|s| s.activation.clone());
        let proof_fits = match intent.supervision.as_ref() {
            // A legacy record names no unit, so the only possible proof is that
            // the machine booted again since the grant it ran under.
            None => {
                self.proof == WorkloadEndProof::BootChanged
                    && reservation
                        .acquired_at
                        .as_ref()
                        .is_some_and(|at| at.boot_id != self.observed_boot_id)
            }
            Some(supervision) => match (&supervision.activation, self.proof) {
                (None, WorkloadEndProof::NeverActivated) => true,
                (Some(a), WorkloadEndProof::BootChanged) => a.boot_id != self.observed_boot_id,
                (Some(a), WorkloadEndProof::UnitEmpty | WorkloadEndProof::UnitRemoved) => {
                    a.boot_id == self.observed_boot_id
                }
                _ => false,
            },
        };
        proof_fits
            && &self.resource_id == resource
            && self.reservation_id == reservation.id
            && self.ownership_generation == intent.ownership_generation
            && self.job_id == intent.job_id
            && self.stage_id == intent.stage_id
            && self.workload_invocation_id == intent.workload_invocation_id
            && self.activation == activation
    }
}
/// How the fence on a grant was lifted. The two are never interchangeable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustodyClearance {
    /// The authority proved the workload ended.
    Verified(TerminalEvidence),
    /// A user attested the hardware is physically safe. Not termination proof.
    Operator {
        reason: String,
        operator: String,
        unix_millis: i64,
    },
}

/// Operator-facing explanation of one reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustodyStatus {
    /// This reservation holds the resource.
    pub occupies_resource: bool,
    /// Nobody holds the resource and its gate is open.
    pub resource_available: bool,
    /// Reservation currently holding the resource, whichever was asked about.
    pub occupant: Option<ReservationId>,
    pub owner_live: Option<bool>,
    pub workload_termination: &'static str,
    pub missing_evidence: Option<&'static str>,
    pub available_action: &'static str,
}

pub fn describe_custody(record: &ResourceRecord, reservation: &Reservation) -> CustodyStatus {
    let occupant = record.reservations.iter().find(|q| q.state.occupied());
    let occupies = reservation.state.occupied();
    let stale = matches!(reservation.state, ReservationState::NeedsAttention { .. });
    let intent = reservation.custody.as_ref();
    let unresolved = intent.is_some_and(|i| !i.cleared);
    let (termination, missing) = match intent {
        None => ("no_workload_registered", None),
        Some(i) if matches!(i.clearance, Some(CustodyClearance::Operator { .. })) => {
            ("operator_attested", None)
        }
        Some(i) if i.cleared => ("verified", None),
        Some(i) => match &i.supervision {
            None => (
                "unverified",
                Some(
                    "legacy custody record without a supervised workload: only a reboot or the user can clear it",
                ),
            ),
            Some(s) if s.activation.is_none() => (
                "unverified",
                Some("supervised launch not yet admitted or never started"),
            ),
            Some(_) => (
                "unverified",
                Some("supervised unit not yet proven empty or removed"),
            ),
        },
    };
    let legacy = unresolved && intent.is_some_and(|i| i.supervision.is_none());
    let action = match (occupies, stale) {
        (false, _) => "none",
        (true, false) if unresolved && legacy => "user_force_take_back",
        (true, false) if unresolved => "wait_for_workload_end_or_user_force",
        (true, false) => "owner_release",
        (true, true) if legacy => "operator_physical_clearance",
        (true, true) if unresolved => "wait_for_workload_end_or_user_force",
        (true, true) => "recover",
    };
    CustodyStatus {
        occupies_resource: occupies,
        resource_available: occupant.is_none() && record.gate == ResourceGate::Open,
        occupant: occupant.map(|q| q.id.clone()),
        owner_live: occupies.then_some(!stale),
        workload_termination: termination,
        missing_evidence: missing,
        available_action: action,
    }
}
