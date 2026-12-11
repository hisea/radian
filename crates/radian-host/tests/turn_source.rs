//! ADR 0011 L2: a turn's effective source is the least-privileged of every input admitted
//! into it. These tests drive the inbox's claim seam directly (the same
//! [`radian_host::CommandHooks`] callbacks `open_session` installs) so the order is
//! deterministic: both inputs are queued before anything claims the turn.
//!
//! The observation is the permission layer's own answer: a `User` turn earns a session
//! grant for a tool, and a turn whose source lowered cannot use it.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::future::BoxFuture;
use radian_core::{
    CancellationToken, HookContext, Hooks, InputSource, Message, ToolCall, ToolDecision,
};
use radian_host::CommandHooks;
use radian_permissions::{
    Action, ApprovalError, ApprovalOutcome, ApprovalPolicy, ApprovalRequest, Approver, NoopAudit,
    PermissionHooks, Preset, Profile, ResourceMatcher, Rule, ToolMatcher,
};
use serde_json::json;

/// An approver that always grants "allow for this session" and counts its calls.
struct AllowForSession(AtomicUsize);

impl AllowForSession {
    fn new() -> Arc<Self> {
        Arc::new(Self(AtomicUsize::new(0)))
    }

    fn calls(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Approver for AllowForSession {
    fn decide(
        &self,
        _request: ApprovalRequest,
    ) -> BoxFuture<'_, Result<ApprovalOutcome, ApprovalError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(ApprovalOutcome::AllowForSession) })
    }
}

fn context() -> HookContext {
    HookContext {
        cancellation: CancellationToken::new(),
        model_calls: 0,
    }
}

fn write_call(workspace: &Path) -> ToolCall {
    ToolCall {
        id: "call-write".into(),
        name: "write".into(),
        arguments: json!({
            "path": workspace.join("note.txt").to_string_lossy(),
            "content": "x",
        }),
    }
}

/// A workspace with an `ask` rule on `write` and a live permission layer wired to the
/// command hooks' claim/drain observers.
fn hooks(
    workspace: &Path,
    label: &str,
) -> (
    Arc<radian_runtime::Inbox>,
    Arc<PermissionHooks>,
    Arc<AllowForSession>,
) {
    let (inbox, permissions, approver, _commands) = hooks_and_commands(workspace, label);
    (inbox, permissions, approver)
}

/// [`hooks`], also returning the command hooks (whose notice-starter map a job notifier
/// shares).
fn hooks_and_commands(
    workspace: &Path,
    label: &str,
) -> (
    Arc<radian_runtime::Inbox>,
    Arc<PermissionHooks>,
    Arc<AllowForSession>,
    Arc<CommandHooks>,
) {
    let inbox = radian_runtime::Inbox::new(16);
    let commands = Arc::new(CommandHooks::new(
        &radian_host::config::HooksConfig::default(),
        &radian_host::config::HooksConfig::default(),
        workspace,
        label,
        radian_sandbox::SandboxSlot::empty(),
        &inbox,
        &tokio::runtime::Handle::current(),
        Arc::new(|_message: &str| {}),
        Arc::new(|_message: &str| {}),
        Arc::new(|_message: &str| {}),
        Arc::new(|_message: &str| {}),
    ));
    let approver = AllowForSession::new();
    let profile = Profile::custom(
        Preset::FullAccess,
        ApprovalPolicy::OnAsk,
        workspace,
        vec![Rule::new(
            ToolMatcher::Name("write".into()),
            ResourceMatcher::Any,
            Action::Ask,
        )],
    )
    .unwrap();
    let permissions = Arc::new(PermissionHooks::new(
        profile,
        Some(Arc::clone(&approver) as Arc<dyn Approver>),
        Arc::new(NoopAudit),
    ));
    commands.set_turn_source_hooks(Arc::downgrade(&permissions));
    (inbox, permissions, approver, commands)
}

/// A `User` turn earns the grant this test then tries to reuse.
async fn earn_the_grant(
    permissions: &PermissionHooks,
    approver: &AllowForSession,
    workspace: &Path,
) {
    permissions.set_turn_source(Some(InputSource::User));
    let decision = permissions
        .before_tool_call(&context(), &write_call(workspace))
        .await
        .unwrap();
    assert!(
        matches!(decision, ToolDecision::Allow),
        "the first (human) call earns the grant: {decision:?}"
    );
    assert_eq!(approver.calls(), 1);
}

/// Edge 1: an owner `followup` is queued, then a no-token `steer` arrives before the claim.
/// The turn that admits both runs as `Scheduler`, so the session grant no longer applies.
#[tokio::test]
async fn an_idle_owner_turn_that_absorbs_a_queued_scheduler_steer_runs_non_human() {
    let workspace = common::TempDir::canonical("radian-turn-source-idle");
    let (inbox, permissions, approver) = hooks(workspace.path(), "idle-owner-steer");
    earn_the_grant(&permissions, &approver, workspace.path()).await;

    // Idle: the owner's followup is queued first, then a no-token steer. Both control-port
    // branches keep the permission layer current; the last one leaves `Scheduler`.
    let owner = inbox
        .followup(Message::user("owner task"), InputSource::User)
        .await
        .unwrap();
    let steer = inbox
        .steer(Message::user("scheduled steer"), InputSource::Scheduler)
        .await
        .unwrap();
    permissions.set_turn_source(Some(InputSource::Scheduler));

    let claimed = inbox.claim_next_turn().await.expect("a turn opens");
    assert_eq!(claimed.id, owner, "the owner's followup opens the turn");
    assert_ne!(claimed.id, steer);
    assert_eq!(
        permissions.turn_source(),
        Some(InputSource::Scheduler),
        "the claim must not raise the source above the queued steer it admits (ADR 0011 L2)"
    );

    // The admitted steer is non-human: the session grant cannot answer the ask, and the
    // approver is never asked.
    let decision = permissions
        .before_tool_call(&context(), &write_call(workspace.path()))
        .await
        .unwrap();
    assert!(
        matches!(decision, ToolDecision::Deny { .. }),
        "a non-human turn must not borrow the human grant: {decision:?}"
    );
    assert_eq!(approver.calls(), 1, "the approver is never asked");
}

/// Edge 5: two owner inputs in one turn still leave the turn `User`.
#[tokio::test]
async fn an_owner_turn_with_two_owner_inputs_stays_user() {
    let workspace = common::TempDir::canonical("radian-turn-source-owner-only");
    let (inbox, permissions, approver) = hooks(workspace.path(), "owner-only");
    earn_the_grant(&permissions, &approver, workspace.path()).await;

    let owner = inbox
        .followup(Message::user("owner task"), InputSource::User)
        .await
        .unwrap();
    inbox
        .steer(Message::user("owner steer"), InputSource::User)
        .await
        .unwrap();
    permissions.set_turn_source(Some(InputSource::User));

    let claimed = inbox.claim_next_turn().await.expect("a turn opens");
    assert_eq!(claimed.id, owner);
    assert_eq!(
        permissions.turn_source(),
        Some(InputSource::User),
        "two owner inputs leave the turn the owner's (ADR 0011 L2)"
    );

    // The grant still answers the ask without a new prompt.
    let decision = permissions
        .before_tool_call(&context(), &write_call(workspace.path()))
        .await
        .unwrap();
    assert!(
        matches!(decision, ToolDecision::Allow),
        "an owner-only turn keeps the session grant: {decision:?}"
    );
    assert_eq!(approver.calls(), 1);
}

/// A call on a turn that has no one to ask: a fresh `write` call (no grant covers it), so the
/// answer is the permission layer's own.
fn fresh_write_call(workspace: &Path) -> ToolCall {
    ToolCall {
        id: "call-fresh".into(),
        name: "write".into(),
        arguments: json!({
            "path": workspace.join("other.txt").to_string_lossy(),
            "content": "y",
        }),
    }
}

/// T-0028: a job notice (radian's own input) queued while a `User` turn runs is admitted by
/// that turn and changes nothing: the next ask still reaches the approver.
#[tokio::test]
async fn a_notice_steered_into_a_user_turn_keeps_the_approver() {
    let workspace = common::TempDir::canonical("radian-turn-source-notice-steer");
    let (inbox, permissions, approver) = hooks(workspace.path(), "notice-steer");
    inbox
        .followup(Message::user("owner task"), InputSource::User)
        .await
        .unwrap();
    // A notice queued before the claim, on the waking lane: the claim sees it in `queued`.
    inbox
        .steer(
            radian_runtime::notice_message(radian_runtime::Notice::JobSettled, "[job finished]"),
            InputSource::System,
        )
        .await
        .unwrap();
    inbox.claim_next_turn().await.expect("a turn opens");
    assert_eq!(permissions.turn_source(), Some(InputSource::User));
    let decision = permissions
        .before_tool_call(&context(), &fresh_write_call(workspace.path()))
        .await
        .unwrap();
    assert!(matches!(decision, ToolDecision::Allow), "{decision:?}");
    assert_eq!(approver.calls(), 1, "the approver answered the ask");
}

/// T-0028: a notice that opens a turn by itself keeps the source the previous turn ended
/// with, so a wake turn after a `User` turn still asks the approver.
#[tokio::test]
async fn a_notice_opened_turn_after_a_user_turn_keeps_the_approver() {
    let workspace = common::TempDir::canonical("radian-turn-source-notice-wake");
    let (inbox, permissions, approver) = hooks(workspace.path(), "notice-wake");
    inbox
        .followup(Message::user("owner task"), InputSource::User)
        .await
        .unwrap();
    inbox.claim_next_turn().await.expect("the user's turn");
    inbox.turn_ended();
    inbox
        .followup(
            radian_runtime::notice_message(radian_runtime::Notice::JobSettled, "[job finished]"),
            InputSource::System,
        )
        .await
        .unwrap();
    inbox.claim_next_turn().await.expect("the wake turn");
    assert_eq!(permissions.turn_source(), Some(InputSource::User));
    let decision = permissions
        .before_tool_call(&context(), &fresh_write_call(workspace.path()))
        .await
        .unwrap();
    assert!(matches!(decision, ToolDecision::Allow), "{decision:?}");
    assert_eq!(approver.calls(), 1);
}

/// Asserts the denial a turn with no one to ask gets: it says approval is unavailable for the
/// turn and tells the model what to do instead, so it is not read as broken tools.
fn assert_no_approver_denial(decision: &ToolDecision) {
    let ToolDecision::Deny { reason } = decision else {
        panic!("a turn with no one to ask must refuse: {decision:?}");
    };
    assert!(reason.starts_with("approval unavailable: "), "{reason}");
    assert!(
        reason.contains(radian_permissions::NO_APPROVER_INSTRUCTION),
        "{reason}"
    );
}

/// T-0028: a turn opened by a `System` input that is not a notice (a `Stop` hook's
/// continuation) really has no one to ask: it still refuses without asking, and the refusal
/// says approval is unavailable for this turn and what to do.
#[tokio::test]
async fn a_turn_with_no_one_to_ask_still_refuses_and_says_what_to_do() {
    let workspace = common::TempDir::canonical("radian-turn-source-no-approver");
    let (inbox, permissions, approver) = hooks(workspace.path(), "no-approver");
    permissions.set_turn_source(Some(InputSource::User));
    inbox
        .followup(Message::user("[stop hook] keep going"), InputSource::System)
        .await
        .unwrap();
    inbox
        .claim_next_turn()
        .await
        .expect("the continuation turn");
    assert_eq!(permissions.turn_source(), Some(InputSource::System));
    let decision = permissions
        .before_tool_call(&context(), &fresh_write_call(workspace.path()))
        .await
        .unwrap();
    assert_no_approver_denial(&decision);
    let ToolDecision::Deny { reason } = &decision else {
        unreachable!()
    };
    assert!(reason.contains("`system`"), "it names the source: {reason}");
    assert_eq!(approver.calls(), 0, "no one was asked");
}

/// T-0028: a notice opening the first turn of a fresh session has no earlier turn to inherit
/// from, so it stays non-human (fail closed) and refuses with the same message.
#[tokio::test]
async fn a_notice_opening_a_fresh_sessions_first_turn_still_refuses() {
    let workspace = common::TempDir::canonical("radian-turn-source-notice-fresh");
    let (inbox, permissions, approver) = hooks(workspace.path(), "notice-fresh");
    inbox
        .followup(
            radian_runtime::notice_message(radian_runtime::Notice::JobSettled, "[job finished]"),
            InputSource::System,
        )
        .await
        .unwrap();
    inbox.claim_next_turn().await.expect("the wake turn");
    assert_eq!(permissions.turn_source(), None);
    let decision = permissions
        .before_tool_call(&context(), &fresh_write_call(workspace.path()))
        .await
        .unwrap();
    assert_no_approver_denial(&decision);
    assert_eq!(approver.calls(), 0);
}

/// A job notifier on `inbox` whose completion notices record their starter in `commands`'
/// map, as `open_session` wires it. The driver is idle, so a settle wakes a turn.
fn job_notifier(
    dir: &Path,
    inbox: &Arc<radian_runtime::Inbox>,
    commands: &CommandHooks,
) -> (Arc<radian_host::JobNotifier>, Arc<radian_coding::Jobs>) {
    let jobs = Arc::new(radian_coding::Jobs::new(dir.join("jobs")));
    let journal = Arc::new(
        radian_session::SessionJournal::create(
            dir.join("s.jsonl"),
            "sid",
            radian_session::SessionCreatedData::new(
                "/work/example",
                json!({"provider": "example", "model": "m-1"}),
            ),
        )
        .unwrap(),
    );
    let notifier = radian_host::JobNotifier::new(
        Arc::clone(&jobs),
        Arc::clone(inbox),
        journal,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(|_: &radian_session::RuntimeEvent| {}),
        Arc::new(|_: &str| {}),
        Arc::new(|_: &str| {}),
    );
    notifier.set_notice_starters(commands.notice_starters());
    (notifier, jobs)
}

fn job_started(id: &str, starter: Option<InputSource>) -> radian_coding::JobEvent {
    radian_coding::JobEvent::Started {
        id: id.into(),
        command: "make test".into(),
        output: radian_coding::OUTPUT_HINT.into(),
        starter,
    }
}

fn job_settled(id: &str) -> radian_coding::JobEvent {
    radian_coding::JobEvent::Settled {
        id: id.into(),
        state: radian_coding::JobState::Exited(0),
        duration_ms: 10,
        notify: true,
    }
}

/// T-0029: the wake turn a job's completion notice opens asks whoever started the job, not
/// whoever ran the turn before it. A `User` turn starts the job, a `Stop` continuation turn
/// (no one to ask) runs in between, and the wake turn still reaches the approver.
/// Mutation (T-0029-M4): the turn-claimed observer ignores the recorded starter → the wake
/// turn keeps the continuation's `System` source and this fails.
#[tokio::test]
async fn a_job_wake_turn_asks_whoever_started_the_job_after_a_non_human_turn() {
    let workspace = common::TempDir::canonical("radian-turn-source-job-starter");
    let (inbox, permissions, approver, commands) =
        hooks_and_commands(workspace.path(), "job-starter");
    let (notifier, _jobs) = job_notifier(workspace.path(), &inbox, &commands);

    inbox
        .followup(Message::user("start the build"), InputSource::User)
        .await
        .unwrap();
    inbox.claim_next_turn().await.expect("the user's turn");
    notifier
        .deliver(job_started("job-1", permissions.turn_source()))
        .await;
    inbox.turn_ended();

    inbox
        .followup(Message::user("[stop hook] keep going"), InputSource::System)
        .await
        .unwrap();
    inbox
        .claim_next_turn()
        .await
        .expect("the continuation turn");
    assert_eq!(permissions.turn_source(), Some(InputSource::System));
    inbox.turn_ended();

    notifier.deliver(job_settled("job-1")).await;
    inbox.claim_next_turn().await.expect("the wake turn");
    assert_eq!(permissions.turn_source(), Some(InputSource::User));
    let decision = permissions
        .before_tool_call(&context(), &fresh_write_call(workspace.path()))
        .await
        .unwrap();
    assert!(matches!(decision, ToolDecision::Allow), "{decision:?}");
    assert_eq!(approver.calls(), 1, "the starter's approver answered");
}

/// T-0029: the same rule the other way: a job a turn with no one to ask started does not
/// gain an approver because a `User` turn ran before it finished.
#[tokio::test]
async fn a_job_a_non_human_turn_started_wakes_a_turn_that_still_refuses() {
    let workspace = common::TempDir::canonical("radian-turn-source-job-system-starter");
    let (inbox, permissions, approver, commands) =
        hooks_and_commands(workspace.path(), "job-system-starter");
    let (notifier, _jobs) = job_notifier(workspace.path(), &inbox, &commands);

    inbox
        .followup(Message::user("[stop hook] keep going"), InputSource::System)
        .await
        .unwrap();
    inbox
        .claim_next_turn()
        .await
        .expect("the continuation turn");
    notifier
        .deliver(job_started("job-1", permissions.turn_source()))
        .await;
    inbox.turn_ended();

    inbox
        .followup(Message::user("owner task"), InputSource::User)
        .await
        .unwrap();
    inbox.claim_next_turn().await.expect("the user's turn");
    inbox.turn_ended();

    notifier.deliver(job_settled("job-1")).await;
    inbox.claim_next_turn().await.expect("the wake turn");
    assert_eq!(permissions.turn_source(), Some(InputSource::System));
    let decision = permissions
        .before_tool_call(&context(), &fresh_write_call(workspace.path()))
        .await
        .unwrap();
    assert_no_approver_denial(&decision);
    assert_eq!(approver.calls(), 0);
}
