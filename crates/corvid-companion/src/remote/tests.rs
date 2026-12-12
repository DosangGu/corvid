use super::*;
use corvid_protocol::snapshot::SnapshotAssembler;
use corvid_protocol::wire::envelope::Body as Message;
use corvid_protocol::wire::*;
use corvid_protocol::{PeerRole, accept_hello, hello};

fn snapshot(entities: Vec<SnapshotEntity>) -> SynchronizedSnapshot {
    let greeting = hello("hello".into(), Some(Uuid::new_v4().to_string()), vec![]);
    let (session, _) = accept_hello(
        &greeting,
        PeerRole::Control,
        &Uuid::new_v4().to_string(),
        &Uuid::new_v4().to_string(),
        &[],
    )
    .unwrap();
    let chunks: Vec<_> = entities.chunks(128).collect();
    let mut assembler = SnapshotAssembler::new(session.clone(), "snapshot".into(), false);
    let mut messages = vec![Message::SnapshotBegin(SnapshotBegin {
        chunks: chunks.len() as u32,
        capabilities: vec![],
    })];
    messages.extend(chunks.into_iter().enumerate().map(|(index, chunk)| {
        Message::SnapshotChunk(SnapshotChunk {
            index: index as u32,
            entities: chunk.to_vec(),
            ..Default::default()
        })
    }));
    messages.push(Message::SnapshotEnd(SnapshotEnd {}));
    let mut result = None;
    for body in messages {
        let mut message = session.envelope(Some("snapshot".into()), body);
        message.sequence = Some(1);
        result = assembler.push(message).unwrap();
    }
    result.unwrap()
}

fn evidence() -> EvidenceState {
    EvidenceState {
        source: EvidenceSource::ProviderHook as i32,
        source_version: "fixture".into(),
        confidence: EvidenceConfidence::Confirmed as i32,
        ..Default::default()
    }
}

fn agent(run: Uuid, location: &ViewSelection, sequence: u64) -> AgentState {
    AgentState {
        summary: Some(AgentInfo {
            agent_run_id: run.to_string(),
            terminal_id: Uuid::new_v4().to_string(),
            location: Some(location.clone()),
            provider: AgentProvider::Claude as i32,
            process: AgentProcessState::Running as i32,
            badge: AgentBadge::Ended as i32,
            collection: AgentCollection::Healthy as i32,
            ..Default::default()
        }),
        lifecycle: AgentLifecycle::Ended as i32,
        activity: AgentActivity::Unknown as i32,
        lifecycle_evidence: Some(evidence()),
        process_evidence: Some(evidence()),
        activity_evidence: Some(evidence()),
        collection_evidence: Some(evidence()),
        created_sequence: Some(sequence),
        ..Default::default()
    }
}

fn workspace(location: &ViewSelection) -> Body {
    Body::Workspace(WorkspaceState {
        workspace_id: location.workspace_id.clone(),
        label: "Fixture".into(),
        tabs: vec![TabState {
            manual_name: None,
            tab_id: location.tab_id.clone(),
            label: "Fixture".into(),
            nodes: vec![LayoutNodeState {
                title: String::new(),
                manual_name: None,
                body: Some(layout_node_state::Body::PaneId(location.pane_id.clone())),
                resume_info: None,
            }],
        }],
    })
}

#[cfg(unix)]
#[test]
fn reconnect_imports_the_current_observation_after_the_watch_is_ready() -> anyhow::Result<()> {
    corvid_async::task::worker("corvid-reconnect-test", |runtime| {
        runtime
            .block_on(check_observation_after_reconnect())
            .unwrap();
    })?
    .join()
    .expect("agent reconnect fixture panicked");
    Ok(())
}

#[cfg(unix)]
async fn check_observation_after_reconnect() -> anyhow::Result<()> {
    use std::time::Duration;

    use anyhow::Context;
    use corvid_async::oneshot;
    use corvid_async::time::{sleep, timeout};
    use corvid_client::ControlEndpoint;
    use corvid_protocol::unix::{RuntimeDir, SocketRole};

    use crate::{HostEndpoint, PresentationClient, initialize, run_native};

    let root = tempfile::tempdir_in(std::env::home_dir().context("home")?)?;
    let runtime = root.path().join("daemon");
    let state = root.path().join("state");
    let address = root.path().join("ipc");
    let directory = RuntimeDir::create_all(&runtime)?;
    let instance = directory.lock_instance()?;
    let listener = instance.bind_compio(SocketRole::Control).await?;
    let host = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let run = Uuid::new_v4();
    initialize(
        &state,
        host,
        HostEndpoint::from(&ControlEndpoint::Local(runtime)),
        8,
    )?;

    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let (finish_sync, finish_requested) = oneshot::channel();
    let (disconnect, mut disconnect_requested) = oneshot::channel();
    let daemon = Box::pin(async {
        let mut finish_requested = Some(finish_requested);
        for (sequence, observation) in [
            (1, PromptObservation::Submitted),
            (2, PromptObservation::Responded),
            (3, PromptObservation::ToolExecuted),
        ] {
            let mut agent = agent(run, &location, 1);
            agent.lifecycle = AgentLifecycle::Live as i32;
            let summary = agent.summary.as_mut().unwrap();
            summary.badge = AgentBadge::Unknown as i32;
            summary.prompt_observed_unix_ms = Some(sequence * 100);
            agent.prompt_observation = observation as i32;
            let entities = [workspace(&location), Body::Agent(Box::new(agent))]
                .into_iter()
                .map(|body| SnapshotEntity { body: Some(body) })
                .collect();
            let stream = listener.accept().await?.context("missing control peer")?;
            let watch = serve_run_watch(
                stream,
                host,
                epoch,
                sequence,
                entities,
                (sequence == 2).then(|| finish_requested.take().unwrap()),
            );
            if sequence == 2 {
                corvid_async::select! {
                    _ = &mut disconnect_requested => {}
                    result = watch => result?,
                }
            } else {
                watch.await?;
            }
        }
        Ok::<_, anyhow::Error>(())
    });
    let consumer = Box::pin(async {
        let mut client = loop {
            if let Some(client) = PresentationClient::connect_if_present(&address).await? {
                break client;
            }
            sleep(Duration::from_millis(10)).await;
        };
        let first = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32 && page.remote_sequence == Some(1)
        })
        .await?;
        let key = first.slots[0].run.as_ref().unwrap().key.clone();
        assert_eq!(
            first.slots[0].run.as_ref().unwrap().prompt_observation,
            PromptObservation::Submitted as i32
        );
        let prior_generation = first.control_generation.context("initial generation")?;
        let focus = || {
            Message::FocusSlot(FocusSlot {
                control_generation: prior_generation.clone(),
                ..Default::default()
            })
        };
        client.reconnect_monitor().await?;
        let syncing = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Syncing as i32
        })
        .await?;
        assert!(syncing.control_generation.is_none());
        assert!(syncing.slots.iter().all(|slot| slot.run.is_none()));
        let cached = client.slots(None).await?;
        let cached = cached.slots[0].run.as_ref().unwrap();
        assert_eq!(cached.key, key);
        assert_eq!(cached.availability, RunAvailability::Offline as i32);
        let Message::PresentationAttention(attention) = client
            .request(Message::GetPresentationAttention(
                GetPresentationAttention {},
            ))
            .await?
        else {
            anyhow::bail!("missing attention during synchronization");
        };
        assert!(attention.control_generation.is_none());
        assert!(attention.remote_epoch.is_none());
        let unavailable = client
            .request(focus())
            .await
            .expect_err("focus was accepted during synchronization");
        assert_eq!(
            unavailable.downcast_ref::<ProtocolFault>().unwrap().code,
            "ConnectionRequired"
        );
        finish_sync
            .send(())
            .expect("daemon did not wait for synchronization");

        let latest = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32 && page.remote_sequence == Some(2)
        })
        .await?;
        let current = latest.slots[0].run.as_ref().unwrap();
        assert_eq!(current.key, key);
        assert_eq!(
            current.prompt_observation,
            PromptObservation::Responded as i32
        );
        assert_eq!(current.prompt_observed_unix_ms, Some(200));
        assert_eq!(first.remote_epoch, latest.remote_epoch);
        assert_ne!(Some(prior_generation.clone()), latest.control_generation);
        let stale = client
            .request(focus())
            .await
            .expect_err("pre-reconnect focus was accepted");
        assert_eq!(
            stale.downcast_ref::<ProtocolFault>().unwrap().code,
            "StaleBinding"
        );

        disconnect
            .send(())
            .expect("daemon watch was already closed");
        let recovered = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32 && page.remote_sequence == Some(3)
        })
        .await?;
        let current = recovered.slots[0].run.as_ref().unwrap();
        assert_eq!(current.key, key);
        assert_eq!(
            current.prompt_observation,
            PromptObservation::ToolExecuted as i32
        );
        assert_eq!(current.prompt_observed_unix_ms, Some(300));
        assert_eq!(recovered.remote_epoch, latest.remote_epoch);
        assert_ne!(recovered.control_generation, latest.control_generation);
        Ok(())
    });
    let companion = Box::pin(run_native(&address, &state, std::future::pending()));
    timeout(Duration::from_secs(10), async {
        corvid_async::select! {
            result = consumer => result,
            result = daemon => result.and(Err(anyhow::anyhow!("test daemon stopped early"))),
            result = companion => {
                result.and(Err(anyhow::anyhow!("test companion stopped early")))
            }
        }
    })
    .await?
}

#[cfg(unix)]
#[test]
fn reconnect_interrupts_an_in_flight_connect_attempt() -> anyhow::Result<()> {
    corvid_async::task::worker("corvid-reconnect-in-flight-test", |runtime| {
        runtime
            .block_on(check_reconnect_interrupts_connect())
            .unwrap();
    })?
    .join()
    .expect("in-flight reconnect fixture panicked");
    Ok(())
}

#[cfg(unix)]
async fn check_reconnect_interrupts_connect() -> anyhow::Result<()> {
    use std::time::Duration;

    use anyhow::Context;
    use corvid_async::oneshot;
    use corvid_async::time::{sleep, timeout};
    use corvid_client::ControlEndpoint;
    use corvid_protocol::unix::{RuntimeDir, SocketRole};

    use crate::{HostEndpoint, PresentationClient, initialize, run_native};

    let root = tempfile::tempdir_in(std::env::home_dir().context("home")?)?;
    let runtime = root.path().join("daemon");
    let state = root.path().join("state");
    let address = root.path().join("ipc");
    let directory = RuntimeDir::create_all(&runtime)?;
    let instance = directory.lock_instance()?;
    let listener = instance.bind_compio(SocketRole::Control).await?;
    let host = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let run = Uuid::new_v4();
    initialize(
        &state,
        host,
        HostEndpoint::from(&ControlEndpoint::Local(runtime)),
        8,
    )?;

    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let (release_hung, mut hung_released) = oneshot::channel();
    let daemon = Box::pin(async {
        // Hold the first control connection open without completing hello so connect() stays pending.
        let _hung = listener
            .accept()
            .await?
            .context("missing hung control peer")?;
        let stream = listener
            .accept()
            .await?
            .context("missing recovered control peer")?;
        let mut agent = agent(run, &location, 1);
        agent.lifecycle = AgentLifecycle::Live as i32;
        let entities = [workspace(&location), Body::Agent(Box::new(agent))]
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect();
        serve_run_watch(stream, host, epoch, 1, entities, None).await?;
        let _ = (&mut hung_released).await;
        Ok::<_, anyhow::Error>(())
    });
    let consumer = Box::pin(async {
        let mut client = loop {
            if let Some(client) = PresentationClient::connect_if_present(&address).await? {
                break client;
            }
            sleep(Duration::from_millis(10)).await;
        };
        wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Connecting as i32
        })
        .await?;
        client.reconnect_monitor().await?;
        let ready = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32 && page.remote_sequence == Some(1)
        })
        .await?;
        assert!(ready.control_generation.is_some());
        let _ = release_hung.send(());
        Ok(())
    });
    let companion = Box::pin(run_native(&address, &state, std::future::pending()));
    timeout(Duration::from_secs(10), async {
        corvid_async::select! {
            result = consumer => result,
            result = daemon => result.and(Err(anyhow::anyhow!("test daemon stopped early"))),
            result = companion => {
                result.and(Err(anyhow::anyhow!("test companion stopped early")))
            }
        }
    })
    .await?
}

#[cfg(unix)]
async fn wait_for_runs(
    client: &mut crate::PresentationClient,
    matches: impl Fn(&PresentationSlots) -> bool,
) -> anyhow::Result<PresentationSlots> {
    loop {
        let reply = client
            .request(Message::GetPresentationRuns(GetPresentationRuns {
                page: 0,
            }))
            .await?;
        if let Message::PresentationRuns(PresentationRuns {
            page: Some(page), ..
        }) = reply
            && matches(&page)
        {
            return Ok(page);
        }
        corvid_async::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
async fn serve_run_watch(
    stream: compio::net::UnixStream,
    host: Uuid,
    epoch: Uuid,
    sequence: u64,
    entities: Vec<SnapshotEntity>,
    finish_sync: Option<corvid_async::oneshot::Receiver<()>>,
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use compio::io::util::Splittable;
    use corvid_protocol::snapshot::WATCH_CAPABILITY;
    use corvid_protocol::{CompioFrameReader, CompioFrameWriter, FrameRole};

    let (input, output) = stream.split();
    let role = FrameRole::StructuredOnly;
    let mut writer = CompioFrameWriter::start(output, role).await?;
    let mut reader = CompioFrameReader::start(input, role).await?;
    let hello = reader
        .next_envelope()
        .await?
        .context("missing control Hello")?;
    let (session, reply) = accept_hello(
        &hello,
        PeerRole::Control,
        &host.to_string(),
        &epoch.to_string(),
        &[WATCH_CAPABILITY],
    )?;
    writer.envelope(&reply).await?;
    let request = reader
        .next_envelope()
        .await?
        .context("missing watch request")?;
    ensure!(matches!(
        session.validate_request(&request)?,
        Message::SnapshotWatch(_)
    ));
    let subscription = Uuid::new_v4().to_string();
    let frame = |id, body| {
        let mut frame = session.envelope(id, body);
        frame.subscription_id = Some(subscription.clone());
        frame.sequence = Some(sequence);
        frame
    };
    for body in [
        Message::SnapshotBegin(SnapshotBegin {
            chunks: 1,
            capabilities: session.capabilities.clone(),
        }),
        Message::SnapshotChunk(SnapshotChunk {
            entities,
            ..Default::default()
        }),
        Message::SnapshotEnd(SnapshotEnd {}),
    ] {
        writer
            .envelope(&frame(request.request_id.clone(), body))
            .await?;
    }
    if let Some(finish_sync) = finish_sync {
        finish_sync.await?;
    }
    writer
        .envelope(&frame(None, Message::WatchReady(WatchReady {})))
        .await?;
    // Hold the first watch open until Companion abandons it for the explicit refresh.
    while let Some(ping) = reader.next_envelope().await? {
        ensure!(matches!(session.validate_request(&ping)?, Message::Ping(_)));
        writer
            .envelope(&session.envelope(ping.request_id, Message::Pong(Pong {})))
            .await?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn wait_presentation_change_returns_immediately_when_behind_and_wakes_on_delta()
-> anyhow::Result<()> {
    corvid_async::task::worker("corvid-watch-wait-test", |runtime| {
        runtime.block_on(check_wait_presentation_change()).unwrap();
    })?
    .join()
    .expect("watch wait fixture panicked");
    Ok(())
}

#[cfg(unix)]
async fn check_wait_presentation_change() -> anyhow::Result<()> {
    use std::time::Duration;

    use anyhow::Context;
    use compio::io::util::Splittable;
    use corvid_async::oneshot;
    use corvid_async::time::{sleep, timeout};
    use corvid_client::ControlEndpoint;
    use corvid_protocol::snapshot::WATCH_CAPABILITY;
    use corvid_protocol::unix::{RuntimeDir, SocketRole};
    use corvid_protocol::{CompioFrameReader, CompioFrameWriter, FrameRole};

    use crate::{HostEndpoint, PresentationClient, initialize, run_native};

    let root = tempfile::tempdir_in(std::env::home_dir().context("home")?)?;
    let runtime = root.path().join("daemon");
    let state = root.path().join("state");
    let address = root.path().join("ipc");
    let directory = RuntimeDir::create_all(&runtime)?;
    let instance = directory.lock_instance()?;
    let listener = instance.bind_compio(SocketRole::Control).await?;
    let host = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let run = Uuid::new_v4();
    initialize(
        &state,
        host,
        HostEndpoint::from(&ControlEndpoint::Local(runtime)),
        8,
    )?;

    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let (send_delta, delta_ready) = oneshot::channel();
    let (done, finish_daemon) = oneshot::channel();
    let daemon = Box::pin(async {
        let stream = listener.accept().await?.context("missing control peer")?;
        let (input, output) = stream.split();
        let role = FrameRole::StructuredOnly;
        let mut writer = CompioFrameWriter::start(output, role).await?;
        let mut reader = CompioFrameReader::start(input, role).await?;
        let hello = reader.next_envelope().await?.context("hello")?;
        let (session, reply) = accept_hello(
            &hello,
            PeerRole::Control,
            &host.to_string(),
            &epoch.to_string(),
            &[WATCH_CAPABILITY],
        )?;
        writer.envelope(&reply).await?;
        let request = reader.next_envelope().await?.context("watch")?;
        let subscription = Uuid::new_v4().to_string();
        let frame = |id, seq, body| {
            let mut frame = session.envelope(id, body);
            frame.subscription_id = Some(subscription.clone());
            frame.sequence = Some(seq);
            frame
        };
        let mut initial = agent(run, &location, 1);
        initial.lifecycle = AgentLifecycle::Live as i32;
        initial.summary.as_mut().unwrap().badge = AgentBadge::Working as i32;
        let entities = [workspace(&location), Body::Agent(Box::new(initial))]
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect();
        for body in [
            Message::SnapshotBegin(SnapshotBegin {
                chunks: 1,
                capabilities: session.capabilities.clone(),
            }),
            Message::SnapshotChunk(SnapshotChunk {
                entities,
                ..Default::default()
            }),
            Message::SnapshotEnd(SnapshotEnd {}),
        ] {
            writer
                .envelope(&frame(request.request_id.clone(), 1, body))
                .await?;
        }
        writer
            .envelope(&frame(None, 1, Message::WatchReady(WatchReady {})))
            .await?;
        delta_ready.await?;

        let mut updated = agent(run, &location, 1);
        updated.lifecycle = AgentLifecycle::Live as i32;
        updated.summary.as_mut().unwrap().badge = AgentBadge::NeedsInput as i32;
        updated.summary.as_mut().unwrap().pending_requests = 1;
        writer
            .envelope(&frame(
                None,
                2,
                Message::SnapshotDelta(SnapshotDelta {
                    upsert: vec![SnapshotEntity {
                        body: Some(Body::Agent(Box::new(updated))),
                    }],
                    remove: Vec::new(),
                }),
            ))
            .await?;
        let _ = finish_daemon.await;
        Ok::<_, anyhow::Error>(())
    });

    let consumer = Box::pin(async {
        let mut client = loop {
            if let Some(client) = PresentationClient::connect_if_present(&address).await? {
                break client;
            }
            sleep(Duration::from_millis(10)).await;
        };
        let _ = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32 && page.remote_sequence == Some(1)
        })
        .await?;
        let Message::PresentationRuns(initial_runs) = client
            .request(Message::GetPresentationRuns(GetPresentationRuns {
                page: 0,
            }))
            .await?
        else {
            anyhow::bail!("missing initial runs");
        };
        let rev = initial_runs.state_revision;
        assert!(rev > 0);
        // Behind revision returns immediately.
        let Message::PresentationChanged(immediate) = client
            .request(Message::WaitPresentationChange(WaitPresentationChange {
                after_revision: 0,
            }))
            .await?
        else {
            anyhow::bail!("missing immediate change");
        };
        assert!(immediate.revision >= rev);

        // Waiting after current revision blocks until delta arrives.
        let waiter = client.request(Message::WaitPresentationChange(WaitPresentationChange {
            after_revision: rev,
        }));
        let trigger = async {
            sleep(Duration::from_millis(40)).await;
            let _ = send_delta.send(());
        };
        let (wait_result, _) = futures_util::join!(waiter, trigger);
        let Message::PresentationChanged(changed) = wait_result? else {
            anyhow::bail!("missing change notification");
        };
        assert!(changed.revision > rev);

        let Message::PresentationRuns(updated_runs) = client
            .request(Message::GetPresentationRuns(GetPresentationRuns {
                page: 0,
            }))
            .await?
        else {
            anyhow::bail!("missing updated runs");
        };
        let badge = updated_runs.page.unwrap().slots[0]
            .run
            .as_ref()
            .unwrap()
            .last_badge;
        assert_eq!(badge, AgentBadge::NeedsInput as i32);
        let _ = done.send(());
        Ok(())
    });

    let companion = Box::pin(run_native(&address, &state, std::future::pending()));
    timeout(Duration::from_secs(10), async {
        corvid_async::select! {
            result = consumer => result,
            result = daemon => result.and(Err(anyhow::anyhow!("test daemon stopped early"))),
            result = companion => {
                result.and(Err(anyhow::anyhow!("test companion stopped early")))
            }
        }
    })
    .await?
}

#[test]
fn run_titles_follow_the_owning_pane_or_its_custom_single_pane_tab_name() {
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let Body::Workspace(mut layout) = workspace(&location) else {
        unreachable!();
    };
    layout.tabs[0].manual_name = Some("Release checklist".into());
    layout.tabs[0].nodes[0].title = "Shell".into();

    let split_tab = Uuid::new_v4().to_string();
    let [first, second] = std::array::from_fn(|_| ViewSelection {
        tab_id: split_tab.clone(),
        pane_id: Uuid::new_v4().to_string(),
        ..location.clone()
    });
    layout.tabs.push(TabState {
        tab_id: split_tab,
        label: "Reviews".into(),
        manual_name: Some("Reviews".into()),
        nodes: vec![
            LayoutNodeState {
                body: Some(layout_node_state::Body::Split(SplitState {
                    axis: SplitAxis::Horizontal as i32,
                    children: vec![1, 2],
                })),
                ..Default::default()
            },
            LayoutNodeState {
                body: Some(layout_node_state::Body::PaneId(first.pane_id.clone())),
                title: "Review SSH reconnect".into(),
                ..Default::default()
            },
            LayoutNodeState {
                body: Some(layout_node_state::Body::PaneId(second.pane_id.clone())),
                ..Default::default()
            },
        ],
    });

    let cases = [
        (Uuid::new_v4(), &location, Some("Release checklist")),
        (Uuid::new_v4(), &first, Some("Review SSH reconnect")),
        (Uuid::new_v4(), &second, None),
    ];
    let bodies = std::iter::once(Body::Workspace(layout)).chain(
        cases
            .iter()
            .map(|(run, location, _)| Body::Agent(Box::new(agent(*run, location, 1)))),
    );
    let cache = snapshot(
        bodies
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();

    for (id, _, title) in cases {
        let (_, run) = remote.runs.iter().find(|(key, _)| key.run == id).unwrap();
        assert!(run.observation.eligible);
        assert_eq!(run.display.session_title.as_deref(), title);
    }
}

#[test]
fn presented_attention_propagates_session_title() {
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let Body::Workspace(mut layout) = workspace(&location) else {
        unreachable!();
    };
    layout.tabs[0].manual_name = Some("Deploy checklist".into());
    let run_id = Uuid::new_v4();
    let cache = snapshot(vec![
        SnapshotEntity {
            body: Some(Body::Workspace(layout)),
        },
        SnapshotEntity {
            body: Some(Body::Agent(Box::new(agent(run_id, &location, 1)))),
        },
        SnapshotEntity {
            body: Some(Body::Attention(AttentionState {
                agent_run_id: run_id.to_string(),
                attention_id: Uuid::new_v4().to_string(),
                reason: AttentionReason::Response as i32,
                created_unix_ms: 100,
                ..Default::default()
            })),
        },
    ]);
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    assert_eq!(remote.attention.len(), 1);
    assert_eq!(
        remote.attention[0].session_title.as_deref(),
        Some("Deploy checklist")
    );
}

#[test]
fn excludes_confirmed_process_exits_from_admission_with_an_open_pane() {
    let locations: Vec<_> = (0..3)
        .map(|_| ViewSelection {
            workspace_id: Uuid::new_v4().to_string(),
            tab_id: Uuid::new_v4().to_string(),
            pane_id: Uuid::new_v4().to_string(),
        })
        .collect();
    let bodies = [
        AgentProcessState::Running,
        AgentProcessState::Unknown,
        AgentProcessState::Exited,
    ]
    .into_iter()
    .enumerate()
    .flat_map(|(index, process)| {
        let location = &locations[index];
        let mut agent = agent(Uuid::new_v4(), location, index as u64 + 1);
        agent.summary.as_mut().unwrap().process = process as i32;
        [workspace(location), Body::Agent(Box::new(agent))]
    });
    let cache = snapshot(
        bodies
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    let mut eligible = Vec::new();
    for run in remote.runs.values() {
        assert!(run.observation.ended);
        assert!(!run.observation.navigable);
        assert_eq!(run.observation.eligible, !run.retire);
        if run.observation.eligible {
            eligible.push(run.observation.created_sequence.unwrap());
        }
    }
    eligible.sort_unstable();
    assert_eq!(eligible, [1, 2]);
}

#[test]
fn retires_context_replaced_runs_even_when_pane_stays_open() {
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let running_replaced = Uuid::new_v4();
    let unknown_replaced = Uuid::new_v4();
    let second_location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let mut first = agent(running_replaced, &location, 1);
    first.summary.as_mut().unwrap().end_reason = AgentEndReason::ContextReplaced as i32;
    let mut second = agent(unknown_replaced, &second_location, 2);
    second.summary.as_mut().unwrap().process = AgentProcessState::Unknown as i32;
    second.summary.as_mut().unwrap().end_reason = AgentEndReason::ContextReplaced as i32;

    let cache = snapshot(
        [
            workspace(&location),
            workspace(&second_location),
            Body::Agent(Box::new(first)),
            Body::Agent(Box::new(second)),
        ]
        .into_iter()
        .map(|body| SnapshotEntity { body: Some(body) })
        .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    for run in remote.runs.values() {
        assert!(!run.observation.eligible);
        assert!(run.retire);
    }
}

#[test]
fn deduplicates_same_pane_runs_and_supersedes_older_unknown_or_ended_runs() {
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let stale_id = Uuid::new_v4();
    let live_id = Uuid::new_v4();

    let mut stale = agent(stale_id, &location, 1);
    stale.summary.as_mut().unwrap().process = AgentProcessState::Unknown as i32;
    stale.summary.as_mut().unwrap().badge = AgentBadge::Unknown as i32;

    let mut live = agent(live_id, &location, 2);
    live.lifecycle = AgentLifecycle::Live as i32;
    let live_terminal = {
        let live_summary = live.summary.as_mut().unwrap();
        live_summary.badge = AgentBadge::Working as i32;
        live_summary.terminal_available = true;
        live_summary.terminal_id.clone()
    };

    let cache = snapshot(
        [
            workspace(&location),
            Body::Terminal(TerminalState {
                terminal_id: live_terminal,
                location: Some(location),
                ..Default::default()
            }),
            Body::Agent(Box::new(stale)),
            Body::Agent(Box::new(live)),
        ]
        .into_iter()
        .map(|body| SnapshotEntity { body: Some(body) })
        .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    let find = |id| remote.runs.iter().find(|(key, _)| key.run == id).unwrap().1;
    assert!(!find(stale_id).observation.eligible);
    assert!(find(stale_id).retire);
    assert!(find(live_id).observation.eligible);
    assert!(!find(live_id).retire);
}

#[test]
fn bounded_attention_includes_queued_runs_and_request_metadata() {
    let first = Uuid::new_v4();
    let queued = Uuid::new_v4();
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let queued_location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let request = Uuid::new_v4().to_string();
    let mut bodies = vec![
        workspace(&location),
        workspace(&queued_location),
        Body::Agent(Box::new(agent(first, &location, 1))),
        Body::Agent(Box::new(agent(queued, &queued_location, 2))),
        Body::Request(RequestState {
            agent_run_id: queued.to_string(),
            request_id: request.clone(),
            kind: InputRequestKind::Permission as i32,
            status: InputRequestStatus::Unverified as i32,
            evidence: Some(evidence()),
        }),
    ];
    for index in 0..=crate::PRESENTATION_ATTENTION_LIMIT {
        bodies.push(Body::Attention(AttentionState {
            agent_run_id: queued.to_string(),
            attention_id: Uuid::new_v4().to_string(),
            reason: AttentionReason::Input as i32,
            created_unix_ms: index as u64 + 1,
            request_id: Some(request.clone()),
            ..Default::default()
        }));
    }
    bodies.push(Body::Attention(AttentionState {
        agent_run_id: first.to_string(),
        attention_id: Uuid::new_v4().to_string(),
        reason: AttentionReason::Response as i32,
        acknowledged_unix_ms: Some(1),
        ..Default::default()
    }));
    let cache = snapshot(
        bodies
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    let observations = remote
        .runs
        .iter()
        .map(|(key, run)| (*key, run.observation))
        .collect();
    let mut slots = crate::SlotLayout::new(1).unwrap();
    slots.reconcile(&observations, &BTreeSet::new()).unwrap();
    assert_eq!(slots.slots()[0].run.unwrap().run, first);
    assert_eq!(slots.overflow().next().unwrap().run, queued);
    assert_eq!(remote.attention.len(), crate::PRESENTATION_ATTENTION_LIMIT);
    assert_eq!(remote.omitted_attention, 1);
    assert!(
        remote
            .attention
            .iter()
            .all(
                |alert| alert.run.as_ref().unwrap().agent_run_id == queued.to_string()
                    && alert.request_kind == Some(InputRequestKind::Permission as i32)
                    && alert.request_status == Some(InputRequestStatus::Unverified as i32)
            )
    );
    assert!(
        remote
            .attention
            .windows(2)
            .all(|pair| pair[0].created_unix_ms > pair[1].created_unix_ms)
    );
    assert_eq!(
        remote.panes,
        BTreeSet::from([
            Uuid::parse_str(&location.pane_id).unwrap(),
            Uuid::parse_str(&queued_location.pane_id).unwrap(),
        ])
    );
}

#[test]
fn priority_uses_request_opening_time_and_only_the_latest_unread_result() {
    let [waiting, finished, working] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let request = Uuid::new_v4().to_string();
    let mut bodies = vec![workspace(&location)];
    for (run, badge) in [
        (waiting, AgentBadge::NeedsInput),
        (finished, AgentBadge::ResponseObserved),
        (working, AgentBadge::Unknown),
    ] {
        let mut state = agent(run, &location, 1);
        let summary = state.summary.as_mut().unwrap();
        summary.badge = badge as i32;
        if run == working {
            state.prompt_observation = PromptObservation::ModelRequested as i32;
            summary.prompt_observed_unix_ms = Some(60);
            summary.unverified_requests = 1;
        }
        bodies.push(Body::Agent(Box::new(state)));
    }
    bodies.push(Body::Request(RequestState {
        agent_run_id: waiting.to_string(),
        request_id: request.clone(),
        kind: InputRequestKind::Question as i32,
        status: InputRequestStatus::Pending as i32,
        evidence: Some(EvidenceState {
            observed_unix_ms: 40,
            ..evidence()
        }),
    }));
    for (run, reason, created, acknowledged, request_id) in [
        (waiting, AttentionReason::Input, 10, Some(30), Some(request)),
        (finished, AttentionReason::Response, 20, None, None),
        (finished, AttentionReason::Response, 30, Some(40), None),
        (working, AttentionReason::Failure, 50, None, None),
    ] {
        bodies.push(Body::Attention(AttentionState {
            agent_run_id: run.to_string(),
            attention_id: Uuid::new_v4().to_string(),
            reason: reason as i32,
            created_unix_ms: created,
            acknowledged_unix_ms: acknowledged,
            request_id,
        }));
    }
    let cache = snapshot(
        bodies
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    let display = |run| {
        &remote
            .runs
            .iter()
            .find(|(key, _)| key.run == run)
            .unwrap()
            .1
            .display
    };
    assert_eq!(display(waiting).pending_since_unix_ms, Some(10));
    assert_eq!(display(finished).new_result_unix_ms, None);
    assert_eq!(
        display(working).prompt_observation,
        PromptObservation::ModelRequested as i32
    );
    assert_eq!(display(working).prompt_observed_unix_ms, Some(60));
    assert_eq!(display(working).unverified_requests, 1);
    assert_eq!(display(working).new_result_unix_ms, None);
}

#[test]
fn unlinked_input_alerts_use_latest_timestamp_instead_of_earlier_turns() {
    let osc_run = Uuid::new_v4();
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let mut state = agent(osc_run, &location, 1);
    state.summary.as_mut().unwrap().badge = AgentBadge::NeedsInput as i32;
    let mut bodies = vec![workspace(&location), Body::Agent(Box::new(state))];
    for (created, acknowledged) in [(10, Some(20)), (50, None), (100, None)] {
        bodies.push(Body::Attention(AttentionState {
            agent_run_id: osc_run.to_string(),
            attention_id: Uuid::new_v4().to_string(),
            reason: AttentionReason::Input as i32,
            created_unix_ms: created,
            acknowledged_unix_ms: acknowledged,
            request_id: None,
        }));
    }
    let cache = snapshot(
        bodies
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    let display = &remote.runs.values().next().unwrap().display;
    assert_eq!(display.pending_since_unix_ms, Some(100));
}

#[test]
fn pending_request_ignores_older_unlinked_and_resolved_input_alerts() {
    let run_id = Uuid::new_v4();
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let resolved_request = Uuid::new_v4().to_string();
    let active_request = Uuid::new_v4().to_string();
    let mut state = agent(run_id, &location, 1);
    state.summary.as_mut().unwrap().badge = AgentBadge::NeedsInput as i32;
    let mut bodies = vec![
        workspace(&location),
        Body::Agent(Box::new(state)),
        Body::Request(RequestState {
            agent_run_id: run_id.to_string(),
            request_id: resolved_request.clone(),
            kind: InputRequestKind::Question as i32,
            status: InputRequestStatus::Resolved as i32,
            evidence: Some(EvidenceState {
                observed_unix_ms: 6,
                ..evidence()
            }),
        }),
        Body::Request(RequestState {
            agent_run_id: run_id.to_string(),
            request_id: active_request.clone(),
            kind: InputRequestKind::Question as i32,
            status: InputRequestStatus::Pending as i32,
            evidence: Some(EvidenceState {
                observed_unix_ms: 80,
                ..evidence()
            }),
        }),
    ];
    for (created, request_id) in [
        (5, Some(resolved_request)),
        (10, None),
        (70, Some(active_request)),
    ] {
        bodies.push(Body::Attention(AttentionState {
            agent_run_id: run_id.to_string(),
            attention_id: Uuid::new_v4().to_string(),
            reason: AttentionReason::Input as i32,
            created_unix_ms: created,
            acknowledged_unix_ms: None,
            request_id,
        }));
    }
    let cache = snapshot(
        bodies
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    let display = &remote.runs.values().next().unwrap().display;
    assert_eq!(display.pending_since_unix_ms, Some(70));
}

#[test]
fn degraded_recovered_runs_project_inferred_badge_while_keeping_degraded_collection() {
    let working_run = Uuid::new_v4();
    let ready_run = Uuid::new_v4();
    let responded_run = Uuid::new_v4();
    let unverified_run = Uuid::new_v4();
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };

    let make_agent =
        |run_id: Uuid, activity: AgentActivity, prompt_obs: PromptObservation, unverified: u32| {
            let mut state = agent(run_id, &location, 1);
            state.activity = activity as i32;
            state.prompt_observation = prompt_obs as i32;
            let summary = state.summary.as_mut().unwrap();
            summary.badge = AgentBadge::Unknown as i32;
            summary.collection = AgentCollection::Degraded as i32;
            summary.unverified_requests = unverified;
            summary.prompt_observation = prompt_obs as i32;
            Body::Agent(Box::new(state))
        };

    let mut bodies = vec![workspace(&location)];
    bodies.extend([
        make_agent(
            working_run,
            AgentActivity::Working,
            PromptObservation::ModelRequested,
            0,
        ),
        make_agent(
            ready_run,
            AgentActivity::AwaitingPrompt,
            PromptObservation::Unspecified,
            0,
        ),
        make_agent(
            responded_run,
            AgentActivity::AwaitingPrompt,
            PromptObservation::Responded,
            0,
        ),
        make_agent(
            unverified_run,
            AgentActivity::Working,
            PromptObservation::Submitted,
            1,
        ),
    ]);
    let cache = snapshot(
        bodies
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect(),
    );
    let remote = Remote::read(&cache, &Uuid::new_v4().to_string()).unwrap();
    let find = |id: Uuid| {
        &remote
            .runs
            .iter()
            .find(|(key, _)| key.run == id)
            .unwrap()
            .1
            .display
    };

    assert_eq!(find(working_run).last_badge, AgentBadge::Working as i32);
    assert_eq!(
        find(working_run).collection,
        AgentCollection::Degraded as i32
    );
    assert_eq!(
        find(working_run).confidence,
        EvidenceConfidence::Inferred as i32
    );

    assert_eq!(find(ready_run).last_badge, AgentBadge::Ready as i32);
    assert_eq!(find(ready_run).collection, AgentCollection::Degraded as i32);

    assert_eq!(
        find(responded_run).last_badge,
        AgentBadge::ResponseObserved as i32
    );

    assert_eq!(find(unverified_run).last_badge, AgentBadge::Unknown as i32);
}

#[cfg(unix)]
#[compio::test]
async fn companion_preserves_pin_and_recovers_degraded_badge_across_daemon_epoch_switch()
-> anyhow::Result<()> {
    use std::time::Duration;

    use anyhow::Context;
    use compio::time::{sleep, timeout};
    use corvid_async::oneshot;
    use corvid_protocol::unix::{RuntimeDir, SocketRole};
    use corvid_protocol::wire::envelope::Body as Message;
    use corvid_protocol::wire::{
        EditSlotLayout, PinSlot, PresentedSlotToken, SnapshotBegin, SnapshotChunk, SnapshotDelta,
        SnapshotEnd, WatchReady,
    };
    use corvid_protocol::{
        CompioFrameReader, CompioFrameWriter, FrameRole, accept_hello, snapshot::WATCH_CAPABILITY,
    };

    use crate::{PresentationClient, run_native};

    let root = tempfile::tempdir_in(std::env::home_dir().unwrap())?;
    let daemon_dir = root.path().join("daemon");
    let state = root.path().join("companion");
    let address = root.path().join("presentation");
    let host = Uuid::new_v4();
    let epoch1 = Uuid::new_v4();
    let epoch2 = Uuid::new_v4();
    let run1 = Uuid::new_v4();
    let run2 = Uuid::new_v4();
    let location = ViewSelection {
        workspace_id: Uuid::new_v4().to_string(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let runtime = RuntimeDir::create_all(&daemon_dir)?;
    let instance = runtime.lock_instance()?;
    let listener = instance.bind_compio(SocketRole::Control).await?;
    crate::initialize(
        &state,
        host,
        crate::HostEndpoint::Local {
            runtime_dir: daemon_dir,
        },
        1,
    )?;

    let (send_switch, switch_epoch) = oneshot::channel::<()>();
    let (send_delta, delta_ready) = oneshot::channel::<()>();
    let (done, finish_daemon) = oneshot::channel::<()>();

    let daemon = Box::pin(async move {
        // Epoch 1
        let stream1 = loop {
            if let Some(stream) = listener.accept().await? {
                break stream;
            }
        };
        {
            let (read, write) = compio::io::util::Splittable::split(stream1);
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;
            let hello = reader.next_envelope().await?.context("hello1")?;
            let (session, reply) = accept_hello(
                &hello,
                corvid_protocol::PeerRole::Control,
                &host.to_string(),
                &epoch1.to_string(),
                &[WATCH_CAPABILITY],
            )?;
            writer.envelope(&reply).await?;
            let request = reader.next_envelope().await?.context("watch1")?;
            let sub1 = Uuid::new_v4().to_string();
            let frame1 = |id, seq, body| {
                let mut f = session.envelope(id, body);
                f.subscription_id = Some(sub1.clone());
                f.sequence = Some(seq);
                f
            };
            let mut initial = agent(run1, &location, 1);
            initial.lifecycle = AgentLifecycle::Live as i32;
            initial.activity = AgentActivity::Working as i32;
            initial.summary.as_mut().unwrap().badge = AgentBadge::Working as i32;
            let entities = [workspace(&location), Body::Agent(Box::new(initial))]
                .into_iter()
                .map(|body| SnapshotEntity { body: Some(body) })
                .collect();
            for body in [
                Message::SnapshotBegin(SnapshotBegin {
                    chunks: 1,
                    capabilities: session.capabilities.clone(),
                }),
                Message::SnapshotChunk(SnapshotChunk {
                    entities,
                    ..Default::default()
                }),
                Message::SnapshotEnd(SnapshotEnd {}),
            ] {
                writer
                    .envelope(&frame1(request.request_id.clone(), 1, body))
                    .await?;
            }
            writer
                .envelope(&frame1(None, 1, Message::WatchReady(WatchReady {})))
                .await?;
            switch_epoch.await?;
        }

        // Epoch 2 (simulates upgraded daemon with recovered Degraded run on same pane)
        let stream2 = loop {
            if let Some(stream) = listener.accept().await? {
                break stream;
            }
        };
        let (read, write) = compio::io::util::Splittable::split(stream2);
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;
        let hello = reader.next_envelope().await?.context("hello2")?;
        let (session, reply) = accept_hello(
            &hello,
            corvid_protocol::PeerRole::Control,
            &host.to_string(),
            &epoch2.to_string(),
            &[WATCH_CAPABILITY],
        )?;
        writer.envelope(&reply).await?;
        let request = reader.next_envelope().await?.context("watch2")?;
        let sub2 = Uuid::new_v4().to_string();
        let frame2 = |id, seq, body| {
            let mut f = session.envelope(id, body);
            f.subscription_id = Some(sub2.clone());
            f.sequence = Some(seq);
            f
        };
        let mut recovered = agent(run2, &location, 1);
        recovered.lifecycle = AgentLifecycle::Live as i32;
        recovered.activity = AgentActivity::Working as i32;
        recovered.prompt_observation = PromptObservation::ModelRequested as i32;
        {
            let summary = recovered.summary.as_mut().unwrap();
            summary.badge = AgentBadge::Unknown as i32;
            summary.collection = AgentCollection::Degraded as i32;
            summary.prompt_observation = PromptObservation::ModelRequested as i32;
        }
        let entities = [workspace(&location), Body::Agent(Box::new(recovered))]
            .into_iter()
            .map(|body| SnapshotEntity { body: Some(body) })
            .collect();
        for body in [
            Message::SnapshotBegin(SnapshotBegin {
                chunks: 1,
                capabilities: session.capabilities.clone(),
            }),
            Message::SnapshotChunk(SnapshotChunk {
                entities,
                ..Default::default()
            }),
            Message::SnapshotEnd(SnapshotEnd {}),
        ] {
            writer
                .envelope(&frame2(request.request_id.clone(), 1, body))
                .await?;
        }
        writer
            .envelope(&frame2(None, 1, Message::WatchReady(WatchReady {})))
            .await?;
        delta_ready.await?;

        let mut healthy = agent(run2, &location, 1);
        healthy.lifecycle = AgentLifecycle::Live as i32;
        healthy.activity = AgentActivity::AwaitingPrompt as i32;
        healthy.prompt_observation = PromptObservation::Responded as i32;
        {
            let summary = healthy.summary.as_mut().unwrap();
            summary.badge = AgentBadge::ResponseObserved as i32;
            summary.collection = AgentCollection::Healthy as i32;
            summary.prompt_observation = PromptObservation::Responded as i32;
        }
        writer
            .envelope(&frame2(
                None,
                2,
                Message::SnapshotDelta(SnapshotDelta {
                    upsert: vec![SnapshotEntity {
                        body: Some(Body::Agent(Box::new(healthy))),
                    }],
                    remove: Vec::new(),
                }),
            ))
            .await?;
        let _ = finish_daemon.await;
        Ok::<_, anyhow::Error>(())
    });

    let consumer = Box::pin(async {
        let mut client = loop {
            if let Some(client) = PresentationClient::connect_if_present(&address).await? {
                break client;
            }
            sleep(Duration::from_millis(10)).await;
        };
        let epoch1_page = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32
                && page.remote_epoch.as_deref() == Some(&epoch1.to_string())
        })
        .await?;
        let slot1 = &epoch1_page.slots[0];
        let reply = client
            .request(Message::EditSlotLayout(EditSlotLayout {
                control_generation: epoch1_page.control_generation.clone(),
                action: Some(corvid_protocol::wire::edit_slot_layout::Action::Pin(
                    PinSlot {
                        slot: Some(PresentedSlotToken {
                            slot_id: slot1.slot_id,
                            revision: Some(slot1.revision),
                            run: slot1.run.as_ref().and_then(|r| r.key.clone()),
                        }),
                        pinned: Some(true),
                    },
                )),
            }))
            .await?;
        assert!(matches!(reply, Message::SlotLayoutEdited(_)));

        let _ = send_switch.send(());
        let epoch2_page = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32
                && page.remote_epoch.as_deref() == Some(&epoch2.to_string())
        })
        .await?;
        let recovered_slot = &epoch2_page.slots[0];
        assert!(recovered_slot.pinned);
        let recovered_run = recovered_slot.run.as_ref().unwrap();
        assert_eq!(recovered_run.last_badge, AgentBadge::Working as i32);
        assert_eq!(recovered_run.collection, AgentCollection::Degraded as i32);

        let _ = send_delta.send(());
        let healthy_page = wait_for_runs(&mut client, |page| {
            page.connection == CompanionConnection::Ready as i32
                && page.remote_epoch.as_deref() == Some(&epoch2.to_string())
                && page.remote_sequence == Some(2)
        })
        .await?;
        let healthy_run = healthy_page.slots[0].run.as_ref().unwrap();
        assert_eq!(healthy_run.last_badge, AgentBadge::ResponseObserved as i32);
        assert_eq!(healthy_run.collection, AgentCollection::Healthy as i32);

        let _ = done.send(());
        Ok::<_, anyhow::Error>(())
    });

    let companion = Box::pin(run_native(&address, &state, std::future::pending()));
    timeout(Duration::from_secs(10), async {
        corvid_async::select! {
            result = daemon => result,
            result = consumer => result,
            result = companion => result,
        }
    })
    .await?
}
