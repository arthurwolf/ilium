//! A simulated USB board whose owner exits while custody is registered.
use super::*;

const BOARD: &str = "usb-board";

fn identity(name: &str) -> AgentIdentity {
    AgentIdentity {
        project_id: "project".into(),
        session_id: "session".into(),
        pane_id: crate::NodeId(1),
        runtime_generation: "runtime".into(),
        invocation_id: InvocationId(name.into()),
        label: name.into(),
    }
}
fn context(catalog: &ResourceCatalog, n: i64, actor: ResourceActor) -> MutationContext {
    MutationContext {
        force: false,
        request_id: RequestId(format!("{n}:request")),
        clock: ResourceClock {
            unix_millis: n,
            monotonic_millis: n as u64,
            boot_id: "boot".into(),
        },
        actor,
        expected_revision: Some(catalog.revision),
        eligibility: ["a", "b", "c"]
            .map(|name| (InvocationId(name.into()), InvocationEligibility::Live))
            .into(),
    }
}
fn agent(name: &str) -> ResourceActor {
    ResourceActor::Agent(identity(name))
}
fn run(
    c: &ResourceCatalog,
    command: ResourceCommand,
    n: i64,
    actor: ResourceActor,
) -> Result<ResourceCatalog, &'static str> {
    apply_resource_command(c, command, &context(c, n, actor))
        .map(|t| t.catalog)
        .map_err(|e| &*e.code.leak())
}
/// Owner "a" holds the board; "b" and "c" wait.
fn board() -> ResourceCatalog {
    let create = ResourceCommand::Create {
        definition: ResourceDefinition {
            policy: ResourcePolicy::ExclusiveFifo,
            created_at_unix_millis: 0,
            updated_at_unix_millis: 0,
            id: BOARD.into(),
            title: "Simulated USB board".into(),
            kind: "usb-board".into(),
            physical_identity: Some("USB 0000:0000 simulated".into()),
            description: String::new(),
            rules: String::new(),
            definition_revision: 0,
            archived: false,
        },
        link: ProjectResourceLink {
            created_at_unix_millis: 0,
            project_id: "project".into(),
            resource_id: BOARD.into(),
            slug: "board".into(),
            project_path: "/project".into(),
            desired_instruction_revision: 0,
            sync_debt: None,
        },
    };
    let mut c = run(&ResourceCatalog::default(), create, 1, ResourceActor::User).unwrap();
    for (n, name) in [(2, "a"), (3, "b"), (4, "c")] {
        let reserve = ResourceCommand::Reserve {
            resource_id: BOARD.into(),
            reservation_id: name.into(),
            estimate_seconds: 60,
        };
        c = run(&c, reserve, n, agent(name)).unwrap();
    }
    c
}
fn claim<'a>(c: &'a ResourceCatalog, id: &str) -> &'a Reservation {
    c.resources[&BOARD.into()]
        .reservations
        .iter()
        .find(|q| q.id.0 == id)
        .unwrap()
}
fn owner_exits(c: &ResourceCatalog) -> ResourceCatalog {
    let exit = ResourceCommand::ReconcileInvocation {
        agent: identity("a"),
        evidence: InvocationEligibility::Dead,
    };
    run(c, exit, 20, ResourceActor::System).unwrap()
}
fn registered() -> ResourceCatalog {
    let register = ResourceCommand::RegisterCustody {
        reservation_id: "a".into(),
        ownership_generation: 1,
        job_id: "rollback".into(),
        stage_id: "amoled".into(),
        workload_invocation_id: "worker".into(),
    };
    run(&board(), register, 10, agent("a")).unwrap()
}
fn supervised() -> ResourceCatalog {
    let prepare = ResourceCommand::PrepareSupervision {
        reservation_id: "a".into(),
        ownership_generation: 1,
    };
    let c = run(&board(), prepare, 10, agent("a")).unwrap();
    let activate = ResourceCommand::ActivateSupervision {
        reservation_id: "a".into(),
        ownership_generation: 1,
        activation: WorkloadActivation {
            cgroup_path: "/user.slice/unit.scope".into(),
            boot_id: "boot".into(),
            process_id: 42,
            process_started_at: 7,
        },
    };
    run(&c, activate, 11, ResourceActor::System).unwrap()
}
/// Stands in for a host that observed the unit empty.
struct Observed;
impl CustodyProofVerifier for Observed {
    fn verify_stopped(
        &self,
        _: &ResourceId,
        _: &Reservation,
        _: &CustodyIntent,
        _: &TerminalEvidence,
    ) -> bool {
        true
    }
}
fn evidence(c: &ResourceCatalog) -> TerminalEvidence {
    let q = claim(c, "a");
    TerminalEvidence::for_intent(
        &BOARD.into(),
        q,
        q.custody.as_ref().unwrap(),
        WorkloadEndProof::UnitRemoved,
        &context(c, 30, ResourceActor::System).clock,
    )
}
fn clear(
    c: &ResourceCatalog,
    evidence: TerminalEvidence,
    verifier: Option<&dyn CustodyProofVerifier>,
    n: i64,
) -> Result<ResourceCatalog, &'static str> {
    let command = ResourceCommand::ClearCustody {
        reservation_id: "a".into(),
        ownership_generation: 1,
        evidence: Box::new(evidence),
    };
    apply_resource_command_with_verifier(
        c,
        command,
        &context(c, n, ResourceActor::System),
        verifier,
    )
    .map(|t| t.catalog)
    .map_err(|e| &*e.code.leak())
}
fn recover(
    c: &ResourceCatalog,
    n: i64,
    actor: ResourceActor,
) -> Result<ResourceCatalog, &'static str> {
    let command = ResourceCommand::RecoverStaleOwner {
        resource_id: BOARD.into(),
        reason: "checked".into(),
    };
    run(c, command, n, actor)
}
fn operator_clear(
    c: &ResourceCatalog,
    id: &str,
    generation: u64,
    actor: ResourceActor,
) -> Result<ResourceCatalog, &'static str> {
    let command = ResourceCommand::OperatorClearCustody {
        resource_id: BOARD.into(),
        reservation_id: id.into(),
        ownership_generation: generation,
        reason: "board inspected".into(),
    };
    run(c, command, c.revision as i64 + 40, actor)
}

#[test]
fn exited_owner_with_registered_custody_stays_stuck() {
    let c = owner_exits(&registered());
    assert_eq!(recover(&c, 30, agent("b")), Err("custody_unresolved"));
    assert_eq!(
        recover(&c, 30, ResourceActor::User),
        Err("custody_unresolved")
    );
    let status = describe_custody(&c.resources[&BOARD.into()], claim(&c, "a"));
    assert!(status.occupies_resource && !status.resource_available);
    assert_eq!(status.owner_live, Some(false));
    assert_eq!(status.available_action, "operator_physical_clearance");
    assert!(status.missing_evidence.unwrap().contains("legacy"));
}
#[test]
fn verified_evidence_clears_and_stale_recovery_promotes_one_waiter() {
    let c = owner_exits(&supervised());
    assert_eq!(clear(&c, evidence(&c), None, 31), Err("custody_unverified"));
    assert_eq!(
        recover(&c, 30, ResourceActor::System),
        Err("agent_or_user_required")
    );
    let c = clear(&c, evidence(&c), Some(&Observed), 31).unwrap();
    assert!(matches!(
        claim(&c, "a").custody.as_ref().unwrap().clearance,
        Some(CustodyClearance::Verified(_))
    ));
    // A crash here leaves a cleared, still stale grant that recovery finishes.
    let c: ResourceCatalog = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
    assert_eq!(
        clear(&c, evidence(&c), Some(&Observed), 34),
        Err("stale_generation")
    );
    let c = recover(&c, 32, ResourceActor::System).unwrap();
    assert_eq!(claim(&c, "b").state, ReservationState::Owned);
    assert_eq!(claim(&c, "c").state, ReservationState::Queued);
    assert_eq!(recover(&c, 33, agent("c")), Err("owner_live"));
}
#[test]
fn mismatched_evidence_is_rejected() {
    let c = supervised();
    let changes: [fn(&mut TerminalEvidence); 8] = [
        |e| e.resource_id = "other".into(),
        |e| e.reservation_id = "b".into(),
        |e| e.ownership_generation = 2,
        |e| e.job_id.push('x'),
        |e| e.stage_id.push('x'),
        |e| e.workload_invocation_id.push('x'),
        |e| e.activation.as_mut().unwrap().process_id += 1,
        |e| e.observed_boot_id = "other".into(),
    ];
    for change in changes {
        let mut wrong = evidence(&c);
        change(&mut wrong);
        assert_eq!(
            clear(&c, wrong, Some(&Observed), 31),
            Err("evidence_mismatch")
        );
    }
}
#[test]
fn live_owner_keeps_resource_after_verified_end_and_releases_normally() {
    let c = supervised();
    let release = ResourceCommand::Release {
        reservation_id: "a".into(),
        ownership_generation: 1,
    };
    assert_eq!(
        run(&c, release.clone(), 30, agent("a")),
        Err("custody_unresolved")
    );
    let c = clear(&c, evidence(&c), Some(&Observed), 31).unwrap();
    assert_eq!(claim(&c, "a").state, ReservationState::Owned);
    let c = run(&c, release, 32, agent("a")).unwrap();
    assert_eq!(claim(&c, "b").state, ReservationState::Owned);
}
#[test]
fn operator_clearance_touches_only_the_confirmed_stale_legacy_grant() {
    let stuck = owner_exits(&registered());
    let user = ResourceActor::User;
    assert_eq!(
        operator_clear(&stuck, "a", 1, agent("b")),
        Err("user_required")
    );
    assert_eq!(
        operator_clear(&stuck, "a", 9, user.clone()),
        Err("stale_generation")
    );
    assert_eq!(
        operator_clear(&stuck, "b", 0, user.clone()),
        Err("stale_generation")
    );
    assert_eq!(
        operator_clear(&owner_exits(&supervised()), "a", 1, user.clone()),
        Err("supervised_workload")
    );
    assert_eq!(
        operator_clear(&registered(), "a", 1, user.clone()),
        Err("owner_live")
    );
    let c = operator_clear(&stuck, "a", 1, user.clone()).unwrap();
    assert!(matches!(
        claim(&c, "a").custody.as_ref().unwrap().clearance,
        Some(CustodyClearance::Operator { .. })
    ));
    assert_eq!(claim(&c, "b").state, ReservationState::Owned);
    assert_eq!(claim(&c, "c"), claim(&stuck, "c"));
    assert_eq!(operator_clear(&c, "a", 1, user), Err("stale_generation"));
}

fn forced(c: &ResourceCatalog, command: ResourceCommand) -> ResourceCatalog {
    let mut ctx = context(c, c.revision as i64 + 90, ResourceActor::User);
    ctx.force = true;
    ctx.expected_revision = None;
    let next = apply_resource_command(c, command, &ctx).unwrap().catalog;
    validate_resource_catalog(&next).unwrap();
    next
}
/// The grant generation has moved on since custody was registered.
fn aged(mut c: ResourceCatalog) -> ResourceCatalog {
    let record = c.resources.get_mut(&BOARD.into()).unwrap();
    record.next_generation += 5;
    for q in &mut record.reservations {
        if q.id.0 == "a" {
            q.ownership_generation += 5;
        }
    }
    c
}
#[test]
fn forced_actions_escape_every_stuck_grant_shape() {
    let revoke = ResourceCommand::Revoke {
        reservation_id: "a".into(),
        reason: "stuck".into(),
    };
    let confirm = ResourceCommand::ConfirmClear {
        resource_id: BOARD.into(),
        reason: "checked".into(),
    };
    for stuck in [
        owner_exits(&registered()),
        owner_exits(&supervised()),
        supervised(),
    ] {
        let c = forced(&stuck, confirm.clone());
        assert!(matches!(
            claim(&c, "a").state,
            ReservationState::Revoked { .. }
        ));
        assert_eq!(claim(&c, "b").state, ReservationState::Owned);
        let c = forced(&stuck, revoke.clone());
        assert!(claim(&c, "a").custody.as_ref().unwrap().cleared);
        assert_eq!(claim(&c, "b").state, ReservationState::Queued);
    }
    // A legacy record whose generation lags its grant.
    let c = forced(&aged(owner_exits(&registered())), confirm);
    assert_eq!(claim(&c, "b").state, ReservationState::Owned);
}
#[test]
fn only_the_user_can_force() {
    let c = supervised();
    for actor in [agent("a"), ResourceActor::System] {
        let mut ctx = context(&c, 90, actor);
        ctx.force = true;
        let command = ResourceCommand::Release {
            reservation_id: "a".into(),
            ownership_generation: 1,
        };
        let refusal = apply_resource_command(&c, command, &ctx).unwrap_err();
        assert_eq!(refusal.code, "user_required");
    }
}
#[test]
fn a_reboot_proves_a_legacy_workload_ended() {
    for stuck in [owner_exits(&registered()), aged(owner_exits(&registered()))] {
        let q = claim(&stuck, "a");
        let intent = q.custody.as_ref().unwrap();
        let mut clock = context(&stuck, 50, ResourceActor::System).clock;
        let proof = |clock: &ResourceClock| {
            TerminalEvidence::for_intent(
                &BOARD.into(),
                q,
                intent,
                WorkloadEndProof::BootChanged,
                clock,
            )
        };
        assert!(!proof(&clock).matches(&BOARD.into(), q, intent));
        clock.boot_id = "next-boot".into();
        let command = ResourceCommand::ClearCustody {
            reservation_id: "a".into(),
            ownership_generation: intent.ownership_generation,
            evidence: Box::new(proof(&clock)),
        };
        let c = apply_resource_command_with_verifier(
            &stuck,
            command,
            &context(&stuck, 51, ResourceActor::System),
            Some(&Observed),
        )
        .unwrap()
        .catalog;
        validate_resource_catalog(&c).unwrap();
        assert!(claim(&c, "a").custody.as_ref().unwrap().cleared);
    }
}
