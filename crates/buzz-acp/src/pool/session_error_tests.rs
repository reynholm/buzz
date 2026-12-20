//! Failed turns: a session is marked departed only after the adapter process
//! that held it has stopped, and a pipe-intact error keeps the session live
//! until it fails several turns in a row.
use super::*;
use crate::acp::TerminationReport;
use crate::pool::TimeoutKind;
use crate::session_controls::SessionControlRuntime;
use std::collections::HashSet;

/// A context whose relay answers locally, so no turn waits on network retries.
async fn quiet_ctx(
    scope: &SessionScope,
    initial_message: Option<&str>,
) -> (Arc<PromptContext>, tokio::task::JoinHandle<()>) {
    let (mut ctx, server) = relay_context(scope.channel_id(), vec![]).await;
    ctx.context_message_limit = 0;
    ctx.initial_message = initial_message.map(str::to_owned);
    (Arc::new(ctx), server)
}

/// A thread opened by `root`, so the first turn needs no relay history.
fn opened_thread(human: &Keys, channel: u128) -> (nostr::Event, SessionScope) {
    let channel_id = Uuid::from_u128(channel);
    let root = mention(human, channel_id, None, "first");
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };
    (root, scope)
}

fn follow_up(human: &Keys, scope: &SessionScope, text: &str) -> FlushBatch {
    batch(
        scope,
        mention(human, scope.channel_id(), scope.root_event_id(), text),
    )
}

async fn failed_turn(
    agent: OwnedAgent,
    ctx: &Arc<PromptContext>,
    batch: FlushBatch,
) -> crate::pool::PromptResult {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch),
        None,
        ctx.clone(),
        tx,
        None,
        "failed-turn".into(),
        crate::queue::PromptRouting::default(),
    )
    .await;
    rx.recv().await.expect("prompt result")
}

/// A worker whose state owns a live record of `scope`.
async fn owning_agent(fixture: &Fixture, scope: &SessionScope, env: &[(&str, &str)]) -> OwnedAgent {
    let mut agent = fixture.agent(env).await;
    let (state, _) = owned_state(fixture, scope, "s-1");
    agent.state = state;
    agent
}

fn process_alive(pid: u32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

fn slot() -> crate::SlotCircuit {
    crate::SlotCircuit {
        crash_times: vec![],
        open_until: None,
        respawn_in_flight: false,
    }
}

fn replacement_config() -> crate::Config {
    let mut config = crate::build_mcp_servers_tests::test_config();
    // The replacement fails fast; only the old worker's fate is under test.
    config.agent_command = "true".into();
    config.agent_args = vec![];
    config
}

/// A pipe-intact error that may come from the session itself.
fn application_error() -> PromptOutcome {
    PromptOutcome::Error(AcpError::Json(
        serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
    ))
}

/// Errors the provider reports about itself, as the adapters send them.
fn provider_errors() -> Vec<PromptOutcome> {
    let error = |code: i64, message: &str, provider_side: bool| {
        PromptOutcome::Error(AcpError::AgentError {
            code,
            message: message.into(),
            provider_side,
        })
    };
    vec![
        // An overload in the adapter's structured failure.
        error(-32603, "Claude is temporarily overloaded.", true),
        // Sign-in: the structured failure, ACP's authRequired, an expired
        // Claude token, the buzz agent's provider sign-in.
        error(-32000, "Re-authenticate: Sign in to continue.", true),
        error(-32000, "Authentication required", false),
        error(-32000, "API Error: 401 OAuth token has expired.", false),
        error(-32001, "llm auth: invalid api key", false),
        // ACP quota exceeded.
        error(-32003, "Quota exceeded", false),
        // A plain internal error of an adapter without structured failure
        // data, naming an overload or a rate limit.
        error(
            -32603,
            r#"Internal error: API Error: 529 {"type":"error","error":{"type":"overloaded_error"}}"#,
            false,
        ),
        error(
            -32603,
            "Internal error: 429 Too Many Requests: rate limit exceeded",
            false,
        ),
        error(-32603, "Internal error: Rate limited, retry later", false),
        // The buzz agent after retrying a rate limit or a server error.
        error(
            -32000,
            "llm: (m) exhausted retries: 503 Service Unavailable: busy (cumulative 2s, 5 attempts)",
            false,
        ),
        error(
            -32000,
            "llm: (m) rate limited: slow down (cumulative 2s, 5 attempts)",
            false,
        ),
    ]
}

/// The text of every prompt the adapter received, in order.
fn prompt_texts(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let params: serde_json::Value = serde_json::from_str(line).unwrap();
            params["prompt"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

const SETUP: &str = "INITIAL-SETUP-MESSAGE";

fn source(scope: &SessionScope) -> PromptSource {
    PromptSource::Channel(scope.clone())
}

#[tokio::test]
async fn pipe_intact_turn_error_keeps_the_session_for_the_next_turn() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 61);
    let (ctx, server) = quiet_ctx(&scope, Some(SETUP)).await;
    let prompts = fixture.dir.path().join("prompts.ndjson");
    // The initial message is the first prompt; it fails with the pipe intact.
    let agent = fixture
        .agent(&[("FAIL_PROMPT", "1"), ("PROMPTS", prompts.to_str().unwrap())])
        .await;
    let result = failed_turn(agent, &ctx, batch(&scope, root)).await;
    assert!(matches!(
        result.outcome,
        PromptOutcome::Error(AcpError::AgentError { .. })
    ));
    let live = fixture
        .record(&scope)
        .live
        .expect("a pipe-intact error must not tombstone the session");
    assert_eq!(live.session_id, "new-1");
    assert_eq!(live.departed, None, "the worker is still alive");
    assert!(
        live.initial_message_pending,
        "the setup turn did not complete"
    );
    assert_eq!(result.agent.state.sessions[&scope], "new-1");

    let mut agent = run_turn(result.agent, &ctx, follow_up(&human, &scope, "RETRY-TURN")).await;
    agent.acp.shutdown().await;
    server.abort();
    assert_eq!(agent.state.sessions[&scope], "new-1");
    let texts = prompt_texts(&prompts);
    assert_eq!(
        texts.len(),
        3,
        "failed setup, resent setup, turn: {texts:?}"
    );
    assert!(
        texts[1].contains(SETUP),
        "the kept session gets its setup first"
    );
    assert!(texts[2].contains("RETRY-TURN") && !texts[2].contains(SETUP));
    assert!(!fixture.record(&scope).live.unwrap().initial_message_pending);
    assert!(!agent.state.deliveries[&scope].initial_message_pending);
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/new")
            .count(),
        1,
        "the next turn continues the same session"
    );
}

#[tokio::test]
async fn consecutive_pipe_intact_failures_discard_with_repeated_failure() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    for failure in 1..MAX_CONSECUTIVE_TURN_FAILURES {
        state.settle_failed_turn(&source(&scope), &application_error());
        let live = fixture.record(&scope).live;
        assert_eq!(
            live.map(|live| live.session_id),
            Some("s-1".into()),
            "failure {failure} keeps the session"
        );
        assert_eq!(state.sessions[&scope], "s-1");
    }
    state.settle_failed_turn(&source(&scope), &application_error());
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::RepeatedFailure));
    assert!(!state.sessions.contains_key(&scope));
}

#[tokio::test]
async fn successful_turn_resets_the_failure_count() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (_, scope) = opened_thread(&human, 62);
    let (ctx, server) = quiet_ctx(&scope, None).await;
    let mut agent = owning_agent(&fixture, &scope, &[]).await;
    for _ in 1..MAX_CONSECUTIVE_TURN_FAILURES {
        agent
            .state
            .settle_failed_turn(&source(&scope), &application_error());
    }
    let mut agent = run_turn(agent, &ctx, follow_up(&human, &scope, "works")).await;
    for _ in 1..MAX_CONSECUTIVE_TURN_FAILURES {
        agent
            .state
            .settle_failed_turn(&source(&scope), &application_error());
    }
    assert_eq!(
        fixture.record(&scope).live.map(|live| live.session_id),
        Some("s-1".into()),
        "failures before the successful turn no longer count"
    );
    // Forgetting the scope's memory resets the count as well.
    agent.state.release_scope(&scope);
    agent.state.sessions.insert(scope.clone(), "s-1".into());
    agent
        .state
        .settle_failed_turn(&source(&scope), &application_error());
    assert!(fixture.record(&scope).live.is_some());
    agent.acp.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn heartbeat_failure_stays_memory_only() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    state.heartbeat_session = Some("hb".into());
    state.settle_failed_turn(&PromptSource::Heartbeat, &application_error());
    assert_eq!(state.heartbeat_session, None);
    assert_eq!(state.sessions[&scope], "s-1");
    assert!(fixture.record(&scope).live.is_some());
}

#[test]
fn heartbeat_session_is_forgotten_only_when_the_adapter_lost_it() {
    let mut state = SessionState {
        heartbeat_session: Some("hb".into()),
        ..SessionState::default()
    };
    let adapter_error = |message: &str| {
        PromptOutcome::Error(AcpError::AgentError {
            code: -32602,
            message: message.into(),
            provider_side: false,
        })
    };
    state.settle_failed_turn(&PromptSource::Heartbeat, &adapter_error("bad prompt"));
    assert_eq!(state.heartbeat_session.as_deref(), Some("hb"));
    state.settle_failed_turn(
        &PromptSource::Heartbeat,
        &adapter_error("session/prompt: unknown session"),
    );
    assert_eq!(state.heartbeat_session, None);
}

#[tokio::test]
async fn respawn_departs_only_after_the_old_process_stopped() {
    let fixture = Fixture::new();
    let scope = scope();
    let mut agent = owning_agent(&fixture, &scope, &[]).await;
    let pid = agent.acp.process_id().unwrap();
    // A hard timeout ends the turn; the result handler respawns the worker.
    agent.state.settle_failed_turn(
        &source(&scope),
        &PromptOutcome::Timeout(TimeoutKind::Hard {
            recently_active: false,
        }),
    );
    assert!(agent.state.sessions.is_empty(), "memory is released");
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut tasks = tokio::task::JoinSet::new();
    assert!(crate::spawn_respawn_task(
        agent,
        &replacement_config(),
        &mut slot(),
        &tx,
        &mut tasks,
        None,
        Departure::WorkerCrash,
    ));
    assert!(process_alive(pid), "the old process has not stopped yet");
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(
        live.departed, None,
        "a departure while the old process runs lets another worker resume it"
    );
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!process_alive(pid));
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        Some(Departure::WorkerCrash)
    );
    tasks.shutdown().await;
}

#[cfg(target_os = "linux")]
async fn checked_retirement(clean: bool) -> (Fixture, SessionScope, crate::RespawnResult) {
    let fixture = Fixture::new();
    let scope = scope();
    let mut agent = owning_agent(&fixture, &scope, &[]).await;
    let group = agent.acp.inject_unverified_resource_scope();
    if clean {
        std::fs::remove_dir(group.join("cgroup.kill")).unwrap();
        std::fs::write(group.join("cgroup.kill"), "").unwrap();
        std::fs::write(group.join("cgroup.events"), "populated 0\n").unwrap();
    }
    agent.state.settle_failed_turn(
        &source(&scope),
        &PromptOutcome::Error(AcpError::WriteTimeout(Duration::from_secs(1))),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut tasks = tokio::task::JoinSet::new();
    assert!(crate::spawn_respawn_task(
        agent,
        &replacement_config(),
        &mut slot(),
        &tx,
        &mut tasks,
        None,
        Departure::WorkerCrash,
    ));
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        None,
        "nothing is departed before checked termination"
    );
    let result = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    tasks.shutdown().await;
    (fixture, scope, result)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn clean_checked_retirement_departs_the_sessions() {
    let (fixture, scope, result) = checked_retirement(true).await;
    assert_eq!(
        result.retirement.as_ref().unwrap().report,
        TerminationReport::Clean
    );
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        Some(Departure::WorkerCrash)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unverified_checked_retirement_keeps_the_session_pinned() {
    let (fixture, scope, mut result) = checked_retirement(false).await;
    let retirement = result.retirement.as_mut().unwrap();
    assert_eq!(retirement.report, TerminationReport::Unverified);
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.departed, None, "the old process may still hold it");
    assert_eq!(live.worker_index, 0);
    let other = ResumeContext {
        adapter: "fake-acp".into(),
        cwd: "/tmp".into(),
        model: None,
        instance: fixture.store.instance(),
        worker_index: 1,
        lease: None,
        resume_supported: true,
        poisoned: false,
    };
    assert_eq!(
        new_reason(resume_decision(&fixture.store.load(&scope), &other, |_| {
            true
        })),
        SessionReason::LiveElsewhere,
        "no other worker resumes a session the old process may hold"
    );
    let mut retained = retirement.retained.take().unwrap();
    assert!(
        retained.state.leases.contains_key(&scope),
        "the retained worker still owns the record"
    );
    retained.acp.shutdown().await;
}

#[tokio::test]
async fn agent_exit_departs_once_the_process_is_reaped() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 63);
    let (ctx, server) = quiet_ctx(&scope, None).await;
    let die = fixture.dir.path().join("die");
    std::fs::write(&die, "").unwrap();
    let agent = fixture
        .agent(&[("DIE_PROMPT", die.to_str().unwrap())])
        .await;
    let result = failed_turn(agent, &ctx, batch(&scope, root)).await;
    server.abort();
    assert!(matches!(result.outcome, PromptOutcome::AgentExited));
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        None,
        "an exit is not confirmed until the process is reaped"
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut tasks = tokio::task::JoinSet::new();
    assert!(crate::spawn_respawn_task(
        result.agent,
        &replacement_config(),
        &mut slot(),
        &tx,
        &mut tasks,
        None,
        Departure::WorkerCrash,
    ));
    let respawn = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        respawn.retirement.is_none(),
        "the reaped worker is not kept"
    );
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        Some(Departure::WorkerCrash)
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn verified_retirement_departs_released_scopes_too() {
    let fixture = Fixture::new();
    let (kept, released) = (thread_scope(64, "a"), thread_scope(64, "b"));
    let (mut state, _) = owned_state(&fixture, &kept, "s-kept");
    let lease = fixture
        .store
        .claim(
            &released,
            &Expect::Missing,
            live_session(&fixture.store, &ctx(), "s-released"),
        )
        .unwrap();
    state.leases.insert(released.clone(), lease);
    // Checked termination of the old process was verified clean.
    let mut agent = fixture.agent(&[]).await;
    agent.acp.shutdown().await;
    agent.state = state;
    let controls = SessionControlRuntime::new(Some(fixture.store.clone()));
    agent
        .prepare_retired_neighbors(&HashSet::new(), &controls)
        .unwrap();
    for scope in [&kept, &released] {
        assert_eq!(
            fixture.record(scope).live.unwrap().departed,
            Some(Departure::WorkerRecycled)
        );
    }
}

#[test]
fn provider_errors_do_not_count_as_session_failures() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    for provider_error in provider_errors() {
        for _ in 0..=MAX_CONSECUTIVE_TURN_FAILURES {
            state.settle_failed_turn(&source(&scope), &provider_error);
        }
    }
    assert_eq!(state.sessions[&scope], "s-1");
    assert!(fixture.record(&scope).live.is_some());
    // They also leave the count of real failures unchanged.
    for _ in 1..MAX_CONSECUTIVE_TURN_FAILURES {
        state.settle_failed_turn(&source(&scope), &application_error());
    }
    assert!(fixture.record(&scope).live.is_some());
}

/// A departed record of `scope` whose setup turn is `pending` or complete.
fn departed_with_setup(fixture: &Fixture, scope: &SessionScope, pending: bool) {
    fixture.departed_record(scope, &ctx(), &[]);
    let lease = fixture.record(scope).live.unwrap().lease;
    fixture
        .store
        .commit(scope, lease, |live| live.initial_message_pending = pending)
        .unwrap();
}

async fn resumed_turn_prompts(pending: bool) -> (Fixture, SessionScope, Vec<String>) {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (_, scope) = opened_thread(&human, 65);
    departed_with_setup(&fixture, &scope, pending);
    let (ctx, server) = quiet_ctx(&scope, Some(SETUP)).await;
    let prompts = fixture.dir.path().join("prompts.ndjson");
    let agent = fixture
        .agent(&[("RESUME_CAP", "1"), ("PROMPTS", prompts.to_str().unwrap())])
        .await;
    let mut agent = run_turn(agent, &ctx, follow_up(&human, &scope, "RESUMED-TURN")).await;
    agent.acp.shutdown().await;
    server.abort();
    assert!(fixture.methods().contains(&"session/resume".to_owned()));
    assert_eq!(agent.state.sessions[&scope], "old-1");
    (fixture, scope, prompt_texts(&prompts))
}

#[tokio::test]
async fn resumed_session_with_pending_setup_gets_it_first() {
    let (fixture, scope, texts) = resumed_turn_prompts(true).await;
    assert_eq!(texts.len(), 2, "setup, then the turn: {texts:?}");
    assert!(texts[0].contains(SETUP));
    assert!(texts[1].contains("RESUMED-TURN"));
    assert!(!fixture.record(&scope).live.unwrap().initial_message_pending);
}

#[tokio::test]
async fn resumed_briefed_session_does_not_resend_setup() {
    let (_, _, texts) = resumed_turn_prompts(false).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("RESUMED-TURN") && !texts[0].contains(SETUP));
}

#[test]
fn record_without_pending_flag_reads_as_briefed() {
    let fixture = Fixture::new();
    let mut value = serde_json::to_value(live_session(&fixture.store, &ctx(), "s-1")).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .remove("initial_message_pending")
        .expect("the flag is written");
    let live: LiveSession = serde_json::from_value(value).unwrap();
    assert!(!live.initial_message_pending);
}

#[tokio::test]
async fn completed_setup_is_not_pending() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 66);
    let (ctx, server) = quiet_ctx(&scope, Some(SETUP)).await;
    let prompts = fixture.dir.path().join("prompts.ndjson");
    let agent = fixture
        .agent(&[("PROMPTS", prompts.to_str().unwrap())])
        .await;
    let agent = run_turn(agent, &ctx, batch(&scope, root)).await;
    let mut agent = run_turn(agent, &ctx, follow_up(&human, &scope, "SECOND-TURN")).await;
    agent.acp.shutdown().await;
    server.abort();
    let texts = prompt_texts(&prompts);
    assert_eq!(texts.len(), 3, "setup once, then two turns: {texts:?}");
    assert!(texts[0].contains(SETUP));
    assert!(!texts[2].contains(SETUP));
    assert!(!fixture.record(&scope).live.unwrap().initial_message_pending);
}
#[tokio::test]
async fn closed_stdout_keeps_the_session_leased_while_the_process_runs() {
    let fixture = Fixture::new();
    let (root, scope) = opened_thread(&Keys::generate(), 100);
    let (ctx, server) = quiet_ctx(&scope, None).await;
    // The adapter closes its stdout during the prompt but keeps running.
    let agent = fixture.agent(&[("CLOSE_STDOUT", "1")]).await;
    let pid = agent.acp.process_id().unwrap();
    let mut result = failed_turn(agent, &ctx, batch(&scope, root)).await;
    server.abort();
    assert!(matches!(result.outcome, PromptOutcome::AgentExited));
    assert!(process_alive(pid), "the adapter process still runs");
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(
        live.departed, None,
        "a departure while the process runs lets another worker resume it"
    );
    assert_eq!(
        result.agent.state.leases.get(&scope),
        Some(&live.lease),
        "the worker keeps its lease until its process is reaped"
    );
    result.agent.acp.shutdown().await;
}

/// A worker that owns `scope` and whose process outlives its stop.
async fn unreapable_owner(fixture: &Fixture, scope: &SessionScope) -> (OwnedAgent, u32) {
    let mut agent = owning_agent(fixture, scope, &[]).await;
    agent.acp.unreapable = true;
    let pid = agent.acp.process_id().unwrap();
    agent
        .state
        .settle_failed_turn(&source(scope), &PromptOutcome::AgentExited);
    (agent, pid)
}

/// The worker a respawn handed back because its stop was unconfirmed.
async fn retained_after_respawn(mut slot: crate::SlotCircuit, agent: OwnedAgent) -> OwnedAgent {
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut tasks = tokio::task::JoinSet::new();
    crate::spawn_respawn_task(
        agent,
        &replacement_config(),
        &mut slot,
        &tx,
        &mut tasks,
        None,
        Departure::WorkerCrash,
    );
    let mut result = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    tasks.shutdown().await;
    assert!(result.result.is_err(), "no replacement started in the slot");
    let retirement = result.retirement.take().expect("the worker is retained");
    assert_eq!(retirement.report, TerminationReport::Unverified);
    retirement.retained.expect("the original worker is kept")
}

async fn assert_unconfirmed_stop_keeps_the_session_pinned(slot: crate::SlotCircuit) {
    let fixture = Fixture::new();
    let scope = scope();
    let (agent, pid) = unreapable_owner(&fixture, &scope).await;
    let mut retained = retained_after_respawn(slot, agent).await;
    assert!(process_alive(pid));
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.departed, None, "the old process may still hold it");
    assert_eq!(retained.state.leases.get(&scope), Some(&live.lease));
    let replacement = ResumeContext {
        adapter: "fake-acp".into(),
        cwd: "/tmp".into(),
        model: None,
        instance: fixture.store.instance(),
        worker_index: 0,
        lease: None,
        resume_supported: true,
        poisoned: false,
    };
    assert_eq!(
        new_reason(resume_decision(
            &fixture.store.load(&scope),
            &replacement,
            |_| true
        )),
        SessionReason::LiveElsewhere,
        "a later process of the same slot does not resume it"
    );
    retained.acp.unreapable = false;
    assert!(retained.acp.shutdown().await);
}

#[tokio::test]
async fn unconfirmed_respawn_stop_keeps_the_session_and_the_slot() {
    assert_unconfirmed_stop_keeps_the_session_pinned(slot()).await;
}

#[tokio::test]
async fn unconfirmed_stop_with_an_open_circuit_keeps_the_session_and_the_slot() {
    let mut circuit = slot();
    circuit.open_until = Some(std::time::Instant::now() + Duration::from_secs(60));
    assert_unconfirmed_stop_keeps_the_session_pinned(circuit).await;
}

#[tokio::test]
async fn retained_crashed_worker_departs_and_frees_its_slot_once_reaped() {
    let fixture = Fixture::new();
    let scope = scope();
    let (agent, pid) = unreapable_owner(&fixture, &scope).await;
    let mut circuits = vec![slot()];
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut tasks = tokio::task::JoinSet::new();
    crate::spawn_respawn_task(
        agent,
        &replacement_config(),
        &mut circuits[0],
        &tx,
        &mut tasks,
        None,
        Departure::WorkerCrash,
    );
    let mut result = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    tasks.shutdown().await;
    let controls = SessionControlRuntime::new(None);
    let mut pool = AgentPool::from_slots(vec![None]);
    let mut parked = HashMap::new();
    let mut awaiting_reap = HashMap::new();
    crate::worker_retirement::note_unreaped(&mut awaiting_reap, &result);
    assert!(crate::worker_retirement::finish(
        &mut pool,
        &controls,
        &mut parked,
        &mut result
    ));
    crate::worker_retirement::reap_unreaped(
        &mut parked,
        &mut awaiting_reap,
        &controls,
        &mut circuits,
    );
    assert!(process_alive(pid));
    assert!(parked.contains_key(&0), "a running process stays parked");
    assert!(circuits[0].respawn_in_flight, "its slot is not refilled");
    assert_eq!(fixture.record(&scope).live.unwrap().departed, None);

    nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while parked.contains_key(&0) {
            crate::worker_retirement::reap_unreaped(
                &mut parked,
                &mut awaiting_reap,
                &controls,
                &mut circuits,
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the exited process is reaped on a maintenance tick");
    assert!(awaiting_reap.is_empty());
    assert!(!circuits[0].respawn_in_flight);
    assert!(
        circuits[0].can_refill(),
        "the ordinary refill respawns the slot"
    );
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        Some(Departure::WorkerCrash)
    );
}

#[tokio::test]
async fn unconfirmed_stop_before_sleep_keeps_the_session_pinned() {
    let fixture = Fixture::new();
    let scope = scope();
    let mut agent = owning_agent(&fixture, &scope, &[]).await;
    agent.acp.unreapable = true;
    let mut pool = AgentPool::from_slots(vec![Some(agent)]);
    pool.set_session_store(Some(fixture.store.clone()));
    pool.shut_down_idle_workers(Departure::IdleSleep).await;
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        None,
        "the process may still hold the session"
    );
}

#[tokio::test]
async fn next_message_starts_a_new_session_when_the_adapter_lost_the_kept_one() {
    // The lost session's first prompt is an ordinary turn, or the setup turn
    // of the initial message.
    for (channel, initial_message) in [(101, None), (102, Some(SETUP))] {
        let fixture = Fixture::new();
        let human = Keys::generate();
        let (root, scope) = opened_thread(&human, channel);
        let (ctx, server) = quiet_ctx(&scope, initial_message).await;
        let agent = fixture.agent(&[("UNKNOWN_SESSION", "new-1")]).await;
        let result = failed_turn(agent, &ctx, batch(&scope, root)).await;
        assert!(matches!(
            result.outcome,
            PromptOutcome::Error(AcpError::AgentError { code: -32602, .. })
        ));
        assert!(!result.agent.state.sessions.contains_key(&scope));
        let record = fixture.record(&scope);
        assert_eq!(record.live, None, "the adapter no longer has the session");
        assert_eq!(record.discarded_by, Some(DiscardCause::SessionNotFound));

        let mut agent = run_turn(result.agent, &ctx, follow_up(&human, &scope, "two")).await;
        agent.acp.shutdown().await;
        server.abort();
        assert_eq!(
            agent.state.sessions[&scope], "new-2",
            "the next message starts a new session"
        );
        assert_eq!(fixture.record(&scope).live.unwrap().session_id, "new-2");
    }
}

#[test]
fn adapter_errors_are_classified_by_what_they_say_about_the_session() {
    let error = |code: i64, message: &str| AcpError::AgentError {
        code,
        message: message.into(),
        provider_side: false,
    };
    for (lost, why) in [
        (error(-32002, "Resource not found"), "ACP sessionNotFound"),
        (error(-32002, "Session s-1 not found"), "codex-acp"),
        (error(-32002, "Session not found: s-1"), "session index"),
        (error(-32002, "unknown session s-1"), "unknown session"),
        (
            error(-32602, "session/prompt: unknown session"),
            "buzz agent",
        ),
    ] {
        assert_eq!(
            classify_turn_error(&lost),
            TurnErrorClass::SessionLost,
            "{why}"
        );
    }
    for (other, why) in [
        (
            error(-32002, "llm model not found: (m) 404 Not Found: no session"),
            "a missing model",
        ),
        (
            error(-32002, "Resource not found: file:///a"),
            "a missing file",
        ),
        (
            error(
                -32002,
                "Resource not found: file:///work/.agent/sessions/s-1.jsonl",
            ),
            "a missing file under a sessions directory",
        ),
        (
            error(-32002, "Session store entry for model x not found"),
            "a sentence that is not the session shape",
        ),
        (error(-32602, "Invalid params: bad prompt"), "a bad request"),
        (error(-32603, "Internal error: boom"), "an adapter failure"),
        (
            error(-32603, "Internal error: rate limiter config missing"),
            "a rate limiter, not a rate limit",
        ),
        (
            error(-32603, "Internal error: the method is overloaded"),
            "an overloaded method",
        ),
        (
            error(-32603, "Internal error: read 429 rows, wrote 529"),
            "numbers without HTTP wording",
        ),
        (
            error(-32602, "Invalid params: rate limited"),
            "not an internal error",
        ),
        (
            error(-32000, "llm: mcp: tool failed"),
            "a buzz agent failure",
        ),
    ] {
        assert_eq!(classify_turn_error(&other), TurnErrorClass::Other, "{why}");
    }
    for provider in provider_errors() {
        let PromptOutcome::Error(error) = provider else {
            unreachable!()
        };
        assert_eq!(
            classify_turn_error(&error),
            TurnErrorClass::ProviderSide,
            "{error}"
        );
    }
}

#[test]
fn other_adapter_errors_count_toward_the_discard() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    let adapter_error = || {
        PromptOutcome::Error(AcpError::AgentError {
            code: -32603,
            message: "Internal error: boom".into(),
            provider_side: false,
        })
    };
    for _ in 1..MAX_CONSECUTIVE_TURN_FAILURES {
        state.settle_failed_turn(&source(&scope), &adapter_error());
        assert_eq!(state.sessions[&scope], "s-1");
    }
    state.settle_failed_turn(&source(&scope), &adapter_error());
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::RepeatedFailure));
}

#[tokio::test]
async fn handover_keeps_the_record_of_the_departing_holder() {
    let fixture = Fixture::new();
    let scope = scope();
    let mut holder = owning_agent(&fixture, &scope, &[("RESUME_CAP", "1")]).await;
    holder.state.release_all();
    let mut other = fixture.agent(&[("RESUME_CAP", "1")]).await;
    other.index = 1;
    let (_, start) = acquire_session(&mut other, &ctx(), None, channel_context(&scope), &scope)
        .await
        .unwrap();
    assert!(holder
        .shut_down_and_depart(Departure::WorkerCrash)
        .await
        .is_none());
    other.acp.shutdown().await;
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::LiveElsewhere
        }
    );
    assert!(!other.state.leases.contains_key(&scope));
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(
        live.session_id, "s-1",
        "another worker replaced the original record during shutdown"
    );
    assert_eq!(live.departed, Some(Departure::WorkerCrash));
}

/// A pool whose worker 1 is idle while worker 0, the holder of `scope`'s
/// record, released it and is being stopped.
async fn pool_with_departing_holder(
    fixture: &Fixture,
    scope: &SessionScope,
) -> (AgentPool, OwnedAgent) {
    let mut holder = owning_agent(fixture, scope, &[("RESUME_CAP", "1")]).await;
    let mut other = fixture.agent(&[("RESUME_CAP", "1")]).await;
    other.index = 1;
    let mut pool = AgentPool::from_slots(vec![None, Some(other)]);
    pool.set_session_store(Some(fixture.store.clone()));
    holder.state.release_all();
    (pool, holder)
}

#[tokio::test]
async fn batch_waits_for_the_departing_holder_then_resumes_its_session() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut pool, holder) = pool_with_departing_holder(&fixture, &scope).await;
    let now = tokio::time::Instant::now();
    assert!(matches!(
        pool.hold_decision(&scope, now, crate::pool::HOLD_BUSY_OWNER_TIMEOUT),
        crate::pool::HoldDecision::AwaitDeparture { .. }
    ));
    assert!(
        pool.next_hold_deadline(crate::pool::HOLD_BUSY_OWNER_TIMEOUT)
            .is_some(),
        "the held batch is polled"
    );
    assert!(holder
        .shut_down_and_depart(Departure::WorkerCrash)
        .await
        .is_none());
    assert_eq!(
        pool.hold_decision(&scope, now, crate::pool::HOLD_BUSY_OWNER_TIMEOUT),
        crate::pool::HoldDecision::Dispatch
    );
    let mut other = pool.try_claim(Some(&scope)).unwrap();
    let (sid, start) = acquire_session(&mut other, &ctx(), None, channel_context(&scope), &scope)
        .await
        .unwrap();
    other.acp.shutdown().await;
    assert_eq!(sid, "s-1");
    assert_eq!(
        start,
        SessionStart::Resumed {
            reason: SessionReason::WorkerCrash
        }
    );
}

#[tokio::test]
async fn batch_runs_unpersisted_when_the_holder_outlasts_the_wait() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut pool, mut holder) = pool_with_departing_holder(&fixture, &scope).await;
    let before = fixture.record(&scope).live.unwrap();
    let expired = tokio::time::Instant::now() + crate::pool::HOLD_DEPARTING_HOLDER_TIMEOUT;
    assert_eq!(
        pool.hold_decision(&scope, expired, crate::pool::HOLD_BUSY_OWNER_TIMEOUT),
        crate::pool::HoldDecision::Dispatch,
        "the wait is bounded"
    );
    let mut other = pool.try_claim(Some(&scope)).unwrap();
    let (sid, start) = acquire_session(&mut other, &ctx(), None, channel_context(&scope), &scope)
        .await
        .unwrap();
    other.acp.shutdown().await;
    holder.acp.shutdown().await;
    assert_eq!(sid, "new-1");
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::LiveElsewhere
        }
    );
    assert_eq!(
        fixture.record(&scope).live.unwrap(),
        before,
        "the holder's record is untouched"
    );
}
