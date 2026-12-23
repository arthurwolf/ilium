//! Isolated application-service acceptance. No real catalog, provider or device.
use super::*;
use crate::config::{DetectionConfig, NotificationsConfig};
use crate::state::ServerStateOptions;
pub(super) struct Fixture {
    // Read only by the Linux-only queue tests; elsewhere it just keeps the directory alive.
    #[cfg_attr(not(target_os = "linux"), expect(dead_code))]
    directory: tempfile::TempDir,
    pub(super) state: Arc<ServerState>,
    pub(super) project: NodeId,
    playback: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.playback.abort();
    }
}
pub(super) async fn fixture(shared: Option<PathBuf>) -> Fixture {
    let directory = store::durable_test_directory();
    let root = directory.path().canonicalize().unwrap();
    let (sound_requests, playback) = crate::sounds::spawn(
        Arc::new(crate::NoopSoundPlayer),
        crate::execution::test_general_client(),
    );
    let state = Arc::new(ServerState::new(ServerStateOptions {
        session_name: "resource-service-test".into(),
        session_cwd: root.clone(),
        home_dir: root.clone(),
        snapshot_path: root.join("session.json"),
        socket_path: root.join("session.sock"),
        detection_config: DetectionConfig::default(),
        notifications_config: NotificationsConfig::default(),
        sound_settings: crate::sounds::test_settings(ilium_sound::SoundSettings::default()),
        sound_requests,
        custom_signatures: Vec::new(),
        agent_debug_menu_enabled: false,
        progress_monitor_enabled: true,
    }));
    assert!(state
        .execution
        .set(crate::execution::ServerExecution::start().unwrap())
        .is_ok());
    assert!(state
        .resources
        .set(ResourceService {
            read_cache: Default::default(),
            catalog_access: Default::default(),
            path: shared.unwrap_or_else(|| root.join("isolated-ledger/catalog.json")),
            incarnation: uuid::Uuid::new_v4().to_string(),
            waits: Default::default(),
            changed: tokio::sync::watch::channel(0).0,
            confirmations: Default::default()
        })
        .is_ok());
    let project = state.tree.read().await.project_ids()[0];
    Fixture {
        directory,
        state,
        project,
        playback,
    }
}
fn definition() -> ResourceDefinition {
    ResourceDefinition {
        policy: ResourcePolicy::ExclusiveFifo,
        created_at_unix_millis: 0,
        updated_at_unix_millis: 0,
        id: "test-gpu".into(),
        title: "Test GPU".into(),
        kind: "gpu".into(),
        physical_identity: Some("test-device:gpu-serial".into()),
        description: "Synthetic isolated GPU descriptor".into(),
        rules: "Release after workloads finish".into(),
        definition_revision: 0,
        archived: false,
    }
}
// Linux-only helper: used only by the Linux-only resource queue tests.
#[cfg(target_os = "linux")]
fn link() -> ProjectResourceLink {
    ProjectResourceLink {
        created_at_unix_millis: 0,
        project_id: "overwritten-by-server".into(),
        resource_id: "test-gpu".into(),
        slug: "gpu".into(),
        project_path: "/overwritten-by-server".into(),
        desired_instruction_revision: 0,
        sync_debt: None,
    }
}
// Linux-only helper: used only by the Linux-only resource queue tests.
#[cfg(target_os = "linux")]
pub(super) fn request(f: &Fixture, command: ResourceCommand) -> ResourceRequest {
    let mut r = ResourceRequest::new(Some(f.project), ResourceOperation::Mutate(command));
    r.request_key = Some(key(&clock().unwrap()).0);
    r
}
// Linux-only helper: used only by the Linux-only resource queue tests.
#[cfg(target_os = "linux")]
pub(super) async fn create(f: &Fixture) -> ResourceMemory<ResourceReply> {
    execute(
        &f.state,
        request(
            f,
            ResourceCommand::Create {
                definition: definition(),
                link: link(),
            },
        ),
    )
    .await
    .unwrap()
}
// Linux-only helper: used only by the Linux-only resource queue tests.
#[cfg(target_os = "linux")]
pub(super) fn store(f: &Fixture) -> store::ResourceStore {
    store::ResourceStore::new(service(&f.state).unwrap().path.clone()).unwrap()
}
#[cfg(target_os = "linux")]
async fn snapshot_when_store_available(f: &Fixture) -> ResourceCatalog {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match store(f).snapshot() {
            Ok(catalog) => return catalog,
            Err(store::ResourceStoreError::Busy) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Err(error) => panic!("could not read resource catalog: {error}"),
        }
    }
}
#[cfg(target_os = "linux")]
async fn resource_snapshot_when_admitted(f: &Fixture) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match snapshot(&f.state).await {
            Ok(event) => {
                drop(event);
                return;
            }
            Err(error)
                if (error.code == "busy"
                    || (error.code == "admission" && error.message.contains("Busy")))
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(error) => panic!("resource snapshot was not admitted: {error}"),
        }
    }
}
// Linux-only helper: used only by the Linux-only resource queue tests.
#[cfg(target_os = "linux")]
pub(super) fn synthetic_agent(f: &Fixture) -> AgentIdentity {
    AgentIdentity {
        project_id: project_identity(f.directory.path()).unwrap(),
        session_id: "synthetic-provider-session".into(),
        pane_id: NodeId(77),
        runtime_generation: "synthetic-provider-runtime".into(),
        invocation_id: "synthetic-provider-invocation".into(),
        label: "Synthetic GPU owner".into(),
    }
}

// The fixture creates a reservation through the Linux durable ledger.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn restored_participant_navigation_requires_the_original_session_endpoint_and_pane() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    reserve_synthetic(&fixture);
    let pane = fixture
        .state
        .tree
        .write()
        .await
        .add_pane(
            fixture.project,
            "Restored agent",
            ilium_core::PaneContentKind::Terminal,
        )
        .unwrap();
    let mut catalog = store(&fixture).snapshot().unwrap();
    let claims = &mut catalog
        .resources
        .get_mut(&ResourceId::from("test-gpu"))
        .unwrap()
        .reservations;
    let claim = &mut claims[0];
    claim.agent.session_id = fixture.state.session_name.clone();
    claim.agent.pane_id = pane;
    claim.agent.label = "Restored agent".into();
    claim.agent.runtime_generation = uuid::Uuid::new_v4().to_string();
    claim.state = ReservationState::NeedsAttention {
        reason: "old invocation exited".into(),
    };
    let registry = service(&fixture.state).unwrap().path.parent().unwrap();
    std::fs::write(
        registry.join(format!("server-{}.json", claim.agent.runtime_generation)),
        serde_json::to_vec(&fixture.state.socket_path).unwrap(),
    )
    .unwrap();
    let expected = claim.id.clone();
    let mut foreign = claim.clone();
    foreign.id = "foreign-collision".into();
    foreign.agent.runtime_generation = uuid::Uuid::new_v4().to_string();
    std::fs::write(
        registry.join(format!("server-{}.json", foreign.agent.runtime_generation)),
        serde_json::to_vec(&fixture.directory.path().join("foreign.sock")).unwrap(),
    )
    .unwrap();
    claims.push(foreign);
    let mut missing = claims[0].clone();
    missing.id = "missing-endpoint".into();
    missing.agent.runtime_generation = uuid::Uuid::new_v4().to_string();
    claims.push(missing);
    let mut replaced = claims[0].clone();
    replaced.id = "replaced-pane".into();
    replaced.agent.label = "Different agent".into();
    claims.push(replaced);
    let mut wrong_session = claims[0].clone();
    wrong_session.id = "wrong-session".into();
    wrong_session.agent.session_id = "another-session".into();
    claims.push(wrong_session);
    let candidates = navigable_reservations(&fixture.state, &catalog)
        .await
        .unwrap();
    assert_eq!(&*candidates, &[expected]);
}

#[test]
fn resource_observation_changes_when_navigation_evidence_changes_without_a_catalog_edit() {
    let mut event = ServerEvent::ResourceSnapshot {
        catalog: ResourceCatalog::default(),
        clock: ResourceClock {
            unix_millis: 0,
            monotonic_millis: 0,
            boot_id: "fixture".into(),
        },
        local_invocations: Vec::new(),
        navigable_reservations: Vec::new(),
        active_waits: Vec::new(),
        wait_revision: 0,
    };
    let before = observation_signature(&event);
    if let ServerEvent::ResourceSnapshot {
        navigable_reservations,
        ..
    } = &mut event
    {
        navigable_reservations.push("restored-claim".into());
    }
    assert_ne!(before, observation_signature(&event));
}
// Linux-only helper: used only by the Linux-only resource queue tests.
#[cfg(target_os = "linux")]
pub(super) fn reserve_synthetic(f: &Fixture) {
    let now = clock().unwrap();
    let agent = synthetic_agent(f);
    store(f)
        .transact(
            ResourceCommand::Reserve {
                resource_id: "test-gpu".into(),
                reservation_id: "synthetic-claim".into(),
                estimate_seconds: 600,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::Agent(agent.clone()),
                expected_revision: None,
                eligibility: [(agent.invocation_id, InvocationEligibility::Live)].into(),
            },
        )
        .unwrap();
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn create_and_project_binding_roundtrip_durable_authority() {
    let f = fixture(None).await;
    let reply = create(&f).await;
    let persisted = store(&f).snapshot().unwrap();
    assert_eq!(reply.catalog.links, persisted.links);
    assert_eq!(
        persisted.links[0].project_id,
        project_identity(f.directory.path()).unwrap()
    );
    assert_eq!(persisted.links[0].resource_id, ResourceId::from("test-gpu"));
    assert!(!persisted.receipts.is_empty());
    assert!(reply.catalog.receipts.is_empty());
    let settings = std::fs::read_to_string(f.directory.path().join(".ilium/config.yaml")).unwrap();
    assert!(settings.contains("test-gpu"));
    assert!(settings.contains("resource synchronization"));
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn monitoring_records_a_committed_resource_snapshot_once() {
    let fixture = fixture(None).await;
    let quota = fixture.state.execution.get().unwrap().client.quota_group();
    assert!(fixture.state.events.initialize_journal(quota));
    create(&fixture).await;
    memory::publish(&fixture.state, snapshot(&fixture.state).await.unwrap()).unwrap();
    memory::publish(&fixture.state, snapshot(&fixture.state).await.unwrap()).unwrap();
    let log = fixture.state.events.monitoring.lock().unwrap();
    let events = log.read_after(0).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].kind,
        ilium_ipc::MonitoringEventKind::ResourceChanged
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn independent_project_services_share_one_catalog_binding() {
    let first = fixture(None).await;
    create(&first).await;
    let second = fixture(Some(service(&first.state).unwrap().path.clone())).await;
    execute(
        &second.state,
        request(&second, ResourceCommand::Link { link: link() }),
    )
    .await
    .unwrap();
    let shared = store(&first).snapshot().unwrap();
    assert_eq!(shared.resources.len(), 1);
    assert_eq!(shared.links.len(), 2);
    assert!(shared
        .links
        .iter()
        .any(|l| l.project_id == project_identity(first.directory.path()).unwrap()));
    assert!(shared
        .links
        .iter()
        .any(|l| l.project_id == project_identity(second.directory.path()).unwrap()));
    assert_eq!(store(&second).snapshot().unwrap(), shared);
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn connected_server_discovers_first_external_project_link() {
    let fixture = fixture(None).await;
    let quota = fixture.state.execution.get().unwrap().client.quota_group();
    assert!(fixture.state.events.initialize_journal(quota));
    let _connected_client = fixture.state.events.subscribe_shared();
    let subscriber = fixture.state.events.subscribe_ordered().unwrap();
    let observer = spawn(Arc::clone(&fixture.state));

    // Observe the empty initial scan before simulating another server's commit.
    let initial = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let received = subscriber.recv().await.unwrap().unwrap();
            match received.event() {
                ServerEvent::ResourceSnapshot { catalog, .. } if catalog.links.is_empty() => {
                    break received;
                }
                ServerEvent::ResourceObservationFailed { .. } => {
                    subscriber.acknowledge(received.sequence).unwrap();
                }
                event => panic!("expected an empty resource snapshot, got {event:?}"),
            }
        }
    })
    .await
    .expect("observer did not publish its initial resource snapshot");
    assert!(
        matches!(initial.event(),ServerEvent::ResourceSnapshot{catalog,..} if catalog.links.is_empty())
    );
    subscriber.acknowledge(initial.sequence).unwrap();

    let mut external_link = link();
    external_link.project_id = project_identity(fixture.directory.path()).unwrap();
    external_link.project_path = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now = clock().unwrap();
    store(&fixture)
        .transact(
            ResourceCommand::Create {
                definition: definition(),
                link: external_link,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::User,
                expected_revision: None,
                eligibility: BTreeMap::new(),
            },
        )
        .unwrap();
    // Direct durable store mutation leaves this server's changed watch untouched.
    let updated = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let received = subscriber.recv().await.unwrap().unwrap();
            match received.event() {
                ServerEvent::ResourceSnapshot { catalog, .. } if catalog.links.len() == 1 => {
                    break received;
                }
                ServerEvent::ResourceSnapshot { .. }
                | ServerEvent::ResourceObservationFailed { .. } => {
                    subscriber.acknowledge(received.sequence).unwrap();
                }
                event => panic!("expected a resource snapshot update, got {event:?}"),
            }
        }
    })
    .await
    .expect("observer did not publish the external project link");
    let ServerEvent::ResourceSnapshot { catalog, .. } = updated.event() else {
        panic!("expected resource snapshot")
    };
    assert_eq!(catalog.links.len(), 1);
    assert_eq!(catalog.links[0].resource_id, ResourceId::from("test-gpu"));
    subscriber.acknowledge(updated.sequence).unwrap();
    observer.abort();
    let _ = observer.await;
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn unknown_live_observation_never_discards_occupied_claim() {
    let f = fixture(None).await;
    create(&f).await;
    reserve_synthetic(&f);
    let (catalog, _) = reconciled(&f.state).await.unwrap();
    assert_eq!(
        catalog.resources[&"test-gpu".into()].reservations[0].state,
        ReservationState::Owned
    );
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stale_interactive_recovery_token_cannot_clear_new_revision() {
    let f = fixture(None).await;
    create(&f).await;
    reserve_synthetic(&f);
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
    let mut edited = definition();
    edited.title = "Updated GPU description".into();
    execute(
        &f.state,
        request(&f, ResourceCommand::Edit { definition: edited }),
    )
    .await
    .unwrap();
    let mut clear = request(
        &f,
        ResourceCommand::ConfirmClear {
            resource_id: "test-gpu".into(),
            reason: "Synthetic interactive confirmation".into(),
        },
    );
    clear.expected_revision = Some(prepared.catalog.revision);
    clear.recovery_token = prepared.recovery_token.clone();
    let error = execute(&f.state, clear).await.unwrap_err();
    assert_eq!(error.code, "stale_confirmation");
    assert_eq!(
        store(&f).snapshot().unwrap().resources[&"test-gpu".into()].reservations[0].state,
        ReservationState::Owned
    );
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn headless_recovery_without_fresh_confirmation_is_refused() {
    let f = fixture(None).await;
    create(&f).await;
    reserve_synthetic(&f);
    let mut clear = request(
        &f,
        ResourceCommand::ConfirmClear {
            resource_id: "test-gpu".into(),
            reason: "No fresh interaction".into(),
        },
    );
    clear.expected_revision = Some(store(&f).snapshot().unwrap().revision);
    let error = execute(&f.state, clear).await.unwrap_err();
    assert_eq!(error.code, "confirmation");
    assert_eq!(
        store(&f).snapshot().unwrap().resources[&"test-gpu".into()].reservations[0].state,
        ReservationState::Owned
    );
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn public_mutation_cannot_forge_internal_eligibility() {
    let f = fixture(None).await;
    create(&f).await;
    let error = execute(&f.state, request(&f, ResourceCommand::ReconcileEligibility))
        .await
        .unwrap_err();
    assert_eq!(error.code, "system_required");
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn provider_validation_rejects_previous_server_incarnation() {
    let f = fixture(None).await;
    let agent = synthetic_agent(&f);
    let error = execute(
        &f.state,
        ResourceRequest::new(None, ResourceOperation::ValidateInvocation { agent }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "stale_invocation");
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn project_metadata_failure_retains_authority_and_records_sync_debt() {
    let f = fixture(None).await;
    std::fs::create_dir(f.directory.path().join(".ilium")).unwrap();
    std::fs::write(f.directory.path().join(".ilium/config.yaml"), "[malformed").unwrap();
    let reply = create(&f).await;
    assert!(reply
        .message
        .as_ref()
        .is_some_and(|message| message.contains("synchronization")));
    let catalog = store(&f).snapshot().unwrap();
    assert_eq!(catalog.resources.len(), 1);
    assert_eq!(catalog.links.len(), 1);
    assert!(catalog.links[0].sync_debt.is_some());
    assert_eq!(
        std::fs::read_to_string(f.directory.path().join(".ilium/config.yaml")).unwrap(),
        "[malformed"
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
// Final unlink has no surviving link on which to store projection debt.
// Reopening the affected project must still reconcile its empty binding set.
#[tokio::test]
async fn final_unlink_cleanup_failure_retries_after_project_state_restart() {
    let original = fixture(None).await;
    std::fs::write(
        original.directory.path().join("CLAUDE.md"),
        "Authored project policy\n",
    )
    .unwrap();
    drop(create(&original).await);
    let root = original.directory.path();
    let instructions = root.join("CLAUDE.md");
    let authored = std::fs::read_to_string(&instructions).unwrap();
    assert!(authored.contains("test-gpu"));
    let tree_path = root.join("restart-tree.json");
    std::fs::write(
        &tree_path,
        serde_json::to_vec(&*original.state.tree.read().await).unwrap(),
    )
    .unwrap();
    // A directory at an instruction target deterministically refuses writes.
    std::fs::remove_file(&instructions).unwrap();
    std::fs::create_dir(&instructions).unwrap();
    let reply = execute(
        &original.state,
        request(
            &original,
            ResourceCommand::Unlink {
                project_id: project_identity(root).unwrap(),
                resource_id: "test-gpu".into(),
            },
        ),
    )
    .await
    .unwrap();
    assert!(reply.catalog.links.is_empty());
    assert!(reply
        .message
        .as_deref()
        .unwrap()
        .contains("synchronization"));
    let shared = service(&original.state).unwrap().path.clone();
    let restarted = fixture(Some(shared)).await;
    *restarted.state.tree.write().await =
        serde_json::from_slice(&std::fs::read(&tree_path).unwrap()).unwrap();
    let paths = vec![root.to_string_lossy().into_owned()];
    let mut current = reconciled(&restarted.state).await.unwrap().0;
    assert!(
        repair_local_projections(&restarted.state, &mut current, &paths)
            .await
            .is_err(),
        "failed empty-link cleanup must retain a retry obligation"
    );
    std::fs::remove_dir(&instructions).unwrap();
    std::fs::write(&instructions, &authored).unwrap();
    repair_local_projections(&restarted.state, &mut current, &paths)
        .await
        .unwrap();
    let repaired = std::fs::read_to_string(&instructions).unwrap();
    assert!(
        !repaired.contains("test-gpu"),
        "removed resource instructions must not survive reopening"
    );
    assert!(repaired.starts_with("Authored project policy\n"));
    let settings: serde_norway::Value =
        serde_norway::from_str(&std::fs::read_to_string(root.join(".ilium/config.yaml")).unwrap())
            .unwrap();
    assert!(settings["resources"].as_sequence().unwrap().is_empty());
    let authoritative = store(&restarted).snapshot().unwrap();
    assert!(authoritative.links.is_empty());
    assert_eq!(
        authoritative.resources.len(),
        1,
        "repair must not delete the shared definition"
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
// Opening a project is observable even when its client disconnects before the
// resource observer ticks. No subscriber or waiter may be needed for cleanup.
#[tokio::test]
async fn final_unlink_cleanup_observes_new_project_while_idle() {
    let original = fixture(None).await;
    let instructions = original.directory.path().join("CLAUDE.md");
    std::fs::write(&instructions, "Authored project policy\n").unwrap();
    drop(create(&original).await);
    let stale = std::fs::read_to_string(&instructions).unwrap();
    let tree = serde_json::to_vec(&*original.state.tree.read().await).unwrap();
    drop(
        execute(
            &original.state,
            request(
                &original,
                ResourceCommand::Unlink {
                    project_id: project_identity(original.directory.path()).unwrap(),
                    resource_id: "test-gpu".into(),
                },
            ),
        )
        .await
        .unwrap(),
    );
    std::fs::write(&instructions, &stale).unwrap();
    let observer_fixture = fixture(Some(service(&original.state).unwrap().path.clone())).await;
    let initial = observer_fixture.directory.path().join("CLAUDE.md");
    std::fs::write(&initial, &stale).unwrap();
    assert!(!observer_fixture.state.events.has_subscribers());
    let observer = spawn(Arc::clone(&observer_fixture.state));
    async fn await_cleanup(path: &std::path::Path) {
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            loop {
                if std::fs::read_to_string(path).is_ok_and(|text| !text.contains("test-gpu")) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("idle resource observer did not remove stale instructions");
    }
    await_cleanup(&initial).await;
    // Initial cleanup proves the empty-link observer completed a cycle. Its
    // next cycle must notice this changed path even with no connected client.
    *observer_fixture.state.tree.write().await = serde_json::from_slice(&tree).unwrap();
    await_cleanup(&instructions).await;
    observer.abort();
    let _ = observer.await;
    assert!(!observer_fixture.state.events.has_subscribers());
    assert!(service(&observer_fixture.state)
        .unwrap()
        .waits
        .lock()
        .unwrap()
        .entries
        .is_empty());
    assert!(std::fs::read_to_string(&instructions)
        .unwrap()
        .starts_with("Authored project policy\n"));
    let settings: serde_norway::Value = serde_norway::from_str(
        &std::fs::read_to_string(original.directory.path().join(".ilium/config.yaml")).unwrap(),
    )
    .unwrap();
    assert!(settings["resources"].as_sequence().unwrap().is_empty());
    let authoritative = store(&observer_fixture).snapshot().unwrap();
    assert!(authoritative.links.is_empty());
    assert_eq!(authoritative.resources.len(), 1);
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn guarded_recovery_retry_reuses_receipt_after_token_consumed() {
    let f = fixture(None).await;
    create(&f).await;
    reserve_synthetic(&f);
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
    let mut revoke = request(
        &f,
        ResourceCommand::Revoke {
            reservation_id: "synthetic-claim".into(),
            reason: "Synthetic interactive recovery".into(),
        },
    );
    revoke.expected_revision = Some(prepared.catalog.revision);
    revoke.recovery_token = prepared.recovery_token.clone();
    let first = execute(&f.state, revoke.clone()).await.unwrap();
    let second = execute(&f.state, revoke).await.unwrap();
    assert!(second.result.as_ref().unwrap().reused);
    assert_eq!(first.catalog, second.catalog);
    assert!(store(&f).snapshot().unwrap().resources[&"test-gpu".into()].clearance_required);
}
#[tokio::test]
async fn duplicate_wait_guard_keeps_badge_until_last_waiter_disconnects() {
    let f = fixture(None).await;
    let reservation = ReservationId::from("duplicate-wait");
    service(&f.state)
        .unwrap()
        .waits
        .lock()
        .unwrap()
        .entries
        .insert(reservation.clone(), (NodeId(77), 2));
    let mut events = f.state.events.subscribe_owned();
    let first = WaitGuard {
        state: &f.state,
        pane: NodeId(77),
        reservation: reservation.clone(),
    };
    let second = WaitGuard {
        state: &f.state,
        pane: NodeId(77),
        reservation: reservation.clone(),
    };
    drop(first);
    assert_eq!(
        service(&f.state)
            .unwrap()
            .waits
            .lock()
            .unwrap()
            .entries
            .get(&reservation),
        Some(&(NodeId(77), 1))
    );
    assert!(events.try_recv().is_err());
    drop(second);
    assert!(!service(&f.state)
        .unwrap()
        .waits
        .lock()
        .unwrap()
        .entries
        .contains_key(&reservation));
    assert!(matches!(
        events.try_recv().unwrap(),
        ServerEvent::ResourceWaitChanged {
            pane_id: NodeId(77),
            reservation_id: None,
            ..
        }
    ));
}

#[test]
fn bounded_duplicate_wait_attachments_reject_without_changing_registry() {
    let mut registry = WaitRegistry::default();
    let reservation = ReservationId::from("bounded-wait");
    let pane = NodeId(77);
    assert!(registry.attach(reservation.clone(), pane).unwrap());
    for _ in 1..MAX_WAIT_ATTACHMENTS_PER_RESERVATION {
        assert!(!registry.attach(reservation.clone(), pane).unwrap());
    }
    let before = registry.entries.clone();
    let revision = registry.revision;
    assert_eq!(
        registry.attach(reservation.clone(), pane).unwrap_err().code,
        "capacity"
    );
    assert_eq!(registry.entries, before);
    assert_eq!(registry.revision, revision);
    assert_eq!(
        registry.attach(reservation, NodeId(78)).unwrap_err().code,
        "actor"
    );
    assert_eq!(registry.entries, before);
    assert_eq!(registry.revision, revision);
}
// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn shared_catalog_charge_survives_clones_and_retires_with_last_owner() {
    let f = fixture(None).await;
    drop(create(&f).await);
    let quota = f.state.execution.get().unwrap().client.quota_group();
    let before = quota.snapshot().worker_bytes;
    let catalog = read(&f.state).await.unwrap();
    let held = quota.snapshot().worker_bytes;
    assert!(
        held > before,
        "retained catalog must keep its allocation debit"
    );
    let shared = Arc::clone(&catalog);
    drop(catalog);
    assert_eq!(
        quota.snapshot().worker_bytes,
        held,
        "Arc clones share the same charge"
    );
    drop(shared);
    assert_eq!(
        quota.snapshot().worker_bytes,
        before,
        "last catalog owner retires the charge"
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
/// Distinct synthetic USB descriptors model two independently usable boards.
/// This exercises catalog coordination only; no USB device is accessed.
#[tokio::test]
async fn individual_usb_board_bindings_have_independent_ownership_and_queues() {
    let fixture = fixture(None).await;
    for name in ["alpha", "beta"] {
        let mut board = definition();
        board.id = ResourceId(format!("test-board-{name}"));
        board.title = format!("Synthetic USB board {name}");
        board.kind = "usb-board".into();
        board.physical_identity = Some(format!("synthetic-usb:{name}"));
        let mut binding = link();
        binding.resource_id = board.id.clone();
        binding.slug = format!("board-{name}");
        execute(
            &fixture.state,
            request(
                &fixture,
                ResourceCommand::Create {
                    definition: board,
                    link: binding,
                },
            ),
        )
        .await
        .unwrap();
    }
    let mut owner = synthetic_agent(&fixture);
    owner.label = "Synthetic board owner".into();
    let mut beta_owner = owner.clone();
    beta_owner.pane_id = NodeId(79);
    beta_owner.invocation_id = "synthetic-beta-owner".into();
    let mut queued = owner.clone();
    queued.pane_id = NodeId(78);
    queued.invocation_id = "synthetic-board-waiter".into();
    let mutate = |command: ResourceCommand, agent: AgentIdentity| {
        let now = clock().unwrap();
        store(&fixture)
            .transact(
                command,
                MutationContext {
                    force: false,
                    request_id: key(&now),
                    clock: now,
                    actor: ResourceActor::Agent(agent),
                    expected_revision: None,
                    eligibility: [
                        (owner.invocation_id.clone(), InvocationEligibility::Live),
                        (queued.invocation_id.clone(), InvocationEligibility::Live),
                        (
                            beta_owner.invocation_id.clone(),
                            InvocationEligibility::Live,
                        ),
                    ]
                    .into(),
                },
            )
            .unwrap()
    };
    for name in ["alpha", "beta"] {
        mutate(
            ResourceCommand::Reserve {
                resource_id: ResourceId(format!("test-board-{name}")),
                reservation_id: ReservationId(format!("board-{name}-owner")),
                estimate_seconds: 600,
            },
            if name == "alpha" {
                owner.clone()
            } else {
                beta_owner.clone()
            },
        );
    }
    mutate(
        ResourceCommand::Reserve {
            resource_id: "test-board-alpha".into(),
            reservation_id: "board-alpha-waiter".into(),
            estimate_seconds: 60,
        },
        queued.clone(),
    );
    let before = store(&fixture).snapshot().unwrap();
    let beta_before = before.resources[&"test-board-beta".into()].clone();
    let generation =
        before.resources[&"test-board-alpha".into()].reservations[0].ownership_generation;
    mutate(
        ResourceCommand::Release {
            reservation_id: "board-alpha-owner".into(),
            ownership_generation: generation,
        },
        owner.clone(),
    );
    let after = store(&fixture).snapshot().unwrap();
    assert_eq!(after.resources[&"test-board-beta".into()], beta_before);
    assert_eq!(
        after.resources[&"test-board-alpha".into()].reservations[1].state,
        ReservationState::Owned
    );
    let config =
        std::fs::read_to_string(fixture.directory.path().join(".ilium/config.yaml")).unwrap();
    assert!(config.contains("board-alpha"));
    assert!(config.contains("board-beta"));
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn reply_to_event_mapping_preserves_charge_until_payload_drop() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    let quota = fixture.state.execution.get().unwrap().client.quota_group();
    let baseline = quota.snapshot().worker_bytes;
    let reply = execute(
        &fixture.state,
        ResourceRequest::new(Some(fixture.project), ResourceOperation::Snapshot),
    )
    .await
    .unwrap();
    let held = quota.snapshot().worker_bytes;
    assert!(held > baseline);
    let event = reply.map(|reply| ServerEvent::ResourceResult {
        request_id: 51,
        result: Ok(Box::new(reply)),
    });
    assert_eq!(quota.snapshot().worker_bytes, held);
    assert!(matches!(
        event.value,
        ServerEvent::ResourceResult { request_id: 51, .. }
    ));
    drop(event);
    assert_eq!(quota.snapshot().worker_bytes, baseline);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn new_server_incarnation_cannot_clear_owner_while_synthetic_workload_lives() {
    struct Workload(std::process::Child);
    impl Drop for Workload {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    // This isolated process stands in for a workload that can outlive an agent.
    let mut workload = Workload(
        std::process::Command::new("/bin/sleep")
            .arg("600")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let process = capture_resource_process(workload.0.id()).unwrap();
    let original = fixture(None).await;
    drop(create(&original).await);
    let mut agent = synthetic_agent(&original);
    agent.runtime_generation = service(&original.state).unwrap().incarnation.clone();
    agent.session_id = original.state.session_name.clone();
    agent.invocation_id = InvocationId(format!(
        "{}:{}:{}:1",
        process.boot_id, process.process_id, process.started_at
    ));
    let now = clock().unwrap();
    store(&original)
        .transact(
            ResourceCommand::Reserve {
                resource_id: "test-gpu".into(),
                reservation_id: "surviving-workload-owner".into(),
                estimate_seconds: 1,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::Agent(agent.clone()),
                expected_revision: None,
                eligibility: [(agent.invocation_id.clone(), InvocationEligibility::Live)].into(),
            },
        )
        .unwrap();
    let path = service(&original.state).unwrap().path.clone();
    let restarted = fixture(Some(path)).await;
    let error = execute(
        &restarted.state,
        ResourceRequest::new(
            None,
            ResourceOperation::ValidateInvocation {
                agent: agent.clone(),
            },
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "stale_invocation");
    let (observed, _) = reconciled(&restarted.state).await.unwrap();
    let claim = &observed.resources[&"test-gpu".into()].reservations[0];
    assert_eq!(claim.state, ReservationState::Owned);
    assert_eq!(claim.agent, agent);
    assert!(workload.0.try_wait().unwrap().is_none());
    assert_eq!(
        store(&restarted).snapshot().unwrap().resources[&"test-gpu".into()].reservations[0].state,
        ReservationState::Owned
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn recovery_confirmation_from_previous_owner_cannot_revoke_after_handoff() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    reserve_synthetic(&fixture);
    let owner = synthetic_agent(&fixture);
    let mut waiter = owner.clone();
    waiter.pane_id = NodeId(78);
    waiter.invocation_id = "synthetic-next-owner".into();
    let now = clock().unwrap();
    let eligibility: BTreeMap<_, _> = [
        (owner.invocation_id.clone(), InvocationEligibility::Live),
        (waiter.invocation_id.clone(), InvocationEligibility::Live),
    ]
    .into();
    store(&fixture)
        .transact(
            ResourceCommand::Reserve {
                resource_id: "test-gpu".into(),
                reservation_id: "next-owner".into(),
                estimate_seconds: 60,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::Agent(waiter),
                expected_revision: None,
                eligibility: eligibility.clone(),
            },
        )
        .unwrap();
    let prepared = execute(
        &fixture.state,
        ResourceRequest::new(
            Some(fixture.project),
            ResourceOperation::PrepareRecovery {
                resource_id: "test-gpu".into(),
            },
        ),
    )
    .await
    .unwrap();
    let generation = store(&fixture).snapshot().unwrap().resources[&"test-gpu".into()].reservations
        [0]
    .ownership_generation;
    let now = clock().unwrap();
    store(&fixture)
        .transact(
            ResourceCommand::Release {
                reservation_id: "synthetic-claim".into(),
                ownership_generation: generation,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::Agent(owner),
                expected_revision: None,
                eligibility,
            },
        )
        .unwrap();
    let mut recovery = request(
        &fixture,
        ResourceCommand::Revoke {
            reservation_id: "synthetic-claim".into(),
            reason: "Stale synthetic confirmation".into(),
        },
    );
    recovery.expected_revision = Some(prepared.catalog.revision);
    recovery.recovery_token = prepared.recovery_token.clone();
    assert_eq!(
        execute(&fixture.state, recovery).await.unwrap_err().code,
        "stale_confirmation"
    );
    let persisted = store(&fixture).snapshot().unwrap();
    assert_eq!(
        persisted.resources[&"test-gpu".into()].reservations[1].state,
        ReservationState::Owned
    );
    assert!(!persisted.resources[&"test-gpu".into()].clearance_required);
}

#[test]
fn detail_projection_keeps_all_active_claims_and_latest_sixteen_terminal_claims() {
    let clock = ResourceClock {
        unix_millis: 1,
        monotonic_millis: 1,
        boot_id: "projection-test".into(),
    };
    let agent = AgentIdentity {
        project_id: "projection-project".into(),
        session_id: "projection-session".into(),
        pane_id: NodeId(1),
        runtime_generation: "projection-runtime".into(),
        invocation_id: "projection-invocation".into(),
        label: "Synthetic projection owner".into(),
    };
    let seed = Reservation {
        id: "projection-claim".into(),
        request_id: "1:projection".into(),
        resource_id: "test-gpu".into(),
        agent,
        ticket: 1,
        estimate_seconds: 60,
        requested_at: clock.clone(),
        acquired_at: None,
        terminal_at: None,
        state: ReservationState::Queued,
        ownership_generation: 0,
        acquisition_pending: false,
        custody: None,
    };
    let mut claims = Vec::new();
    for index in 0..24 {
        let mut terminal = seed.clone();
        terminal.id = ReservationId(format!("terminal-{index}"));
        terminal.ticket = index + 3;
        terminal.state = ReservationState::Released;
        terminal.terminal_at = Some(index as i64 + 2);
        claims.push(terminal);
    }
    let mut owner = seed.clone();
    owner.id = "active-owner".into();
    owner.state = ReservationState::Owned;
    owner.acquired_at = Some(clock);
    owner.ownership_generation = 1;
    let mut queued = seed.clone();
    queued.id = "active-waiter".into();
    queued.ticket = 2;
    queued.agent.pane_id = NodeId(2);
    queued.agent.invocation_id = "projection-waiter".into();
    claims.insert(0, owner.clone());
    claims.insert(3, queued.clone());
    let mut catalog = ResourceCatalog {
        revision: 24,
        boot_id: seed.requested_at.boot_id.clone(),
        ..Default::default()
    };
    let mut resource_definition = definition();
    resource_definition.definition_revision = 1;
    let record = ResourceRecord {
        definition: resource_definition,
        gate: ResourceGate::Open,
        clearance_required: false,
        next_ticket: 27,
        next_generation: 2,
        reservations: claims,
    };
    catalog.resources.insert("test-gpu".into(), record.clone());
    let mut attention = record;
    attention.definition.id = "attention-resource".into();
    attention.definition.physical_identity = None;
    let mut stale = seed;
    stale.id = "active-attention".into();
    stale.resource_id = attention.definition.id.clone();
    stale.state = ReservationState::NeedsAttention {
        reason: "Synthetic stale owner".into(),
    };
    stale.agent.pane_id = NodeId(3);
    stale.agent.invocation_id = "projection-stale-owner".into();
    stale.acquired_at = owner.acquired_at.clone();
    stale.ownership_generation = 1;
    attention.reservations = vec![stale.clone()];
    catalog
        .resources
        .insert(attention.definition.id.clone(), attention);
    catalog.receipts.insert(
        "1:projection".into(),
        MutationReceipt {
            command: ResourceCommand::SetGate {
                resource_id: "test-gpu".into(),
                gate: ResourceGate::Open,
            },
            actor: ResourceActor::User,
            result: ResourceCommandResult {
                resource_id: Some("test-gpu".into()),
                reservation_id: None,
                revision: 1,
                reused: false,
            },
            created_at: 1,
        },
    );
    for (resource, slug) in [("test-gpu", "gpu"), ("attention-resource", "attention")] {
        catalog.links.push(ProjectResourceLink {
            created_at_unix_millis: 0,
            project_id: "projection-project".into(),
            resource_id: resource.into(),
            slug: slug.into(),
            project_path: "/synthetic-projection".into(),
            desired_instruction_revision: 1,
            sync_debt: None,
        });
    }
    validate_resource_catalog(&catalog).unwrap();
    let projected = projection(catalog);
    assert!(projected.receipts.is_empty());
    let claims = &projected.resources[&"test-gpu".into()].reservations;
    assert_eq!(claims.len(), 18);
    assert!(claims.contains(&owner));
    assert!(claims.contains(&queued));
    let terminal: Vec<_> = claims
        .iter()
        .filter(|claim| !claim.state.active())
        .map(|claim| claim.id.clone())
        .collect();
    assert_eq!(
        terminal,
        (8..24)
            .map(|index| ReservationId(format!("terminal-{index}")))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        projected.resources[&"attention-resource".into()].reservations,
        vec![stale]
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn late_attach_snapshot_includes_deduplicated_waiters_and_revision() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    let reservation = ReservationId::from("late-attaching-waiter");
    {
        let mut waits = service(&fixture.state).unwrap().waits.lock().unwrap();
        waits.revision = 9;
        waits.entries.insert(reservation.clone(), (NodeId(77), 2));
    }
    let event = snapshot(&fixture.state).await.unwrap();
    let ServerEvent::ResourceSnapshot {
        active_waits,
        wait_revision,
        ..
    } = &event.value
    else {
        panic!("expected resource snapshot")
    };
    assert_eq!(*wait_revision, 9);
    assert_eq!(active_waits, &vec![(NodeId(77), reservation)]);
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn full_active_claim_capacity_crosses_admitted_snapshot_transport() {
    let fixture = fixture(None).await;
    let client = fixture.state.execution.get().unwrap().client.clone();
    let baseline = client.quota_group().snapshot().worker_bytes;
    let catalog = Arc::new(
        io(&fixture.state, || Ok(store::capacity_test_catalog()))
            .await
            .unwrap(),
    );
    let event = snapshot_from(&fixture.state, catalog, clock().unwrap())
        .await
        .unwrap();
    let (sender, mut receiver) = DirectEventSender::admitted_channel(1, client.clone());
    memory::send(&fixture.state, &sender, event).await.unwrap();
    let queued = receiver.recv_queued().await.unwrap();
    assert!(
        queued.producer_storage.is_some(),
        "transport retains the admitted producer envelope"
    );
    let decoded = io(&fixture.state, move || {
        let queued = queued;
        let frame = ilium_ipc::encode_frame(&queued.event).map_err(|error| err("encode", error))?;
        let decoded: ServerEvent =
            ilium_ipc::decode_bounded_frame(&frame).map_err(|error| err("decode", error))?;
        drop(queued); // Keep producer custody until framing and bounded decoding finish.
        Ok(decoded)
    })
    .await
    .unwrap();
    let ServerEvent::ResourceSnapshot { catalog, .. } = &decoded.value else {
        panic!("expected snapshot")
    };
    assert_eq!(
        catalog
            .resources
            .values()
            .map(|resource| resource.reservations.len())
            .sum::<usize>(),
        8192
    );
    drop(decoded);
    drop(sender);
    drop(receiver);
    assert_eq!(
        client.quota_group().snapshot().worker_bytes,
        baseline,
        "snapshot and transport allocations retire with their owners"
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn lifecycle_history_survives_repository_reopen_and_acknowledgement_loss() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    reserve_synthetic(&fixture);
    let reopened = store::ResourceStore::new(store(&fixture).catalog_path()).unwrap();
    let before = reopened.snapshot().unwrap();
    assert!(before
        .history
        .iter()
        .any(|event| event.kind == ResourceLifecycleKind::Acquired));
    let now = clock().unwrap();
    let context = MutationContext {
        force: false,
        request_id: key(&now),
        clock: now,
        actor: ResourceActor::Agent(synthetic_agent(&fixture)),
        expected_revision: None,
        eligibility: BTreeMap::new(),
    };
    let command = ResourceCommand::Release {
        reservation_id: "synthetic-claim".into(),
        ownership_generation: 1,
    };
    let committed = reopened.transact(command.clone(), context.clone()).unwrap();
    let replay = store(&fixture).transact(command, context).unwrap();
    assert!(replay.result.reused);
    assert_eq!(committed.catalog.history, replay.catalog.history);
    assert_eq!(
        store(&fixture).snapshot().unwrap().history,
        committed.catalog.history
    );
    assert!(committed
        .catalog
        .history
        .iter()
        .any(|event| event.kind == ResourceLifecycleKind::Released));
}

/// A synthetic provider backed by a real, continuously ready PTY composer.
/// Detection metadata is explicitly installed; this is not provider detection proof.
#[cfg(target_os = "linux")]
async fn composer_fixture(fixture: &Fixture) -> (NodeId, PathBuf) {
    use sysinfo::{Pid, ProcessesToUpdate, System};
    let transcript = fixture.directory.path().join("composer-submissions.txt");
    let command=ilium_pty::PtyCommand::new("/bin/sh",fixture.directory.path(),24,160)
        .arg("-c").arg(r#"stty -echo; printf '\033[2J\033[H› '; while IFS= read -r line; do printf '%s\n' "$line" >> "$1"; printf '\033[2J\033[H› '; done"#)
        .arg("resource-composer-fixture").arg(transcript.to_string_lossy().into_owned());
    let session = ilium_pty::PtySession::spawn(command).unwrap();
    let process_id = session.process_id().unwrap();
    let mut screens = session.subscribe_screen_changed();
    let mut runtime = crate::pane::TerminalPaneRuntime::new(
        session,
        crate::pane::TerminalOrigin::Command("Synthetic resource composer".into()),
        None,
        std::time::Duration::from_secs(1),
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if runtime.session.try_screen_snapshot().is_some_and(|screen| {
                ilium_detect::is_agent_prompt_ready_at_cursor(
                    &ilium_core::AgentClass::Codex,
                    &screen.text,
                    screen.cursor_position.0,
                    screen.cursor_position.1,
                    &screen.dimmed_cells,
                )
            }) {
                break;
            }
            screens.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    // Capture identity only after the shell drew its prompt: right after spawn the
    // child may not have exec'd /bin/sh yet and still carry the test binary's name.
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(process_id)]), true);
    let process = system.process(Pid::from_u32(process_id)).unwrap();
    let identity = ilium_detect::AgentIdentity {
        class: ilium_core::AgentClass::Codex,
        pid: process_id,
        started_at_unix_seconds: process.start_time(),
        process_name: ilium_detect::identifying_process_names(process)
            .into_iter()
            .next()
            .unwrap(),
        matched_signature: "synthetic-composer".into(),
        process_tree_depth: 0,
    };
    runtime.adopt_agent_process(&identity).unwrap();
    runtime.detected_agent_process_id = Some(process_id);
    runtime.detected_agent_class = Some(ilium_core::AgentClass::Codex);
    runtime.detection_schedule.cached_identity = Some(identity);
    runtime.agent_input_available = true;
    let pane = fixture
        .state
        .tree
        .write()
        .await
        .add_pane(
            fixture.project,
            "Synthetic resource composer",
            ilium_core::PaneContentKind::Terminal,
        )
        .unwrap();
    fixture
        .state
        .tree
        .write()
        .await
        .set_pane_status(
            pane,
            ilium_core::PaneStatus::from_activity(
                ilium_core::AgentClass::Codex,
                ilium_core::AgentActivity::Idle,
                None,
            ),
        )
        .unwrap();
    fixture
        .state
        .panes
        .write()
        .await
        .insert(pane, PaneResource::Terminal(Box::new(runtime)));
    (pane, transcript)
}
#[cfg(target_os = "linux")]
async fn close_composer(fixture: &Fixture, pane: NodeId) {
    let runtime = fixture.state.panes.write().await.remove(&pane).unwrap();
    tokio::task::spawn_blocking(move || {
        if let PaneResource::Terminal(mut runtime) = runtime {
            runtime
                .session
                .shutdown_blocking(std::time::Duration::from_secs(5))
                .unwrap();
        }
    })
    .await
    .unwrap();
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn invocation_label_uses_bounded_pane_title_without_changing_identity() {
    let fixture = fixture(None).await;
    let (pane, _) = composer_fixture(&fixture).await;
    fixture
        .state
        .tree
        .write()
        .await
        .rename_node(pane, "Shared board worker", None, None)
        .unwrap();
    let ResourceActor::Agent(before) = actor(&fixture.state, Some(pane), fixture.directory.path())
        .await
        .unwrap()
    else {
        panic!("agent actor")
    };
    assert_eq!(before.label, "Shared board worker");
    fixture
        .state
        .tree
        .write()
        .await
        .rename_node(pane, "🧪".repeat(200), None, None)
        .unwrap();
    let ResourceActor::Agent(after) = actor(&fixture.state, Some(pane), fixture.directory.path())
        .await
        .unwrap()
    else {
        panic!("agent actor")
    };
    assert!(
        before.same_invocation(&after),
        "renaming is presentation, not an ownership change"
    );
    assert_eq!(after.label.chars().count(), 120);
    assert_eq!(after.label.len(), 480);
    close_composer(&fixture, pane).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn captured_actor_replaced_before_commit_cannot_mutate_authority() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    let (pane, _) = composer_fixture(&fixture).await;
    let captured = actor(&fixture.state, Some(pane), fixture.directory.path())
        .await
        .unwrap();
    // Deterministic boundary: capture completes, replacement occurs, then the
    // durable commit is attempted using the previously authenticated actor.
    {
        let mut panes = fixture.state.panes.write().await;
        let PaneResource::Terminal(runtime) = panes.get_mut(&pane).unwrap() else {
            panic!("terminal fixture")
        };
        runtime.agent_generation += 1;
    }
    let before = store(&fixture).snapshot().unwrap();
    let now = clock().unwrap();
    let result = commit(
        &fixture.state,
        ResourceCommand::Reserve {
            resource_id: "test-gpu".into(),
            reservation_id: "stale-captured-actor".into(),
            estimate_seconds: 60,
        },
        MutationContext {
            force: false,
            request_id: key(&now),
            clock: now,
            actor: captured,
            expected_revision: None,
            eligibility: BTreeMap::new(),
        },
        None,
    )
    .await;
    close_composer(&fixture, pane).await;
    assert_eq!(result.unwrap_err().code, "stale_invocation");
    assert_eq!(
        store(&fixture).snapshot().unwrap(),
        before,
        "neither queue, receipts nor lifecycle history may change"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ready_notice_is_once_per_grant_across_reconnect_snapshots_and_wait_retries() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    reserve_synthetic(&fixture);
    let (pane, transcript) = composer_fixture(&fixture).await;
    let ResourceActor::Agent(agent) = actor(&fixture.state, Some(pane), fixture.directory.path())
        .await
        .unwrap()
    else {
        panic!("agent actor")
    };
    let now = clock().unwrap();
    let claim = ReservationId::from("composer-ready-claim");
    store(&fixture)
        .transact(
            ResourceCommand::Reserve {
                resource_id: "test-gpu".into(),
                reservation_id: claim.clone(),
                estimate_seconds: 60,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::Agent(agent.clone()),
                expected_revision: None,
                eligibility: [(agent.invocation_id.clone(), InvocationEligibility::Live)].into(),
            },
        )
        .unwrap();
    assert_eq!(
        store(&fixture).snapshot().unwrap().resources[&"test-gpu".into()].reservations[1].state,
        ReservationState::Queued
    );
    let now = clock().unwrap();
    store(&fixture)
        .transact(
            ResourceCommand::Release {
                reservation_id: "synthetic-claim".into(),
                ownership_generation: 1,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::Agent(synthetic_agent(&fixture)),
                expected_revision: None,
                eligibility: [(agent.invocation_id.clone(), InvocationEligibility::Live)].into(),
            },
        )
        .unwrap();
    let mut observed = service(&fixture.state).unwrap().changed.subscribe();
    struct OwnedObserver(tokio::task::JoinHandle<()>);
    impl Drop for OwnedObserver {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut observer = OwnedObserver(spawn(Arc::clone(&fixture.state)));
    let mut stage = "waiting for the first observer refresh";
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        // The watch channel tracks catalog revisions, not every retry of a
        // same-revision agent notice, so transcript observation also needs a
        // bounded periodic wakeup.
        let mut notice_recheck = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            stage = "waiting for the ready notice or another catalog revision";
            tokio::select! {
                changed = observed.changed() => changed.unwrap(),
                _ = notice_recheck.tick() => {},
            }
            if std::fs::read_to_string(&transcript)
                .unwrap_or_default()
                .contains("Resource reservation composer-ready-claim acquired generation")
            {
                break;
            }
        }
        // Reconnect uses the same production snapshot boundary as late attach.
        for _ in 0..3 {
            stage = "requesting a reconnect snapshot";
            resource_snapshot_when_admitted(&fixture).await;
            stage = "waiting for the observer refresh after reconnect";
            observed.changed().await.unwrap();
        }
        stage = "reading the pending reservation state";
        let pending = snapshot_when_store_available(&fixture).await;
        assert!(
            pending.resources[&"test-gpu".into()]
                .reservations
                .iter()
                .find(|reservation| reservation.id == claim)
                .unwrap()
                .acquisition_pending,
            "a delivered hint is not acquisition acknowledgement"
        );
        for _ in 0..3 {
            stage = "waiting for the promoted reservation";
            let mut request = ResourceRequest::new(
                Some(fixture.project),
                ResourceOperation::Wait {
                    reservation_id: claim.clone(),
                },
            );
            request.pane_id = Some(pane);
            let (sender, _receiver) = DirectEventSender::channel(1);
            let admission_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let reply = loop {
                match wait(&fixture.state, &request, &sender).await {
                    Ok(reply) => break reply,
                    Err(error)
                        if error.code == "admission"
                            && error.message.contains("Busy")
                            && std::time::Instant::now() < admission_deadline =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Err(error) => panic!("resource wait failed: {error}"),
                }
            };
            assert_eq!(
                reply.reservation.as_ref().unwrap().state,
                ReservationState::Owned
            );
            let mut status = ResourceRequest::new(
                Some(fixture.project),
                ResourceOperation::Status {
                    reservation_id: claim.clone(),
                },
            );
            status.pane_id = Some(pane);
            stage = "checking status after the ready notice";
            drop(execute(&fixture.state, status).await.unwrap());
            stage = "waiting for the observer refresh after status";
            observed.changed().await.unwrap();
        }
        stage = "checking duplicate notice delivery";
        let submissions = std::fs::read_to_string(&transcript).unwrap();
        assert_eq!(
            submissions
                .matches("Resource reservation composer-ready-claim acquired generation")
                .count(),
            1,
            "ready composer must not receive duplicate grant notices"
        );
        assert!(
            !snapshot_when_store_available(&fixture).await.resources[&"test-gpu".into()]
                .reservations
                .iter()
                .find(|reservation| reservation.id == claim)
                .unwrap()
                .acquisition_pending
        );
    })
    .await;
    observer.0.abort();
    let _ = (&mut observer.0).await;
    close_composer(&fixture, pane).await;
    result.unwrap_or_else(|error| panic!("resource observer timed out while {stage}: {error}"));
}

#[tokio::test]
async fn wait_snapshot_vector_retains_lease_and_refuses_saturated_admission() {
    let fixture = fixture(None).await;
    let client = &fixture.state.execution.get().unwrap().client;
    let quota = client.quota_group();
    let baseline = quota.snapshot().worker_bytes;
    {
        let mut waits = service(&fixture.state).unwrap().waits.lock().unwrap();
        waits.revision = 12;
        for index in 0..64 {
            waits.entries.insert(
                ReservationId(format!("wait-allocation-{index}")),
                (NodeId(index + 1), 2),
            );
        }
    }
    let waiting = active_waits(&fixture.state).unwrap();
    assert_eq!(waiting.value.1.len(), 64);
    assert_eq!(waiting.value.0, 12);
    assert!(
        quota.snapshot().worker_bytes > baseline,
        "cloned waiter identities must retain an allocation lease"
    );
    drop(waiting);
    assert_eq!(quota.snapshot().worker_bytes, baseline);
    let available = quota.snapshot().limits.worker_bytes - baseline;
    let pressure = client.try_reserve_storage(available).unwrap();
    let error = active_waits(&fixture.state).unwrap_err();
    assert_eq!(error.code, "admission");
    assert_eq!(
        service(&fixture.state)
            .unwrap()
            .waits
            .lock()
            .unwrap()
            .entries
            .len(),
        64,
        "admission refusal must preserve authoritative wait registrations"
    );
    drop(pressure);
    assert_eq!(quota.snapshot().worker_bytes, baseline);
    drop(active_waits(&fixture.state).unwrap());
    assert_eq!(quota.snapshot().worker_bytes, baseline);
}

// These futures are constructed by every IPC request/attach, including when
// resources are disabled. Their inline size must not include the queue's full
// reconciliation and blocking-wait state machines.
#[tokio::test]
async fn resource_entry_futures_do_not_inflate_connection_stack() {
    fn future_bytes<F: std::future::Future>(_: impl FnOnce() -> F) -> usize {
        std::mem::size_of::<F>()
    }
    let fixture = fixture(None).await;
    let (sender, _receiver) = DirectEventSender::channel(1);
    let operation = || ResourceRequest::new(Some(fixture.project), ResourceOperation::Snapshot);
    let handle_bytes = future_bytes(|| handle(&fixture.state, 1, operation(), &sender));
    let attach_bytes = future_bytes(|| send_snapshot(&fixture.state, &sender));
    let inner_handle_bytes = future_bytes(|| handle_inner(&fixture.state, 1, operation(), &sender));
    let inner_attach_bytes = future_bytes(|| send_snapshot_inner(&fixture.state, &sender));
    let execute_bytes = future_bytes(|| execute(&fixture.state, operation()));
    let snapshot_bytes = future_bytes(|| snapshot(&fixture.state));
    let connection_handler_bytes = future_bytes(|| {
        crate::ipc::handlers::handle_request(
            &fixture.state,
            ilium_ipc::ClientRequest::Resource {
                request_id: 1,
                request: operation(),
            },
            &sender,
        )
    });
    eprintln!("resource async layout: entry={handle_bytes} attach={attach_bytes} inner_request={inner_handle_bytes} inner_attach={inner_attach_bytes} execute={execute_bytes} snapshot={snapshot_bytes} ipc_handler={connection_handler_bytes}");
    let pointer_envelope = 2 * std::mem::size_of::<usize>();
    assert!(
        handle_bytes <= pointer_envelope,
        "resource request workflow must be heap-backed, got {handle_bytes} inline bytes"
    );
    assert!(
        attach_bytes <= pointer_envelope,
        "resource attach workflow must be heap-backed, got {attach_bytes} inline bytes"
    );
    assert!(
        connection_handler_bytes <= pointer_envelope,
        "IPC request dispatch must be heap-backed, got {connection_handler_bytes} inline bytes"
    );
}

// Catalog reads must progress while unrelated logging/request results retain
// general-client capacity. Sharing its full result allowance deadlocked attach.
#[tokio::test]
async fn catalog_io_progresses_with_retained_general_results() {
    let fixture = fixture(None).await;
    let execution = fixture.state.execution.get().unwrap();
    let retained_general = execution
        .client
        .foundation
        .try_reserve(
            ilium_execution::Lane::Io,
            ilium_execution::JobCost {
                input_bytes: 0,
                result_bytes: 64 * 1024,
            },
        )
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        memory::io(&fixture.state, || {
            Ok(PathBuf::from("synthetic-catalog-read"))
        }),
    )
    .await
    .expect("catalog I/O must not wait for unrelated general results to be dropped")
    .unwrap();
    assert_eq!(result.value, PathBuf::from("synthetic-catalog-read"));
    assert!(execution.client.foundation.usage().result_bytes >= 64 * 1024);
    drop(result);
    drop(retained_general);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resource_instructions_do_not_wake_a_new_idle_agent() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    let (pane, transcript) = composer_fixture(&fixture).await;
    let mut observed = service(&fixture.state).unwrap().changed.subscribe();
    let observer = spawn(Arc::clone(&fixture.state));
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        for _ in 0..3 {
            resource_snapshot_when_admitted(&fixture).await;
            observed.changed().await.unwrap();
        }
    })
    .await
    .expect("resource observer did not complete its initial observations");
    observer.abort();
    let _ = observer.await;
    let submitted = std::fs::read_to_string(&transcript).unwrap_or_default();
    close_composer(&fixture, pane).await;
    assert!(
        submitted.is_empty(),
        "initial resource projection must not wake an idle agent: {submitted}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn instruction_notices_follow_metadata_revisions_without_queue_churn() {
    const NOTICE: &str = "Shared resource instructions changed.";
    async fn notice_count(transcript: &std::path::Path, expected: usize) {
        let mut recheck = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            recheck.tick().await;
            let count = std::fs::read_to_string(transcript)
                .unwrap_or_default()
                .matches(NOTICE)
                .count();
            assert!(count <= expected, "duplicate instruction notice: {count}");
            if count == expected {
                return;
            }
        }
    }
    struct OwnedObserver(tokio::task::JoinHandle<()>);
    impl Drop for OwnedObserver {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    let (pane, transcript) = composer_fixture(&fixture).await;
    let instructions = fixture.directory.path().join("CLAUDE.md");
    let mut observed = service(&fixture.state).unwrap().changed.subscribe();
    let mut observer = OwnedObserver(spawn(Arc::clone(&fixture.state)));
    let mut stage = "waiting for the initial projection";
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        for _ in 0..3 {
            resource_snapshot_when_admitted(&fixture).await;
            observed.changed().await.unwrap();
        }
        let original = std::fs::read(&instructions).unwrap();
        let original_modified = std::fs::metadata(&instructions)
            .unwrap()
            .modified()
            .unwrap();
        stage = "checking repeated reconnect snapshots and observer ticks";
        for _ in 0..3 {
            resource_snapshot_when_admitted(&fixture).await;
            observed.changed().await.unwrap();
        }
        assert_eq!(std::fs::read(&instructions).unwrap(), original);
        assert_eq!(
            std::fs::metadata(&instructions)
                .unwrap()
                .modified()
                .unwrap(),
            original_modified
        );
        assert_eq!(
            std::fs::read_to_string(&transcript)
                .unwrap_or_default()
                .matches(NOTICE)
                .count(),
            0
        );

        stage = "changing resource metadata";
        let mut edited = definition();
        edited.description = "Revised synthetic GPU instructions".into();
        edited.rules = "Revised advisory rules; release after cleanup".into();
        let edit = request(&fixture, ResourceCommand::Edit { definition: edited });
        loop {
            match execute(&fixture.state, edit.clone()).await {
                Ok(reply) => {
                    drop(reply);
                    break;
                }
                Err(error) if error.code == "admission" && error.message.contains("Busy") => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(error) => panic!("metadata edit failed: {error}"),
            }
        }
        stage = "waiting for the changed projection without waking the agent";
        for _ in 0..3 {
            resource_snapshot_when_admitted(&fixture).await;
            observed.changed().await.unwrap();
        }
        assert!(std::fs::read_to_string(&transcript)
            .unwrap_or_default()
            .is_empty());
        let mut latest = definition();
        latest.description = "Revised synthetic GPU instructions".into();
        latest.rules = "Latest advisory rules; release after cleanup".into();
        let edit = request(&fixture, ResourceCommand::Edit { definition: latest });
        loop {
            match execute(&fixture.state, edit.clone()).await {
                Ok(reply) => {
                    drop(reply);
                    break;
                }
                Err(error) if error.code == "admission" && error.message.contains("Busy") => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(error) => panic!("second metadata edit failed: {error}"),
            }
        }
        for _ in 0..3 {
            resource_snapshot_when_admitted(&fixture).await;
            observed.changed().await.unwrap();
        }
        assert!(std::fs::read_to_string(&transcript)
            .unwrap_or_default()
            .is_empty());
        assert!(
            crate::ipc::handlers::submit_terminal_text(
                &fixture.state,
                pane,
                "unsafe\nmultiline notification",
                ilium_ipc::PromptSubmissionSource::ProgressResult,
            )
            .await
            .is_err(),
            "the fixture does not support bracketed paste"
        );
        crate::ipc::handlers::submit_terminal_text(
            &fixture.state,
            pane,
            "An existing notification",
            ilium_ipc::PromptSubmissionSource::ProgressResult,
        )
        .await
        .unwrap();
        notice_count(&transcript, 1).await;
        let delivered = std::fs::read_to_string(&transcript).unwrap();
        assert!(delivered.contains("An existing notification"));
        assert!(delivered.contains("from Ilium, not the user"));
        assert!(delivered.contains("no reply or acknowledgement"));
        let revised = std::fs::read(&instructions).unwrap();
        assert_ne!(revised, original);
        let revised_text = std::str::from_utf8(&revised).unwrap();
        assert!(revised_text.contains("Revised synthetic GPU instructions"));
        assert!(revised_text.contains("Latest advisory rules; release after cleanup"));
        assert_eq!(
            revised_text
                .matches("<!-- ilium-agent-feature: resources")
                .count(),
            1
        );
        let revised_modified = std::fs::metadata(&instructions)
            .unwrap()
            .modified()
            .unwrap();
        let before_queue = snapshot_when_store_available(&fixture).await;
        assert!(
            before_queue.links[0].sync_debt.is_none(),
            "instruction synchronization debt after notice: {:?}",
            before_queue.links[0].sync_debt
        );

        stage = "reserving an owner and adding a queued participant";
        // Direct fixture actors keep grant-ready notices separate from the live
        // composer whose metadata-change notices this test observes.
        let owner = synthetic_agent(&fixture);
        let mut waiter = owner.clone();
        waiter.pane_id = NodeId(78);
        waiter.invocation_id = "synthetic-queued-invocation".into();
        waiter.label = "Synthetic queued participant".into();
        for (agent, reservation) in [(owner, "notice-owner"), (waiter, "notice-waiter")] {
            let now = clock().unwrap();
            let context = MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::Agent(agent.clone()),
                expected_revision: None,
                eligibility: [(agent.invocation_id.clone(), InvocationEligibility::Live)].into(),
            };
            let command = ResourceCommand::Reserve {
                resource_id: "test-gpu".into(),
                reservation_id: reservation.into(),
                estimate_seconds: 60,
            };
            loop {
                match store(&fixture).transact(command.clone(), context.clone()) {
                    Ok(_) => break,
                    Err(store::ResourceStoreError::Busy) => {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Err(error) => panic!("fixture reservation failed: {error}"),
                }
            }
        }
        let after_queue = snapshot_when_store_available(&fixture).await;
        let record = &after_queue.resources[&ResourceId::from("test-gpu")];
        assert_eq!(record.reservations.len(), 2);
        assert_eq!(record.reservations[0].state, ReservationState::Owned);
        assert_eq!(record.reservations[1].state, ReservationState::Queued);
        assert!(after_queue.revision > before_queue.revision);
        assert_eq!(
            after_queue.links[0].desired_instruction_revision,
            before_queue.links[0].desired_instruction_revision
        );
        stage = "checking queue-only revisions do not notify or rewrite instructions";
        for _ in 0..3 {
            resource_snapshot_when_admitted(&fixture).await;
            observed.changed().await.unwrap();
        }
        assert_eq!(std::fs::read(&instructions).unwrap(), revised);
        assert_eq!(
            std::fs::metadata(&instructions)
                .unwrap()
                .modified()
                .unwrap(),
            revised_modified
        );
        assert_eq!(
            std::fs::read_to_string(&transcript)
                .unwrap()
                .matches(NOTICE)
                .count(),
            1
        );
    })
    .await;
    observer.0.abort();
    let _ = (&mut observer.0).await;
    close_composer(&fixture, pane).await;
    result.unwrap_or_else(|error| {
        panic!(
            "instruction notice test timed out while {stage}: {error}; catalog: {:?}; instructions: {:?}; transcript: {:?}",
            store(&fixture).snapshot(),
            std::fs::read_to_string(&instructions),
            std::fs::read_to_string(&transcript)
        )
    });
}

// An unrelated admitted I/O capture must not starve catalog operations, even
// when another full conservative catalog capture cannot fit beside it.
#[tokio::test]
async fn catalog_io_progresses_with_retained_general_inputs() {
    let fixture = fixture(None).await;
    let execution = fixture.state.execution.get().unwrap();
    let retained_general = execution
        .client
        .foundation
        .try_reserve(
            ilium_execution::Lane::Io,
            ilium_execution::JobCost {
                input_bytes: 300 * 1024 * 1024,
                result_bytes: 0,
            },
        )
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        memory::io(&fixture.state, || {
            Ok(PathBuf::from("synthetic-catalog-read"))
        }),
    )
    .await
    .expect("catalog I/O must not wait for unrelated general inputs to be dropped")
    .unwrap();
    assert_eq!(result.value, PathBuf::from("synthetic-catalog-read"));
    assert!(execution.client.foundation.usage().input_bytes >= 300 * 1024 * 1024);
    drop(result);
    drop(retained_general);
}

// Cancelling an await must not release memory still owned by a physical worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_catalog_io_retains_workspace_until_worker_exits() {
    let fixture = fixture(None).await;
    let execution = fixture.state.execution.get().unwrap();
    let baseline = execution.client.quota_group().snapshot().worker_bytes;
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let state = Arc::clone(&fixture.state);
    let task = tokio::spawn(async move {
        memory::io(&state, move || {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            Ok(PathBuf::from("synthetic-cancelled-catalog"))
        })
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let retained = execution.client.quota_group().snapshot().worker_bytes;
    assert!(
        retained >= baseline + (286 + 128) * 1024 * 1024,
        "cancelled worker must retain full catalog scratch and result custody"
    );
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while execution.client.quota_group().snapshot().worker_bytes > baseline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("finished physical worker must retire scratch and result custody");
}

#[tokio::test(start_paused = true)]
async fn slow_observation_leaves_a_full_period_for_catalog_requests() {
    let period = std::time::Duration::from_secs(1);
    let mut interval = tokio::time::interval(period);
    interval.tick().await;
    tokio::time::advance(period * 5).await;
    finish_observation_cycle(&mut interval);
    assert!(tokio::time::timeout(period / 2, interval.tick())
        .await
        .is_err());
    tokio::time::advance(period / 2).await;
    assert!(
        tokio::time::timeout(std::time::Duration::ZERO, interval.tick())
            .await
            .is_ok()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attached_wait_survives_catalog_busy_until_grant_or_disconnect() {
    for disconnect in [false, true] {
        let fixture = fixture(None).await;
        drop(create(&fixture).await);
        let (owner_pane, _) = composer_fixture(&fixture).await;
        let ResourceActor::Agent(owner) =
            actor(&fixture.state, Some(owner_pane), fixture.directory.path())
                .await
                .unwrap()
        else {
            panic!("live owner actor")
        };
        let mut owner_request = request(
            &fixture,
            ResourceCommand::Reserve {
                resource_id: "test-gpu".into(),
                reservation_id: "busy-live-owner".into(),
                estimate_seconds: 600,
            },
        );
        owner_request.pane_id = Some(owner_pane);
        let owned = execute(&fixture.state, owner_request)
            .await
            .unwrap()
            .reservation
            .clone()
            .unwrap();
        assert_eq!(owned.state, ReservationState::Owned);
        let (pane, _) = composer_fixture(&fixture).await;
        let ResourceActor::Agent(agent) =
            actor(&fixture.state, Some(pane), fixture.directory.path())
                .await
                .unwrap()
        else {
            panic!("agent actor")
        };
        let claim = ReservationId::from("busy-attached-wait");
        let now = clock().unwrap();
        store(&fixture)
            .transact(
                ResourceCommand::Reserve {
                    resource_id: "test-gpu".into(),
                    reservation_id: claim.clone(),
                    estimate_seconds: 60,
                },
                MutationContext {
                    force: false,
                    request_id: key(&now),
                    clock: now,
                    actor: ResourceActor::Agent(agent.clone()),
                    expected_revision: None,
                    eligibility: [(agent.invocation_id.clone(), InvocationEligibility::Live)]
                        .into(),
                },
            )
            .unwrap();
        let mut request = ResourceRequest::new(
            Some(fixture.project),
            ResourceOperation::Wait {
                reservation_id: claim.clone(),
            },
        );
        request.pane_id = Some(pane);
        let (sender, receiver) = DirectEventSender::channel(1);
        let mut events = fixture.state.events.subscribe_owned();
        let waiting = wait(&fixture.state, &request, &sender);
        tokio::pin!(waiting);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    result = &mut waiting => panic!("queued wait ended before attachment: {result:?}"),
                    event = events.recv() => {
                        if matches!(event.unwrap(), ServerEvent::ResourceWaitChanged {
                            pane_id, reservation_id: Some(ref id), ..
                        } if pane_id == pane && id == &claim) {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .expect("real queued waiter must publish its attachment");

        // Acquire the actual stable catalog lock after authentication/attachment.
        // Driving the waiter while acquiring it allows any in-flight read to finish.
        let path = store(&fixture).catalog_path().to_path_buf();
        let ledger = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(ledger) =
                    ilium_platform::resource_fs::ResourceLedgerFile::try_lock(&path).unwrap()
                {
                    break ledger;
                }
                tokio::select! {
                    result = &mut waiting => panic!("queued wait ended before contention: {result:?}"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .expect("test must acquire the isolated catalog lock");
        assert!(matches!(
            store(&fixture).snapshot(),
            Err(store::ResourceStoreError::Busy)
        ));
        let resource_service = service(&fixture.state).unwrap();
        // Wake an already-idle waiter, or leave an unseen revision for its next
        // watch read. Either ordering forces a catalog read under this lock.
        resource_service
            .changed
            .send_modify(|revision| *revision += 1);
        let notification_revision = *resource_service.changed.borrow();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut waiting)
                .await
                .is_err(),
            "catalog contention must not finish an attached wait"
        );
        assert_eq!(
            resource_service.waits.lock().unwrap().entries.get(&claim),
            Some(&(pane, 1)),
            "Busy must retain the attached waiting badge"
        );

        if disconnect {
            drop(receiver);
            let error = tokio::time::timeout(std::time::Duration::from_secs(5), &mut waiting)
                .await
                .expect("disconnect must cancel the Busy retry even while catalog stays locked")
                .unwrap_err();
            assert_eq!(error.code, "interrupted");
            drop(ledger);
            let persisted = store(&fixture).snapshot().unwrap();
            assert_eq!(
                locate(&persisted, &claim).unwrap().state,
                ReservationState::Queued,
                "disconnect removes attachment, not the durable queued claim"
            );
        } else {
            // Apply a real domain release through the held durable ledger. No
            // observer is spawned, and no watch notification follows the grant.
            let catalog: ResourceCatalog = serde_json::from_slice(
                &ledger
                    .read_reconciled(store::MAX_CATALOG_BYTES)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                locate(&catalog, &claim).unwrap().state,
                ReservationState::Queued
            );
            let now = clock().unwrap();
            let transition = apply_resource_command(
                &catalog,
                ResourceCommand::Release {
                    reservation_id: owned.id.clone(),
                    ownership_generation: owned.ownership_generation,
                },
                &MutationContext {
                    force: false,
                    request_id: key(&now),
                    clock: now,
                    actor: ResourceActor::Agent(owner.clone()),
                    expected_revision: None,
                    eligibility: [(agent.invocation_id.clone(), InvocationEligibility::Live)]
                        .into(),
                },
            )
            .unwrap();
            assert_eq!(
                locate(&transition.catalog, &claim).unwrap().state,
                ReservationState::Owned,
                "live owner release must grant the queued live invocation before publication"
            );
            ledger
                .replace(&serde_json::to_vec(&transition.catalog).unwrap())
                .unwrap();
            drop(ledger);
            let reply = tokio::time::timeout(std::time::Duration::from_secs(10), &mut waiting)
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "Busy retry did not discover a grant without a new observer notification: {error}; durable catalog: {:?}",
                        store(&fixture).snapshot()
                    )
                })
                .unwrap();
            assert_eq!(
                reply.reservation.as_ref().unwrap().state,
                ReservationState::Owned
            );
            drop(reply);
            assert!(
                !locate(&store(&fixture).snapshot().unwrap(), &claim)
                    .unwrap()
                    .acquisition_pending,
                "successful wait must durably acknowledge acquisition"
            );
            drop(receiver);
        }
        assert_eq!(*resource_service.changed.borrow(), notification_revision);
        assert!(!resource_service
            .waits
            .lock()
            .unwrap()
            .entries
            .contains_key(&claim));
        assert!(
            matches!(events.try_recv().unwrap(), ServerEvent::ResourceWaitChanged {
            pane_id, reservation_id: None, ..
        } if pane_id == pane)
        );
        close_composer(&fixture, pane).await;
        close_composer(&fixture, owner_pane).await;
    }
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_catalog_admission_waits_without_spending_worker_capacity() {
    let fixture = fixture(None).await;
    let service = service(&fixture.state).unwrap();
    let held = service.catalog_access.lock().await;
    let baseline = fixture
        .state
        .execution
        .get()
        .unwrap()
        .client
        .quota_group()
        .snapshot();
    let pending = read(&fixture.state);
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), &mut pending)
            .await
            .is_err()
    );
    let queued = fixture
        .state
        .execution
        .get()
        .unwrap()
        .client
        .quota_group()
        .snapshot();
    assert_eq!(queued.worker_bytes, baseline.worker_bytes);
    assert_eq!(queued.input_bytes, baseline.input_bytes);
    drop(held);
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(5), &mut pending)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.resources.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_live_invocation_with_local_pane_number_is_unknown_not_dead() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    let (local_pane, _) = composer_fixture(&fixture).await;
    let (foreign_process_pane, _) = composer_fixture(&fixture).await;
    let ResourceActor::Agent(local) =
        actor(&fixture.state, Some(local_pane), fixture.directory.path())
            .await
            .unwrap()
    else {
        panic!("local live actor")
    };
    let ResourceActor::Agent(mut foreign) = actor(
        &fixture.state,
        Some(foreign_process_pane),
        fixture.directory.path(),
    )
    .await
    .unwrap() else {
        panic!("foreign live process actor")
    };
    // Preserve a real process birth proof, but model another daemon's pane
    // namespace. Its endpoint is deliberately unavailable: only Unknown is
    // justified until the owning daemon can confirm the invocation.
    foreign.runtime_generation = uuid::Uuid::new_v4().to_string();
    foreign.pane_id = local_pane;
    assert_ne!(foreign.invocation_id, local.invocation_id);
    let proof = process_from_invocation(&foreign.invocation_id).unwrap();
    assert!(resource_process_is_live(&proof).unwrap());
    assert!(!service(&fixture.state)
        .unwrap()
        .path
        .parent()
        .unwrap()
        .join(format!("server-{}.json", foreign.runtime_generation))
        .exists());
    for (claim, agent) in [("collision-local", &local), ("collision-foreign", &foreign)] {
        let now = clock().unwrap();
        store(&fixture)
            .transact(
                ResourceCommand::Reserve {
                    resource_id: "test-gpu".into(),
                    reservation_id: claim.into(),
                    estimate_seconds: 600,
                },
                MutationContext {
                    force: false,
                    request_id: key(&now),
                    clock: now,
                    actor: ResourceActor::Agent(agent.clone()),
                    expected_revision: None,
                    eligibility: [
                        (local.invocation_id.clone(), InvocationEligibility::Live),
                        (foreign.invocation_id.clone(), InvocationEligibility::Live),
                    ]
                    .into(),
                },
            )
            .unwrap();
    }
    let catalog = read(&fixture.state).await.unwrap();
    let observed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        evidence(&fixture.state, &catalog),
    )
    .await;
    close_composer(&fixture, foreign_process_pane).await;
    close_composer(&fixture, local_pane).await;
    let observed = observed.unwrap().unwrap();
    assert_eq!(
        observed.get(&local.invocation_id),
        Some(&InvocationEligibility::Live)
    );
    assert_eq!(
        observed.get(&foreign.invocation_id),
        Some(&InvocationEligibility::Unknown),
        "a different live process in another daemon's same-numbered pane is not death evidence"
    );
}

// Linux-only: the resource queue ledger needs Linux durable filesystem guarantees and refuses other platforms (see resource_fs unsupported_platform_tests)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stale_owner_recovery_is_one_step_and_refuses_a_live_owner() {
    let fixture = fixture(None).await;
    drop(create(&fixture).await);
    reserve_synthetic(&fixture);
    let recover = |revision: u64| {
        let mut recovery = request(
            &fixture,
            ResourceCommand::RecoverStaleOwner {
                resource_id: "test-gpu".into(),
                reason: "Synthetic owner process is gone".into(),
            },
        );
        recovery.expected_revision = Some(revision);
        recovery
    };
    let live_revision = store(&fixture).snapshot().unwrap().revision;
    assert_eq!(
        execute(&fixture.state, recover(live_revision))
            .await
            .unwrap_err()
            .code,
        "owner_live"
    );
    let now = clock().unwrap();
    store(&fixture)
        .transact(
            ResourceCommand::ReconcileInvocation {
                agent: synthetic_agent(&fixture),
                evidence: InvocationEligibility::Dead,
            },
            MutationContext {
                force: false,
                request_id: key(&now),
                clock: now,
                actor: ResourceActor::System,
                expected_revision: None,
                eligibility: BTreeMap::new(),
            },
        )
        .unwrap();
    let stale = store(&fixture).snapshot().unwrap();
    assert!(matches!(
        stale.resources[&"test-gpu".into()].reservations[0].state,
        ReservationState::NeedsAttention { .. }
    ));
    execute(&fixture.state, recover(stale.revision))
        .await
        .unwrap();
    let recovered = store(&fixture).snapshot().unwrap();
    let record = &recovered.resources[&"test-gpu".into()];
    assert!(matches!(
        record.reservations[0].state,
        ReservationState::Revoked { .. }
    ));
    assert!(!record.clearance_required);
    assert_eq!(record.gate, ResourceGate::Open);
}
