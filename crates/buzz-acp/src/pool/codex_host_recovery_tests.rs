//! Exercise Codex host failure through the ACP pipes, dispatcher and queue.
use super::*;
use crate::queue::{EventQueue, QueuedEvent};
use nostr::{EventBuilder, Keys, Kind, Tag};
use std::os::unix::fs::PermissionsExt;

const ADAPTER: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, signal, subprocess, sys, time
root = pathlib.Path(sys.argv[1])
case = sys.argv[2]
kimi = case == 'steer_fallback_kimi'
old_worker = not (root / 'worker-started').exists()
(root / 'worker-started').touch()
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
prompts = 0
session = f'codex-session-{os.getpid()}'

def send(**fields):
    print(json.dumps(dict(jsonrpc='2.0', **fields)), flush=True)

def warn():
    title = 'Code Mode is unavailable because failed to spawn code-mode host /old package/bin/codex-code-mode-host: host executable was not found. Code mode will fail closed; enable `features.code_mode_host` and install `codex-code-mode-host`.'
    failure = {'id': f'notice-{prompts}', 'revision': 1, 'category': 'unknown', 'severity': 'warning', 'title': title, 'actions': []}
    update = {'sessionUpdate': 'session_info_update', '_meta': {'jetbrains': {'air': {'version': 1, 'sessionFailure': failure}}}}
    send(method='session/update', params={'sessionId': session, 'update': update})

def await_warning_read():
    # A response proves Buzz has consumed all preceding notifications, including the warning.
    send(id='permission', method='session/request_permission', params={'sessionId': session,
         'toolCall': {'toolCallId': 'sync', 'title': 'Sync after warning'},
         'options': [{'optionId': 'allow', 'name': 'Allow', 'kind': 'allow_once'}]})
    assert json.loads(sys.stdin.readline())['id'] == 'permission'
    (root / 'warning-read').touch()

def start_child():
    subprocess.Popen([sys.executable, '-c', """
from pathlib import Path
import sys, time
root = Path(sys.argv[1])
deadline = time.monotonic() + 30
while not (root / 'release').exists() and time.monotonic() < deadline:
    time.sleep(0.01)
if (root / 'release').exists():
    (root / 'child-result').touch()
""", str(root)])

for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request['method']
    result = {}
    if method == 'initialize':
        result = {'protocolVersion': 1 if kimi else 2,
                  'agentInfo': {'name': 'Kimi Code CLI' if kimi else '@agentclientprotocol/codex-acp', 'version': '2.1.1'},
                  '_meta': {'steering': {'supported': not case.startswith('steer_fallback')}}}
    elif method == 'session/new':
        result = {'sessionId': session}
    elif method == 'session/prompt':
        prompts += 1
        with (root / 'prompts').open('a') as log:
            print(json.dumps(request['params']), file=log)
        result = {'stopReason': 'end_turn'}
        if old_worker and prompts == 1:
            if case.startswith('steer_fallback'):
                (root / 'prompt-read').touch()
                assert json.loads(sys.stdin.readline())['method'] == 'session/cancel'
                if case == 'steer_fallback_error':
                    send(id=request['id'], error={'code': -32603, 'message': 'temporary error'})
                    continue
                result = {'stopReason': 'cancelled'}
            elif case == 'steer_accepted':
                (root / 'prompt-read').touch()
                steer = json.loads(sys.stdin.readline())
                assert steer['method'] == '_session/steering'
                warn()
                send(id=steer['id'], result={'outcome':'injected'})
            elif case == 'steer_pending':
                warn()
                await_warning_read()
                # Hold the prompt open so the test can observe the acknowledgment.
                # If a broken worker receives a steer it will answer with success.
                import select
                deadline = time.monotonic() + 10
                while not (root / 'finish-turn').exists() and time.monotonic() < deadline:
                    if select.select([sys.stdin], [], [], 0.01)[0]:
                        steer = json.loads(sys.stdin.readline())
                        (root / 'unexpected-steer').touch()
                        send(id=steer['id'], result={'outcome':'injected'})
            else:
                start_child()
                if case != 'interrupt':
                    warn()
                if case == 'metric':
                    result['usage'] = {'inputTokens': 7, 'outputTokens': 3, 'totalTokens': 10}
        elif old_worker and prompts == 2:
            if case in ('collection_rpc_error', 'collection_warning', 'interrupt'):
                warn()
            if case == 'collection_rpc_error':
                send(id=request['id'], error={'code': -32603, 'message': 'temporary error'})
                continue
            if case == 'interrupt':
                await_warning_read()
                assert json.loads(sys.stdin.readline())['method'] == 'session/cancel'
    send(id=request['id'], result=result)
"#;

struct Fixture {
    dir: tempfile::TempDir,
    config: crate::Config,
    pool: AgentPool,
    scope: SessionScope,
    event_id: String,
    queue: EventQueue,
    ctx: Arc<PromptContext>,
    notices: mpsc::UnboundedReceiver<nostr::Event>,
    relay: tokio::task::JoinHandle<()>,
}

fn worker(acp: AcpClient, protocol_version: u32, agent_name: String) -> OwnedAgent {
    OwnedAgent {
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
    }
}

impl Fixture {
    async fn start(case: &str) -> Self {
        Self::start_in(
            case,
            SessionScope::Thread {
                channel_id: Uuid::new_v4(),
                root_event_id: "a".repeat(64),
            },
        )
        .await
    }

    async fn start_in(case: &str, scope: SessionScope) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let kimi = case == "steer_fallback_kimi";
        let adapter = dir.path().join(if kimi { "kimi" } else { "codex-acp" });
        std::fs::write(&adapter, ADAPTER).unwrap();
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut config = crate::build_mcp_servers_tests::test_config();
        config.agent_command = adapter.to_string_lossy().into_owned();
        config.agent_args = vec![dir.path().to_string_lossy().into_owned(), case.into()];
        let (acp, protocol, name) = crate::spawn_and_init(
            &config.agent_command,
            &config.agent_args,
            &[],
            false,
            0,
            None,
        )
        .await
        .unwrap();
        let pool = AgentPool::from_slots(vec![Some(worker(acp, protocol, name))]);
        let thread_root = scope
            .root_event_id()
            .map_or_else(|| "a".repeat(64), str::to_owned);
        let event = EventBuilder::new(Kind::Custom(9), "original request")
            .tag(Tag::parse(["e", &thread_root, "", "reply"]).unwrap())
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let event_id = event.id.to_hex();
        let mut queue = EventQueue::new(DedupMode::Queue);
        if kimi {
            queue = queue.with_kimi_recovery(
                crate::queue::RecoveryPolicy::default(),
                dir.path().to_str().unwrap(),
            );
        }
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
        if case.starts_with("steer_fallback") {
            ctx.dedup_mode = DedupMode::Queue;
        }
        if case == "metric" {
            ctx.agent_owner_pubkey = Some(Keys::generate().public_key());
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        ctx.rest_client.base_url = format!("http://{}", listener.local_addr().unwrap());
        ctx.channel_info = ChannelInfoResolver::new(HashMap::new(), ctx.rest_client.clone());
        let (notices_tx, notices) = mpsc::unbounded_channel();
        let root = dir.path().to_path_buf();
        let project_unavailable = root.join("project-unavailable");
        let relay = axum::Router::new()
            .route(
                "/query",
                axum::routing::post(move || async move {
                    let status = if project_unavailable.exists() {
                        axum::http::StatusCode::BAD_REQUEST
                    } else {
                        axum::http::StatusCode::OK
                    };
                    (status, axum::Json(serde_json::json!([])))
                }),
            )
            .route(
                "/events",
                axum::routing::post(move |axum::Json(event): axum::Json<nostr::Event>| {
                    let root = root.clone();
                    let notices_tx = notices_tx.clone();
                    async move {
                        if event.kind == Kind::Custom(9) {
                            notices_tx.send(event).unwrap();
                        } else if event.kind
                            == Kind::Custom(buzz_core::kind::KIND_AGENT_TURN_METRIC as u16)
                        {
                            std::fs::write(root.join("release"), "").unwrap();
                            wait_for(|| root.join("child-result").exists()).await;
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        axum::Json(serde_json::json!({"accepted": true}))
                    }
                }),
            );
        let relay = tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });
        Self {
            dir,
            config,
            pool,
            scope,
            event_id,
            queue,
            ctx: Arc::new(ctx),
            notices,
            relay,
        }
    }

    fn dispatch(&mut self) -> usize {
        background_work_tests::dispatch(&mut self.pool, &mut self.queue, &self.ctx)
    }

    async fn result(&mut self) -> PromptResult {
        timeout(Duration::from_secs(10), self.pool.result_rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn apply(&mut self, result: PromptResult) {
        background_work_tests::apply_result(
            &mut self.pool,
            &mut self.queue,
            result,
            Some(&self.ctx.rest_client),
            &HashSet::new(),
        );
    }

    fn follow_up(&mut self) {
        background_work_tests::push_new_message(&mut self.queue, &self.scope);
    }

    async fn finish_child(&mut self) {
        std::fs::write(self.dir.path().join("release"), "").unwrap();
        wait_for(|| {
            self.pool.queue_finished_background_work(&mut self.queue);
            self.queue.has_pending_continuation(&self.scope)
        })
        .await;
        assert!(self.dir.path().join("child-result").exists());
    }

    async fn stop(&mut self) {
        for agent in self.pool.agents.iter_mut().flatten() {
            agent.acp.shutdown().await;
        }
        self.relay.abort();
    }
}

async fn wait_for(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn codex_host_loss_does_not_replay_and_replaces_only_after_collection() {
    let mut fixture = Fixture::start("standard").await;
    let mut circuits = [crate::SlotCircuit {
        crash_times: vec![],
        open_until: None,
        respawn_in_flight: false,
    }];
    let (tx, mut rx) = mpsc::channel(8);
    let mut tasks = JoinSet::new();
    let mut replace = |fixture: &mut Fixture| {
        crate::worker_retirement::replace_failed_codex_workers(
            &mut fixture.pool,
            &fixture.config,
            &mut circuits,
            &tx,
            &mut tasks,
            None,
        );
    };
    assert_eq!(fixture.dispatch(), 1);
    let result = fixture.result().await;
    assert!(
        matches!(&result.outcome, PromptOutcome::Error(AcpError::CodexHostUnavailable(title))
        if title.ends_with("/old package/bin/codex-code-mode-host: host executable was not found"))
    );
    assert!(!result
        .agent
        .state
        .deliveries
        .get(&fixture.scope)
        .is_some_and(|ledger| ledger.delivered_event_ids.contains(&fixture.event_id)));
    let old_process = result.agent.acp.process_instance;
    let old_session = result.agent.state.sessions[&fixture.scope].clone();
    fixture.apply(result);
    let notice = timeout(Duration::from_secs(5), fixture.notices.recv())
        .await
        .unwrap()
        .unwrap();
    notice.verify().unwrap();
    assert_eq!(notice.pubkey, fixture.ctx.agent_keys.public_key());
    assert_eq!(
        crate::queue::parse_thread_tags(&notice)
            .root_event_id
            .as_deref(),
        fixture.scope.root_event_id()
    );
    assert!(
        !fixture.queue.has_undispatched_work(),
        "the failed request must never be replayed"
    );
    assert!(
        fixture.pool.has_runtime_hold(),
        "an actual child must hold the failed worker"
    );
    assert!(fixture.pool.try_claim(Some(&fixture.scope)).is_none());
    assert!(fixture.pool.try_claim(None).is_none());
    replace(&mut fixture);
    assert!(
        fixture.pool.slot_alive(0),
        "replacement must wait for the child"
    );
    assert!(rx.try_recv().is_err());
    fixture.follow_up();
    assert_eq!(fixture.dispatch(), 0);
    fixture.finish_child().await;
    replace(&mut fixture);
    assert!(
        fixture.pool.slot_alive(0),
        "replacement must also wait for collection"
    );
    assert_eq!(fixture.dispatch(), 1);
    let result = fixture.result().await;
    assert_eq!(result.agent.state.sessions[&fixture.scope], old_session);
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    fixture.apply(result);
    assert!(
        fixture.pool.try_claim(Some(&fixture.scope)).is_none(),
        "completed collection must not heal the worker"
    );
    replace(&mut fixture);
    let replacement = timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (acp, protocol, name) = replacement.result.unwrap();
    assert_ne!(acp.process_instance, old_process);
    fixture.pool.return_agent(worker(acp, protocol, name));
    assert_eq!(fixture.dispatch(), 1);
    let mut result = fixture.result().await;
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    assert_ne!(result.agent.state.sessions[&fixture.scope], old_session);
    result.agent.acp.shutdown().await;

    let log = std::fs::read_to_string(fixture.dir.path().join("prompts")).unwrap();
    let prompts: Vec<_> = log.lines().collect();
    assert_eq!(prompts.len(), 3);
    assert!(prompts[0].contains("original request"));
    assert!(prompts[1].contains("The background child process"));
    assert!(prompts[2].contains("unrelated new request"));
    assert!(prompts[1..]
        .iter()
        .all(|prompt| !prompt.contains(&fixture.event_id)));
    fixture.stop().await;
}

#[tokio::test]
async fn codex_host_collection_retry_preserves_original_delivery_key() {
    for case in ["project", "collection_rpc_error", "collection_warning"] {
        let mut fixture = Fixture::start(case).await;
        assert_eq!(fixture.dispatch(), 1);
        let result = fixture.result().await;
        assert!(matches!(
            result.outcome,
            PromptOutcome::Error(AcpError::CodexHostUnavailable(_))
        ));
        let session = result.agent.state.sessions[&fixture.scope].clone();
        fixture.apply(result);
        fixture.finish_child().await;
        let key = fixture.pool.runtime_holds[&0]
            .continuation
            .as_ref()
            .unwrap()
            .delivery_key;
        if case == "project" {
            fixture.ctx.channel_info.cache.write().unwrap().insert(
                fixture.scope.channel_id(),
                PromptChannelInfo {
                    name: "channel".into(),
                    channel_type: "stream".into(),
                    ..Default::default()
                },
            );
            fixture.ctx.channel_info.projects.write().unwrap().insert(
                fixture.scope.channel_id(),
                CachedProjectInfo {
                    fetched_at: std::time::Instant::now() - Duration::from_secs(31),
                    value: None,
                },
            );
            std::fs::write(fixture.dir.path().join("project-unavailable"), "").unwrap();
        }
        assert_eq!(fixture.dispatch(), 1);
        let result = fixture.result().await;
        assert!(
            matches!(
                (&result.outcome, case),
                (PromptOutcome::ProjectContextIndeterminate(_), "project")
                    | (
                        PromptOutcome::Error(AcpError::AgentError { code: -32603, .. }),
                        "collection_rpc_error"
                    )
                    | (
                        PromptOutcome::Error(AcpError::CodexHostUnavailable(_)),
                        "collection_warning"
                    )
            ),
            "{case}"
        );
        assert_eq!(result.agent.state.sessions[&fixture.scope], session);
        assert_eq!(
            result.agent.acp.codex_host_warning().is_some(),
            case != "project"
        );
        assert!(result.agent.acp.codex_host_failed);
        fixture.apply(result);
        assert!(fixture.pool.has_runtime_hold(), "{case}");
        assert!(
            !fixture.queue.has_flushable_work(),
            "retry backoff must apply to {case}"
        );
        tokio::time::sleep_until(fixture.queue.next_retry_deadline().unwrap().into()).await;
        let retry = fixture.queue.flush_next().unwrap();
        assert_eq!(retry.continuation.unwrap().delivery_key, key);
        assert!(retry.events.is_empty() && retry.cancelled_events.is_empty());
        fixture.stop().await;
    }
}

#[tokio::test]
async fn codex_host_loss_preserves_child_observed_before_metric_await() {
    let mut fixture = Fixture::start("metric").await;
    assert_eq!(fixture.dispatch(), 1);
    let result = fixture.result().await;
    assert!(fixture.dir.path().join("child-result").exists());
    assert!(matches!(
        result.outcome,
        PromptOutcome::Error(AcpError::CodexHostUnavailable(_))
    ));
    fixture.apply(result);
    fixture
        .pool
        .queue_finished_background_work(&mut fixture.queue);
    assert!(fixture.queue.has_pending_continuation(&fixture.scope));
    fixture.stop().await;
}

#[tokio::test]
async fn codex_host_warning_during_interrupt_preserves_earlier_collection() {
    for signal in [ControlSignal::Interrupt, ControlSignal::Cancel] {
        let preserve = matches!(signal, ControlSignal::Interrupt);
        let mut fixture = Fixture::start("interrupt").await;
        assert_eq!(fixture.dispatch(), 1);
        let result = fixture.result().await;
        let session = result.agent.state.sessions[&fixture.scope].clone();
        fixture.apply(result);
        let key = fixture.pool.runtime_holds[&0]
            .continuation
            .as_ref()
            .unwrap()
            .delivery_key;
        fixture.follow_up();
        assert_eq!(fixture.dispatch(), 1);
        wait_for(|| fixture.dir.path().join("warning-read").exists()).await;
        assert!(crate::signal_in_flight_task_for_scope(
            &mut fixture.pool,
            &fixture.scope,
            signal
        ));
        let result = fixture.result().await;
        assert_eq!(
            result.agent.state.sessions.get(&fixture.scope),
            Some(&session),
            "neither interrupt nor stop ends the provider session"
        );
        fixture.apply(result);
        assert!(
            !fixture.queue.has_undispatched_work(),
            "interrupted foreground request must never replay"
        );
        if preserve {
            fixture.finish_child().await;
            let batch = fixture.queue.flush_next().unwrap();
            assert_eq!(batch.continuation.unwrap().delivery_key, key);
        } else {
            assert!(fixture
                .pool
                .runtime_holds
                .get(&0)
                .is_none_or(|hold| hold.continuation.is_none()));
        }
        fixture.stop().await;
    }
}

#[tokio::test]
async fn codex_host_warning_releases_only_unsent_steer() {
    for (case, marker) in [
        ("steer_pending", "warning-read"),
        ("steer_accepted", "prompt-read"),
    ] {
        let mut fixture = Fixture::start(case).await;
        assert_eq!(fixture.dispatch(), 1);
        wait_for(|| fixture.dir.path().join(marker).exists()).await;
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        fixture
            .pool
            .send_steer(
                &fixture.scope,
                SteerRequest {
                    prompt_blocks: vec!["follow up".into()],
                    ack_tx,
                },
            )
            .unwrap();
        let ack = timeout(Duration::from_secs(5), ack_rx)
            .await
            .unwrap()
            .unwrap();
        std::fs::write(fixture.dir.path().join("finish-turn"), "").unwrap();
        let result = fixture.result().await;
        assert!(matches!(
            result.outcome,
            PromptOutcome::Error(AcpError::CodexHostUnavailable(_))
        ));
        if case == "steer_pending" {
            assert!(matches!(ack, SteerAck::PromptCompletedNeutral));
            assert!(!fixture.dir.path().join("unexpected-steer").exists());
        } else {
            assert!(matches!(ack, SteerAck::Success { .. }));
        }
        fixture.apply(result);
        fixture.stop().await;
    }
}

#[tokio::test]
async fn codex_host_late_steers_preserve_dm_order_and_reply_anchor() {
    let channel_id = Uuid::new_v4();
    let mut fixture =
        Fixture::start_in("steer_pending", SessionScope::Conversation { channel_id }).await;
    let dm = PromptChannelInfo {
        name: "DM".into(),
        channel_type: "dm".into(),
        ..Default::default()
    };
    fixture
        .ctx
        .channel_info
        .cache
        .write()
        .unwrap()
        .insert(channel_id, dm.clone());
    fixture.ctx.channel_info.projects.write().unwrap().insert(
        channel_id,
        CachedProjectInfo {
            fetched_at: std::time::Instant::now(),
            value: None,
        },
    );
    assert_eq!(fixture.dispatch(), 1);
    wait_for(|| fixture.dir.path().join("warning-read").exists()).await;

    let (ack_tx, mut ack_rx) = mpsc::unbounded_channel();
    let author = Keys::generate();
    let created_at = nostr::Timestamp::now();
    let received_at = std::time::Instant::now();
    let mut event_ids = Vec::new();
    for (index, content) in ["choose A", "correction B"].into_iter().enumerate() {
        let event = EventBuilder::new(Kind::Custom(9), content)
            .custom_created_at(created_at)
            .tag(Tag::parse(["e", &"a".repeat(64), "", "reply"]).unwrap())
            .sign_with_keys(&author)
            .unwrap();
        let event_id = event.id.to_hex();
        let queued = QueuedEvent {
            channel_id,
            scope: fixture.scope.clone(),
            event,
            received_at: received_at + Duration::from_nanos(index as u64),
            prompt_tag: "test".into(),
            edit: None,
        };
        assert!(fixture.queue.push(queued.clone()));
        crate::QueuedNormalListenerEvent {
            accepted: true,
            scope: fixture.scope.clone(),
            effective_author: author.public_key().to_hex(),
            reaction_target_id: event_id.clone(),
            steer_event: crate::queue::BatchEvent {
                event: queued.event,
                received_at: queued.received_at,
                prompt_tag: queued.prompt_tag,
                edit: queued.edit,
            },
            channel_is_dm: true,
        }
        .steer_or_interrupt(
            crate::MultipleEventHandling::Steer,
            &fixture.ctx.session_controls,
            None,
            &mut fixture.pool,
            &mut fixture.queue,
            &ack_tx,
        );
        // The first ack is handled before the next message is admitted.
        let ack = timeout(Duration::from_secs(5), ack_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.event_id, event_id);
        assert!(matches!(ack.ack.unwrap(), SteerAck::PromptCompletedNeutral));
        crate::restore_steer_after_ack(
            &mut fixture.pool,
            &mut fixture.queue,
            &ack.scope,
            &event_id,
            false,
        );
        event_ids.push(event_id);
    }
    std::fs::write(fixture.dir.path().join("finish-turn"), "").unwrap();
    let result = fixture.result().await;
    assert!(matches!(
        result.outcome,
        PromptOutcome::Error(AcpError::CodexHostUnavailable(_))
    ));
    assert!(!fixture.dir.path().join("unexpected-steer").exists());
    fixture.apply(result);

    let batch = fixture.queue.flush_next().unwrap();
    let rendered = crate::queue::format_prompt(
        &batch,
        &crate::queue::FormatPromptArgs {
            channel_info: Some(&dm),
            ..Default::default()
        },
    )
    .join("\n");
    let actual_ids: Vec<_> = batch
        .events
        .iter()
        .map(|entry| entry.event.id.to_hex())
        .collect();
    assert_eq!(
        actual_ids, event_ids,
        "the correction must follow the original clarification exactly once"
    );
    assert!(rendered.find("choose A").unwrap() < rendered.find("correction B").unwrap());
    assert!(rendered.contains(&format!("--reply-to {}", event_ids[1])));
    assert!(!rendered.contains(&format!("--reply-to {}", event_ids[0])));
    fixture.queue.mark_complete(&fixture.scope);
    assert!(!fixture.queue.has_undispatched_work());
    fixture.stop().await;
}

impl Fixture {
    async fn start_dm(case: &str) -> (Self, PromptChannelInfo) {
        let channel_id = Uuid::new_v4();
        let fixture = Self::start_in(case, SessionScope::Conversation { channel_id }).await;
        let dm = PromptChannelInfo {
            name: "DM".into(),
            channel_type: "dm".into(),
            ..Default::default()
        };
        fixture
            .ctx
            .channel_info
            .cache
            .write()
            .unwrap()
            .insert(channel_id, dm.clone());
        fixture.ctx.channel_info.projects.write().unwrap().insert(
            channel_id,
            CachedProjectInfo {
                fetched_at: std::time::Instant::now(),
                value: None,
            },
        );
        (fixture, dm)
    }

    async fn send_steer_fallback(&mut self, correction: QueuedEvent) {
        let correction_id = correction.event.id.to_hex();
        assert!(self.queue.push(correction.clone()));
        let (ack_tx, mut ack_rx) = mpsc::unbounded_channel();
        crate::QueuedNormalListenerEvent {
            accepted: true,
            scope: self.scope.clone(),
            effective_author: correction.event.pubkey.to_hex(),
            reaction_target_id: correction_id.clone(),
            steer_event: crate::queue::BatchEvent {
                event: correction.event,
                received_at: correction.received_at,
                prompt_tag: correction.prompt_tag,
                edit: correction.edit,
            },
            channel_is_dm: true,
        }
        .steer_or_interrupt(
            crate::MultipleEventHandling::Steer,
            &self.ctx.session_controls,
            None,
            &mut self.pool,
            &mut self.queue,
            &ack_tx,
        );
        let ack = timeout(Duration::from_secs(5), ack_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.event_id, correction_id);
        assert!(matches!(
            ack.ack.unwrap(),
            SteerAck::Err(SteerError::ExpectedRunIdMissing)
        ));
        crate::restore_steer_after_ack(
            &mut self.pool,
            &mut self.queue,
            &ack.scope,
            &ack.event_id,
            true,
        );
    }
}

fn queued_dm_events(scope: SessionScope) -> impl Fn(&str) -> QueuedEvent {
    let author = Keys::generate();
    let created_at = nostr::Timestamp::now();
    move |content| QueuedEvent {
        channel_id: scope.channel_id(),
        scope: scope.clone(),
        event: EventBuilder::new(Kind::Custom(9), content)
            .custom_created_at(created_at)
            .tag(Tag::parse(["e", &"a".repeat(64), "", "reply"]).unwrap())
            .sign_with_keys(&author)
            .unwrap(),
        received_at: std::time::Instant::now(),
        prompt_tag: "test".into(),
        edit: None,
    }
}

#[tokio::test]
async fn native_steer_fallback_includes_correction_in_first_merged_dm_batch() {
    for waiting_count in [49, 50] {
        let (mut fixture, dm) = Fixture::start_dm("steer_fallback").await;
        let queued_dm = queued_dm_events(fixture.scope.clone());
        for n in 1..50 {
            assert!(fixture
                .queue
                .push(queued_dm(&format!("original message {n}"))));
        }
        assert_eq!(fixture.dispatch(), 1);
        wait_for(|| fixture.dir.path().join("prompt-read").exists()).await;
        let mut waiting_ids = Vec::new();
        for n in 0..waiting_count {
            let event = queued_dm(&format!("waiting message {n}"));
            waiting_ids.push(event.event.id);
            assert!(fixture.queue.push(event));
        }
        let correction = queued_dm("stop, correction C");
        let correction_id = correction.event.id;
        fixture.send_steer_fallback(correction).await;
        let result = fixture.result().await;
        assert!(matches!(result.outcome, PromptOutcome::Cancelled));
        assert!(!result.agent.acp.codex_host_failed);
        fixture.apply(result);

        let merged = fixture.queue.flush_next().unwrap();
        assert_eq!(merged.cancelled_events.len(), 50);
        assert_eq!(merged.events.len(), 50);
        let expected = waiting_ids
            .iter()
            .take(49)
            .copied()
            .chain([correction_id])
            .collect::<Vec<_>>();
        assert_eq!(
            merged
                .events
                .iter()
                .map(|entry| entry.event.id)
                .collect::<Vec<_>>(),
            expected,
            "waiting={waiting_count}"
        );
        let rendered = crate::queue::format_prompt(
            &merged,
            &crate::queue::FormatPromptArgs {
                channel_info: Some(&dm),
                ..Default::default()
            },
        )
        .join("\n");
        assert!(rendered.contains(&format!("--reply-to {}", correction_id.to_hex())));
        fixture.queue.consume_steer_merge_target(&merged);
        fixture.queue.mark_complete(&fixture.scope);
        let remaining = fixture
            .queue
            .flush_next()
            .into_iter()
            .flat_map(|batch| batch.events)
            .map(|entry| entry.event.id)
            .collect::<Vec<_>>();
        assert_eq!(remaining, waiting_ids[49..]);
        fixture.stop().await;
    }
}

#[tokio::test]
async fn native_steer_fallback_preserves_kimi_order_and_reserves_at_capacity() {
    for waiting_count in [1, 49, 50] {
        let (mut fixture, _) = Fixture::start_dm("steer_fallback_kimi").await;
        let queued_dm = queued_dm_events(fixture.scope.clone());
        // Hold the logical work once. Messages arriving after this point wait
        // behind that work, even before a worker becomes available.
        let worker = fixture.pool.agents[0].take().unwrap();
        assert!(worker.acp.is_kimi());
        assert_eq!(fixture.dispatch(), 0);
        fixture.pool.agents[0] = Some(worker);
        let backlog: Vec<_> = (0..waiting_count)
            .map(|n| format!("choose option [{n}]"))
            .collect();
        for message in &backlog {
            assert!(fixture.queue.push(queued_dm(message)));
        }
        assert_eq!(fixture.dispatch(), 1);
        assert!(fixture.queue.has_logical_work_in_flight(&fixture.scope));
        wait_for(|| fixture.dir.path().join("prompt-read").exists()).await;
        fixture.send_steer_fallback(queued_dm("correction C")).await;
        let result = fixture.result().await;
        assert!(matches!(result.outcome, PromptOutcome::Cancelled));
        fixture.apply(result);

        assert_eq!(fixture.dispatch(), 1);
        let result = fixture.result().await;
        fixture.apply(result);
        let prompts = std::fs::read_to_string(fixture.dir.path().join("prompts")).unwrap();
        assert_eq!(prompts.lines().count(), 2);
        let resumed = prompts.lines().last().unwrap();
        let mut positions = Vec::new();
        for expected in backlog
            .iter()
            .take(49)
            .map(String::as_str)
            .chain(["correction C"])
        {
            assert_eq!(resumed.matches(expected).count(), 1, "{resumed}");
            positions.push(resumed.find(expected).unwrap());
        }
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{resumed}"
        );
        let remaining = fixture
            .queue
            .flush_next()
            .into_iter()
            .flat_map(|batch| batch.events)
            .map(|entry| entry.event.content)
            .collect::<Vec<_>>();
        assert_eq!(remaining, backlog[waiting_count.min(49)..]);
        fixture.stop().await;
    }
}

#[tokio::test]
async fn native_steer_fallback_cancel_error_retries_full_original_batch() {
    let (mut fixture, _) = Fixture::start_dm("steer_fallback_error").await;
    let queued_dm = queued_dm_events(fixture.scope.clone());
    let mut original_ids = vec![fixture.event_id.clone()];
    for n in 1..50 {
        let event = queued_dm(&format!("original message {n}"));
        original_ids.push(event.event.id.to_hex());
        assert!(fixture.queue.push(event));
    }
    assert_eq!(fixture.dispatch(), 1);
    wait_for(|| fixture.dir.path().join("prompt-read").exists()).await;
    let correction = queued_dm("correction C");
    let correction_id = correction.event.id;
    fixture.send_steer_fallback(correction).await;
    let result = fixture.result().await;
    assert!(matches!(
        result.outcome,
        PromptOutcome::Error(crate::acp::AcpError::AgentError { code: -32603, .. })
    ));
    fixture.apply(result);

    let deadline = fixture.queue.next_retry_deadline().unwrap();
    tokio::time::sleep_until(deadline.into()).await;
    let retry = fixture.queue.flush_next().unwrap();
    assert!(retry.cancelled_events.is_empty());
    assert_eq!(
        retry
            .events
            .iter()
            .map(|entry| entry.event.id.to_hex())
            .collect::<Vec<_>>(),
        original_ids
    );
    fixture.queue.mark_complete(&fixture.scope);
    let correction = fixture.queue.flush_next().unwrap();
    assert_eq!(correction.events.len(), 1);
    assert_eq!(correction.events[0].event.id, correction_id);
    fixture.stop().await;
}
