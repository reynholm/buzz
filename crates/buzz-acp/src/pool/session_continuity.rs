//! Session continuity: provider sessions that outlive their worker process.
//!
//! On a session miss the next turn in a scope first consults the durable
//! [`SessionStore`] and resumes the provider session with ACP `session/resume`
//! when that is safe. Every acquisition runs in rounds of
//! *decision → claim → RPC → commit with the same lease*: the claim happens
//! before the provider call, and a commit that finds the record taken over in
//! the meantime (a rotate, a channel removal, another owner) drops the session
//! it just obtained and starts a new round.
//!
//! [`SessionState`] keeps the lease of every scope it owns, so its invalidation
//! primitives can tombstone, mark departed, or update exactly the records it
//! still owns and never a record another owner has claimed since.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use uuid::Uuid;

use super::{
    cached_model_catalog, catalog_switches_models, create_or_resume_session_and_apply_model,
    AcpError, AcquiredSession, AgentModelCapabilities, AgentPool, ChannelDeliveryState,
    DesiredModel, NewSessionChannelContext, OwnedAgent, PendingModelSwitch, PromptContext,
    PromptOutcome, PromptSource, RecordedModel, SessionState, TimeoutKind,
};
use crate::acp::{resolve_model_switch_method, resume_failure_code, StopReason};
use crate::scope::SessionScope;
use crate::session_store::{
    append_delivered, Departure, DiscardCause, Expect, LiveSession, LoadOutcome, SessionReason,
    SessionStore, StoreError,
};

/// Acquisition rounds before a turn gives up on owning the scope's record.
const MAX_ACQUIRE_ROUNDS: usize = 3;

/// How the provider session for a turn came to be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionStart {
    New { reason: SessionReason },
    Resumed { reason: SessionReason },
}

impl SessionStart {
    pub(crate) fn is_resumed(&self) -> bool {
        matches!(self, Self::Resumed { .. })
    }
}

/// What the deciding worker knows about itself.
pub(crate) struct ResumeContext {
    pub adapter: String,
    pub cwd: String,
    pub model: Option<String>,
    pub instance: Uuid,
    pub worker_index: usize,
    /// This worker's lease of the scope's record, when its own process
    /// claimed it.
    pub lease: Option<Uuid>,
    pub resume_supported: bool,
    pub poisoned: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ResumeDecision {
    Resume {
        live: LiveSession,
        reason: SessionReason,
    },
    New {
        reason: SessionReason,
    },
}

/// Decide whether a scope's stored session may be resumed by this worker.
pub(crate) fn resume_decision(
    record: &LoadOutcome,
    me: &ResumeContext,
    instance_alive: impl Fn(Uuid) -> bool,
) -> ResumeDecision {
    let new = |reason| ResumeDecision::New { reason };
    if me.poisoned {
        return new(SessionReason::ResumeFailed("not_persisted".into()));
    }
    let live = match record {
        LoadOutcome::Missing => return new(SessionReason::FirstInThread),
        LoadOutcome::Unreadable => {
            return new(SessionReason::ResumeFailed("store_unreadable".into()))
        }
        LoadOutcome::Found(record) => match &record.live {
            None => return new(SessionReason::Discarded),
            Some(live) => live,
        },
    };
    // A claim whose provider call never completed has no session to resume.
    if live.session_id.is_empty() {
        return new(SessionReason::FirstInThread);
    }
    // The model is not compared: the record holds the scope's desired model,
    // which is applied to the resumed session instead of replacing it.
    if live.adapter != me.adapter || live.cwd != me.cwd {
        return new(SessionReason::ConfigChanged);
    }
    if !me.resume_supported {
        return new(SessionReason::ResumeUnsupported);
    }
    let resume = |reason| ResumeDecision::Resume {
        live: live.clone(),
        reason,
    };
    if live.instance != me.instance {
        return if instance_alive(live.instance) {
            new(SessionReason::LiveElsewhere)
        } else {
            resume(SessionReason::HarnessRestart)
        };
    }
    if let Some(departure) = live.departed {
        return resume(departure.into());
    }
    if live.worker_index != me.worker_index {
        return new(SessionReason::LiveElsewhere);
    }
    // A live record of this slot that this worker's process did not claim
    // belongs to a previous process of the slot whose stop was never
    // confirmed: it may still hold the session.
    if me.lease != Some(live.lease) {
        return new(SessionReason::LiveElsewhere);
    }
    // This worker released the session from memory; its process still holds it.
    resume(SessionReason::WorkerCrash)
}

/// A departure mark that did not land leaves the previous record in place;
/// a lost lease is expected and stays quiet.
fn warn_departure_not_recorded(scope: &SessionScope, err: &StoreError) {
    if !matches!(err, StoreError::Conflict) {
        tracing::warn!(
            target: "session_store",
            scope = %scope.telemetry_label(),
            "durable session departure not recorded: {err}"
        );
    }
}

/// Open the agent's session store, or `None` when resume is disabled or the
/// directory cannot be used.
pub(crate) fn open_session_store(
    configured_dir: Option<PathBuf>,
    resume_enabled: bool,
    agent_pubkey_hex: &str,
    relay_url: &str,
) -> Option<Arc<SessionStore>> {
    if !resume_enabled {
        return None;
    }
    let dir = match configured_dir {
        Some(dir) => dir,
        None => std::env::current_dir().ok()?.join(".buzz-sessions"),
    };
    match SessionStore::open(dir.clone(), relay_url, agent_pubkey_hex) {
        Ok(store) => Some(Arc::new(store)),
        Err(err) => {
            tracing::warn!(
                target: "session_store",
                dir = %dir.display(),
                "session store unavailable, sessions will not resume: {err}"
            );
            None
        }
    }
}

/// Failed turns in a row after which a kept session is discarded, so a
/// session that keeps failing is replaced instead of resumed forever.
pub(crate) const MAX_CONSECUTIVE_TURN_FAILURES: u32 = 3;

/// Turns in a row that stop on the provider's token limit after which a kept
/// session is discarded: its context no longer leaves room for an answer.
pub(crate) const MAX_CONSECUTIVE_MAX_TOKENS: u32 = 3;

/// What a scope's session does after a turn stopped on the token limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MaxTokensOutcome {
    /// Keep the session for the next turn.
    Continue,
    /// The limit was hit [`MAX_CONSECUTIVE_MAX_TOKENS`] turns in a row:
    /// discard the session as [`DiscardCause::ContextOverflow`].
    Discard,
}

/// How a failed turn's error bears on the scope's session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnErrorClass {
    /// The adapter no longer knows the session.
    SessionLost,
    /// The provider reported a failure of its own (signed out, overloaded,
    /// rate limited, out of quota): it says nothing about the session.
    ProviderSide,
    /// Any other failure, which may come from the session itself.
    Other,
}

/// JSON-RPC "resource not found", ACP's answer for an unknown session.
const RESOURCE_NOT_FOUND: i64 = -32002;
/// JSON-RPC "invalid params".
const INVALID_PARAMS: i64 = -32602;
/// ACP "authentication required" (also any server error of an adapter).
const AUTH_REQUIRED: i64 = -32000;
/// ACP quota exceeded, sent by claude-agent-acp and codex-acp.
const QUOTA_EXCEEDED: i64 = -32003;
/// The buzz agent's provider sign-in failure (`llm auth: …`).
const LLM_AUTH: i64 = -32001;
/// JSON-RPC "internal error", an adapter's answer for any failed turn.
const INTERNAL_ERROR: i64 = -32603;

/// Classify the error a turn failed with; see [`TurnErrorClass`].
fn classify_turn_error(error: &AcpError) -> TurnErrorClass {
    match error {
        AcpError::KimiFailure(_) | AcpError::CodexHostUnavailable(_) => {
            TurnErrorClass::ProviderSide
        }
        AcpError::AgentError {
            provider_side: true,
            ..
        } => TurnErrorClass::ProviderSide,
        AcpError::AgentError { code, message, .. } => {
            if session_lost(*code, message) {
                TurnErrorClass::SessionLost
            } else if crate::is_auth_error(error) || provider_rpc_error(*code, message) {
                TurnErrorClass::ProviderSide
            } else {
                TurnErrorClass::Other
            }
        }
        _ => TurnErrorClass::Other,
    }
}

/// Whether an adapter's error says it does not know the session: ACP's
/// `sessionNotFound` (`-32002 Resource not found`, claude-agent-acp), a
/// `-32002` in one of the known shapes that name the session (`Session <id>
/// not found`, codex-acp; `Session not found: <id>`; `unknown session`), or
/// invalid params naming an unknown session (`session/prompt: unknown
/// session`, the buzz agent). Any other missing resource, such as a model
/// or a file, is not one.
fn session_lost(code: i64, message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    match code {
        RESOURCE_NOT_FOUND => message == "resource not found" || names_lost_session(&message),
        INVALID_PARAMS => {
            message.contains("unknown session") || message.contains("session not found")
        }
        _ => false,
    }
}

/// Whether a lowercase `-32002` message has a known shape that names an
/// unknown session, optionally after the `resource not found: ` prefix.
fn names_lost_session(message: &str) -> bool {
    let message = message
        .strip_prefix("resource not found: ")
        .unwrap_or(message)
        .trim();
    message.starts_with("session not found")
        || message.contains("unknown session")
        || message
            .strip_prefix("session ")
            .and_then(|rest| rest.strip_suffix(" not found"))
            .is_some_and(|id| !id.is_empty() && !id.contains(char::is_whitespace))
}

/// Whether a JSON-RPC error of an adapter is a provider failure: ACP's
/// `authRequired` and quota-exceeded errors (claude-agent-acp, codex-acp),
/// and the buzz agent's provider sign-in failure and its terminal error after
/// retrying a rate limit or a server error. Sign-in failures that
/// [`crate::is_auth_error`] recognises are classified there.
fn provider_rpc_error(code: i64, message: &str) -> bool {
    match code {
        AUTH_REQUIRED => {
            message.starts_with("Authentication required")
                || (message.starts_with("llm: ")
                    && (message.contains("exhausted retries") || message.contains("rate limited:")))
        }
        QUOTA_EXCEEDED => true,
        LLM_AUTH => message.starts_with("llm auth: "),
        INTERNAL_ERROR => provider_overload(message),
        _ => false,
    }
}

/// Whether an internal error of an adapter without structured failure data
/// reports a provider overload or rate limit in one of its known wordings
/// (Anthropic and OpenAI error types, HTTP 429/529).
fn provider_overload(message: &str) -> bool {
    const SHAPES: [&str; 14] = [
        "overloaded_error",
        "temporarily overloaded",
        "rate_limit_error",
        "rate_limit_exceeded",
        "rate limit exceeded",
        "rate limit reached",
        "rate limited",
        "too many requests",
        "api error: 429",
        "api error: 529",
        "http 429",
        "http 529",
        "status 429",
        "status 529",
    ];
    let message = message.to_ascii_lowercase();
    SHAPES.iter().any(|shape| message.contains(shape))
}

/// What a failed turn ended with, for the session log.
fn failure_label(outcome: &PromptOutcome) -> String {
    match outcome {
        PromptOutcome::Error(error) => error.to_string(),
        PromptOutcome::AgentExited => "agent exited".into(),
        PromptOutcome::Timeout(TimeoutKind::Idle) => "idle timeout".into(),
        PromptOutcome::Timeout(TimeoutKind::Hard { .. }) => "hard timeout".into(),
        PromptOutcome::CancelDrainTimeout(grace) => format!("cancel not drained in {grace:?}"),
        PromptOutcome::Cancelled => "cancelled".into(),
        PromptOutcome::ProjectContextIndeterminate(reason) => reason.clone(),
        PromptOutcome::Ok(stop_reason) => format!("{stop_reason:?}"),
    }
}

impl SessionState {
    /// Settle the sessions after a failed turn, by what the result handler
    /// does with its `outcome`.
    ///
    /// An outcome that ends the worker process (respawn or checked
    /// retirement) forgets every session in memory but keeps the leases: the
    /// old adapter process may still hold the provider sessions, so they are
    /// marked departed only after it has stopped. Any other failure returns
    /// the worker with its pipe intact, and is settled by what its error says
    /// about the session (see [`classify_turn_error`]):
    ///
    /// - The adapter does not know the session: it is discarded at once as
    ///   [`DiscardCause::SessionNotFound`], so the next turn starts a new one.
    /// - The provider reported a failure of its own (sign-in, overload, rate
    ///   limit, quota, a Kimi failure, an unavailable Codex host): the session
    ///   is kept, and the failure neither counts toward nor resets the
    ///   consecutive-failure counter.
    /// - Any other failure, including any other adapter error, keeps the
    ///   session for the next turn; a scope that fails
    ///   [`MAX_CONSECUTIVE_TURN_FAILURES`] turns in a row is discarded as
    ///   [`DiscardCause::RepeatedFailure`].
    ///
    /// A heartbeat session has no record and no failure count: it is kept
    /// after an adapter error unless the adapter lost it, and forgotten after
    /// any other failure.
    pub(super) fn settle_failed_turn(&mut self, source: &PromptSource, outcome: &PromptOutcome) {
        if outcome.requires_retirement() {
            tracing::warn!(
                target: "pool::session",
                scope = %source.scope().map_or_else(|| "heartbeat".into(), SessionScope::telemetry_label),
                failure = %failure_label(outcome),
                "turn ended the worker; its sessions depart once the process has stopped"
            );
            self.release_all();
            return;
        }
        let class = match outcome {
            PromptOutcome::Error(error) => classify_turn_error(error),
            _ => TurnErrorClass::Other,
        };
        if class == TurnErrorClass::ProviderSide {
            return;
        }
        let PromptSource::Channel(scope) = source else {
            let adapter_error =
                matches!(outcome, PromptOutcome::Error(AcpError::AgentError { .. }));
            if class == TurnErrorClass::SessionLost || !adapter_error {
                self.release_heartbeat();
            }
            return;
        };
        if !self.sessions.contains_key(scope) {
            return;
        }
        if class == TurnErrorClass::SessionLost {
            tracing::warn!(
                target: "pool::session",
                scope = %scope.telemetry_label(),
                failure = %failure_label(outcome),
                "adapter does not know the session; discarding it"
            );
            self.invalidate_scope(scope, DiscardCause::SessionNotFound);
            return;
        }
        let failures = self
            .consecutive_turn_failures
            .entry(scope.clone())
            .or_insert(0);
        *failures += 1;
        let failures = *failures;
        if failures < MAX_CONSECUTIVE_TURN_FAILURES {
            tracing::warn!(
                target: "pool::session",
                scope = %scope.telemetry_label(),
                failure = %failure_label(outcome),
                failures,
                "turn failed; session kept for the next turn"
            );
            return;
        }
        tracing::warn!(
            target: "pool::session",
            scope = %scope.telemetry_label(),
            failure = %failure_label(outcome),
            failures,
            "turn failed repeatedly; discarding the session"
        );
        self.invalidate_scope(scope, DiscardCause::RepeatedFailure);
    }

    /// A turn ended successfully: earlier failures of its scope are no longer
    /// consecutive. A turn that stopped on the token limit still answered, so
    /// it ends a run of failures too, but it continues its own run of
    /// `max_tokens` stops (see [`Self::note_max_tokens`]); any other stop ends
    /// that run.
    pub(super) fn note_turn_success(&mut self, source: &PromptSource, stop_reason: &StopReason) {
        if let PromptSource::Channel(scope) = source {
            self.consecutive_turn_failures.remove(scope);
            if *stop_reason != StopReason::MaxTokens {
                self.consecutive_max_tokens.remove(scope);
            }
        }
    }

    /// Count a turn of `scope` that stopped on the provider's token limit.
    /// The session is kept until the limit is hit
    /// [`MAX_CONSECUTIVE_MAX_TOKENS`] turns in a row.
    pub(crate) fn note_max_tokens(&mut self, scope: &SessionScope) -> MaxTokensOutcome {
        let count = self
            .consecutive_max_tokens
            .entry(scope.clone())
            .or_insert(0);
        *count += 1;
        if *count < MAX_CONSECUTIVE_MAX_TOKENS {
            MaxTokensOutcome::Continue
        } else {
            MaxTokensOutcome::Discard
        }
    }

    /// Settle the session after a turn that completed with `stop_reason`.
    ///
    /// The session is kept unless a bound is reached: the token limit hit
    /// [`MAX_CONSECUTIVE_MAX_TOKENS`] turns in a row discards it as
    /// [`DiscardCause::ContextOverflow`], and the operator's `max_turns`
    /// limit (`0` = off) as [`DiscardCause::TurnLimit`]. A `max_turn_requests`
    /// stop keeps it. While the scope's background work runs, the discard is
    /// deferred with its cause and fires after a later turn of the scope.
    ///
    /// The heartbeat session has no durable record: a limit stop or its turn
    /// limit forgets it, unless background work runs.
    pub(super) fn settle_completed_turn(
        &mut self,
        source: &PromptSource,
        stop_reason: &StopReason,
        max_turns: u32,
        background_running: bool,
    ) {
        let PromptSource::Channel(scope) = source else {
            let rotate = matches!(
                stop_reason,
                StopReason::MaxTokens | StopReason::MaxTurnRequests
            ) || max_turns > 0 && {
                self.heartbeat_turn_count += 1;
                self.heartbeat_turn_count >= max_turns
            };
            if rotate && !background_running {
                tracing::info!(
                    target: "pool::session",
                    "rotating heartbeat session after {stop_reason:?}"
                );
                self.release_heartbeat();
            }
            return;
        };
        let overflow = *stop_reason == StopReason::MaxTokens
            && self.note_max_tokens(scope) == MaxTokensOutcome::Discard;
        let turn_limit = max_turns > 0 && {
            let count = self.turn_counts.entry(scope.clone()).or_insert(0);
            *count += 1;
            let reached = *count >= max_turns;
            self.persist_turns(scope);
            reached
        };
        let cause = if overflow {
            Some(DiscardCause::ContextOverflow)
        } else if turn_limit {
            Some(DiscardCause::TurnLimit)
        } else {
            None
        };
        // A discard deferred by an earlier turn keeps its own cause.
        let Some(cause) = self
            .background_rotation_pending
            .get(scope)
            .copied()
            .or(cause)
        else {
            if matches!(
                stop_reason,
                StopReason::MaxTokens | StopReason::MaxTurnRequests
            ) {
                tracing::warn!(
                    target: "pool::session",
                    scope = %scope.telemetry_label(),
                    max_tokens_in_a_row = self.consecutive_max_tokens.get(scope).copied().unwrap_or(0),
                    "turn stopped on {stop_reason:?}; session kept for the next turn"
                );
            }
            return;
        };
        if background_running {
            tracing::info!(
                target: "pool::session",
                scope = %scope.telemetry_label(),
                ?cause,
                "session discard deferred until background work is collected"
            );
            self.background_rotation_pending
                .entry(scope.clone())
                .or_insert(cause);
            return;
        }
        tracing::info!(
            target: "pool::session",
            scope = %scope.telemetry_label(),
            ?cause,
            "discarding session after {stop_reason:?}"
        );
        self.invalidate_scope(scope, cause);
    }

    pub(crate) fn with_store(store: Option<Arc<SessionStore>>) -> Self {
        Self {
            store,
            ..Self::default()
        }
    }

    /// Tombstone the record this state owns for `scope`, if any, and retire
    /// its status generation. `cause` is recorded on the tombstone.
    pub(super) fn discard_durable(&mut self, scope: &SessionScope, cause: DiscardCause) {
        self.retire_status(scope);
        if let (Some(store), Some(lease)) = (&self.store, self.leases.remove(scope)) {
            tracing::warn!(
                target: "pool::session",
                scope = %scope.telemetry_label(),
                ?cause,
                "durable session discarded"
            );
            let _ = store.discard(scope, lease, cause);
        }
    }

    /// Mark every owned record departed and forget the leases: the worker's
    /// memory is gone, the provider sessions are not.
    pub(super) fn depart_durable_all(&mut self, departure: Departure) {
        self.retire_all_status();
        let leases = std::mem::take(&mut self.leases);
        if let Some(store) = &self.store {
            for (scope, lease) in leases {
                if let Err(err) = store.mark_departed(&scope, lease, departure) {
                    warn_departure_not_recorded(&scope, &err);
                }
            }
        }
    }

    /// Mark every owned record departed while keeping memory and leases
    /// (the pool is about to sleep).
    pub(crate) fn depart_all(&mut self, departure: Departure) {
        self.retire_all_status();
        if let Some(store) = &self.store {
            for (scope, lease) in &self.leases {
                if let Err(err) = store.mark_departed(scope, *lease, departure) {
                    warn_departure_not_recorded(scope, &err);
                }
            }
        }
    }

    /// Record a successful delivery in the owned record.
    pub(super) fn persist_delivery(
        &mut self,
        scope: &SessionScope,
        standing_context_sent: bool,
        event_ids: &[String],
        hydrated_thread_roots: &[String],
    ) {
        self.commit_owned(scope, |live| {
            live.standing_context_sent |= standing_context_sent;
            append_delivered(&mut live.delivered_event_ids, event_ids.iter().cloned());
            for root in hydrated_thread_roots {
                if !live.hydrated_thread_roots.contains(root) {
                    live.hydrated_thread_roots.push(root.clone());
                }
            }
            let excess = live
                .hydrated_thread_roots
                .len()
                .saturating_sub(super::MAX_HYDRATED_THREAD_ROOTS_PER_SCOPE);
            live.hydrated_thread_roots.drain(..excess);
        });
    }

    /// The configured initial message completed in the scope's session: no
    /// later turn of this session sends it again.
    pub(super) fn complete_initial_message(&mut self, scope: &SessionScope) {
        if let Some(delivery) = self.deliveries.get_mut(scope) {
            delivery.initial_message_pending = false;
        }
        self.commit_owned(scope, |live| live.initial_message_pending = false);
    }

    /// A live model pick for `scope`. When the session's model catalog
    /// offers a way to switch models, the session is kept and the pick is
    /// applied to it before its next prompt; the pick is written through to
    /// the record as the scope's desired model only when the catalog offers
    /// that model, so a pick the adapter does not know never outlives the
    /// session. A pick that replaces a pending one restores, if the adapter
    /// refuses it, the model the record held before the first of them. Otherwise the session is discarded as
    /// [`DiscardCause::ModelUnsupported`], and the scope's next session on
    /// this worker applies the pick. Returns whether the session was kept.
    pub(super) fn switch_model(
        &mut self,
        scope: &SessionScope,
        pick: DesiredModel,
        cached: Option<&AgentModelCapabilities>,
    ) -> bool {
        let switchable = self
            .session_model_catalog(scope, cached)
            .is_some_and(|catalog| catalog_switches_models(&catalog));
        if !switchable {
            tracing::info!(
                target: "pool::model",
                scope = %scope.telemetry_label(),
                "adapter cannot switch the model of a live session; the next turn starts a new one"
            );
            self.invalidate_scope(scope, DiscardCause::ModelUnsupported);
            self.pending_model_switches.insert(
                scope.clone(),
                PendingModelSwitch {
                    desired: pick,
                    revert: None,
                },
            );
            return false;
        }
        let written = self.record_offered_pick(scope, &pick, cached);
        if self.sessions.contains_key(scope) {
            // A pick that replaces one not yet applied keeps that pick's
            // revert: the record's model before either pick was written is
            // the one the session last confirmed.
            let revert = self
                .pending_model_switches
                .remove(scope)
                .and_then(|replaced| replaced.revert)
                .or(written);
            self.pending_model_switches.insert(
                scope.clone(),
                PendingModelSwitch {
                    desired: pick,
                    revert,
                },
            );
        }
        true
    }

    /// Write a live pick through to the scope's record when the session's
    /// catalog offers its model: any later resume of the session applies it.
    /// Returns the record's previous model when the pick was written.
    pub(super) fn record_offered_pick(
        &mut self,
        scope: &SessionScope,
        pick: &DesiredModel,
        cached: Option<&AgentModelCapabilities>,
    ) -> Option<RecordedModel> {
        let offered = self
            .session_model_catalog(scope, cached)
            .is_some_and(|catalog| resolve_model_switch_method(&catalog, &pick.model_id).is_some());
        if offered {
            self.record_model(scope, &pick.recorded())
        } else {
            None
        }
    }

    /// Set the model the scope's record holds. Returns the previous one when
    /// this state owns the record.
    pub(super) fn record_model(
        &mut self,
        scope: &SessionScope,
        model: &RecordedModel,
    ) -> Option<RecordedModel> {
        let mut previous = None;
        self.commit_owned(scope, |live| {
            previous = Some(RecordedModel {
                model: live.model.take(),
                overridden: live.model_overridden,
            });
            live.model = model.model.clone();
            live.model_overridden = model.overridden;
        });
        previous
    }

    /// Remember the catalog an acquired session came with, for a later live
    /// switch of the session. Returns its session id.
    pub(super) fn keep_model_catalog(
        &mut self,
        scope: &SessionScope,
        acquired: AcquiredSession,
    ) -> String {
        self.model_catalogs.insert(scope.clone(), acquired.catalog);
        acquired.session_id
    }

    /// The catalog the scope's session was acquired with, else the worker's
    /// cached one.
    pub(super) fn session_model_catalog(
        &self,
        scope: &SessionScope,
        cached: Option<&AgentModelCapabilities>,
    ) -> Option<serde_json::Value> {
        self.model_catalogs
            .get(scope)
            .cloned()
            .or_else(|| cached_model_catalog(cached))
    }

    /// Record the scope's turn counter after it was incremented.
    pub(crate) fn persist_turns(&mut self, scope: &SessionScope) {
        let turns = self.turn_counts.get(scope).copied().unwrap_or(0);
        self.commit_owned(scope, |live| live.turns = turns);
    }

    fn commit_owned(&mut self, scope: &SessionScope, change: impl FnOnce(&mut LiveSession)) {
        let (Some(store), Some(lease)) = (&self.store, self.leases.get(scope).copied()) else {
            return;
        };
        if let Err(StoreError::Conflict) = store.commit(scope, lease, change) {
            // Another owner took the record; this state no longer speaks for it.
            self.leases.remove(scope);
        }
    }

    pub(super) fn restore_delivery(&mut self, scope: &SessionScope, live: LiveSession) {
        self.deliveries.insert(
            scope.clone(),
            ChannelDeliveryState {
                standing_context_sent: live.standing_context_sent,
                initial_message_pending: live.initial_message_pending,
                delivered_event_ids: live.delivered_event_ids.into_iter().collect(),
                hydrated_thread_roots: VecDeque::from(live.hydrated_thread_roots),
            },
        );
        if live.turns > 0 {
            self.turn_counts.insert(scope.clone(), live.turns);
        }
    }
}

impl AgentPool {
    /// Attach the session store to the pool and to every worker in it.
    pub(crate) fn set_session_store(&mut self, store: Option<Arc<SessionStore>>) {
        for agent in self.agents.iter_mut().flatten() {
            agent.state.store = store.clone();
        }
        self.store = store;
    }

    /// Before the pool sleeps: stop every idle worker and mark the owned
    /// sessions of each one whose process was confirmed reaped departed, so
    /// the next turn resumes them. A process that may still run keeps its
    /// sessions live and leased: no later worker resumes them while it may
    /// hold them (see [`resume_decision`]).
    pub(crate) async fn shut_down_idle_workers(&mut self, departure: Departure) {
        for slot in self.agents.iter_mut() {
            let Some(mut agent) = slot.take() else {
                continue;
            };
            if agent.acp.shutdown().await {
                agent.state.depart_all(departure);
            } else {
                tracing::error!(
                    target: "pool::session",
                    agent = agent.index,
                    "worker process stop unconfirmed before sleep; its sessions stay pinned"
                );
            }
        }
    }

    /// Owner rotate: tombstone the scope's record whoever owns it, including
    /// a session that lives only on disk after a sleep or respawn. Leases in
    /// memory stay, so a late write of the previous owner is a conflict.
    #[cfg(all(test, unix))]
    pub(crate) fn discard_durable_scope(&mut self, scope: &SessionScope) {
        if let Some(store) = &self.store {
            let _ = store.discard_scope(scope, DiscardCause::UserRestart);
        }
    }

    /// Channel removal: tombstone every record of the channel.
    pub(crate) fn discard_durable_channel(&mut self, channel_id: Uuid) {
        if let Some(store) = &self.store {
            let _ = store.discard_channel(channel_id);
        }
    }
}

/// Provide a provider session for `scope` on a session miss: resume the
/// stored one when safe, otherwise create a new one. On success the session's
/// delivery state is restored for a resumed session; the caller records the
/// session id and, for a new session, a fresh delivery state.
pub(super) async fn acquire_session(
    agent: &mut OwnedAgent,
    ctx: &PromptContext,
    agent_core: Option<&str>,
    channel: NewSessionChannelContext<'_>,
    scope: &SessionScope,
) -> Result<(String, SessionStart), AcpError> {
    ensure_dispatch_current(agent)?;
    // A live pick whose session was discarded because the adapter could not
    // switch it: the scope's next session applies it.
    let queued = agent
        .state
        .pending_model_switches
        .remove(scope)
        .map(|pending| pending.desired);
    let Some(store) = agent.state.store.clone() else {
        let desired = queued.or_else(|| agent.desired());
        let acquired = create_or_resume_session_and_apply_model(
            agent, ctx, agent_core, channel, None, desired,
        )
        .await?;
        let sid = agent.state.keep_model_catalog(scope, acquired);
        return Ok((
            sid,
            SessionStart::New {
                reason: agent
                    .state
                    .control_dispatch
                    .as_ref()
                    .and_then(|dispatch| dispatch.intent.as_ref())
                    .map_or_else(
                        || {
                            if ctx.session_controls.recycled_reason(scope) {
                                SessionReason::WorkerRecycled
                            } else {
                                SessionReason::FirstInThread
                            }
                        },
                        |intent| SessionReason::UserRestart(intent.depth),
                    ),
            },
        ));
    };
    for _ in 0..MAX_ACQUIRE_ROUNDS {
        ensure_dispatch_current(agent)?;
        let outcome = store.load(scope);
        let me = ResumeContext {
            adapter: agent.agent_name.clone(),
            cwd: ctx.cwd.clone(),
            model: agent.desired_model.clone(),
            instance: store.instance(),
            worker_index: agent.index,
            lease: agent.state.leases.get(scope).copied(),
            resume_supported: agent.acp.resume_supported(),
            poisoned: store.is_poisoned(scope),
        };
        let mut decision =
            resume_decision(&outcome, &me, |instance| store.instance_alive(instance));
        if let Some(intent) = agent
            .state
            .control_dispatch
            .as_ref()
            .and_then(|dispatch| dispatch.intent.as_ref())
        {
            decision = ResumeDecision::New {
                reason: SessionReason::UserRestart(intent.depth),
            };
        }
        // The record belongs to a live holder: another worker of this
        // instance, a previous process of this slot, or another live
        // instance. This worker runs its own session without touching it,
        // so the holder's session stays resumable once it departs.
        if matches!(
            decision,
            ResumeDecision::New {
                reason: SessionReason::LiveElsewhere
            }
        ) {
            return new_unpersisted(
                agent,
                ctx,
                agent_core,
                channel,
                scope,
                queued.or_else(|| agent.desired()),
                SessionReason::LiveElsewhere,
            )
            .await;
        }
        if let ResumeDecision::New {
            reason: SessionReason::ResumeFailed(code),
        } = &decision
        {
            if code == "not_persisted" {
                return new_unpersisted(
                    agent,
                    ctx,
                    agent_core,
                    channel,
                    scope,
                    queued,
                    decision_reason(&decision),
                )
                .await;
            }
        }
        // A resumed session runs the scope's recorded pick, so a resume by
        // another worker does not revert it; otherwise this worker's model.
        // The record learns which one applied when the session is committed.
        let desired = match &decision {
            ResumeDecision::Resume { live, .. } => {
                queued.clone().or_else(|| agent.resume_model(live))
            }
            ResumeDecision::New { .. } => queued.clone().or_else(|| agent.desired()),
        };
        let claim = match &decision {
            ResumeDecision::Resume { live, .. } => LiveSession {
                instance: me.instance,
                worker_index: me.worker_index,
                departed: None,
                ..live.clone()
            },
            ResumeDecision::New { .. } => LiveSession {
                lease: Uuid::nil(),
                adapter: me.adapter.clone(),
                session_id: String::new(),
                cwd: me.cwd.clone(),
                model: me.model.clone(),
                model_overridden: false,
                instance: me.instance,
                worker_index: me.worker_index,
                departed: None,
                turns: 0,
                standing_context_sent: false,
                delivered_event_ids: Vec::new(),
                hydrated_thread_roots: Vec::new(),
                initial_message_pending: ctx.initial_message.is_some(),
            },
        };
        let lease = match store.claim(scope, &Expect::from_outcome(&outcome), claim) {
            Ok(lease) => lease,
            Err(StoreError::Conflict) => continue,
            Err(err) => {
                // Without a claim no resume may run; the scope is poisoned.
                let reason = match (&decision, &err) {
                    (ResumeDecision::Resume { .. }, StoreError::Busy) => {
                        SessionReason::ResumeFailed("store_busy".into())
                    }
                    (ResumeDecision::Resume { .. }, _) => {
                        SessionReason::ResumeFailed("not_persisted".into())
                    }
                    (ResumeDecision::New { reason }, _) => reason.clone(),
                };
                return new_unpersisted(agent, ctx, agent_core, channel, scope, desired, reason)
                    .await;
            }
        };
        // Owned from here: a crash before commit marks this claim departed.
        agent.state.leases.insert(scope.clone(), lease);

        let (acquired, start, restored) = match decision {
            ResumeDecision::Resume { live, reason } => {
                match create_or_resume_session_and_apply_model(
                    agent,
                    ctx,
                    agent_core,
                    channel,
                    Some(&live.session_id),
                    desired.clone(),
                )
                .await
                {
                    Ok(acquired) => (acquired, SessionStart::Resumed { reason }, Some(live)),
                    Err(AcpError::AgentExited) => return Err(AcpError::AgentExited),
                    Err(err) => {
                        // A restart during resume also forbids the fallback RPC.
                        if ensure_dispatch_current(agent).is_err() {
                            // Preserve the original error's health classification;
                            // the retired result fence suppresses application output.
                            return Err(err);
                        }
                        let code = resume_failure_code(&err);
                        tracing::warn!(
                            target: "pool::session",
                            "resume of session {} failed ({code}): {err}",
                            live.session_id
                        );
                        let acquired = create_or_resume_session_and_apply_model(
                            agent, ctx, agent_core, channel, None, desired,
                        )
                        .await?;
                        (
                            acquired,
                            SessionStart::New {
                                reason: SessionReason::ResumeFailed(code),
                            },
                            None,
                        )
                    }
                }
            }
            ResumeDecision::New { reason } => {
                let acquired = create_or_resume_session_and_apply_model(
                    agent, ctx, agent_core, channel, None, desired,
                )
                .await?;
                (acquired, SessionStart::New { reason }, None)
            }
        };

        ensure_dispatch_current(agent)?;
        let sid = acquired.session_id.clone();
        let committed = store.commit(scope, lease, |live| {
            live.session_id = sid.clone();
            live.model = acquired.model.model.clone();
            live.model_overridden = acquired.model.overridden;
            if restored.is_none() {
                live.turns = 0;
                live.standing_context_sent = false;
                live.delivered_event_ids.clear();
                live.hydrated_thread_roots.clear();
                live.initial_message_pending = ctx.initial_message.is_some();
            }
        });
        match committed {
            Ok(())
            | Err(
                StoreError::Busy
                | StoreError::Io(_)
                | StoreError::Unreadable
                | StoreError::InvalidControl
                | StoreError::StaleRequest
                | StoreError::AlreadyRecorded,
            ) => {
                if let Some(live) = restored {
                    agent.state.restore_delivery(scope, live);
                }
                agent.state.keep_model_catalog(scope, acquired);
                return Ok((sid, start));
            }
            Err(StoreError::Conflict) => {
                // The record was taken over during the call: the session just
                // obtained must not be used.
                agent.state.leases.remove(scope);
                tracing::info!(
                    target: "pool::session",
                    "dropping session {sid}: scope {} changed owner during acquisition",
                    scope.telemetry_label()
                );
            }
        }
    }
    let desired = agent.desired();
    new_unpersisted(
        agent,
        ctx,
        agent_core,
        channel,
        scope,
        desired,
        SessionReason::LiveElsewhere,
    )
    .await
}

/// The agent-facing marker for the first prompt of a new or resumed session:
/// `<session state="new|resumed" reason="..."/>`, plus
/// `first_mention="not_found"` when a cold start could not find the agent's
/// first mention in the thread.
pub(crate) fn format_session_marker(
    start: &SessionStart,
    first_mention: Option<&super::first_mention::FirstMention>,
) -> String {
    let (state, reason) = match start {
        SessionStart::New { reason } => ("new", reason),
        SessionStart::Resumed { reason } => ("resumed", reason),
    };
    let not_found = matches!(
        first_mention,
        Some(super::first_mention::FirstMention::NotFound)
    );
    format!(
        r#"<session state="{state}" reason="{}"{}/>"#,
        reason.as_wire(),
        if not_found {
            r#" first_mention="not_found""#
        } else {
            ""
        }
    )
}

/// Put the marker right before the conversation context section, or first
/// when the prompt has none.
pub(crate) fn insert_session_marker(sections: &mut Vec<String>, marker: String) {
    let at = sections
        .iter()
        .position(|section| {
            section.starts_with("<thread-context") || section.starts_with("<conversation-context")
        })
        .unwrap_or(0);
    sections.insert(at, marker);
}

fn decision_reason(decision: &ResumeDecision) -> SessionReason {
    match decision {
        ResumeDecision::Resume { reason, .. } | ResumeDecision::New { reason } => reason.clone(),
    }
}

/// A new session that this worker keeps only in memory.
#[allow(clippy::too_many_arguments)]
async fn new_unpersisted(
    agent: &mut OwnedAgent,
    ctx: &PromptContext,
    agent_core: Option<&str>,
    channel: NewSessionChannelContext<'_>,
    scope: &SessionScope,
    desired: Option<DesiredModel>,
    reason: SessionReason,
) -> Result<(String, SessionStart), AcpError> {
    ensure_dispatch_current(agent)?;
    let acquired =
        create_or_resume_session_and_apply_model(agent, ctx, agent_core, channel, None, desired)
            .await?;
    ensure_dispatch_current(agent)?;
    let sid = agent.state.keep_model_catalog(scope, acquired);
    Ok((sid, SessionStart::New { reason }))
}

#[cfg(all(test, unix))]
#[path = "session_continuity_tests.rs"]
mod tests;

fn ensure_dispatch_current(agent: &OwnedAgent) -> Result<(), AcpError> {
    if agent
        .state
        .control_dispatch
        .as_ref()
        .is_some_and(|dispatch| !dispatch.current())
    {
        Err(AcpError::DispatchRetired)
    } else {
        Ok(())
    }
}
