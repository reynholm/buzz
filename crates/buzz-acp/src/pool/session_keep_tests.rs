//! Stop, steer, interrupt, stale control results and ownership changes keep
//! the provider session: the next turn of the scope continues it instead of
//! starting a new one, and no automatic transition tombstones its record.
use super::*;
use crate::config::DedupMode;
use crate::queue::{EventQueue, QueuedEvent, RecoveryPolicy};
use std::collections::HashSet;

/// Long enough for a control signal to land while the prompt is in flight.
const SLOW_PROMPT: &[(&str, &str)] = &[("PROMPT_DELAY", "0.5")];

/// A context whose relay answers locally, so no turn waits on network retries.
async fn quiet_ctx(scope: &SessionScope) -> (Arc<PromptContext>, tokio::task::JoinHandle<()>) {
    let (mut ctx, server) = relay_context(scope.channel_id(), vec![]).await;
    ctx.context_message_limit = 0;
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

fn count(fixture: &Fixture, method: &str) -> usize {
    fixture.methods().iter().filter(|m| *m == method).count()
}

async fn wait_for_prompt(fixture: &Fixture, prompts: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while count(fixture, "session/prompt") < prompts {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("prompt never reached the adapter: {:?}", fixture.methods()));
}

/// Run one turn and deliver `signal` once its prompt is in flight.
async fn controlled_turn(
    fixture: &Fixture,
    agent: OwnedAgent,
    ctx: &Arc<PromptContext>,
    batch: FlushBatch,
    signal: ControlSignal,
) -> crate::pool::PromptResult {
    let prompts = count(fixture, "session/prompt");
    let (control_tx, control_rx) = tokio::sync::oneshot::channel();
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(run_prompt_task(
        agent,
        Some(batch),
        None,
        ctx.clone(),
        result_tx,
        Some(control_rx),
        "controlled".into(),
        crate::queue::PromptRouting::default(),
    ));
    wait_for_prompt(fixture, prompts + 1).await;
    control_tx.send(signal).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), result_rx.recv())
        .await
        .unwrap()
        .unwrap();
    task.await.unwrap();
    result
}

/// Run one turn to completion and return the raw result.
async fn finished_turn(
    agent: OwnedAgent,
    ctx: &Arc<PromptContext>,
    batch: FlushBatch,
) -> crate::pool::PromptResult {
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch),
        None,
        ctx.clone(),
        result_tx,
        None,
        "finished".into(),
        crate::queue::PromptRouting::default(),
    )
    .await;
    result_rx.recv().await.unwrap()
}

/// A pool whose slot 0 is the authoritative owner of `scope` for `result`.
fn owning_pool(result: &mut crate::pool::PromptResult, scope: &SessionScope) -> AgentPool {
    let index = result.agent.index;
    let mut pool = AgentPool::from_slots(vec![None]);
    let generation = pool.record_scope_owner(scope.clone(), index);
    result
        .agent
        .state
        .set_scope_owner_generation(scope.clone(), generation);
    let handle = pool.join_set.spawn(std::future::pending());
    pool.task_map.insert(
        handle.id(),
        crate::pool::TaskMeta {
            permission_tx: None,
            agent_index: index,
            channel_id: Some(scope.channel_id()),
            scope: Some(scope.clone()),
            turn_id: "owned".into(),
            recoverable_batch: None,
            control_tx: None,
            steer_tx: None,
            control_dispatch: None,
            successful_steer_deliveries: HashSet::new(),
        },
    );
    pool
}

/// The main-loop result handler, without respawn.
fn handle_result(pool: &mut AgentPool, queue: &mut EventQueue, result: crate::pool::PromptResult) {
    let config = crate::error_outcome_emission_tests::test_config();
    let mut circuits: Vec<_> = (0..pool.agents.len())
        .map(|_| crate::SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        })
        .collect();
    let (respawn_tx, _respawn_rx) = tokio::sync::mpsc::channel(8);
    let mut respawns = tokio::task::JoinSet::new();
    crate::handle_prompt_result(
        pool,
        queue,
        &config,
        result,
        &mut false,
        &HashSet::new(),
        &mut circuits,
        &respawn_tx,
        &mut respawns,
        None,
        None,
        &mut tokio::time::Instant::now(),
    );
    assert!(respawns.is_empty(), "a healthy adapter stays in the pool");
}

fn assert_live(fixture: &Fixture, scope: &SessionScope, sid: &str, why: &str) {
    let live = fixture.record(scope).live.expect(why);
    assert_eq!(live.session_id, sid, "{why}");
    assert_eq!(live.departed, None, "{why}: a live worker still holds it");
}

#[tokio::test]
async fn stop_steer_and_interrupt_continue_the_same_provider_session() {
    for signal in [
        ControlSignal::Cancel,
        ControlSignal::Steer,
        ControlSignal::Interrupt,
    ] {
        let fixture = Fixture::new();
        let human = Keys::generate();
        let (root, scope) = opened_thread(&human, 50);
        let (ctx, _relay) = quiet_ctx(&scope).await;
        let agent = fixture.agent(SLOW_PROMPT).await;
        let result =
            controlled_turn(&fixture, agent, &ctx, batch(&scope, root), signal.clone()).await;
        assert!(
            matches!(result.outcome, PromptOutcome::Cancelled),
            "{signal:?}: the turn was cancelled and confirmed"
        );
        let sid = result
            .agent
            .state
            .sessions
            .get(&scope)
            .cloned()
            .unwrap_or_else(|| panic!("{signal:?} dropped the worker's session"));
        assert_live(&fixture, &scope, &sid, "a cancelled turn keeps its session");

        let mut agent = run_turn(result.agent, &ctx, follow_up(&human, &scope, "next")).await;
        assert_eq!(
            agent.state.sessions.get(&scope),
            Some(&sid),
            "{signal:?}: the next turn continues the same session"
        );
        assert_eq!(count(&fixture, "session/new"), 1, "{signal:?}");
        assert_eq!(count(&fixture, "session/resume"), 0, "{signal:?}");
        assert_live(&fixture, &scope, &sid, "the next turn keeps the session");
        agent.acp.shutdown().await;
    }
}

#[tokio::test]
async fn confirmed_rotate_still_discards_as_user_restart() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 51);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let agent = fixture.agent(SLOW_PROMPT).await;
    let mut result = controlled_turn(
        &fixture,
        agent,
        &ctx,
        batch(&scope, root),
        ControlSignal::Rotate,
    )
    .await;
    assert!(matches!(result.outcome, PromptOutcome::Cancelled));
    assert!(!result.agent.state.sessions.contains_key(&scope));
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::UserRestart));
    result.agent.acp.shutdown().await;
}

#[tokio::test]
async fn dispatch_fenced_during_prompt_keeps_the_provider_session() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 52);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let mut agent = fixture.agent(SLOW_PROMPT).await;
    agent.state.control_dispatch = Some(ctx.session_controls.capture(&scope));
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(run_prompt_task(
        agent,
        Some(batch(&scope, root)),
        None,
        ctx.clone(),
        result_tx,
        None,
        "fenced".into(),
        crate::queue::PromptRouting::default(),
    ));
    wait_for_prompt(&fixture, 1).await;
    ctx.session_controls.fence_dispatches(&scope);
    let mut result = result_rx.recv().await.unwrap();
    task.await.unwrap();
    assert!(
        matches!(result.outcome, PromptOutcome::Cancelled),
        "the stale turn's output is discarded"
    );
    assert!(result.batch.is_none());
    let sid = result
        .agent
        .state
        .sessions
        .get(&scope)
        .cloned()
        .expect("a stale dispatch keeps the worker's session");
    assert_live(
        &fixture,
        &scope,
        &sid,
        "a stale dispatch must not tombstone",
    );
    result.agent.acp.shutdown().await;
}

#[tokio::test]
async fn dispatch_fenced_before_result_handling_keeps_the_provider_session() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 53);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let mut agent = fixture.agent(&[]).await;
    agent.state.control_dispatch = Some(ctx.session_controls.capture(&scope));
    let mut result = finished_turn(agent, &ctx, batch(&scope, root)).await;
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    let sid = result.agent.state.sessions[&scope].clone();
    ctx.session_controls.fence_dispatches(&scope);
    let mut pool = owning_pool(&mut result, &scope);
    let mut queue = EventQueue::new(DedupMode::Queue);
    handle_result(&mut pool, &mut queue, result);
    assert!(
        pool.has_session_for(&scope),
        "the returned owner keeps the session"
    );
    assert_live(&fixture, &scope, &sid, "a stale result must not tombstone");
    let mut agent = pool.try_claim(Some(&scope)).unwrap();
    agent.acp.shutdown().await;
    pool.join_set.shutdown().await;
}

#[tokio::test]
async fn cancelled_managed_work_keeps_the_provider_session() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 54);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let mut queue = EventQueue::new(DedupMode::Queue)
        .with_kimi_recovery(RecoveryPolicy::default(), "/tmp/work");
    queue.push(QueuedEvent {
        channel_id: scope.channel_id(),
        scope: scope.clone(),
        event: root,
        prompt_tag: "mention".into(),
        received_at: std::time::Instant::now(),
        edit: None,
    });
    let work_batch = queue.flush_next().unwrap();
    assert!(work_batch.work.is_some(), "managed work owns the batch");
    let agent = fixture.agent(SLOW_PROMPT).await;
    // A mid-turn message steers the work; its batch comes back for a merge.
    let mut result = controlled_turn(&fixture, agent, &ctx, work_batch, ControlSignal::Steer).await;
    assert!(matches!(result.outcome, PromptOutcome::Cancelled));
    assert!(result.batch.is_some(), "the steered batch is returned");
    let sid = result.agent.state.sessions[&scope].clone();
    // The owner's Stop cancels the logical work before the result is handled.
    assert!(queue.cancel_logical_work(&scope));
    let mut pool = owning_pool(&mut result, &scope);
    handle_result(&mut pool, &mut queue, result);
    assert!(
        pool.has_session_for(&scope),
        "Stop keeps the worker's session"
    );
    assert_live(&fixture, &scope, &sid, "Stop must not tombstone");
    let mut agent = pool.try_claim(Some(&scope)).unwrap();
    agent.acp.shutdown().await;
    pool.join_set.shutdown().await;
}

#[tokio::test]
async fn ownership_change_releases_memory_but_keeps_the_live_record() {
    let fixture = Fixture::new();
    let scope = thread_scope(55, "a");
    let mut pool = AgentPool::from_slots(vec![
        Some(idle_worker(&fixture, 0, &scope, "s-a").await),
        None,
    ]);
    pool.set_session_store(Some(fixture.store.clone()));
    let generation = pool.record_scope_owner(scope.clone(), 0);
    let lease = {
        let agent = pool.agents[0].as_mut().unwrap();
        agent
            .state
            .set_scope_owner_generation(scope.clone(), generation);
        agent.state.leases[&scope]
    };
    let agent = pool.try_claim(Some(&scope)).unwrap();
    // While the owner was busy another worker forked the scope.
    pool.record_scope_owner(scope.clone(), 1);
    pool.return_agent(agent);

    let returned = pool.agents[0].as_ref().unwrap();
    assert!(!returned.state.sessions.contains_key(&scope));
    assert_eq!(
        returned.state.leases.get(&scope),
        Some(&lease),
        "the old owner keeps its lease"
    );
    let live = fixture
        .record(&scope)
        .live
        .expect("an ownership change must not tombstone");
    assert_eq!(live.session_id, "s-a");
    assert_eq!(live.lease, lease);
    assert_eq!(
        live.departed, None,
        "the old adapter process still holds the provider session"
    );
    let other_worker = ResumeContext {
        worker_index: 1,
        ..me(fixture.store.instance())
    };
    assert_eq!(
        new_reason(resume_decision(
            &fixture.store.load(&scope),
            &other_worker,
            |_| false
        )),
        SessionReason::LiveElsewhere,
        "no second worker may load a session the old process still holds"
    );
}

#[tokio::test]
async fn stop_of_idle_background_collection_keeps_the_provider_session() {
    let fixture = Fixture::new();
    let scope = thread_scope(56, "a");
    let mut pool = AgentPool::from_slots(vec![Some(idle_worker(&fixture, 0, &scope, "s-a").await)]);
    pool.set_session_store(Some(fixture.store.clone()));
    let generation = pool.record_scope_owner(scope.clone(), 0);
    let agent = pool.agents[0].as_mut().unwrap();
    agent
        .state
        .set_scope_owner_generation(scope.clone(), generation);
    agent.remember_background_context(&PromptSource::Channel(scope.clone()), None, "s-a");
    let mut hold = agent.background_context.take().unwrap();
    // A background child is still running.
    hold.blocking_pids.insert(u32::MAX);
    pool.set_runtime_hold(0, hold);
    let mut queue = EventQueue::new(DedupMode::Queue);

    assert!(crate::cancel_background_collection_for_scope(
        &mut pool, &mut queue, &scope
    ));

    assert!(
        pool.has_session_for(&scope),
        "Stop keeps the owner's session claimable"
    );
    assert_live(&fixture, &scope, "s-a", "Stop must not tombstone");
    assert!(
        !pool.has_background_collection_for_scope(&scope),
        "Stop revokes the collection"
    );
    assert!(
        pool.runtime_holds[&0].blocking_pids.contains(&u32::MAX),
        "Stop does not expose the running child to another scope"
    );
    assert!(
        !crate::cancel_background_collection_for_scope(&mut pool, &mut queue, &scope),
        "nothing is left to revoke"
    );
}

// ---- model switch: the session is kept and switched in place ----

fn frames(obs: &crate::observer::ObserverHandle, kind: &str) -> Vec<serde_json::Value> {
    obs.snapshot()
        .into_iter()
        .filter(|event| event.kind == kind)
        .map(|event| event.payload)
        .collect()
}

fn pick(model: &str) -> ControlSignal {
    ControlSignal::SwitchModel {
        model_id: model.into(),
        request_id: Some("pick-1".into()),
    }
}

/// The switch request reached the kept session after the cancelled turn and
/// before the next prompt.
fn assert_switched_before_next_prompt(fixture: &Fixture, method: &str) {
    let methods = fixture.methods();
    let switch_at = methods
        .iter()
        .position(|m| m == method)
        .unwrap_or_else(|| panic!("no {method}: {methods:?}"));
    let prompts: Vec<usize> = methods
        .iter()
        .enumerate()
        .filter(|(_, m)| *m == "session/prompt")
        .map(|(at, _)| at)
        .collect();
    assert_eq!(prompts.len(), 2, "{methods:?}");
    assert!(
        prompts[0] < switch_at && switch_at < prompts[1],
        "the switch must precede the next prompt: {methods:?}"
    );
}

#[tokio::test]
async fn busy_model_switch_applies_to_the_same_session_before_the_next_prompt() {
    for (kind, method, value_key) in [
        ("config", "session/set_config_option", "value"),
        ("available", "session/set_model", "modelId"),
    ] {
        let fixture = Fixture::new();
        let human = Keys::generate();
        let (root, scope) = opened_thread(&human, 60);
        let (ctx, _relay) = quiet_ctx(&scope).await;
        let log = fixture.dir.path().join("switches.ndjson");
        let mut agent = fixture
            .agent(&[
                ("PROMPT_DELAY", "0.5"),
                ("MODELS", kind),
                ("SWITCHES", log.to_str().unwrap()),
            ])
            .await;
        let obs = crate::observer::ObserverHandle::in_process();
        agent.acp.set_observer(Some(obs.clone()), 0);
        let result =
            controlled_turn(&fixture, agent, &ctx, batch(&scope, root), pick("model-b")).await;
        assert!(matches!(result.outcome, PromptOutcome::Cancelled), "{kind}");
        let sid = result
            .agent
            .state
            .sessions
            .get(&scope)
            .cloned()
            .unwrap_or_else(|| panic!("{kind}: a model switch dropped the session"));
        assert_live(&fixture, &scope, &sid, "a model switch keeps the session");
        let live = fixture.record(&scope).live.unwrap();
        assert_eq!(live.model.as_deref(), Some("model-b"), "{kind}");
        assert!(live.model_overridden, "{kind}");
        assert!(
            switches(&log).is_empty(),
            "{kind}: applied only before a prompt"
        );

        let agent = run_turn(result.agent, &ctx, follow_up(&human, &scope, "next")).await;
        assert_eq!(agent.state.sessions.get(&scope), Some(&sid), "{kind}");
        assert_eq!(count(&fixture, "session/new"), 1, "{kind}");
        assert_switched_before_next_prompt(&fixture, method);
        let applied = switches(&log);
        assert_eq!(applied.len(), 1, "{kind}: {applied:?}");
        assert_eq!(applied[0]["sessionId"], sid.as_str());
        assert_eq!(applied[0][value_key], "model-b");
        let results = frames(&obs, "control_result");
        assert_eq!(results.len(), 1, "{kind}: {results:?}");
        assert_eq!(results[0]["status"], "switched");
        assert_eq!(results[0]["requestId"], "pick-1");
        let captured = frames(&obs, "session_config_captured");
        assert_eq!(
            captured.last().unwrap()["modelOverridden"],
            true,
            "{kind}: the panel learns the switched model"
        );

        // The switch answer carried no catalog, so the worker's cached one is
        // gone; the session's own catalog still allows switching it again.
        assert!(agent.model_capabilities.is_none(), "{kind}");
        let result = controlled_turn(
            &fixture,
            agent,
            &ctx,
            follow_up(&human, &scope, "again"),
            pick("model-a"),
        )
        .await;
        let mut agent = result.agent;
        assert_eq!(agent.state.sessions.get(&scope), Some(&sid), "{kind}");
        assert_eq!(
            fixture.record(&scope).live.unwrap().model.as_deref(),
            Some("model-a"),
            "{kind}"
        );
        agent.acp.shutdown().await;
    }
}

#[tokio::test]
async fn idle_model_switch_keeps_the_session_and_applies_before_the_next_prompt() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 61);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let log = fixture.dir.path().join("switches.ndjson");
    let agent = fixture
        .agent(&[("MODELS", "config"), ("SWITCHES", log.to_str().unwrap())])
        .await;
    let mut agent = run_turn(agent, &ctx, batch(&scope, root)).await;
    let sid = agent.state.sessions[&scope].clone();
    let mut pool = AgentPool::from_slots(vec![None]);
    let generation = pool.record_scope_owner(scope.clone(), 0);
    agent
        .state
        .set_scope_owner_generation(scope.clone(), generation);
    pool.return_agent(agent);
    pool.set_session_store(Some(fixture.store.clone()));
    assert!(pool.has_session_for(&scope));

    assert_eq!(
        pool.switch_idle_agent_model(scope.channel_id(), "model-b", Some("pick-1".into())),
        crate::pool::IdleSwitchResult::Switched
    );
    assert!(
        pool.has_session_for(&scope),
        "the idle session stays claimable"
    );
    let live = fixture
        .record(&scope)
        .live
        .expect("an idle switch keeps the record");
    assert_eq!(live.session_id, sid);
    assert_eq!(live.model.as_deref(), Some("model-b"));

    let agent = pool.agents[0].take().unwrap();
    let mut agent = run_turn(agent, &ctx, follow_up(&human, &scope, "next")).await;
    assert_eq!(agent.state.sessions.get(&scope), Some(&sid));
    assert_eq!(count(&fixture, "session/new"), 1);
    assert_switched_before_next_prompt(&fixture, "session/set_config_option");
    assert_eq!(switches(&log)[0]["value"], "model-b");
    agent.acp.shutdown().await;
}

/// A departed record for `scope` whose desired model is `model`, picked live
/// or taken from the configuration of the worker that created it.
fn departed_with_model(
    fixture: &Fixture,
    scope: &SessionScope,
    ctx: &PromptContext,
    model: &str,
    picked: bool,
) {
    let mut live = live_session(&fixture.store, ctx, "old-1");
    live.model = Some(model.into());
    live.model_overridden = picked;
    live.departed = Some(Departure::IdleSleep);
    fixture.store.claim(scope, &Expect::Missing, live).unwrap();
}

#[tokio::test]
async fn resume_applies_the_recorded_pick_over_the_worker_model() {
    // A cached catalog covers a resume answer that carries none.
    for resume_models in ["1", "0"] {
        let fixture = Fixture::new();
        let human = Keys::generate();
        let (root, scope) = opened_thread(&human, 62);
        let (ctx, _relay) = quiet_ctx(&scope).await;
        departed_with_model(&fixture, &scope, &ctx, "model-b", true);
        let log = fixture.dir.path().join("switches.ndjson");
        let mut agent = fixture
            .agent(&[
                ("RESUME_CAP", "1"),
                ("MODELS", "config"),
                ("RESUME_MODELS", resume_models),
                ("SWITCHES", log.to_str().unwrap()),
            ])
            .await;
        agent.desired_model = Some("model-a".into());
        if resume_models == "0" {
            agent.model_capabilities = Some(model_catalog("config"));
        }
        let mut agent = run_turn(agent, &ctx, batch(&scope, root)).await;
        assert_eq!(agent.state.sessions[&scope], "old-1");
        let applied = switches(&log);
        assert_eq!(
            applied.len(),
            1,
            "resume models {resume_models}: {applied:?}"
        );
        assert_eq!(applied[0]["sessionId"], "old-1");
        assert_eq!(
            applied[0]["value"], "model-b",
            "a resume on another worker keeps the user's pick"
        );
        let live = fixture.record(&scope).live.unwrap();
        assert_eq!(live.model.as_deref(), Some("model-b"));
        assert!(live.model_overridden);
        agent.acp.shutdown().await;
    }
}

#[tokio::test]
async fn resume_applies_the_worker_model_over_a_configured_one() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 63);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    departed_with_model(&fixture, &scope, &ctx, "model-b", false);
    let log = fixture.dir.path().join("switches.ndjson");
    let mut agent = fixture
        .agent(&[
            ("RESUME_CAP", "1"),
            ("MODELS", "config"),
            ("RESUME_MODELS", "1"),
            ("SWITCHES", log.to_str().unwrap()),
        ])
        .await;
    agent.desired_model = Some("model-a".into());
    let mut agent = run_turn(agent, &ctx, batch(&scope, root)).await;
    assert_eq!(agent.state.sessions[&scope], "old-1", "no ConfigChanged");
    let applied = switches(&log);
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert_eq!(applied[0]["value"], "model-a");
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.model.as_deref(), Some("model-a"));
    assert!(!live.model_overridden);
    agent.acp.shutdown().await;
}

#[tokio::test]
async fn model_switch_on_an_adapter_without_models_discards_as_model_unsupported() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 64);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let mut agent = fixture.agent(SLOW_PROMPT).await;
    let obs = crate::observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);
    let result = controlled_turn(&fixture, agent, &ctx, batch(&scope, root), pick("model-b")).await;
    assert!(matches!(result.outcome, PromptOutcome::Cancelled));
    assert!(!result.agent.state.sessions.contains_key(&scope));
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::ModelUnsupported));

    let mut agent = run_turn(result.agent, &ctx, follow_up(&human, &scope, "next")).await;
    assert_eq!(count(&fixture, "session/new"), 2);
    let results = frames(&obs, "control_result");
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0]["status"], "unsupported_model");
    assert_eq!(results[0]["requestId"], "pick-1");
    agent.acp.shutdown().await;
}

/// The model the scope's record holds and whether it was picked live.
fn recorded_model(fixture: &Fixture, scope: &SessionScope) -> (Option<String>, bool) {
    let live = fixture.record(scope).live.expect("a live record");
    (live.model, live.model_overridden)
}

#[tokio::test]
async fn unknown_pick_is_reported_and_never_pins_the_scope() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 65);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let log = fixture.dir.path().join("switches.ndjson");
    let mut agent = fixture
        .agent(&[
            ("PROMPT_DELAY", "0.3"),
            ("RESUME_CAP", "1"),
            ("RESUME_MODELS", "1"),
            ("MODELS", "config"),
            ("SWITCHES", log.to_str().unwrap()),
        ])
        .await;
    let obs = crate::observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);
    let result = controlled_turn(&fixture, agent, &ctx, batch(&scope, root), pick("model-z")).await;
    let sid = result.agent.state.sessions[&scope].clone();
    assert_eq!(
        recorded_model(&fixture, &scope),
        (None, false),
        "a pick missing from the catalog is not recorded"
    );

    let mut agent = run_turn(result.agent, &ctx, follow_up(&human, &scope, "next")).await;
    let results = frames(&obs, "control_result");
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0]["status"], "unsupported_model");
    assert_eq!(results[0]["requestId"], "pick-1");
    assert!(switches(&log).is_empty());
    assert_eq!(agent.state.sessions[&scope], sid);
    assert_eq!(recorded_model(&fixture, &scope), (None, false));

    // The pool sleeps; a worker configured with `model-a` resumes the scope
    // and runs the configured model, not the unknown pick.
    agent.state.depart_all(Departure::IdleSleep);
    agent.acp.shutdown().await;
    let mut woken = fixture
        .agent(&[
            ("RESUME_CAP", "1"),
            ("RESUME_MODELS", "1"),
            ("MODELS", "config"),
            ("SWITCHES", log.to_str().unwrap()),
        ])
        .await;
    woken.desired_model = Some("model-a".into());
    let woken_obs = crate::observer::ObserverHandle::in_process();
    woken.acp.set_observer(Some(woken_obs.clone()), 0);
    let mut woken = run_turn(woken, &ctx, follow_up(&human, &scope, "after")).await;
    assert_eq!(woken.state.sessions[&scope], sid);
    let applied = switches(&log);
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert_eq!(applied[0]["value"], "model-a");
    assert!(frames(&woken_obs, "control_result").is_empty());
    assert_eq!(
        recorded_model(&fixture, &scope),
        (Some("model-a".into()), false)
    );
    woken.acp.shutdown().await;
}

#[tokio::test]
async fn refused_pick_restores_the_recorded_model() {
    // In place: the pick was recorded, the adapter refuses it, the record
    // gets its previous model back.
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 66);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let mut agent = fixture
        .agent(&[
            ("PROMPT_DELAY", "0.3"),
            ("MODELS", "config"),
            ("REJECT_SWITCH", "1"),
        ])
        .await;
    let obs = crate::observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);
    let result = controlled_turn(&fixture, agent, &ctx, batch(&scope, root), pick("model-b")).await;
    assert_eq!(
        recorded_model(&fixture, &scope),
        (Some("model-b".into()), true),
        "an offered pick is written through"
    );
    let mut agent = run_turn(result.agent, &ctx, follow_up(&human, &scope, "next")).await;
    let results = frames(&obs, "control_result");
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0]["status"], "failure");
    assert_eq!(recorded_model(&fixture, &scope), (None, false));
    agent.acp.shutdown().await;

    // On resume: a recorded pick the adapter refuses gives way to the
    // resuming worker's configured model.
    let fixture = Fixture::new();
    let (root, scope) = opened_thread(&human, 67);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    departed_with_model(&fixture, &scope, &ctx, "model-b", true);
    let mut agent = fixture
        .agent(&[
            ("RESUME_CAP", "1"),
            ("RESUME_MODELS", "1"),
            ("MODELS", "config"),
            ("REJECT_SWITCH", "1"),
        ])
        .await;
    agent.desired_model = Some("model-a".into());
    let mut agent = run_turn(agent, &ctx, batch(&scope, root)).await;
    assert_eq!(agent.state.sessions[&scope], "old-1");
    assert_eq!(
        recorded_model(&fixture, &scope),
        (Some("model-a".into()), false)
    );
    agent.acp.shutdown().await;
}

#[tokio::test]
async fn a_pick_marks_only_its_own_scope() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root_a, scope_a) = opened_thread(&human, 68);
    let (root_b, scope_b) = opened_thread(&human, 168);
    let (ctx, _relay) = quiet_ctx(&scope_a).await;
    let log = fixture.dir.path().join("switches.ndjson");
    let agent = fixture
        .agent(&[
            ("PROMPT_DELAY", "0.3"),
            ("MODELS", "config"),
            ("SWITCHES", log.to_str().unwrap()),
        ])
        .await;
    let result = controlled_turn(
        &fixture,
        agent,
        &ctx,
        batch(&scope_a, root_a),
        pick("model-b"),
    )
    .await;
    assert_eq!(
        recorded_model(&fixture, &scope_a),
        (Some("model-b".into()), true)
    );

    let mut agent = run_turn(result.agent, &ctx, batch(&scope_b, root_b)).await;
    assert_eq!(
        recorded_model(&fixture, &scope_b),
        (None, false),
        "a new scope on the same worker runs the configured model"
    );
    assert!(switches(&log).is_empty(), "the pick does not reach scope B");
    assert_eq!(agent.desired_model, None);
    agent.acp.shutdown().await;
}

#[tokio::test]
async fn a_busy_pick_reports_only_for_its_own_scope() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root_a, scope_a) = opened_thread(&human, 69);
    let (root_b, scope_b) = opened_thread(&human, 169);
    let (ctx, _relay) = quiet_ctx(&scope_a).await;
    // Scope B was left by another worker with a recorded pick.
    departed_with_model(&fixture, &scope_b, &ctx, "model-a", true);
    let log = fixture.dir.path().join("switches.ndjson");
    let mut agent = fixture
        .agent(&[
            ("PROMPT_DELAY", "0.3"),
            ("RESUME_CAP", "1"),
            ("RESUME_MODELS", "1"),
            ("MODELS", "config"),
            ("SWITCHES", log.to_str().unwrap()),
        ])
        .await;
    let obs = crate::observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);
    let result = controlled_turn(
        &fixture,
        agent,
        &ctx,
        batch(&scope_a, root_a),
        pick("model-b"),
    )
    .await;

    let agent = run_turn(result.agent, &ctx, batch(&scope_b, root_b)).await;
    let applied = switches(&log);
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert_eq!(applied[0]["sessionId"], "old-1");
    assert_eq!(applied[0]["value"], "model-a");
    assert!(
        frames(&obs, "control_result").is_empty(),
        "resuming scope B's pick does not report scope A's"
    );

    let mut agent = run_turn(agent, &ctx, follow_up(&human, &scope_a, "next")).await;
    let results = frames(&obs, "control_result");
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0]["status"], "switched");
    assert_eq!(results[0]["modelId"], "model-b");
    assert_eq!(results[0]["requestId"], "pick-1");
    agent.acp.shutdown().await;
}

#[test]
fn channel_removal_clears_pending_switches_and_catalogs() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    state
        .model_catalogs
        .insert(scope.clone(), serde_json::json!({}));
    // A pick queued for a scope whose session is already gone.
    let orphan = SessionScope::Thread {
        channel_id: scope.channel_id(),
        root_event_id: "cd".repeat(32),
    };
    state.pending_model_switches.insert(
        orphan.clone(),
        crate::pool::PendingModelSwitch {
            desired: DesiredModel {
                model_id: "model-b".into(),
                request_id: None,
                overridden: true,
                ack: false,
            },
            revert: None,
        },
    );
    state.invalidate_channel(&scope.channel_id());
    assert!(state.model_catalogs.is_empty());
    assert!(state.pending_model_switches.is_empty());
}

#[tokio::test]
async fn a_session_dropped_during_acquisition_leaves_no_model_catalog() {
    // With a store the acquisition itself refuses the fenced session; without
    // one the caller drops it after acquisition.
    for (channel, persisted) in [(70, true), (170, false)] {
        dropped_during_acquisition(channel, persisted).await;
    }
}

async fn dropped_during_acquisition(channel: u128, persisted: bool) {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, channel);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let mut agent = fixture
        .agent(&[("DELAY", "0.5"), ("MODELS", "config")])
        .await;
    if !persisted {
        agent.state.store = None;
    }
    agent.state.control_dispatch = Some(ctx.session_controls.capture(&scope));
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(run_prompt_task(
        agent,
        Some(batch(&scope, root)),
        None,
        ctx.clone(),
        result_tx,
        None,
        "dropped".into(),
        crate::queue::PromptRouting::default(),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while count(&fixture, "session/new") == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    ctx.session_controls.fence_dispatches(&scope);
    let mut result = result_rx.recv().await.unwrap();
    task.await.unwrap();
    assert!(!result.agent.state.sessions.contains_key(&scope));
    assert!(
        !result.agent.state.model_catalogs.contains_key(&scope),
        "the dropped session's catalog is not kept (persisted: {persisted})"
    );
    result.agent.acp.shutdown().await;
}
/// Hand the idle `agent` to a pool, pick each of `models` in turn while it is
/// idle, and take the agent back.
fn idle_picks(
    fixture: &Fixture,
    mut agent: OwnedAgent,
    scope: &SessionScope,
    models: &[&str],
) -> OwnedAgent {
    let mut pool = AgentPool::from_slots(vec![None]);
    let generation = pool.record_scope_owner(scope.clone(), 0);
    agent
        .state
        .set_scope_owner_generation(scope.clone(), generation);
    pool.return_agent(agent);
    pool.set_session_store(Some(fixture.store.clone()));
    for model in models {
        assert_eq!(
            pool.switch_idle_agent_model(scope.channel_id(), model, Some((*model).into())),
            crate::pool::IdleSwitchResult::Switched
        );
    }
    pool.agents[0].take().unwrap()
}

#[tokio::test]
async fn refused_pick_that_replaced_a_pending_one_restores_the_confirmed_model() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 102);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let log = fixture.dir.path().join("picks.ndjson");
    let agent = fixture
        .agent(&[
            ("MODELS", "config"),
            ("REJECT_SWITCH", "1"),
            ("SWITCHES", log.to_str().unwrap()),
        ])
        .await;
    let agent = run_turn(agent, &ctx, batch(&scope, root)).await;
    let confirmed = recorded_model(&fixture, &scope);
    // Two picks before the next turn: only the last reaches the adapter.
    let agent = idle_picks(&fixture, agent, &scope, &["model-b", "model-a"]);
    let mut agent = run_turn(agent, &ctx, follow_up(&human, &scope, "next")).await;
    agent.acp.shutdown().await;
    let requests = switches(&log);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["value"], "model-a");
    assert_eq!(
        recorded_model(&fixture, &scope),
        confirmed,
        "the refused pick must not restore an unapplied pick"
    );
}

#[tokio::test]
async fn refused_pick_after_an_accepted_one_restores_it_for_the_resume() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope) = opened_thread(&human, 103);
    let (ctx, _relay) = quiet_ctx(&scope).await;
    let log = fixture.dir.path().join("picks.ndjson");
    let env = [
        ("RESUME_CAP", "1"),
        ("RESUME_MODELS", "1"),
        ("MODELS", "config"),
        ("REJECT_MODEL", "model-a"),
        ("SWITCHES", log.to_str().unwrap()),
    ];
    let agent = fixture.agent(&env).await;
    let agent = run_turn(agent, &ctx, batch(&scope, root)).await;
    let sid = agent.state.sessions[&scope].clone();
    let agent = idle_picks(&fixture, agent, &scope, &["model-b"]);
    let agent = run_turn(agent, &ctx, follow_up(&human, &scope, "accepted")).await;
    let accepted = (Some("model-b".to_string()), true);
    assert_eq!(recorded_model(&fixture, &scope), accepted);
    let agent = idle_picks(&fixture, agent, &scope, &["model-a"]);
    let mut agent = run_turn(agent, &ctx, follow_up(&human, &scope, "refused")).await;
    assert_eq!(
        recorded_model(&fixture, &scope),
        accepted,
        "a refused pick restores the accepted one"
    );

    // The pool sleeps; the woken worker resumes the session on the restored
    // pick, not on its own configured model.
    agent.state.depart_all(Departure::IdleSleep);
    agent.acp.shutdown().await;
    let mut woken = fixture.agent(&env).await;
    woken.desired_model = Some("model-a".into());
    let mut woken = run_turn(woken, &ctx, follow_up(&human, &scope, "after")).await;
    woken.acp.shutdown().await;
    assert_eq!(woken.state.sessions[&scope], sid);
    let values: Vec<_> = switches(&log)
        .iter()
        .map(|request| request["value"].clone())
        .collect();
    assert_eq!(values, ["model-b", "model-a", "model-b"]);
    assert_eq!(recorded_model(&fixture, &scope), accepted);
}
