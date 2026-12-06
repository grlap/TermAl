// Runs the disposable native satellite. Commands arrange fixture state only;
// activation, placement and binding under test use production HTTP routes.
use super::federation_entrypoints_fixture::*;
use super::federation_entrypoints_writer::WriterControl;
use super::federation_onboarding_writer::ControlledWriter;
use super::*;

fn build_satellite_enrollment_record(setup: &Setup, native_port: u16) -> FederationPeerRecord {
    let mut record = federation_registry::peer(setup.central_port);
    record.identity = setup.central.clone();
    record.profile = federation_onboarding_fixture::profile();
    record.platform = std::env::consts::OS.to_owned();
    record.arch = std::env::consts::ARCH.to_owned();
    record.endpoint.satellite_federation_port = native_port;
    record.endpoint.satellite_reverse_forward_port = setup.central_port;
    record
}

fn configure_and_enroll_satellite_fixture(
    app: &mut AppState,
    setup: &Setup,
    native_port: u16,
) -> Arc<WriterControl> {
    // Satellite configuration and peer enrollment are fixture setup, not the
    // entrypoint under test. Mirror Central (`Pair::new`) by committing them
    // through the real synchronous SQLite test fallback before starting the
    // queued writer, so setup does not race its five-second fence budget.
    // Every operation exercised after startup still uses the queued writer.
    app.configure_federation(FederationSettings {
        enabled: true,
        role: FederationRole::Satellite,
        central: Some(setup.central.clone()),
    })
    .unwrap();
    app.enroll_federation_peer(build_satellite_enrollment_record(setup, native_port))
        .unwrap();
    let writer_control = start_writer(app);
    writer_control.set_central_store(setup.central_state_path.clone());
    writer_control
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn satellite_child() {
    if std::env::var(CHILD_ENV).as_deref() != Ok("1") {
        return;
    }
    let base = federation_registry::domain_state();
    let path = resolve_coordination_persistence_path(base.persistence_path.as_path());
    let mut app = AppState {
        mailbox_store: Arc::new(MailboxStore::open(&path).unwrap()),
        ..base
    };
    let session = test_session_id(&app, Agent::Codex);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let native = {
        let inner = app.inner.lock().unwrap();
        Native {
            host: inner.federation.local.clone().unwrap(),
            session: session.clone(),
            creation: inner.sessions[inner.find_session_index(&session).unwrap()]
                .federation_native_creation_id
                .clone(),
            port: listener.local_addr().unwrap().port(),
        }
    };
    println!("ENTRY_NATIVE {}", serde_json::to_string(&native).unwrap());
    std::io::stdout().flush().unwrap();
    let setup: Setup = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    })
    .await
    .unwrap();
    let writer_control = configure_and_enroll_satellite_fixture(&mut app, &setup, native.port);
    let mut channel = FederationChannel::for_app(
        app.federation_peer_snapshot(&setup.central.host_id)
            .unwrap(),
        FederationPairCapability::new("a".repeat(64)).unwrap(),
        app.clone(),
    );
    channel.control.clock = FederationControlClock::scripted();
    let hold_after_install = Arc::new(AtomicBool::new(false));
    let hold_active = Arc::new(AtomicBool::new(false));
    let held_commit = Arc::new(AtomicBool::new(false));
    let failed_postcheck = Arc::new(AtomicBool::new(false));
    let arm = hold_after_install.clone();
    let active = hold_active.clone();
    let committed = held_commit.clone();
    let failed = failed_postcheck.clone();
    let observed_app = app.clone();
    let observed_session = session.clone();
    channel.control.observed = Arc::new(move |event, status| {
        if event == "bindingInstalled" && arm.swap(false, Ordering::SeqCst) {
            let stored = load_state(observed_app.persistence_path.as_path())
                .unwrap()
                .unwrap();
            let index = stored.find_session_index(&observed_session).unwrap();
            committed.store(
                stored.sessions[index].federation_mailbox_binding.is_some(),
                Ordering::SeqCst,
            );
            observed_app.inner.lock().unwrap().federation_durable = false;
            active.store(true, Ordering::SeqCst);
        } else if event == "bindingPostcheck" && active.swap(false, Ordering::SeqCst) {
            failed.store(status != 0, Ordering::SeqCst);
            // The handler observed the hold, but signing sees current authority.
            observed_app.inner.lock().unwrap().federation_durable = true;
        }
    });
    let checked = channel.clone();
    let check: FederationAuthorityCheck = Arc::new(move || checked.current_authority().map(|_| ()));
    let rpc = FederationRpcClient::new(setup.central_port, channel.clone(), check.clone()).unwrap();
    app.federation_peer_handles.lock().unwrap().insert(
        setup.central.host_id.clone(),
        Arc::new(FederationPeerHandle {
            channel: channel.clone(),
            rpc: rpc.clone(),
        }),
    );
    let lose_reply = Arc::new(AtomicBool::new(false));
    let dropping = lose_reply.clone();
    let intent_durable = Arc::new(AtomicBool::new(false));
    let observing_intent = intent_durable.clone();
    let central_state_path = setup.central_state_path.clone();
    let install_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recording_requests = install_requests.clone();
    let observed = app.clone();
    let observed_session = session.clone();
    let router = federation_router(channel.clone(), check)
        .layer(axum::Extension(app.clone()))
        .layer(axum::Extension(FederationOnboardingHost {
            app: app.clone(),
            rpc,
            io: federation_onboarding_fixture::io(),
        }))
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let dropping = dropping.clone();
                let observed = observed.clone();
                let session = observed_session.clone();
                let observing_intent = observing_intent.clone();
                let central_state_path = central_state_path.clone();
                let recording_requests = recording_requests.clone();
                async move {
                    let binding_route = request.uri().path() == "/federation/v1/mailbox/binding";
                    let request = if binding_route {
                        let (parts, body) = request.into_parts();
                        let bytes = to_bytes(body, 16384).await.unwrap();
                        let body: Value = serde_json::from_slice(&bytes).unwrap();
                        if body["operation"] == "install" {
                            recording_requests.lock().unwrap().push(body.clone());
                            let connection =
                                rusqlite::Connection::open(&central_state_path).unwrap();
                            let image = read_federation_persist_image(&connection)
                                .unwrap()
                                .unwrap()
                                .to_string();
                            let durable = [
                                body["expectedNativeCreationId"].as_str(),
                                body["binding"]["identity"]["creationId"].as_str(),
                                body["operationKey"].as_str(),
                            ]
                            .into_iter()
                            .all(|value| {
                                value
                                    .is_some_and(|value| !value.is_empty() && image.contains(value))
                            });
                            observing_intent.store(durable, Ordering::SeqCst);
                        }
                        Request::from_parts(parts, Body::from(bytes))
                    } else {
                        request
                    };
                    let response = next.run(request).await;
                    let installed = {
                        let inner = observed.inner.lock().unwrap();
                        inner.sessions[inner.find_session_index(&session).unwrap()]
                            .federation_mailbox_binding
                            .is_some()
                    };
                    if binding_route
                        && response.status().is_success()
                        && installed
                        && dropping.swap(false, Ordering::SeqCst)
                    {
                        // The real handler has completed its durable install; erase
                        // its successful reply at the fake transport boundary.
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        response
                    }
                }
            },
        ))
        .layer(axum::middleware::from_fn(close_connections));
    let (stop, rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve_federation_control_listener(
        listener,
        router,
        rx,
        channel.clone(),
    ));
    println!("ENTRY_CONFIGURED true");
    std::io::stdout().flush().unwrap();
    loop {
        let line = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            line
        })
        .await
        .unwrap();
        if line.is_empty() {
            break;
        }
        let command: Value = serde_json::from_str(&line).unwrap();
        if command["command"] == "stop" {
            break;
        }
        let result = match command["command"].as_str().unwrap() {
            "inspect" => {
                let mut value = {
                    let inner = app.inner.lock().unwrap();
                    let row = &inner.sessions[inner.find_session_index(&session).unwrap()];
                    json!({"binding":row.federation_mailbox_binding,"creation":row.federation_native_creation_id,
                        "version":inner.federation.version,"durable":inner.federation_durable,
                        "intentDurableBeforeInstall":intent_durable.load(Ordering::SeqCst),
                        "bindingCommittedAtHold":held_commit.load(Ordering::SeqCst),
                        "bindingPostcheckFailed":failed_postcheck.load(Ordering::SeqCst)})
                };
                let connection =
                    rusqlite::Connection::open(app.persistence_path.as_path()).unwrap();
                value["image"] =
                    serde_json::to_value(read_federation_persist_image(&connection).unwrap())
                        .unwrap();
                let stored = load_state(app.persistence_path.as_path()).unwrap().unwrap();
                if let Some(index) = stored.find_session_index(&session) {
                    value["persistedBinding"] =
                        serde_json::to_value(&stored.sessions[index].federation_mailbox_binding)
                            .unwrap();
                    value["persistedCreation"] =
                        json!(stored.sessions[index].federation_native_creation_id);
                }
                value
            }
            "nonRoot" => {
                let mut inner = app.inner.lock().unwrap();
                let index = inner.find_session_index(&session).unwrap();
                inner.sessions[index].session.parent_delegation_id = Some("fixture-child".into());
                json!({"changed":true})
            }
            "recreate" => {
                {
                    let mut inner = app.inner.lock().unwrap();
                    let index = inner.find_session_index(&session).unwrap();
                    inner.remove_session_at(index).unwrap();
                    inner.next_session_number =
                        session.trim_start_matches("session-").parse().unwrap();
                }
                assert_eq!(test_session_id(&app, Agent::Codex), session);
                let inner = app.inner.lock().unwrap();
                json!({"creation":inner.sessions[inner.find_session_index(&session).unwrap()].federation_native_creation_id})
            }
            "bindFixture" => {
                let binding: FederationMailboxBinding =
                    serde_json::from_value(command["binding"].clone()).unwrap();
                app.install_federation_mailbox_binding(
                    &app.federation_peer_snapshot(&setup.central.host_id)
                        .unwrap(),
                    binding,
                    &native.creation,
                )
                .unwrap();
                json!({"bound":true})
            }
            "loseInstallReply" => {
                lose_reply.store(true, Ordering::SeqCst);
                json!({"armed":true})
            }
            "revokeCentral" => {
                let peer = app
                    .federation_peer_snapshot(&setup.central.host_id)
                    .unwrap();
                app.transition_federation_peer(&peer, FederationMembershipState::Revoked)
                    .unwrap();
                json!({"revoked":true})
            }
            "installRequests" => serde_json::to_value(&*install_requests.lock().unwrap()).unwrap(),
            "omitBindingRow" => {
                writer_control.omit_next_binding();
                json!({"armed":true})
            }
            "holdBindingPostcheck" => {
                hold_after_install.store(true, Ordering::SeqCst);
                json!({"armed":true})
            }
            "waitOmittedFence" => writer_control.wait_for_omitted_fence(),
            "releaseBindingRow" => {
                writer_control.release(&app);
                json!({"released":true})
            }
            _ => panic!("unknown entrypoint fixture command"),
        };
        println!("ENTRY_RESULT {result}");
        std::io::stdout().flush().unwrap();
    }
    writer_control.release(&app);
    channel.invalidate();
    stop.send_replace(true);
    server.await.unwrap().unwrap();
    app.federation_peer_handles.lock().unwrap().clear();
    app.shutdown_persist_blocking();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn satellite_setup_commits_durably_before_queued_writer_and_preserves_post_start_fence() {
    let central = federation_registry::central();
    let central_identity = central
        .inner
        .lock()
        .unwrap()
        .federation
        .local
        .clone()
        .unwrap();
    let setup = Setup {
        central: central_identity.clone(),
        central_port: 47123,
        central_state_path: central.persistence_path.as_ref().clone(),
    };
    let native_port = 47124;

    // 1. Reproduce the diagnosed satellite setup failure point deterministically:
    //    when a queued writer is already attached before `enroll_federation_peer`,
    //    crossing the five-second fence budget on a scripted clock fails enrollment
    //    with HTTP 500 and keeps admission held.
    {
        let mut app = federation_registry::domain_state();
        let clock = EngramBudgetClock::scripted();
        app.test_federation_durability_clock = clock.clone();
        let mut writer = ControlledWriter::attach(&mut app);

        let configure_app = app.clone();
        let configure_central = setup.central.clone();
        let mut configure_job = tokio::task::spawn_blocking(move || {
            configure_app.configure_federation(FederationSettings {
                enabled: true,
                role: FederationRole::Satellite,
                central: Some(configure_central),
            })
        });
        let configure_fence = tokio::select! {
            result = &mut configure_job => panic!("configure_federation must wait on queued fence: {result:?}"),
            fence = writer.take() => fence,
        };
        ControlledWriter::commit(&app, &configure_fence);
        configure_job.await.unwrap().unwrap();

        let enroll_app = app.clone();
        let enroll_record = build_satellite_enrollment_record(&setup, native_port);
        let mut enroll_job = tokio::task::spawn_blocking(move || {
            capture_reference_publication_diagnostics(|| {
                enroll_app.enroll_federation_peer(enroll_record)
            })
        });
        let enroll_fence = tokio::select! {
            result = &mut enroll_job => panic!("enroll_federation_peer must wait on queued fence: {result:?}"),
            fence = writer.take() => fence,
        };
        clock.advance(Duration::from_secs(5));
        let (enroll_result, enroll_diagnostics) = enroll_job.await.unwrap();
        let error = enroll_result
            .expect_err("stalled queued enrollment fence must fail at the five-second deadline");
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            error.message,
            "federation durability failed; admission remains held"
        );
        assert_eq!(
            enroll_fence.completion.poll_at(clock.now()),
            Some(Err(PersistFenceError::Deadline)),
            "stalled enrollment fence must resolve specifically with Deadline"
        );
        assert!(
            enroll_diagnostics.iter().any(|line| {
                line.contains("REFERENCE_PUBLICATION_DIAGNOSTIC stage=durability.fence_error")
                    && line.contains("error=Deadline")
            }),
            "enrollment deadline must emit durability.fence_error Deadline diagnostic: {enroll_diagnostics:?}"
        );
        assert!(
            !app.inner.lock().unwrap().federation_durable,
            "failed enrollment durability fence must leave admission held"
        );
    }

    // 2. Verify the fixed satellite setup commits configure + enroll durably to
    //    SQLite before starting the queued writer (0 queued setup ticks), then
    //    exercises the real queued writer and durability ACK + leaf error
    //    reporting on post-setup mutations.
    let mut app = federation_registry::domain_state();
    // Script only this witness app's durability clock so post-setup queued
    // assertions never race the real five-second fence budget under suite load;
    // `Pair::new` and `satellite_child` keep their existing clocks unchanged.
    let witness_clock = EngramBudgetClock::scripted();
    app.test_federation_durability_clock = witness_clock.clone();
    let _session = test_session_id(&app, Agent::Codex);
    let writer_control = configure_and_enroll_satellite_fixture(&mut app, &setup, native_port);

    let setup_snapshot = app.persist_observer.snapshot_at(Instant::now());
    assert!(
        setup_snapshot.current.is_none() && setup_snapshot.recent.is_empty(),
        "synchronous satellite setup must not spend queued writer ticks"
    );
    let expected_image = {
        let inner = app.inner.lock().unwrap();
        assert!(
            inner.federation_durable,
            "synchronous satellite setup must leave durability established"
        );
        federation_persist_image(&PersistedState::metadata_from_inner(&inner))
    };
    let connection = rusqlite::Connection::open(app.persistence_path.as_path()).unwrap();
    assert_eq!(
        read_federation_persist_image(&connection).unwrap(),
        Some(expected_image),
        "satellite setup image must already be durable in SQLite before queued writer ticks"
    );
    let stored = load_state(app.persistence_path.as_path()).unwrap().unwrap();
    assert_eq!(
        stored.preferences.federation.role,
        FederationRole::Satellite
    );
    assert!(
        stored
            .federation
            .peers
            .contains_key(&central_identity.host_id),
        "enrolled central peer must be durable in SQLite before queued writer ticks"
    );

    // Post-setup mutation uses the real queued writer started by the fixture
    // and acknowledges durability only after committing to SQLite.
    let peer = app
        .federation_peer_snapshot(&central_identity.host_id)
        .unwrap();
    app.transition_federation_peer(&peer, FederationMembershipState::Revoked)
        .unwrap();
    let post_setup_snapshot = app.persist_observer.snapshot_at(Instant::now());
    // The fence ACK can return before the writer finishes publishing its active
    // tick into `recent`, so inspect both `current` and `recent` in one snapshot.
    let saw_queued_fence = post_setup_snapshot
        .recent
        .iter()
        .any(|tick| tick.counts.accepted_fences > 0)
        || post_setup_snapshot
            .current
            .as_ref()
            .is_some_and(|active| active.sample.counts.accepted_fences > 0);
    assert!(
        saw_queued_fence,
        "post-setup federation mutation must run through the real queued writer and fence"
    );
    assert!(
        app.inner.lock().unwrap().federation_durable,
        "post-setup queued durability fence must acknowledge durability"
    );
    let stored_after_revoke = load_state(app.persistence_path.as_path()).unwrap().unwrap();
    assert_eq!(
        stored_after_revoke.federation.peers[&central_identity.host_id].membership,
        FederationMembershipState::Revoked
    );

    // Leaf failure reporting remains intact on post-setup queued writes.
    drop(writer_control);
    let mut controlled = ControlledWriter::attach(&mut app);
    let failed_app = app.clone();
    let failed_peer_id = central_identity.host_id.clone();
    let mut failed_job = tokio::task::spawn_blocking(move || {
        capture_reference_publication_diagnostics(|| {
            failed_app.mutate_federation(|domain, _| {
                let peer = domain.peers.get_mut(&failed_peer_id).unwrap();
                peer.endpoint.satellite_federation_port += 1;
                Ok(())
            })
        })
    });
    let failed_fence = tokio::select! {
        result = &mut failed_job => panic!("post-setup mutation must wait on durability fence: {result:?}"),
        fence = controlled.take() => fence,
    };
    let injected_cause = "injected satellite durability failure";
    failed_fence.finish(Err(PersistFenceError::WriteFailed(
        injected_cause.to_owned(),
    )));
    let (failed_result, failed_diagnostics) = failed_job.await.unwrap();
    let leaf_error = failed_result.expect_err("injected post-setup writer failure must propagate");
    assert_eq!(leaf_error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        leaf_error.message,
        "federation durability failed; admission remains held"
    );
    assert_eq!(
        failed_fence.completion.poll_at(witness_clock.now()),
        Some(Err(PersistFenceError::WriteFailed(
            injected_cause.to_owned()
        ))),
        "injected failure must resolve specifically with WriteFailed"
    );
    assert!(
        failed_diagnostics.iter().any(|line| {
            line.contains("REFERENCE_PUBLICATION_DIAGNOSTIC stage=durability.fence_error")
                && line.contains("WriteFailed")
                && line.contains(injected_cause)
        }),
        "injected post-setup failure must emit durability.fence_error WriteFailed diagnostic: {failed_diagnostics:?}"
    );
    assert!(
        !app.inner.lock().unwrap().federation_durable,
        "failed post-setup durability fence must hold admission"
    );
    drop(controlled);
    app.shutdown_persist_blocking();
}
