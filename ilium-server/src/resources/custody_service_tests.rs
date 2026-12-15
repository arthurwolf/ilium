//! Server reconciliation of workload custody against a simulated board. Unit
//! state is read from the real cgroup tree; no device or systemd unit is used.
use super::service_tests::*;
use super::*;

fn apply(f: &Fixture, command: ResourceCommand, actor: ResourceActor) {
    let now = clock().unwrap();
    store(f)
        .transact(
            command,
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor,
                expected_revision: None,
                eligibility: [
                    (
                        synthetic_agent(f).invocation_id,
                        InvocationEligibility::Live,
                    ),
                    (waiter(f).invocation_id, InvocationEligibility::Live),
                ]
                .into(),
            },
        )
        .unwrap();
}
fn waiter(f: &Fixture) -> AgentIdentity {
    let mut agent = synthetic_agent(f);
    agent.invocation_id = "synthetic-waiter".into();
    agent
}
/// An owned grant and one waiter.
async fn board(f: &Fixture) {
    create(f).await;
    reserve_synthetic(f);
    apply(
        f,
        ResourceCommand::Reserve {
            resource_id: "test-gpu".into(),
            reservation_id: "waiting-claim".into(),
            estimate_seconds: 60,
        },
        ResourceActor::Agent(waiter(f)),
    );
}
fn launch(f: &Fixture, cgroup_path: &str, boot_id: &str) {
    apply(
        f,
        ResourceCommand::PrepareSupervision {
            reservation_id: "synthetic-claim".into(),
            ownership_generation: 1,
        },
        ResourceActor::Agent(synthetic_agent(f)),
    );
    apply(
        f,
        ResourceCommand::ActivateSupervision {
            reservation_id: "synthetic-claim".into(),
            ownership_generation: 1,
            activation: WorkloadActivation {
                cgroup_path: cgroup_path.into(),
                boot_id: boot_id.into(),
                process_id: 2,
                process_started_at: 1,
            },
        },
        ResourceActor::System,
    );
}
fn owner_exits(f: &Fixture) {
    apply(
        f,
        ResourceCommand::ReconcileInvocation {
            agent: synthetic_agent(f),
            evidence: InvocationEligibility::Dead,
        },
        ResourceActor::System,
    );
}
fn states(catalog: &ResourceCatalog) -> Vec<(String, bool, bool)> {
    catalog.resources[&"test-gpu".into()]
        .reservations
        .iter()
        .map(|q| {
            (
                q.id.0.clone(),
                q.state.occupied(),
                q.custody.as_ref().is_some_and(|intent| intent.cleared),
            )
        })
        .collect()
}
fn boot() -> String {
    clock().unwrap().boot_id
}
/// Promotion needs the waiter observed live; it has no real pane here.
fn settle(f: &Fixture) -> ResourceCatalog {
    apply(
        f,
        ResourceCommand::ReconcileEligibility,
        ResourceActor::System,
    );
    store(f).snapshot().unwrap()
}
const GONE: &str = "/ilium-test-absent.scope";
fn recovered() -> Vec<(String, bool, bool)> {
    vec![
        ("synthetic-claim".into(), false, true),
        ("waiting-claim".into(), true, false),
    ]
}

#[tokio::test]
async fn stale_grant_with_ended_unit_is_recovered_once_across_restart() {
    let first = fixture(None).await;
    board(&first).await;
    launch(&first, GONE, &boot());
    owner_exits(&first);
    let path = service(&first.state).unwrap().path.clone();
    // A second server incarnation on the same ledger holds no supervisor state.
    let restarted = fixture(Some(path)).await;
    drop(reconciled(&restarted.state).await.unwrap());
    assert_eq!(states(&settle(&first)), recovered());
    let revision = store(&first).snapshot().unwrap().revision;
    let (again, _) = reconciled(&restarted.state).await.unwrap();
    assert_eq!(states(&again), recovered());
    assert_eq!(again.revision, revision);
}
#[tokio::test]
async fn crash_between_clearance_and_recovery_is_finished_later() {
    let f = fixture(None).await;
    board(&f).await;
    launch(&f, GONE, &boot());
    owner_exits(&f);
    let now = clock().unwrap();
    let catalog = store(&f).snapshot().unwrap();
    let q = locate(&catalog, &"synthetic-claim".into()).unwrap();
    let intent = q.custody.clone().unwrap();
    let evidence = TerminalEvidence::for_intent(
        &"test-gpu".into(),
        q,
        &intent,
        WorkloadEndProof::UnitRemoved,
        &now,
    );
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
    store(&f)
        .clear_verified_custody(
            q.id.clone(),
            1,
            evidence,
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::System,
                expected_revision: None,
                eligibility: BTreeMap::new(),
            },
            &Observed,
        )
        .unwrap();
    drop(reconciled(&f.state).await.unwrap());
    assert_eq!(states(&settle(&f)), recovered());
}
#[tokio::test]
async fn changed_boot_proves_the_unit_ended() {
    let f = fixture(None).await;
    board(&f).await;
    launch(&f, GONE, "an-earlier-boot");
    owner_exits(&f);
    drop(reconciled(&f.state).await.unwrap());
    assert_eq!(states(&settle(&f)), recovered());
}
#[tokio::test]
async fn live_descendants_keep_the_fence() {
    let membership = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let own = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("cgroup v2 test host");
    assert_ne!(own, "/", "the test process must be inside a cgroup");
    let f = fixture(None).await;
    board(&f).await;
    launch(&f, own, &boot());
    owner_exits(&f);
    let (catalog, _) = reconciled(&f.state).await.unwrap();
    assert_eq!(
        states(&catalog),
        vec![
            ("synthetic-claim".into(), true, false),
            ("waiting-claim".into(), false, false),
        ]
    );
}
#[tokio::test]
async fn operator_clearance_needs_an_identified_user_process() {
    let f = fixture(None).await;
    board(&f).await;
    apply(
        &f,
        ResourceCommand::RegisterCustody {
            reservation_id: "synthetic-claim".into(),
            ownership_generation: 1,
            job_id: "legacy-job-7f3a".into(),
            stage_id: "legacy-stage".into(),
            workload_invocation_id: "legacy-invocation-9c1e".into(),
        },
        ResourceActor::Agent(synthetic_agent(&f)),
    );
    owner_exits(&f);
    let prepared = execute(
        &f.state,
        ResourceRequest::new(
            Some(f.project),
            ResourceOperation::PrepareRecovery {
                resource_id: "test-gpu".into(),
            },
        ),
    )
    .await
    .unwrap();
    let mut clear = request(
        &f,
        ResourceCommand::OperatorClearCustody {
            resource_id: "test-gpu".into(),
            reservation_id: "synthetic-claim".into(),
            ownership_generation: 1,
            reason: "board inspected".into(),
        },
    );
    clear.expected_revision = Some(prepared.catalog.revision);
    clear.recovery_token = prepared.recovery_token.clone();
    let refused = execute_from(&f.state, clear.clone(), RequestOrigin::Socket(None))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "confirmation");
    drop(execute(&f.state, clear.clone()).await.unwrap());
    assert_eq!(states(&settle(&f)), recovered());
    // The same request replays its receipt and moves nothing further.
    let replayed = execute(&f.state, clear).await.unwrap();
    assert_eq!(states(&replayed.catalog), recovered());
}
#[tokio::test]
async fn unverifiable_custody_registration_is_refused() {
    let f = fixture(None).await;
    board(&f).await;
    let before = store(&f).snapshot().unwrap().revision;
    let refused = execute(
        &f.state,
        request(
            &f,
            ResourceCommand::RegisterCustody {
                reservation_id: "synthetic-claim".into(),
                ownership_generation: 1,
                job_id: "job".into(),
                stage_id: "stage".into(),
                workload_invocation_id: "worker".into(),
            },
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "custody_provider_required");
    assert_eq!(store(&f).snapshot().unwrap().revision, before);
}
