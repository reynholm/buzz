use super::super::{
    apply_completed_before_control_signal, run_prompt_task, AgentModelCapabilities,
    ChannelInfoResolver, ControlSignal, FlushBatch, PromptOutcome, PromptSource, RestClient,
};
use super::*;
use crate::acp::{AcpClient, StopReason};
use crate::session_store::SessionRecord;
use nostr::{EventBuilder, Keys, Kind, Tag};
use std::collections::HashMap;
use std::time::Duration;

/// Fake ACP adapter. Logs every method to `$LOG`; `RESUME_CAP=1` advertises
/// resume, `RESUME_ERROR=1` answers resume with -32002, `DELAY=<secs>` delays
/// every session/new and session/resume answer. `MODELS=config|available`
/// advertises models `model-a` and `model-b` in session/new (as a model
/// configOption or as availableModels), `RESUME_MODELS=1` in session/resume
/// too; `SWITCHES=<path>` logs the params of every model switch request,
/// `REJECT_SWITCH=1` refuses them, `REJECT_MODEL=<id>` only those to `<id>`.
/// `STOPS=<reason>,<reason>,...` names the
/// stop reason of each prompt in turn (the last one repeats).
/// `UNKNOWN_SESSION=<id>` answers a prompt of session `<id>` as the buzz agent
/// answers one of a session it does not know.
const ADAPTER: &str = r#"
import json, os, subprocess, sys, time
log = open(os.environ['LOG'], 'a', buffering=1)
delay = float(os.environ.get('DELAY', '0'))
def catalog():
    kind = os.environ.get('MODELS')
    if kind == 'config':
        return {'configOptions': [{'configId': 'model', 'category': 'model', 'currentValue': 'model-a', 'options': [{'value': 'model-a'}, {'value': 'model-b'}]}]}
    if kind == 'available':
        return {'models': {'currentModelId': 'model-a', 'availableModels': [{'modelId': 'model-a'}, {'modelId': 'model-b'}]}}
    return {}
created = 0
prompt_count = 0
for line in sys.stdin:
    req = json.loads(line)
    method = req.get('method')
    log.write(f"{method}\n")
    if method is None and req.get('id') == 'permission-one':
        assert req['result']['outcome']['outcome']=='cancelled'
        log.write('permission-denied\n')
    if 'id' not in req or method is None:
        continue
    reply = {'jsonrpc': '2.0', 'id': req['id']}
    if method == 'initialize':
        caps = {'sessionCapabilities': {'resume': {}}} if os.environ.get('RESUME_CAP') == '1' else {}
        reply['result'] = {'protocolVersion': 1, 'agentCapabilities': caps}
        if os.environ.get('KIMI_IDENTITY') == '1':
            reply['result']['agentInfo'] = {'name':'Kimi Code CLI','version':'synthetic-recovery'}
    elif method == 'session/new':
        if os.environ.get('CHECK_STATUS_STARTED_ROOT'):
            import pathlib
            records=[json.loads(p.read_text()) for p in pathlib.Path(os.environ['CHECK_STATUS_STARTED_ROOT']).rglob('*.json')]
            assert any(record.get('restart_status',{}).get('phase')=='started' for record in records)
        if os.environ.get('FAIL_NEW'):
            reply['error'] = {'code':-32000,'message':'deliberate startup failure'}
            print(json.dumps(reply), flush=True)
            continue
        time.sleep(delay)
        created += 1
        if os.environ.get('NEW_ADVERTISE') == '1':
            print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':f'new-{created}','update':{'sessionUpdate':'available_commands_update','availableCommands':[{'name':'compact','description':'Compact'}]}}}),flush=True)
        reply['result'] = {'sessionId': f'new-{created}', **catalog()}
    elif method == 'session/resume':
        if os.environ.get('COMPACT_STATUS'):
            print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':req['params']['sessionId'],'update':{'sessionUpdate':'available_commands_update','availableCommands':[{'name':'compact','description':'Compact'}]}}}),flush=True)
        time.sleep(delay)
        if os.environ.get('RESUME_PROTOCOL') == '1':
            print('x' * 10000001, flush=True)
            continue
        if os.environ.get('RESUME_ERROR') == '1':
            reply['error'] = {'code': -32002, 'message': 'Resource not found'}
        else:
            reply['result'] = catalog() if os.environ.get('RESUME_MODELS') == '1' else {}
    elif method == 'session/prompt':
        if os.environ.get('CLOSE_STDOUT'):
            os.close(1)
            time.sleep(12)
            break
        if req['params']['sessionId'] == os.environ.get('UNKNOWN_SESSION'):
            reply['error'] = {'code': -32602, 'message': 'session/prompt: unknown session'}
            print(json.dumps(reply), flush=True)
            continue
        time.sleep(float(os.environ.get('PROMPT_DELAY', '0')))
        if os.environ.get('CHECK_STARTED_ROOT'):
            import pathlib
            records=[json.loads(p.read_text()) for p in pathlib.Path(os.environ['CHECK_STARTED_ROOT']).rglob('*.json')]
            assert any(any(r['command_id']==os.environ['COMMAND_ID'] and r['state']=='started' for r in record.get('control_receipts',[])) for record in records)
        if os.environ.get('COMPACT_STATUS') not in (None,'missing') and (os.environ.get('COMPACT_ONLY_SLASH') != '1' or req['params']['prompt'] == [{'type':'text','text':'/compact'}]):
            print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':req['params']['sessionId'],'update':{'sessionUpdate':'compaction_update','compactionId':'compact-one','status':os.environ['COMPACT_STATUS']}}}),flush=True)
        if os.environ.get('HANG_PROMPT') == '1':
            continue
        if os.environ.get('DIE_PROMPT'):
            while not os.path.exists(os.environ['DIE_PROMPT']):
                time.sleep(.01)
            sys.exit(0)
        if os.environ.get('BAD_PROMPT') == '1':
            reply['result'] = {}
            print(json.dumps(reply), flush=True)
            continue
        prompt_count += 1
        session = req['params']['sessionId']
        if os.environ.get('BACKGROUND_MARKER') and prompt_count == 1:
            program = 'import os,sys,time\nwhile not os.path.exists(sys.argv[1]): time.sleep(.01)'
            subprocess.Popen([sys.executable,'-c',program,os.environ['BACKGROUND_MARKER']], stdout=subprocess.DEVNULL)
            for status in ['in_progress','completed']:
                print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':session,'update':{'sessionUpdate':'tool_call_update','toolCallId':'background-one','kind':'execute','status':status}}}),flush=True)
        if os.environ.get('EFFECT_MARKER'):
            with open(os.environ['EFFECT_MARKER'],'a') as out: out.write('performed\n')
            for status in ['in_progress','failed']:
                print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':session,'update':{'sessionUpdate':'tool_call_update','toolCallId':'effect-one','kind':'execute','status':status}}}),flush=True)
        if os.environ.get('STATUS_WRONG_SESSION'):
            session = 'another-session'
        if os.environ.get('STATUS_USAGE'):
            used, size = json.loads(os.environ['STATUS_USAGE'])
            print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':session,'update':{'sessionUpdate':'usage_update','used':used,'size':size}}}), flush=True)
        if os.environ.get('STATUS_TEXT'):
            print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':session,'update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':os.environ['STATUS_TEXT']}}}}), flush=True)
        if os.environ.get('STATUS_THOUGHT'):
            print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':session,'update':{'sessionUpdate':'agent_thought_chunk','content':{'type':'text','text':'private reasoning'}}}}), flush=True)
        if os.environ.get('STATUS_TOOL'):
            print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':session,'update':{'sessionUpdate':'tool_call','toolCallId':'one','title':'forbidden tool','kind':'execute'}}}), flush=True)
        if os.environ.get('STATUS_PERMISSION'):
            print(json.dumps({'jsonrpc':'2.0','id':'permission-one','method':'session/request_permission','params':{'sessionId':session,'options':[{'kind':'allow_once','optionId':'allow'}]}}), flush=True)
        if os.environ.get('PROMPTS'):
            with open(os.environ['PROMPTS'], 'a') as out:
                out.write(json.dumps(req['params']) + '\n')
        if str(prompt_count) == os.environ.get('FAIL_PROMPT'):
            reply['error'] = {'code': int(os.environ.get('FAIL_PROMPT_CODE','-32000')), 'message': 'deliberate prompt failure'}
            if os.environ.get('KIMI_ERROR'): reply['error'] = json.loads(os.environ['KIMI_ERROR'])
        else:
            stops = os.environ.get('STOPS', '').split(',')
            stop = stops[min(prompt_count, len(stops)) - 1] if os.environ.get('STOPS') else os.environ.get('STATUS_STOP','end_turn')
            reply['result'] = {'stopReason': stop}
    else:
        if method in ('session/set_config_option', 'session/set_model') and os.environ.get('SWITCHES'):
            with open(os.environ['SWITCHES'], 'a') as out:
                out.write(json.dumps({'method': method, **req['params']}) + '\n')
        picked = req['params'].get('value', req['params'].get('modelId'))
        if method in ('session/set_config_option', 'session/set_model') and (os.environ.get('REJECT_SWITCH') == '1' or picked == os.environ.get('REJECT_MODEL')):
            reply['error'] = {'code': -32602, 'message': 'model not accepted'}
        else:
            reply['result'] = {}
    print(json.dumps(reply), flush=True)
"#;

struct Fixture {
    dir: tempfile::TempDir,
    store: Arc<SessionStore>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionStore::open(
                dir.path().join("store"),
                "wss://relay.example",
                &Keys::generate().public_key().to_hex(),
            )
            .unwrap(),
        );
        Self { dir, store }
    }

    fn log(&self) -> std::path::PathBuf {
        self.dir.path().join("methods.log")
    }

    fn methods(&self) -> Vec<String> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    async fn agent(&self, env: &[(&str, &str)]) -> OwnedAgent {
        let mut vars = vec![("LOG".to_owned(), self.log().display().to_string())];
        vars.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let mut acp = AcpClient::spawn("python3", &["-c".into(), ADAPTER.into()], &vars, false)
            .await
            .unwrap();
        acp.initialize().await.unwrap();
        OwnedAgent {
            index: 0,
            acp,
            state: SessionState::with_store(Some(self.store.clone())),
            model_capabilities: None,
            desired_model: None,
            startup_effort: None,
            agent_name: "fake-acp".into(),
            goose_system_prompt_supported: None,
            protocol_version: 1,
            background_context: None,
        }
    }

    /// A resumable record for `scope`, as left by a worker that went to sleep.
    fn departed_record(&self, scope: &SessionScope, ctx: &PromptContext, delivered: &[&str]) {
        let lease = self
            .store
            .claim(
                scope,
                &Expect::Missing,
                live_session(&self.store, ctx, "old-1"),
            )
            .unwrap();
        self.store
            .commit(scope, lease, |live| {
                live.departed = Some(Departure::IdleSleep);
                live.turns = 1;
                live.delivered_event_ids = delivered.iter().map(|id| id.to_string()).collect();
            })
            .unwrap();
    }

    fn record(&self, scope: &SessionScope) -> SessionRecord {
        match self.store.load(scope) {
            LoadOutcome::Found(record) => *record,
            other => panic!("expected record, got {other:?}"),
        }
    }
}

fn scope() -> SessionScope {
    SessionScope::Thread {
        channel_id: Uuid::from_u128(42),
        root_event_id: "ab".repeat(32),
    }
}

fn ctx() -> PromptContext {
    let mut ctx = super::super::tests::make_prompt_context_no_owner();
    ctx.cwd = "/tmp".into();
    ctx
}

fn live_session(store: &SessionStore, ctx: &PromptContext, sid: &str) -> LiveSession {
    LiveSession {
        lease: Uuid::nil(),
        adapter: "fake-acp".into(),
        session_id: sid.into(),
        cwd: ctx.cwd.clone(),
        model: None,
        instance: store.instance(),
        worker_index: 0,
        departed: None,
        turns: 0,
        standing_context_sent: false,
        delivered_event_ids: Vec::new(),
        hydrated_thread_roots: Vec::new(),
        model_overridden: false,
        initial_message_pending: false,
    }
}

fn channel_context(scope: &SessionScope) -> NewSessionChannelContext<'_> {
    NewSessionChannelContext {
        huddle_instructions: None,
        canvas: None,
        name: None,
        scope: Some(scope),
        channel_type: None,
    }
}

// ---- decision table ----

fn me(store_instance: Uuid) -> ResumeContext {
    ResumeContext {
        adapter: "fake-acp".into(),
        cwd: "/tmp".into(),
        model: None,
        instance: store_instance,
        worker_index: 0,
        lease: None,
        resume_supported: true,
        poisoned: false,
    }
}

fn stored(live: impl FnOnce(&mut LiveSession)) -> LoadOutcome {
    let mut session = LiveSession {
        lease: Uuid::new_v4(),
        adapter: "fake-acp".into(),
        session_id: "s-1".into(),
        cwd: "/tmp".into(),
        model: None,
        instance: Uuid::from_u128(1),
        worker_index: 0,
        departed: None,
        turns: 0,
        standing_context_sent: false,
        delivered_event_ids: Vec::new(),
        hydrated_thread_roots: Vec::new(),
        model_overridden: false,
        initial_message_pending: false,
    };
    live(&mut session);
    LoadOutcome::Found(Box::new(SessionRecord {
        version: 2,
        namespace: String::new(),
        revision: None,
        pending_restart: None,
        control_receipts: Vec::new(),
        restart_status: None,
        live: Some(session),
        reason: None,
        discarded_by: None,
    }))
}

fn decide(record: LoadOutcome, me: ResumeContext, alive: bool) -> ResumeDecision {
    resume_decision(&record, &me, |_| alive)
}

fn new_reason(decision: ResumeDecision) -> SessionReason {
    match decision {
        ResumeDecision::New { reason } => reason,
        other => panic!("expected a new session, got {other:?}"),
    }
}

fn resume_reason(decision: ResumeDecision) -> SessionReason {
    match decision {
        ResumeDecision::Resume { reason, .. } => reason,
        other => panic!("expected a resume, got {other:?}"),
    }
}

const ME: Uuid = Uuid::from_u128(1);

#[test]
fn decision_poisoned_is_not_persisted() {
    let mut ctx = me(ME);
    ctx.poisoned = true;
    assert_eq!(
        new_reason(decide(stored(|_| {}), ctx, false)),
        SessionReason::ResumeFailed("not_persisted".into())
    );
}

#[test]
fn decision_missing_is_first_in_thread() {
    assert_eq!(
        new_reason(decide(LoadOutcome::Missing, me(ME), false)),
        SessionReason::FirstInThread
    );
}

#[test]
fn decision_unreadable_is_resume_failed() {
    assert_eq!(
        new_reason(decide(LoadOutcome::Unreadable, me(ME), false)),
        SessionReason::ResumeFailed("store_unreadable".into())
    );
}

#[test]
fn decision_tombstone_is_discarded() {
    let tombstone = LoadOutcome::Found(Box::new(SessionRecord {
        version: 2,
        namespace: String::new(),
        revision: None,
        pending_restart: None,
        control_receipts: Vec::new(),
        restart_status: None,
        live: None,
        reason: Some(SessionReason::Discarded),
        discarded_by: Some(DiscardCause::UserRestart),
    }));
    assert_eq!(
        new_reason(decide(tombstone, me(ME), false)),
        SessionReason::Discarded
    );
}

#[test]
fn decision_unfinished_claim_is_first_in_thread() {
    assert_eq!(
        new_reason(decide(stored(|l| l.session_id.clear()), me(ME), false)),
        SessionReason::FirstInThread
    );
}

#[test]
fn decision_model_change_resumes_the_session() {
    // The record's model is the desired model of the scope: a different one
    // is applied to the resumed session instead of replacing the session.
    for (stored_model, my_model) in [
        (Some("model-a"), Some("model-b")),
        (None, Some("model-b")),
        (Some("model-a"), None),
    ] {
        let lease = Uuid::from_u128(7);
        let mut ctx = me(ME);
        ctx.model = my_model.map(str::to_owned);
        ctx.lease = Some(lease);
        assert_eq!(
            resume_reason(decide(
                stored(|l| {
                    l.lease = lease;
                    l.model = stored_model.map(str::to_owned);
                }),
                ctx,
                false
            )),
            SessionReason::WorkerCrash,
            "stored {stored_model:?}, mine {my_model:?}"
        );
    }
}

#[test]
fn decision_adapter_or_cwd_change_is_config_changed() {
    let changes: [fn(&mut LiveSession); 3] = [
        |l| l.adapter = "other-acp".into(),
        |l| l.cwd = "/other".into(),
        |l| {
            l.cwd = "/other".into();
            l.model = Some("model-b".into());
        },
    ];
    for change in changes {
        assert_eq!(
            new_reason(decide(stored(change), me(ME), false)),
            SessionReason::ConfigChanged
        );
    }
}

#[test]
fn decision_without_capability_is_unsupported() {
    let mut ctx = me(ME);
    ctx.resume_supported = false;
    assert_eq!(
        new_reason(decide(
            stored(|l| l.departed = Some(Departure::IdleSleep)),
            ctx,
            false
        )),
        SessionReason::ResumeUnsupported
    );
}

#[test]
fn decision_other_live_instance_is_live_elsewhere() {
    assert_eq!(
        new_reason(decide(
            stored(|l| l.instance = Uuid::from_u128(2)),
            me(ME),
            true
        )),
        SessionReason::LiveElsewhere
    );
}

#[test]
fn decision_dead_instance_resumes_as_harness_restart() {
    assert_eq!(
        resume_reason(decide(
            stored(|l| l.instance = Uuid::from_u128(2)),
            me(ME),
            false
        )),
        SessionReason::HarnessRestart
    );
}

#[test]
fn decision_live_on_other_worker_is_live_elsewhere() {
    assert_eq!(
        new_reason(decide(stored(|l| l.worker_index = 3), me(ME), false)),
        SessionReason::LiveElsewhere
    );
}

#[test]
fn decision_departed_resumes_with_departure_reason() {
    assert_eq!(
        resume_reason(decide(
            stored(|l| {
                l.worker_index = 3;
                l.departed = Some(Departure::IdleSleep);
            }),
            me(ME),
            false
        )),
        SessionReason::IdleSleep
    );
}

#[test]
fn decision_same_slot_resumes_only_with_the_workers_own_lease() {
    let lease = Uuid::from_u128(7);
    let mut ctx = me(ME);
    ctx.lease = Some(lease);
    assert_eq!(
        resume_reason(decide(stored(|l| l.lease = lease), ctx, false)),
        SessionReason::WorkerCrash
    );
}

#[test]
fn decision_same_slot_record_of_a_previous_process_is_live_elsewhere() {
    // A replacement process of the slot does not hold the lease: the
    // previous process's stop was never confirmed.
    assert_eq!(
        new_reason(decide(stored(|_| {}), me(ME), false)),
        SessionReason::LiveElsewhere
    );
}

// ---- SessionState with a real store ----

fn owned_state(fixture: &Fixture, scope: &SessionScope, sid: &str) -> (SessionState, Uuid) {
    let ctx = ctx();
    let lease = fixture
        .store
        .claim(
            scope,
            &Expect::Missing,
            live_session(&fixture.store, &ctx, sid),
        )
        .unwrap();
    let mut state = SessionState::with_store(Some(fixture.store.clone()));
    state.sessions.insert(scope.clone(), sid.into());
    state.leases.insert(scope.clone(), lease);
    (state, lease)
}

#[test]
fn delivery_success_persists_ids() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    state.mark_scope_delivery_success(
        scope.clone(),
        true,
        ["e1".to_owned(), "e2".to_owned()],
        ["root".to_owned()],
    );
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.delivered_event_ids, ["e1", "e2"]);
    assert!(live.standing_context_sent);
    assert_eq!(live.hydrated_thread_roots, ["root"]);
}

#[test]
fn invalidate_scope_writes_tombstone() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    assert!(state.invalidate_scope(&scope, DiscardCause::UserRestart));
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.reason, Some(SessionReason::Discarded));
    assert_eq!(record.discarded_by, Some(DiscardCause::UserRestart));
}

#[test]
fn channel_removal_invalidation_records_channel_removed() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    assert_eq!(state.invalidate_channel(&scope.channel_id()), 1);
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.reason, Some(SessionReason::Discarded));
    assert_eq!(record.discarded_by, Some(DiscardCause::ChannelRemoved));
}

#[test]
fn rotate_after_natural_completion_records_user_restart() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    apply_completed_before_control_signal(
        &mut state,
        None,
        &PromptSource::Channel(scope.clone()),
        &ControlSignal::Rotate,
    );
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::UserRestart));
}

/// A cached catalog offering `model-a` and `model-b`, either as a model
/// configOption or as availableModels.
fn model_catalog(kind: &str) -> AgentModelCapabilities {
    let (config_options_raw, available_models_raw) = match kind {
        "config" => (
            vec![serde_json::json!({
                "configId": "model",
                "category": "model",
                "currentValue": "model-a",
                "options": [{"value": "model-a"}, {"value": "model-b"}],
            })],
            None,
        ),
        "available" => (
            Vec::new(),
            Some(serde_json::json!({
                "currentModelId": "model-a",
                "availableModels": [{"modelId": "model-a"}, {"modelId": "model-b"}],
            })),
        ),
        _ => (Vec::new(), None),
    };
    AgentModelCapabilities {
        config_options_raw,
        available_models_raw,
        thought_level_config_id: None,
    }
}

fn switch_to(model: &str) -> ControlSignal {
    ControlSignal::SwitchModel {
        model_id: model.into(),
        request_id: Some("pick-1".into()),
    }
}

#[test]
fn switch_model_after_natural_completion_keeps_the_session() {
    for kind in ["config", "available"] {
        let fixture = Fixture::new();
        let scope = scope();
        let (mut state, lease) = owned_state(&fixture, &scope, "s-1");
        apply_completed_before_control_signal(
            &mut state,
            Some(&model_catalog(kind)),
            &PromptSource::Channel(scope.clone()),
            &switch_to("model-b"),
        );
        assert_eq!(
            state.sessions.get(&scope).map(String::as_str),
            Some("s-1"),
            "{kind}"
        );
        let live = fixture.record(&scope).live.expect("the session is kept");
        assert_eq!(live.session_id, "s-1");
        assert_eq!(live.lease, lease);
        assert_eq!(live.model.as_deref(), Some("model-b"), "{kind}");
        assert!(live.model_overridden, "{kind}");
        let pending = &state.pending_model_switches[&scope];
        assert_eq!(pending.desired.model_id, "model-b");
        assert_eq!(pending.desired.request_id.as_deref(), Some("pick-1"));
        assert!(pending.desired.ack, "a busy pick reports its outcome");
        assert_eq!(
            pending.revert,
            Some(RecordedModel {
                model: None,
                overridden: false
            }),
            "{kind}: the record's previous model"
        );
    }
}

#[test]
fn switch_model_without_a_model_catalog_discards_as_model_unsupported() {
    for caps in [None, Some(model_catalog("none"))] {
        let fixture = Fixture::new();
        let scope = scope();
        let (mut state, _) = owned_state(&fixture, &scope, "s-1");
        apply_completed_before_control_signal(
            &mut state,
            caps.as_ref(),
            &PromptSource::Channel(scope.clone()),
            &switch_to("model-b"),
        );
        assert!(!state.sessions.contains_key(&scope));
        assert_eq!(
            state.pending_model_switches[&scope].desired.model_id, "model-b",
            "the scope's next session applies the pick"
        );
        let record = fixture.record(&scope);
        assert_eq!(record.live, None);
        assert_eq!(record.discarded_by, Some(DiscardCause::ModelUnsupported));
    }
}

#[test]
fn stale_owner_invalidation_keeps_newer_record() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut stale, _) = owned_state(&fixture, &scope, "s-a");
    let expect = Expect::from_outcome(&fixture.store.load(&scope));
    let newer = fixture
        .store
        .claim(&scope, &expect, live_session(&fixture.store, &ctx(), "s-b"))
        .unwrap();
    stale.invalidate_scope(&scope, DiscardCause::UserRestart);
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.session_id, "s-b");
    assert_eq!(live.lease, newer);
}

#[tokio::test]
async fn release_all_keeps_the_record_live_until_the_stop_settles() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, lease) = owned_state(&fixture, &scope, "s-1");
    state.release_all();
    assert!(state.sessions.is_empty());
    assert_eq!(state.leases.get(&scope), Some(&lease));
    assert_eq!(fixture.record(&scope).live.unwrap().departed, None);
    let bound = crate::pool::HOLD_DEPARTING_HOLDER_TIMEOUT;
    let now = tokio::time::Instant::now();
    assert!(
        fixture
            .store
            .departure_pending(&scope, now, bound)
            .is_some(),
        "the store knows the record is departing"
    );
    state.depart_durable_all(Departure::WorkerCrash);
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.departed, Some(Departure::WorkerCrash));
    assert_eq!(fixture.store.departure_pending(&scope, now, bound), None);
}

#[test]
fn depart_all_marks_idle_sleep_and_keeps_memory() {
    let fixture = Fixture::new();
    let scope = scope();
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    state.depart_all(Departure::IdleSleep);
    assert!(state.sessions.contains_key(&scope));
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        Some(Departure::IdleSleep)
    );
}

// ---- acquire_session against a fake adapter ----

#[tokio::test]
async fn resume_advertised_uses_session_resume_not_new() {
    let fixture = Fixture::new();
    let scope = scope();
    let ctx = ctx();
    fixture.departed_record(&scope, &ctx, &["e-old"]);
    let mut agent = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let (sid, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    agent.acp.shutdown().await;
    assert_eq!(sid, "old-1");
    assert_eq!(
        start,
        SessionStart::Resumed {
            reason: SessionReason::IdleSleep
        }
    );
    let methods = fixture.methods();
    assert!(methods.contains(&"session/resume".to_owned()));
    assert!(!methods.contains(&"session/new".to_owned()));
    assert!(agent.state.deliveries[&scope]
        .delivered_event_ids
        .contains("e-old"));
    assert_eq!(agent.state.turn_counts[&scope], 1);
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.departed, None);
    assert_eq!(Some(&live.lease), agent.state.leases.get(&scope));
}

#[tokio::test]
async fn resume_error_falls_back_to_new_session() {
    let fixture = Fixture::new();
    let scope = scope();
    let ctx = ctx();
    fixture.departed_record(&scope, &ctx, &["e-old"]);
    let mut agent = fixture
        .agent(&[("RESUME_CAP", "1"), ("RESUME_ERROR", "1")])
        .await;
    let (sid, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    agent.acp.shutdown().await;
    assert_eq!(sid, "new-1");
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::ResumeFailed("not_found".into())
        }
    );
    let methods = fixture.methods();
    let resume_at = methods.iter().position(|m| m == "session/resume").unwrap();
    let new_at = methods.iter().position(|m| m == "session/new").unwrap();
    assert!(resume_at < new_at);
    let live = fixture.record(&scope).live.unwrap();
    assert_eq!(live.session_id, "new-1");
    assert!(live.delivered_event_ids.is_empty());
}

#[tokio::test]
async fn resume_not_advertised_creates_new_without_attempt() {
    let fixture = Fixture::new();
    let scope = scope();
    let ctx = ctx();
    fixture.departed_record(&scope, &ctx, &[]);
    let mut agent = fixture.agent(&[]).await;
    let (_, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    agent.acp.shutdown().await;
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::ResumeUnsupported
        }
    );
    assert!(!fixture.methods().contains(&"session/resume".to_owned()));
}

#[tokio::test]
async fn failed_claim_never_calls_resume() {
    use fs2::FileExt;
    let fixture = Fixture::new();
    let scope = scope();
    let ctx = ctx();
    fixture.departed_record(&scope, &ctx, &[]);
    let channel_dir = fixture.store.channel_dir(scope.channel_id());
    let record = std::fs::read_dir(&channel_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let mut lock_path = record.into_os_string();
    lock_path.push(".lock");
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    holder.lock_exclusive().unwrap();
    let mut agent = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let (_, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    agent.acp.shutdown().await;
    FileExt::unlock(&holder).unwrap();
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::ResumeFailed("store_busy".into())
        }
    );
    let methods = fixture.methods();
    assert!(!methods.contains(&"session/resume".to_owned()));
    assert!(methods.contains(&"session/new".to_owned()));
    assert!(!agent.state.leases.contains_key(&scope));
}

/// Tombstone `scope` from another thread while each of the first `times`
/// calls of `method` is in flight (the fake adapter logs a call when it
/// receives it and answers after its delay).
fn rotate_during_calls(
    fixture: &Fixture,
    scope: &SessionScope,
    method: &'static str,
    times: usize,
) -> std::thread::JoinHandle<()> {
    let (store, scope, log) = (fixture.store.clone(), scope.clone(), fixture.log());
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut rotated = 0;
        while rotated < times && std::time::Instant::now() < deadline {
            let calls = std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter(|line| *line == method)
                .count();
            if calls > rotated {
                store
                    .discard_scope(&scope, DiscardCause::UserRestart)
                    .unwrap();
                rotated += 1;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })
}

#[tokio::test]
async fn resume_result_after_rotate_is_dropped() {
    let fixture = Fixture::new();
    let scope = scope();
    let ctx = ctx();
    fixture.departed_record(&scope, &ctx, &[]);
    let mut agent = fixture
        .agent(&[("RESUME_CAP", "1"), ("DELAY", "0.6")])
        .await;
    let rotate = rotate_during_calls(&fixture, &scope, "session/resume", 1);
    let (sid, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    rotate.join().unwrap();
    agent.acp.shutdown().await;
    assert_eq!(sid, "new-1");
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::Discarded
        }
    );
    assert_eq!(fixture.record(&scope).live.unwrap().session_id, "new-1");
}

#[tokio::test]
async fn new_result_after_rotate_is_dropped() {
    let fixture = Fixture::new();
    let scope = scope();
    let ctx = ctx();
    let mut agent = fixture.agent(&[("DELAY", "0.6")]).await;
    let rotate = rotate_during_calls(&fixture, &scope, "session/new", 1);
    let (sid, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    rotate.join().unwrap();
    agent.acp.shutdown().await;
    assert_eq!(sid, "new-2", "the session from the lost round is not used");
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::Discarded
        }
    );
    assert_eq!(fixture.record(&scope).live.unwrap().session_id, "new-2");
}

#[tokio::test]
async fn ownership_lost_three_times_runs_unpersisted() {
    let fixture = Fixture::new();
    let scope = scope();
    let ctx = ctx();
    let mut agent = fixture.agent(&[("DELAY", "0.3")]).await;
    let rotate = rotate_during_calls(&fixture, &scope, "session/new", MAX_ACQUIRE_ROUNDS);
    let (sid, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    rotate.join().unwrap();
    agent.acp.shutdown().await;
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::LiveElsewhere
        }
    );
    assert_eq!(sid, "new-4");
    assert!(!agent.state.leases.contains_key(&scope));
}

// ---- run_prompt_task: the production seams ----

/// The model switch requests the adapter received, in order.
fn switches(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn mention(keys: &Keys, channel_id: Uuid, root: Option<&str>, text: &str) -> nostr::Event {
    let mut tags = vec![Tag::parse(["h", channel_id.to_string().as_str()]).unwrap()];
    if let Some(root) = root {
        tags.push(Tag::parse(["e", root, "", "reply"]).unwrap());
    }
    EventBuilder::new(Kind::Custom(9), text)
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap()
}

fn batch(scope: &SessionScope, event: nostr::Event) -> FlushBatch {
    FlushBatch {
        work: None,
        continuation: None,
        channel_id: scope.channel_id(),
        scope: scope.clone(),
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event,
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    }
}

async fn run_turn(agent: OwnedAgent, ctx: &Arc<PromptContext>, batch: FlushBatch) -> OwnedAgent {
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch),
        None,
        ctx.clone(),
        result_tx,
        None,
        "turn".into(),
        crate::queue::PromptRouting::default(),
    )
    .await;
    let result = result_rx.recv().await.expect("prompt result");
    assert!(
        matches!(result.outcome, PromptOutcome::Ok(StopReason::EndTurn)),
        "turn did not end normally"
    );
    result.agent
}

#[tokio::test]
async fn max_turns_survives_resume() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let channel_id = Uuid::from_u128(42);
    let root = mention(&human, channel_id, None, "first");
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };
    let mut ctx = ctx();
    ctx.context_message_limit = 0;
    ctx.max_turns_per_session = 2;
    let ctx = Arc::new(ctx);

    let agent = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let mut agent = run_turn(agent, &ctx, batch(&scope, root.clone())).await;
    assert_eq!(fixture.record(&scope).live.unwrap().turns, 1);
    // The pool sleeps: sessions are marked departed and the process goes away.
    agent.state.depart_all(Departure::IdleSleep);
    agent.acp.shutdown().await;

    let woken = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let follow_up = mention(&human, channel_id, Some(&root.id.to_hex()), "second");
    let mut agent = run_turn(woken, &ctx, batch(&scope, follow_up)).await;
    agent.acp.shutdown().await;
    assert!(fixture.methods().contains(&"session/resume".to_owned()));
    assert!(
        !agent.state.sessions.contains_key(&scope),
        "the second successful turn reaches max_turns and rotates"
    );
    let record = fixture.record(&scope);
    assert_eq!(record.live, None);
    assert_eq!(record.discarded_by, Some(DiscardCause::TurnLimit));
}

#[tokio::test]
async fn idle_worker_transport_death_keeps_session_resumable() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let channel_id = Uuid::from_u128(44);
    let root = mention(&human, channel_id, None, "first");
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };
    let mut ctx = ctx();
    ctx.context_message_limit = 0;
    let ctx = Arc::new(ctx);
    let agent = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let mut agent = run_turn(agent, &ctx, batch(&scope, root.clone())).await;
    let sid = agent.state.sessions[&scope].clone();
    agent.acp.shutdown().await;
    let follow = mention(&human, channel_id, Some(&root.id.to_hex()), "after death");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch(&scope, follow.clone())),
        None,
        ctx.clone(),
        tx,
        None,
        "dead-worker".into(),
        crate::queue::PromptRouting::default(),
    )
    .await;
    let result = rx.recv().await.unwrap();
    assert!(matches!(
        result.outcome,
        PromptOutcome::Error(AcpError::Io(_)) | PromptOutcome::AgentExited
    ));
    let live = fixture
        .record(&scope)
        .live
        .expect("transport death must not tombstone the provider session");
    assert_eq!(live.session_id, sid);
    // The result handler respawns the worker; its sessions depart once the
    // old process has stopped.
    assert!(result
        .agent
        .shut_down_and_depart(Departure::WorkerCrash)
        .await
        .is_none());
    assert_eq!(
        fixture.record(&scope).live.unwrap().departed,
        Some(Departure::WorkerCrash)
    );
    let replacement = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let mut replacement = run_turn(replacement, &ctx, batch(&scope, follow)).await;
    assert_eq!(replacement.state.sessions[&scope], sid);
    assert!(fixture.methods().contains(&"session/resume".to_owned()));
    replacement.acp.shutdown().await;
}

#[tokio::test]
async fn resumed_session_gets_only_delta() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let channel_id = Uuid::from_u128(42);
    let root = mention(&human, channel_id, None, "original question");
    let root_id = root.id.to_hex();
    let old_reply = mention(
        &human,
        channel_id,
        Some(&root_id),
        "OLD-CONTEXT-ALREADY-SEEN",
    );
    let new_reply = mention(
        &human,
        channel_id,
        Some(&root_id),
        "NEW-CONTEXT-AFTER-SLEEP",
    );
    let trigger = mention(&human, channel_id, Some(&root_id), "follow-up mention");
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root_id.clone(),
    };

    let (ctx, server) = relay_context(
        channel_id,
        vec![
            root.clone(),
            old_reply.clone(),
            new_reply.clone(),
            trigger.clone(),
        ],
    )
    .await;
    let ctx = Arc::new(ctx);
    fixture.departed_record(&scope, &ctx, &[&root_id, &old_reply.id.to_hex()]);

    let prompts = fixture.dir.path().join("prompts.ndjson");
    let agent = fixture
        .agent(&[("RESUME_CAP", "1"), ("PROMPTS", prompts.to_str().unwrap())])
        .await;
    let mut agent = run_turn(agent, &ctx, batch(&scope, trigger)).await;
    agent.acp.shutdown().await;
    server.abort();

    assert!(fixture.methods().contains(&"session/resume".to_owned()));
    let prompt = std::fs::read_to_string(&prompts).unwrap();
    assert!(prompt.contains("NEW-CONTEXT-AFTER-SLEEP"));
    assert!(!prompt.contains("OLD-CONTEXT-ALREADY-SEEN"));
}

// ---- pool control paths (sleep, !rotate, channel removal) ----

async fn idle_worker(
    fixture: &Fixture,
    index: usize,
    scope: &SessionScope,
    sid: &str,
) -> OwnedAgent {
    let acp = AcpClient::spawn("cat", &[], &[], false).await.unwrap();
    let (mut state, _) = owned_state(fixture, scope, sid);
    state.store = Some(fixture.store.clone());
    OwnedAgent {
        index,
        acp,
        state,
        model_capabilities: None,
        desired_model: None,
        startup_effort: None,
        agent_name: "fake-acp".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
        background_context: None,
    }
}

fn thread_scope(channel: u128, root: &str) -> SessionScope {
    SessionScope::Thread {
        channel_id: Uuid::from_u128(channel),
        root_event_id: root.repeat(64 / root.len()),
    }
}

fn decision_now(fixture: &Fixture, scope: &SessionScope) -> ResumeDecision {
    let me = ResumeContext {
        adapter: "fake-acp".into(),
        cwd: "/tmp".into(),
        model: None,
        instance: fixture.store.instance(),
        worker_index: 0,
        lease: None,
        resume_supported: true,
        poisoned: fixture.store.is_poisoned(scope),
    };
    resume_decision(&fixture.store.load(scope), &me, |_| false)
}

#[tokio::test]
async fn pool_sleep_marks_every_idle_session() {
    let fixture = Fixture::new();
    let (a, b) = (thread_scope(42, "a"), thread_scope(42, "b"));
    let mut pool = AgentPool::from_slots(vec![
        Some(idle_worker(&fixture, 0, &a, "s-a").await),
        Some(idle_worker(&fixture, 1, &b, "s-b").await),
    ]);
    pool.set_session_store(Some(fixture.store.clone()));
    pool.shut_down_idle_workers(Departure::IdleSleep).await;
    for scope in [&a, &b] {
        assert_eq!(
            fixture.record(scope).live.unwrap().departed,
            Some(Departure::IdleSleep)
        );
    }
}

#[test]
fn rotate_before_first_resume_discards_disk_session() {
    let fixture = Fixture::new();
    let scope = thread_scope(42, "a");
    fixture.departed_record(&scope, &ctx(), &[]);
    // After sleep the pool has only empty slots.
    let mut pool = AgentPool::from_slots(vec![None, None]);
    pool.set_session_store(Some(fixture.store.clone()));
    pool.discard_durable_scope(&scope);
    assert_eq!(
        new_reason(decision_now(&fixture, &scope)),
        SessionReason::Discarded
    );
}

#[test]
fn rotate_leaves_sibling_thread_resumable() {
    let fixture = Fixture::new();
    let (rotated, sibling) = (thread_scope(42, "a"), thread_scope(42, "b"));
    fixture.departed_record(&rotated, &ctx(), &[]);
    fixture.departed_record(&sibling, &ctx(), &[]);
    let mut pool = AgentPool::from_slots(vec![None]);
    pool.set_session_store(Some(fixture.store.clone()));
    pool.discard_durable_scope(&rotated);
    assert_eq!(
        resume_reason(decision_now(&fixture, &sibling)),
        SessionReason::IdleSleep
    );
}

#[test]
fn channel_removal_then_readd_starts_new_session() {
    let fixture = Fixture::new();
    let (a, b, other) = (
        thread_scope(42, "a"),
        thread_scope(42, "b"),
        thread_scope(43, "a"),
    );
    for scope in [&a, &b, &other] {
        fixture.departed_record(scope, &ctx(), &[]);
    }
    let mut pool = AgentPool::from_slots(vec![None]);
    pool.set_session_store(Some(fixture.store.clone()));
    pool.discard_durable_channel(Uuid::from_u128(42));
    for scope in [&a, &b] {
        assert_eq!(
            new_reason(decision_now(&fixture, scope)),
            SessionReason::Discarded
        );
    }
    assert_eq!(
        resume_reason(decision_now(&fixture, &other)),
        SessionReason::IdleSleep
    );
}

#[test]
fn late_commit_after_rotate_is_ignored() {
    let fixture = Fixture::new();
    let scope = thread_scope(42, "a");
    let (mut state, _) = owned_state(&fixture, &scope, "s-1");
    let mut pool = AgentPool::from_slots(vec![None]);
    pool.set_session_store(Some(fixture.store.clone()));
    pool.discard_durable_scope(&scope);
    state.turn_counts.insert(scope.clone(), 5);
    state.persist_turns(&scope);
    state.mark_scope_delivery_success(scope.clone(), true, ["late".to_owned()], []);
    assert_eq!(fixture.record(&scope).live, None);
    assert!(!state.leases.contains_key(&scope));
}

/// A prompt context whose relay answers every `/query` with `events`.
async fn relay_context(
    channel_id: Uuid,
    events: Vec<nostr::Event>,
) -> (PromptContext, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let body = serde_json::to_string(&events).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = vec![0; 16 * 1024];
            let _ = socket.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let mut ctx = ctx();
    ctx.context_message_limit = 10;
    ctx.rest_client.base_url = base_url.clone();
    ctx.channel_info = ChannelInfoResolver::new(
        HashMap::from([(
            channel_id,
            crate::relay::ChannelInfo {
                name: "thread".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: ctx.agent_keys.clone(),
            auth_tag_json: None,
        },
    );
    (ctx, server)
}

#[tokio::test]
async fn cold_start_prompt_includes_first_mention() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let channel_id = Uuid::from_u128(42);
    let root = mention(&human, channel_id, None, "thread opener");
    let root_id = root.id.to_hex();
    let agent_keys = Keys::generate();
    let agent_hex = agent_keys.public_key().to_hex();
    let mut events = vec![root.clone()];
    for n in 0..30 {
        let mut tags = vec![
            Tag::parse(["h", channel_id.to_string().as_str()]).unwrap(),
            Tag::parse(["e", root_id.as_str(), "", "reply"]).unwrap(),
        ];
        let text = if n == 2 {
            tags.push(Tag::parse(["p", agent_hex.as_str()]).unwrap());
            "FIRST-MENTION-TASK".to_owned()
        } else {
            format!("chatter {n}")
        };
        events.push(
            EventBuilder::new(Kind::Custom(9), text)
                .tags(tags)
                .custom_created_at(nostr::Timestamp::from(2_000 + n))
                .sign_with_keys(&human)
                .unwrap(),
        );
    }
    let trigger = events.last().unwrap().clone();
    let (mut ctx, server) = relay_context(channel_id, events).await;
    ctx.agent_keys = agent_keys;
    ctx.context_message_limit = 12;
    let ctx = Arc::new(ctx);
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root_id,
    };
    let prompts = fixture.dir.path().join("prompts.ndjson");
    let agent = fixture
        .agent(&[("PROMPTS", prompts.to_str().unwrap())])
        .await;
    let mut agent = run_turn(agent, &ctx, batch(&scope, trigger)).await;
    agent.acp.shutdown().await;
    server.abort();
    let prompt = std::fs::read_to_string(&prompts).unwrap();
    assert!(prompt.contains("FIRST-MENTION-TASK"));
    assert!(!prompt.contains("chatter 5"), "window stays bounded");
}

// ---- session marker ----

#[tokio::test]
async fn one_reply_window_keeps_first_mention_over_agent_reply() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let agent_keys = Keys::generate();
    let channel_id = Uuid::from_u128(43);
    let root = mention(&human, channel_id, None, "thread opener");
    let root_id = root.id.to_hex();
    let reply = |keys: &Keys, at, text, addressed| {
        let mut tags = vec![
            Tag::parse(["h", channel_id.to_string().as_str()]).unwrap(),
            Tag::parse(["e", root_id.as_str(), "", "reply"]).unwrap(),
        ];
        if addressed {
            tags.push(Tag::parse(["p", agent_keys.public_key().to_hex().as_str()]).unwrap());
        }
        EventBuilder::new(Kind::Custom(9), text)
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(at))
            .sign_with_keys(keys)
            .unwrap()
    };
    let assignment = reply(&human, 2_000, "ORIGINAL-ASSIGNMENT", true);
    let old_answer = reply(&agent_keys, 2_001, "PREVIOUS-AGENT-ANSWER", false);
    let trigger = reply(&human, 2_002, "continue", true);
    let (mut ctx, server) = relay_context(
        channel_id,
        vec![root, assignment, old_answer, trigger.clone()],
    )
    .await;
    ctx.agent_keys = agent_keys;
    ctx.context_message_limit = 1;
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root_id,
    };
    let prompts = fixture.dir.path().join("prompts.ndjson");
    let agent = fixture
        .agent(&[("PROMPTS", prompts.to_str().unwrap())])
        .await;
    let mut agent = run_turn(agent, &Arc::new(ctx), batch(&scope, trigger)).await;
    agent.acp.shutdown().await;
    server.abort();
    let prompt = std::fs::read_to_string(prompts).unwrap();
    assert!(prompt.contains("ORIGINAL-ASSIGNMENT"));
    assert!(
        !prompt.contains("PREVIOUS-AGENT-ANSWER"),
        "the reply budget remains one"
    );
}

#[test]
fn marker_for_resumed_session() {
    let start = SessionStart::Resumed {
        reason: SessionReason::IdleSleep,
    };
    assert_eq!(
        format_session_marker(&start, None),
        r#"<session state="resumed" reason="idle_sleep"/>"#
    );
}

#[test]
fn marker_for_failed_resume() {
    let start = SessionStart::New {
        reason: SessionReason::ResumeFailed("not_found".into()),
    };
    assert_eq!(
        format_session_marker(&start, None),
        r#"<session state="new" reason="resume_failed:not_found"/>"#
    );
}

#[test]
fn marker_reports_first_mention_not_found() {
    let start = SessionStart::New {
        reason: SessionReason::FirstInThread,
    };
    assert_eq!(
        format_session_marker(
            &start,
            Some(&super::super::first_mention::FirstMention::NotFound)
        ),
        r#"<session state="new" reason="first_in_thread" first_mention="not_found"/>"#
    );
    assert_eq!(
        format_session_marker(
            &start,
            Some(&super::super::first_mention::FirstMention::InRoot)
        ),
        r#"<session state="new" reason="first_in_thread"/>"#
    );
}

#[test]
fn marker_precedes_thread_context() {
    let mut sections = vec![
        "<context-hints/>".to_owned(),
        "<thread-context included=\"1\">x</thread-context>".to_owned(),
        "<buzz-event/>".to_owned(),
    ];
    insert_session_marker(&mut sections, "<session/>".to_owned());
    assert_eq!(sections[1], "<session/>");
    let mut bare = vec!["<buzz-event/>".to_owned()];
    insert_session_marker(&mut bare, "<session/>".to_owned());
    assert_eq!(bare[0], "<session/>");
}

#[tokio::test]
async fn marker_present_once_after_start() {
    let fixture = Fixture::new();
    let human = Keys::generate();
    let channel_id = Uuid::from_u128(42);
    let root = mention(&human, channel_id, None, "first");
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };
    let mut ctx = ctx();
    ctx.context_message_limit = 0;
    let ctx = Arc::new(ctx);
    let prompts = fixture.dir.path().join("prompts.ndjson");
    let agent = fixture
        .agent(&[("PROMPTS", prompts.to_str().unwrap())])
        .await;
    let agent = run_turn(agent, &ctx, batch(&scope, root.clone())).await;
    let follow_up = mention(&human, channel_id, Some(&root.id.to_hex()), "second");
    let mut agent = run_turn(agent, &ctx, batch(&scope, follow_up)).await;
    agent.acp.shutdown().await;
    let prompts = std::fs::read_to_string(&prompts).unwrap();
    let lines: Vec<&str> = prompts.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains(r#"<session state=\"new\" reason=\"first_in_thread\"/>"#));
    assert!(!lines[1].contains("<session state="));
}

// Store creation follows the same entry point as run_harness.
fn scoped_store(root: PathBuf, ctx: &PromptContext) -> Arc<SessionStore> {
    open_session_store(
        Some(root),
        true,
        &ctx.agent_keys.public_key().to_hex(),
        &ctx.relay_url,
    )
    .unwrap()
}

async fn acquire_after_context_change(
    first: PromptContext,
    next: PromptContext,
) -> (String, Vec<String>) {
    let root = tempfile::tempdir().unwrap();
    let scope = SessionScope::Conversation {
        channel_id: Uuid::from_u128(42),
    };
    {
        let fixture = Fixture {
            dir: tempfile::tempdir().unwrap(),
            store: scoped_store(root.path().to_path_buf(), &first),
        };
        fixture.departed_record(&scope, &first, &[]);
    }
    let fixture = Fixture {
        dir: tempfile::tempdir().unwrap(),
        store: scoped_store(root.path().to_path_buf(), &next),
    };
    let mut agent = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let (sid, _) = acquire_session(&mut agent, &next, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    agent.acp.shutdown().await;
    (sid, fixture.methods())
}

#[tokio::test]
async fn acquisition_does_not_resume_another_community_or_agent() {
    for (first_url, next_url, different_agent) in [
        ("wss://a.example", "wss://b.example", false),
        ("ws://localhost:3030", "ws://127.0.0.1:3030", false),
        ("wss://a.example", "wss://a.example", true),
    ] {
        let mut first = ctx();
        first.relay_url = first_url.into();
        let mut next = ctx();
        next.agent_keys = first.agent_keys.clone();
        next.relay_url = next_url.into();
        if different_agent {
            next.agent_keys = Keys::generate();
        }
        let (sid, methods) = acquire_after_context_change(first, next).await;
        assert!(
            !methods.contains(&"session/resume".into()),
            "foreign identity must create a session: {first_url} -> {next_url}"
        );
        assert_eq!(sid, "new-1");
    }
}

#[tokio::test]
async fn acquisition_resumes_canonical_same_community_after_restart() {
    let mut first = ctx();
    first.relay_url = "WSS://Relay.Example:443/".into();
    let mut next = ctx();
    next.agent_keys = first.agent_keys.clone();
    next.relay_url = "wss://relay.example".into();
    let (sid, methods) = acquire_after_context_change(first, next).await;
    assert!(methods.contains(&"session/resume".into()));
    assert_eq!(sid, "old-1");
}

#[tokio::test]
async fn failed_channel_removal_during_sleep_never_resumes_after_readd() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let scope = thread_scope(42, "a");
    let neighbor = thread_scope(43, "a");
    let ctx = ctx();
    for scope in [&scope, &neighbor] {
        fixture.departed_record(scope, &ctx, &[]);
    }
    let mut pool = AgentPool::from_slots(vec![None]);
    pool.set_session_store(Some(fixture.store.clone()));
    let dir = fixture.store.channel_dir(scope.channel_id());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    pool.discard_durable_channel(scope.channel_id());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // A subsequent re-add uses the same shared store, with empty worker memory.
    let mut agent = fixture.agent(&[("RESUME_CAP", "1")]).await;
    let (sid, start) = acquire_session(&mut agent, &ctx, None, channel_context(&scope), &scope)
        .await
        .unwrap();
    agent.acp.shutdown().await;
    assert_eq!(sid, "new-1");
    assert_eq!(
        start,
        SessionStart::New {
            reason: SessionReason::ResumeFailed("not_persisted".into())
        }
    );
    assert!(!fixture.methods().contains(&"session/resume".into()));
    assert_eq!(
        resume_reason(decision_now(&fixture, &neighbor)),
        SessionReason::IdleSleep
    );
    assert_eq!(fixture.record(&scope).live.unwrap().session_id, "old-1");
}

#[path = "session_control_runtime_tests.rs"]
mod control_tests;

#[path = "kimi_runtime_tests.rs"]
mod kimi_runtime_tests;

#[path = "kimi_permission_crash_tests.rs"]
mod kimi_permission_crash_tests;

#[path = "session_retirement_tests.rs"]
mod retirement_tests;

#[path = "compaction_tests.rs"]
mod compaction_tests;

#[path = "restart_status_runtime_tests.rs"]
mod restart_status_tests;

#[path = "session_keep_tests.rs"]
mod keep_tests;

#[path = "session_error_tests.rs"]
mod error_tests;

#[path = "session_turn_limit_tests.rs"]
mod turn_limit_tests;
