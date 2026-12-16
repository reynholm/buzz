use super::*;
use crate::queue::{EventQueue, QueuedEvent};
use nostr::{EventBuilder, Keys, Kind, Tag};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(target_os = "linux")]
pub(crate) async fn resource_adapter(
    directory: &std::path::Path,
    failure: &str,
    trigger: &str,
) -> (AcpClient, std::path::PathBuf) {
    let script = r#"
import json, pathlib, sys
directory, failure, trigger = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method')
    with (directory / 'resource-methods.log').open('a') as log:
        log.write(str(method) + '\n')
    if method == trigger:
        state = pathlib.Path((directory / 'receipt-path').read_text())
        temporary = state.with_suffix('.next')
        temporary.write_text(json.dumps({'state': failure}))
        temporary.replace(state)
        continue
    if method == 'session/prompt' or 'id' not in request:
        continue
    result = {'protocolVersion': 1} if method == 'initialize' else {}
    if method == 'session/new':
        result = {'sessionId': 'resource-session'}
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
"#;
    let mut acp = AcpClient::spawn(
        "python3",
        &[
            "-u".into(),
            "-c".into(),
            script.into(),
            directory.to_string_lossy().into_owned(),
            failure.into(),
            trigger.into(),
        ],
        &[],
        false,
    )
    .await
    .unwrap();
    acp.initialize().await.unwrap();
    let group = acp.inject_unverified_resource_scope();
    std::fs::write(group.join("memory.events"), "oom_kill 0\n").unwrap();
    std::fs::write(
        directory.join("receipt-path"),
        group.parent().unwrap().join("state.json").to_str().unwrap(),
    )
    .unwrap();
    (acp, group)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn resource_failure_during_idle_cancel_is_terminal_for_both_prompt_paths() {
    for initial in [false, true] {
        for failure in ["oom", "guard_failed"] {
            let dir = tempfile::tempdir().unwrap();
            let (acp, group) = resource_adapter(dir.path(), failure, "session/cancel").await;
            let agent = OwnedAgent {
                index: 0,
                acp,
                state: SessionState::default(),
                model_capabilities: None,
                desired_model: None,
                model_overridden: false,
                desired_model_request_id: None,
                desired_model_pending_ack: false,
                startup_effort: None,
                agent_name: "resource-probe".into(),
                goose_system_prompt_supported: None,
                protocol_version: 1,
                background_context: None,
            };
            let channel = Uuid::new_v4();
            let scope = SessionScope::Thread {
                channel_id: channel,
                root_event_id: "a".repeat(64),
            };
            let event = EventBuilder::new(Kind::Custom(9), "please continue")
                .sign_with_keys(&Keys::generate())
                .unwrap();
            let mut queue = EventQueue::new(DedupMode::Queue);
            queue.push(QueuedEvent {
                channel_id: channel,
                scope: scope.clone(),
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
                edit: None,
            });
            let mut ctx = tests::make_prompt_context_no_owner();
            ctx.cwd = dir.path().to_string_lossy().into_owned();
            ctx.memory_enabled = false;
            ctx.context_message_limit = 0;
            ctx.dedup_mode = DedupMode::Queue;
            ctx.idle_timeout = Duration::from_millis(100);
            ctx.initial_message = initial.then(|| "configured bootstrap".into());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            ctx.rest_client.base_url = format!("http://{}", listener.local_addr().unwrap());
            ctx.channel_info = ChannelInfoResolver::new(HashMap::new(), ctx.rest_client.clone());
            let server = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut request = [0; 8192];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await;
                }
            });
            let ctx = Arc::new(ctx);
            let mut pool = AgentPool::from_slots(vec![Some(agent)]);
            assert_eq!(
                background_work_tests::dispatch(&mut pool, &mut queue, &ctx),
                1
            );
            let result = timeout(Duration::from_secs(5), pool.result_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let methods = std::fs::read_to_string(dir.path().join("resource-methods.log")).unwrap();
            assert_eq!(
                methods
                    .lines()
                    .filter(|line| *line == "session/prompt")
                    .count(),
                1
            );
            assert!(methods.lines().any(|line| line == "session/cancel"));
            assert!(
                matches!((&result.outcome, failure),
                    (PromptOutcome::Error(AcpError::ResourceLimit { .. }), "oom")
                    | (PromptOutcome::Error(AcpError::ResourceGuard(_)), "guard_failed")),
                "idle cancellation lost the terminal resource cause: initial={initial}, failure={failure}"
            );
            let config = crate::build_mcp_servers_tests::test_config();
            let mut circuits = vec![crate::SlotCircuit {
                crash_times: vec![],
                open_until: None,
                respawn_in_flight: false,
            }];
            let (tx, mut rx) = mpsc::channel(8);
            let mut tasks = JoinSet::new();
            crate::handle_prompt_result(
                &mut pool,
                &mut queue,
                &config,
                result,
                &mut false,
                &HashSet::new(),
                &mut circuits,
                &tx,
                &mut tasks,
                None,
                None,
                &mut tokio::time::Instant::now(),
            );
            assert_eq!(
                queue.queued_event_count(&scope),
                0,
                "resource failure replayed the original batch"
            );
            assert!(!queue.has_undispatched_work());
            assert_eq!(pool.live_count(), 0, "resource-failed worker was reused");
            let returned = timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let retirement = returned
                .retirement
                .expect("checked retirement was bypassed");
            assert_eq!(retirement.report, crate::acp::TerminationReport::Unverified);
            assert!(
                returned.result.is_err(),
                "replacement started before verified cleanup"
            );
            let mut retained = retirement
                .retained
                .expect("original worker ownership was discarded");
            std::fs::write(group.join("cgroup.events"), "populated 0\n").unwrap();
            retained.acp.shutdown().await;
            tasks.shutdown().await;
            pool.join_set.shutdown().await;
            server.abort();
        }
    }
}

#[tokio::test]
async fn provider_failure_requeues_original_event_and_commits_only_after_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("prompts.jsonl");
    let mut acp = AcpClient::spawn(
        "python3",
        &[
            "-u".into(),
            "-c".into(),
            crate::acp::provider_failure_tests::ADAPTER.into(),
        ],
        &[
            ("FAIL_FIRST".into(), "1".into()),
            ("PROMPTS_LOG".into(), log.to_string_lossy().into_owned()),
        ],
        false,
    )
    .await
    .unwrap();
    acp.initialize().await.unwrap();
    let agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "provider-probe".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
        background_context: None,
    };
    let channel = Uuid::new_v4();
    let scope = SessionScope::Thread {
        channel_id: channel,
        root_event_id: "a".repeat(64),
    };
    let event = EventBuilder::new(Kind::Custom(9), "please continue")
        .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
        .tag(Tag::parse(["e", &"a".repeat(64), "", "reply"]).unwrap())
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let event_id = event.id.to_hex();
    let mut queue = EventQueue::new(DedupMode::Queue);
    queue.push(QueuedEvent {
        channel_id: channel,
        scope: scope.clone(),
        event,
        prompt_tag: "test".into(),
        received_at: std::time::Instant::now(),
        edit: None,
    });
    let mut ctx = tests::make_prompt_context_no_owner();
    ctx.cwd = dir.path().to_string_lossy().into_owned();
    ctx.memory_enabled = false;
    ctx.context_message_limit = 0;
    ctx.dedup_mode = DedupMode::Queue;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    ctx.rest_client.base_url = format!("http://{}", listener.local_addr().unwrap());
    ctx.channel_info = ChannelInfoResolver::new(HashMap::new(), ctx.rest_client.clone());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0; 8192];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await;
        }
    });
    let ctx = Arc::new(ctx);
    let mut pool = AgentPool::from_slots(vec![Some(agent)]);
    assert_eq!(
        background_work_tests::dispatch(&mut pool, &mut queue, &ctx),
        1
    );
    let result = timeout(Duration::from_secs(10), pool.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result.outcome,
        PromptOutcome::Error(AcpError::AgentError { .. })
    ));
    assert!(!result
        .agent
        .state
        .deliveries
        .get(&scope)
        .is_some_and(|delivery| { delivery.delivered_event_ids.contains(&event_id) }));
    assert_eq!(
        result.agent.state.sessions.get(&scope).map(String::as_str),
        Some("provider-session")
    );
    background_work_tests::apply_result(&mut pool, &mut queue, result, None, &HashSet::new());
    assert_eq!(queue.queued_event_count(&scope), 1);
    tokio::time::sleep_until(queue.next_retry_deadline().unwrap().into()).await;
    assert_eq!(
        background_work_tests::dispatch(&mut pool, &mut queue, &ctx),
        1
    );
    let result = timeout(Duration::from_secs(10), pool.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    assert!(result.agent.state.deliveries[&scope]
        .delivered_event_ids
        .contains(&event_id));
    background_work_tests::apply_result(&mut pool, &mut queue, result, None, &HashSet::new());
    assert_eq!(queue.queued_event_count(&scope), 0);
    let prompts = std::fs::read_to_string(log).unwrap();
    assert_eq!(prompts.lines().count(), 2);
    assert!(prompts.lines().all(|line| line.contains(&event_id)));
    for agent in pool.agents.iter_mut().flatten() {
        agent.acp.shutdown().await;
    }
    server.abort();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn codex_host_loss_does_not_replay_and_replaces_only_after_collection() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let adapter = dir.path().join("codex-acp");
    std::fs::write(&adapter, r#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
root = pathlib.Path(sys.argv[1])
old_worker = not (root / 'worker-started').exists()
(root / 'worker-started').touch()
child = None
for line in sys.stdin:
    req = json.loads(line)
    method = req['method']
    if 'id' not in req:
        continue
    result = {}
    if method == 'initialize':
        result = {'protocolVersion': 2, 'agentInfo': {'name': '@agentclientprotocol/codex-acp', 'version': '2.1.1'}}
    elif method == 'session/new':
        result = {'sessionId': f'codex-session-{os.getpid()}'}
    elif method == 'session/prompt':
        params = req['params']
        with (root / 'prompts').open('a') as log:
            print(json.dumps(params), file=log)
        if old_worker and child is None:
            child = subprocess.Popen([sys.executable, '-c', """
from pathlib import Path
import sys, time
root = Path(sys.argv[1])
deadline = time.monotonic() + 20
while not (root / 'release').exists() and time.monotonic() < deadline:
    time.sleep(0.01)
if (root / 'release').exists():
    (root / 'child-result').touch()
""", str(root)])
            title = 'Code Mode is unavailable because failed to spawn code-mode host /old package/bin/codex-code-mode-host: host executable was not found. Code mode will fail closed; enable `features.code_mode_host` and install `codex-code-mode-host`.'
            failure = {'id': 'notice-1', 'revision': 1, 'category': 'unknown', 'severity': 'warning', 'title': title, 'actions': []}
            update = {'sessionUpdate': 'session_info_update', '_meta': {'jetbrains': {'air': {'version': 1, 'sessionFailure': failure}}}}
            print(json.dumps({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': params['sessionId'], 'update': update}}), flush=True)
        result = {'stopReason': 'end_turn'}
    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': result}), flush=True)
"#).unwrap();
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = crate::build_mcp_servers_tests::test_config();
    config.agent_command = adapter.to_string_lossy().into_owned();
    config.agent_args = vec![dir.path().to_string_lossy().into_owned()];
    let (acp, protocol_version, agent_name) = crate::spawn_and_init(
        &config.agent_command,
        &config.agent_args,
        &[],
        false,
        0,
        None,
    )
    .await
    .unwrap();
    let old_process = acp.process_instance;
    let make_worker = |acp, protocol_version, agent_name| OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name,
        goose_system_prompt_supported: None,
        protocol_version,
        background_context: None,
    };
    let mut pool =
        AgentPool::from_slots(vec![Some(make_worker(acp, protocol_version, agent_name))]);
    let scope = SessionScope::Thread {
        channel_id: Uuid::new_v4(),
        root_event_id: "a".repeat(64),
    };
    let event = EventBuilder::new(Kind::Custom(9), "original request")
        .tag(Tag::parse(["e", &"a".repeat(64), "", "reply"]).unwrap())
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let event_id = event.id.to_hex();
    let mut queue = EventQueue::new(DedupMode::Queue);
    queue.push(QueuedEvent {
        channel_id: scope.channel_id(),
        scope: scope.clone(),
        event,
        prompt_tag: "test".into(),
        received_at: std::time::Instant::now(),
        edit: None,
    });
    let mut ctx = tests::make_prompt_context_no_owner();
    ctx.cwd = dir.path().to_string_lossy().into_owned();
    ctx.memory_enabled = false;
    ctx.context_message_limit = 0;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    ctx.rest_client.base_url = format!("http://{}", listener.local_addr().unwrap());
    ctx.channel_info = ChannelInfoResolver::new(HashMap::new(), ctx.rest_client.clone());
    let (notices, mut published) = mpsc::unbounded_channel();
    let relay = axum::Router::new()
        .route(
            "/query",
            axum::routing::post(|| async { axum::Json(serde_json::json!([])) }),
        )
        .route(
            "/events",
            axum::routing::post(
                move |axum::Json(event): axum::Json<nostr::Event>| async move {
                    if event.kind == Kind::Custom(9) {
                        notices.send(event).unwrap();
                    }
                    axum::Json(serde_json::json!({"accepted": true}))
                },
            ),
        );
    let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });
    let ctx = Arc::new(ctx);
    let (tx, mut rx) = mpsc::channel(8);
    let mut tasks = JoinSet::new();
    let mut circuits = vec![crate::SlotCircuit {
        crash_times: vec![],
        open_until: None,
        respawn_in_flight: false,
    }];
    let mut replace = |pool: &mut AgentPool| {
        crate::worker_retirement::replace_failed_codex_workers(
            pool,
            &config,
            &mut circuits,
            &tx,
            &mut tasks,
            None,
        );
    };

    assert_eq!(
        background_work_tests::dispatch(&mut pool, &mut queue, &ctx),
        1
    );
    let result = timeout(Duration::from_secs(10), pool.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&result.outcome, PromptOutcome::Error(AcpError::CodexHostUnavailable(title))
        if title.ends_with("/old package/bin/codex-code-mode-host: host executable was not found"))
    );
    assert!(!result
        .agent
        .state
        .deliveries
        .get(&scope)
        .is_some_and(|ledger| ledger.delivered_event_ids.contains(&event_id)));
    let old_session = result.agent.state.sessions[&scope].clone();
    background_work_tests::apply_result(
        &mut pool,
        &mut queue,
        result,
        Some(&ctx.rest_client),
        &HashSet::new(),
    );
    let notice = timeout(Duration::from_secs(5), published.recv())
        .await
        .unwrap()
        .unwrap();
    notice.verify().unwrap();
    assert_eq!(notice.pubkey, ctx.agent_keys.public_key());
    assert_eq!(
        crate::queue::parse_thread_tags(&notice)
            .root_event_id
            .as_deref(),
        scope.root_event_id(),
    );
    assert!(
        !queue.has_undispatched_work(),
        "the failed request must never be replayed"
    );
    assert!(
        pool.has_runtime_hold(),
        "an actual child must hold the failed worker"
    );
    assert!(pool.try_claim(Some(&scope)).is_none());
    assert!(pool.try_claim(None).is_none());
    replace(&mut pool);
    assert!(pool.slot_alive(0), "replacement must wait for the child");
    assert!(rx.try_recv().is_err());

    background_work_tests::push_new_message(&mut queue, &scope);
    assert_eq!(
        background_work_tests::dispatch(&mut pool, &mut queue, &ctx),
        0
    );
    std::fs::write(dir.path().join("release"), "").unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            pool.queue_finished_background_work(&mut queue);
            if pool.runtime_holds[&0].collection_pending {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(dir.path().join("child-result").exists());
    replace(&mut pool);
    assert!(
        pool.slot_alive(0),
        "replacement must also wait for collection"
    );
    assert_eq!(
        background_work_tests::dispatch(&mut pool, &mut queue, &ctx),
        1
    );
    let result = timeout(Duration::from_secs(10), pool.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.agent.state.sessions[&scope], old_session);
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    background_work_tests::apply_result(&mut pool, &mut queue, result, None, &HashSet::new());
    assert!(
        pool.try_claim(Some(&scope)).is_none(),
        "completed collection must not heal the worker"
    );
    replace(&mut pool);
    let replacement = timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (acp, protocol_version, agent_name) = replacement.result.unwrap();
    assert_ne!(acp.process_instance, old_process);
    pool.return_agent(make_worker(acp, protocol_version, agent_name));
    assert_eq!(
        background_work_tests::dispatch(&mut pool, &mut queue, &ctx),
        1
    );
    let mut result = timeout(Duration::from_secs(10), pool.result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    assert_ne!(result.agent.state.sessions[&scope], old_session);
    result.agent.acp.shutdown().await;

    let log = std::fs::read_to_string(dir.path().join("prompts")).unwrap();
    let prompts: Vec<_> = log.lines().collect();
    assert_eq!(prompts.len(), 3);
    assert!(prompts[0].contains("original request"));
    assert!(prompts[1].contains("The background child process"));
    assert!(prompts[2].contains("unrelated new request"));
    assert!(prompts[1..]
        .iter()
        .all(|prompt| !prompt.contains(&event_id)));
    relay_task.abort();
}
