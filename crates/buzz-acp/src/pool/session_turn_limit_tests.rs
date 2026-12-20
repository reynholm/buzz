//! Turns that end on a limit: a `max_tokens` stop keeps the session until the
//! scope hits it several turns in a row, a `max_turn_requests` stop keeps it,
//! and only the operator's `max_turns_per_session` policy rotates it.
use super::*;
use crate::pool::session_continuity::{MaxTokensOutcome, MAX_CONSECUTIVE_MAX_TOKENS};

/// Run one turn and check the adapter ended it with `expected`.
async fn stopped_turn(
    agent: OwnedAgent,
    ctx: &Arc<PromptContext>,
    batch: FlushBatch,
    expected: StopReason,
) -> OwnedAgent {
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch),
        None,
        ctx.clone(),
        result_tx,
        None,
        "limit-turn".into(),
        crate::queue::PromptRouting::default(),
    )
    .await;
    let result = result_rx.recv().await.expect("prompt result");
    assert!(
        matches!(&result.outcome, PromptOutcome::Ok(stop) if *stop == expected),
        "turn did not end with {expected:?}"
    );
    result.agent
}

/// A thread opened by its root mention, and a context whose relay answers
/// locally, so no turn waits on network retries.
async fn opened_thread(
    human: &Keys,
    channel: u128,
) -> (
    nostr::Event,
    SessionScope,
    Arc<PromptContext>,
    tokio::task::JoinHandle<()>,
) {
    let channel_id = Uuid::from_u128(channel);
    let root = mention(human, channel_id, None, "first");
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };
    let (mut ctx, server) = relay_context(channel_id, vec![]).await;
    ctx.context_message_limit = 0;
    (root, scope, Arc::new(ctx), server)
}

fn reply(human: &Keys, scope: &SessionScope, text: &str) -> FlushBatch {
    batch(
        scope,
        mention(human, scope.channel_id(), scope.root_event_id(), text),
    )
}

fn session_news(fixture: &Fixture) -> usize {
    fixture
        .methods()
        .iter()
        .filter(|method| *method == "session/new")
        .count()
}

#[tokio::test]
async fn consecutive_max_tokens_keep_the_session_until_the_bound_then_discard() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope, ctx, server) = opened_thread(&human, 71).await;
    let mut agent = fixture.agent(&[("STOPS", "max_tokens")]).await;
    agent = stopped_turn(agent, &ctx, batch(&scope, root), StopReason::MaxTokens).await;
    let sid = agent.state.sessions[&scope].clone();
    for turn in 2..MAX_CONSECUTIVE_MAX_TOKENS {
        agent = stopped_turn(
            agent,
            &ctx,
            reply(&human, &scope, "again"),
            StopReason::MaxTokens,
        )
        .await;
        assert_eq!(
            agent.state.sessions.get(&scope),
            Some(&sid),
            "max_tokens turn {turn} keeps the session"
        );
    }
    assert_eq!(
        fixture.record(&scope).live.map(|live| live.session_id),
        Some(sid.clone()),
        "the kept session stays live in the store"
    );
    assert_eq!(
        session_news(&fixture),
        1,
        "every turn used the same session"
    );

    let mut agent = stopped_turn(
        agent,
        &ctx,
        reply(&human, &scope, "once more"),
        StopReason::MaxTokens,
    )
    .await;
    assert!(!agent.state.sessions.contains_key(&scope));
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::ContextOverflow));
    agent.acp.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_normal_turn_resets_the_max_tokens_count() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope, ctx, server) = opened_thread(&human, 72).await;
    let mut stops = vec!["max_tokens"; MAX_CONSECUTIVE_MAX_TOKENS as usize - 1];
    stops.push("end_turn");
    stops.extend(vec!["max_tokens"; MAX_CONSECUTIVE_MAX_TOKENS as usize - 1]);
    let stops = stops.join(",");
    let mut agent = fixture.agent(&[("STOPS", stops.as_str())]).await;
    let mut first = Some(batch(&scope, root));
    for stop in stops.split(',') {
        let expected = if stop == "end_turn" {
            StopReason::EndTurn
        } else {
            StopReason::MaxTokens
        };
        let batch = first
            .take()
            .unwrap_or_else(|| reply(&human, &scope, "next"));
        agent = stopped_turn(agent, &ctx, batch, expected).await;
    }
    assert_eq!(
        fixture.record(&scope).live.map(|live| live.session_id),
        Some(agent.state.sessions[&scope].clone()),
        "max_tokens turns before the normal turn no longer count"
    );
    assert_eq!(session_news(&fixture), 1);
    agent.acp.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn max_turn_requests_keeps_the_session() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let (root, scope, ctx, server) = opened_thread(&human, 73).await;
    let mut agent = fixture.agent(&[("STOPS", "max_turn_requests")]).await;
    agent = stopped_turn(
        agent,
        &ctx,
        batch(&scope, root),
        StopReason::MaxTurnRequests,
    )
    .await;
    let sid = agent.state.sessions[&scope].clone();
    for _ in 0..MAX_CONSECUTIVE_MAX_TOKENS {
        agent = stopped_turn(
            agent,
            &ctx,
            reply(&human, &scope, "continue"),
            StopReason::MaxTurnRequests,
        )
        .await;
    }
    assert_eq!(agent.state.sessions.get(&scope), Some(&sid));
    assert_eq!(
        fixture.record(&scope).live.map(|live| live.session_id),
        Some(sid)
    );
    assert_eq!(session_news(&fixture), 1);
    agent.acp.shutdown().await;
    server.abort();
}

// ---- SessionState: the counter and the deferral ----

#[test]
fn max_tokens_count_is_kept_across_failed_turns_and_reset_by_memory_clear() {
    let fixture = Fixture::new();
    let scope = scope();
    let source = PromptSource::Channel(scope.clone());
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    let failed = PromptOutcome::Error(AcpError::Json(
        serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
    ));
    for _ in 1..MAX_CONSECUTIVE_MAX_TOKENS {
        assert_eq!(state.note_max_tokens(&scope), MaxTokensOutcome::Continue);
        // A failed turn in between neither ends the run nor is a normal turn.
        state.settle_failed_turn(&source, &failed);
    }
    assert_eq!(state.note_max_tokens(&scope), MaxTokensOutcome::Discard);

    state.release_scope(&scope);
    state.sessions.insert(scope.clone(), "s-1".into());
    assert_eq!(
        state.note_max_tokens(&scope),
        MaxTokensOutcome::Continue,
        "forgetting the scope's memory resets the count"
    );
}

#[test]
fn max_tokens_turn_ends_a_run_of_failed_turns() {
    let fixture = Fixture::new();
    let scope = scope();
    let source = PromptSource::Channel(scope.clone());
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    let failed = PromptOutcome::Error(AcpError::Json(
        serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
    ));
    for _ in 1..MAX_CONSECUTIVE_TURN_FAILURES {
        state.settle_failed_turn(&source, &failed);
    }
    // The adapter answered: the session works, only its context is full.
    state.note_turn_success(&source, &StopReason::MaxTokens);
    state.settle_completed_turn(&source, &StopReason::MaxTokens, 0, false);
    state.settle_failed_turn(&source, &failed);
    assert_eq!(state.sessions[&scope], "s-1");
    assert!(fixture.record(&scope).live.is_some());
}

#[test]
fn deferred_context_overflow_discards_with_its_cause_once_background_work_ends() {
    let fixture = Fixture::new();
    let scope = scope();
    let source = PromptSource::Channel(scope.clone());
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    for _ in 0..MAX_CONSECUTIVE_MAX_TOKENS {
        state.note_turn_success(&source, &StopReason::MaxTokens);
        state.settle_completed_turn(&source, &StopReason::MaxTokens, 0, true);
    }
    assert_eq!(
        state.sessions.get(&scope).map(String::as_str),
        Some("s-1"),
        "background work keeps the session until it is collected"
    );
    assert!(fixture.record(&scope).live.is_some());

    // The collecting turn ends normally; the deferred discard still fires.
    state.note_turn_success(&source, &StopReason::EndTurn);
    state.settle_completed_turn(&source, &StopReason::EndTurn, 0, false);
    assert!(!state.sessions.contains_key(&scope));
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::ContextOverflow));
}

#[test]
fn deferred_turn_limit_discards_with_its_cause_once_background_work_ends() {
    let fixture = Fixture::new();
    let scope = scope();
    let source = PromptSource::Channel(scope.clone());
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    state.note_turn_success(&source, &StopReason::EndTurn);
    state.settle_completed_turn(&source, &StopReason::EndTurn, 1, true);
    assert!(state.sessions.contains_key(&scope));
    state.note_turn_success(&source, &StopReason::EndTurn);
    state.settle_completed_turn(&source, &StopReason::EndTurn, 0, false);
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::TurnLimit));
}
