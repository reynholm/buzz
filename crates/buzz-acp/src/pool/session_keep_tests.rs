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
