//! Host side of workload custody: admits contained launches, observes their
//! end, and vouches for the interactive user. The catalog transitions live in
//! `ilium-core`; nothing here trusts a requester's claim about a workload.
use super::*;
use ilium_platform::resource_containment::{self as containment, UnitState};

/// Where a request came from, as the transport (not the requester) reports it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum RequestOrigin {
    /// Server-internal callers; no socket peer exists.
    #[default]
    InProcess,
    Socket(Option<u32>),
}

/// The reason this exact workload can no longer be running, if provable now.
fn observed_end(intent: &CustodyIntent, boot_id: &str) -> Option<WorkloadEndProof> {
    let supervision = intent.supervision.as_ref()?;
    let Some(activation) = &supervision.activation else {
        return Some(WorkloadEndProof::NeverActivated);
    };
    if activation.boot_id != boot_id {
        return Some(WorkloadEndProof::BootChanged);
    }
    match containment::unit_state(&activation.cgroup_path) {
        Ok(UnitState::Populated) => None,
        Ok(UnitState::Empty) => Some(WorkloadEndProof::UnitEmpty),
        Ok(UnitState::Removed) => Some(WorkloadEndProof::UnitRemoved),
        Err(error) => {
            tracing::warn!(unit = %supervision.unit, %error, "workload unit unobservable; custody stays fenced");
            None
        }
    }
}

/// Re-observes under the ledger lock; the submitted evidence only has to agree.
struct HostVerifier {
    boot_id: String,
}
impl CustodyProofVerifier for HostVerifier {
    fn verify_stopped(
        &self,
        resource: &ResourceId,
        reservation: &Reservation,
        intent: &CustodyIntent,
        evidence: &TerminalEvidence,
    ) -> bool {
        evidence.matches(resource, reservation, intent)
            && evidence.observed_boot_id == self.boot_id
            && observed_end(intent, &self.boot_id).is_some()
    }
}

/// Occupied grants the authority may be able to advance.
fn candidates(catalog: &ResourceCatalog, releasing: Option<&ReservationId>) -> Vec<ReservationId> {
    catalog
        .resources
        .values()
        .flat_map(|record| &record.reservations)
        .filter(|q| q.state.occupied())
        .filter(|q| {
            let stale = matches!(q.state, ReservationState::NeedsAttention { .. });
            q.custody.as_ref().is_some_and(|intent| {
                match (&intent.supervision, &intent.clearance) {
                    // A live owner's launch may still be on its way to admission,
                    // unless that owner is releasing the grant right now.
                    (Some(s), None) => s.activation.is_some() || stale || releasing == Some(&q.id),
                    // Cleared but not yet handed off, for example after a crash.
                    (Some(_), Some(CustodyClearance::Verified(_))) => stale,
                    _ => false,
                }
            })
        })
        .map(|q| q.id.clone())
        .collect()
}

/// Clears custody for every provably ended workload, then hands a stale grant
/// to the next waiter through the ordinary recovery transition. Both steps are
/// separately durable and repeatable.
pub(super) async fn reconcile(
    state: &ServerState,
    mut catalog: Catalog,
    now: &ResourceClock,
    eligibility: &Eligibility,
    releasing: Option<&ReservationId>,
) -> Result<Catalog, ResourceError> {
    // Computed inline: an idle pass must not take another worker's quota.
    let work = candidates(&catalog, releasing);
    for id in &work {
        // Earlier iterations may have changed the catalog.
        let Ok(reservation) = locate(&catalog, id).cloned() else {
            continue;
        };
        let reservation = &reservation;
        let Some(intent) = reservation.custody.clone() else {
            continue;
        };
        if !intent.cleared {
            let _access = catalog_access(state).await?;
            let path = service(state)?.path.clone();
            let cache = Arc::clone(&service(state)?.read_cache);
            let resource_id = reservation.resource_id.clone();
            let claim = reservation.clone();
            let clock = now.clone();
            let context = MutationContext {
                request_id: key(now),
                clock: now.clone(),
                actor: ResourceActor::System,
                expected_revision: None,
                eligibility: eligibility.value.clone(),
            };
            let cleared = io(state, move || {
                let Some(proof) = observed_end(&intent, &clock.boot_id) else {
                    return Ok(false);
                };
                let evidence =
                    TerminalEvidence::for_intent(&resource_id, &claim, &intent, proof, &clock);
                let verifier = HostVerifier {
                    boot_id: clock.boot_id.clone(),
                };
                match store::ResourceStore::new(path).and_then(|s| {
                    s.with_read_cache(cache).clear_verified_custody(
                        claim.id.clone(),
                        intent.ownership_generation,
                        evidence,
                        context,
                        &verifier,
                    )
                }) {
                    Ok(_) => Ok(true),
                    // Another server got there first.
                    Err(store::ResourceStoreError::Domain(error))
                        if error.code == "stale_generation" =>
                    {
                        Ok(true)
                    }
                    Err(error) => Err(store_error(error)),
                }
            })
            .await?;
            drop(_access);
            if !cleared.value {
                continue;
            }
            catalog = read(state).await?;
        }
        let still_stale = locate(&catalog, &reservation.id)
            .is_ok_and(|q| matches!(q.state, ReservationState::NeedsAttention { .. }));
        if still_stale {
            catalog = committed_catalog(
                commit(
                    state,
                    ResourceCommand::RecoverStaleOwner {
                        resource_id: reservation.resource_id.clone(),
                        reason: "Server verified that the stale owner's workload ended".into(),
                    },
                    MutationContext {
                        request_id: key(now),
                        clock: now.clone(),
                        actor: ResourceActor::System,
                        expected_revision: Some(catalog.revision),
                        eligibility: BTreeMap::new(),
                    },
                    Some(Arc::clone(eligibility)),
                )
                .await?,
            )
            .0;
        }
    }
    Ok(catalog)
}

/// Admits a launcher the kernel reports to be inside the prepared unit.
pub(super) async fn admit(
    state: &ServerState,
    catalog: &Catalog,
    now: &ResourceClock,
    origin: RequestOrigin,
    reservation_id: &ReservationId,
    ownership_generation: u64,
) -> Result<Catalog, ResourceError> {
    let RequestOrigin::Socket(Some(process_id)) = origin else {
        return Err(err(
            "admission",
            "The launcher process cannot be identified",
        ));
    };
    let unit = locate(catalog, reservation_id)?
        .custody
        .as_ref()
        .filter(|intent| intent.ownership_generation == ownership_generation)
        .and_then(|intent| intent.supervision.as_ref())
        .map(|supervision| supervision.unit.clone())
        .ok_or_else(|| err("admission", "No supervised launch awaits this grant"))?;
    let activation = io(state, move || {
        let cgroup_path =
            containment::process_unit_path(process_id, &unit).map_err(|e| err("admission", e))?;
        let proof = capture_resource_process(process_id).map_err(|e| err("admission", e))?;
        Ok(WorkloadActivation {
            cgroup_path,
            boot_id: proof.boot_id,
            process_id,
            process_started_at: proof.started_at,
        })
    })
    .await?;
    let committed = commit(
        state,
        ResourceCommand::ActivateSupervision {
            reservation_id: reservation_id.clone(),
            ownership_generation,
            activation: activation.value.clone(),
        },
        MutationContext {
            request_id: key(now),
            clock: now.clone(),
            actor: ResourceActor::System,
            expected_revision: None,
            eligibility: BTreeMap::new(),
        },
        Some(evidence(state, catalog).await?),
    )
    .await?;
    Ok(committed_catalog(committed).0)
}

/// An omitted pane number is only a claim. Refuse user authority to any socket
/// peer that is, or descends from, a coding agent. This prevents an agent from
/// taking the user path; same-user processes can still bypass it deliberately.
pub(super) async fn require_user_process(
    state: &ServerState,
    origin: RequestOrigin,
) -> Result<(), ResourceError> {
    let process_id = match origin {
        RequestOrigin::InProcess => return Ok(()),
        RequestOrigin::Socket(Some(process_id)) => process_id,
        RequestOrigin::Socket(None) => {
            return Err(err(
                "confirmation",
                "The requesting process cannot be identified",
            ))
        }
    };
    let agents: Vec<u32> = state
        .panes
        .read()
        .await
        .values()
        .filter_map(|pane| match pane {
            PaneResource::Terminal(runtime) => runtime.detected_agent_process_id,
            _ => None,
        })
        .collect();
    let refused = io(state, move || {
        containment::descends_from_agent(process_id, &agents).map_err(|e| err("confirmation", e))
    })
    .await?;
    if refused.value {
        return Err(err(
            "agent_refused",
            "This action needs the user; it was requested by a process of a coding agent",
        ));
    }
    Ok(())
}

/// A legacy record has no stop proof, but a process naming it proves it lives.
pub(super) async fn refuse_live_legacy_workload(
    state: &ServerState,
    catalog: &ResourceCatalog,
    origin: RequestOrigin,
    reservation_id: &ReservationId,
) -> Result<(), ResourceError> {
    let Some(intent) = locate(catalog, reservation_id)?.custody.clone() else {
        return Ok(());
    };
    let excluded = match origin {
        RequestOrigin::Socket(Some(process_id)) => vec![process_id],
        _ => Vec::new(),
    };
    let live = io(state, move || {
        containment::process_naming(&[&intent.workload_invocation_id, &intent.job_id], &excluded)
            .map_err(|e| err("observation", e))
    })
    .await?;
    if let Some(process_id) = live.value {
        return Err(err(
            "workload_live",
            format!("Process {process_id} still names the recorded workload"),
        ));
    }
    Ok(())
}
