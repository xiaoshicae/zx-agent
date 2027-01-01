//! 运行在回答谁：会话的标签与每条输入的 actor 传给策略与钩子，工具也得知 actor，它随输入一起记录。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Message, ToolCall};
use zx_core::RunContext;
use zx_core::events::RunOutcome;
use zx_core::hooks::{Hook, HookContext, HookResult};
use zx_core::input::Input;
use zx_core::policy::{PolicyDecision, ToolPolicy};
use zx_core::tools::{Tool, ToolContext, ToolOutput};
use zx_core::transcript::{CustomMessage, EntryKind, Transcript, TranscriptHeader};
use zx_testing::{Driven, EchoTool, Seed, Start, config, custom_type, driven_in, header};

/// 策略或钩子得知的关于运行的信息：标签与 actor。
type Told = (BTreeMap<String, String>, Option<String>);

/// 在每次被询问时记下得知的信息。
#[derive(Default)]
struct ContextRecordingPolicy(Mutex<Vec<Told>>);

#[async_trait]
impl ToolPolicy for ContextRecordingPolicy {
    async fn check(&self, _call: &ToolCall, ctx: &RunContext) -> PolicyDecision {
        self.0.lock().unwrap().push((ctx.labels.clone(), ctx.actor.clone()));
        PolicyDecision::Allow
    }
}

/// 钩子的一个回调，以及它在那里得知的 actor。
type Heard = (&'static str, Option<String>);

/// 在每条输入时与每次工具调用之后记下得知的 actor。
#[derive(Clone, Default)]
struct RecordingHook(Arc<Mutex<Vec<Heard>>>);

#[async_trait]
impl Hook for RecordingHook {
    async fn on_input(&self, text: String, ctx: &HookContext) -> HookResult<String> {
        self.0.lock().unwrap().push(("on_input", ctx.run.actor.clone()));
        Ok(text)
    }

    async fn after_tool(&self, _call: &ToolCall, output: ToolOutput, ctx: &HookContext) -> HookResult<ToolOutput> {
        self.0.lock().unwrap().push(("after_tool", ctx.run.actor.clone()));
        Ok(output)
    }
}

/// 名为 `echo` 的工具，记下调用时得知的 actor。
#[derive(Default)]
struct ActorRecordingTool(Mutex<Vec<Option<String>>>);

#[async_trait]
impl Tool for ActorRecordingTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> String {
        "records who asked".into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        self.0.lock().unwrap().push(ctx.actor.clone());
        Ok(ToolOutput::ok("recorded"))
    }
}

fn sent_by(actor: &str, text: &str) -> Input {
    Input::User {
        text: text.into(),
        images: Vec::new(),
        actor: Some(actor.into()),
    }
}

/// 一次运行中模型的部分：先调用 `echo`，再回答。
fn one_call() -> [FauxStep; 2] {
    [
        FauxStep::tool_call("c1", "echo", json!({"text": "hi"})),
        FauxStep::text("done"),
    ]
}

/// 会话 `session`，其模型在 `runs` 次运行中各调用一次 `echo`，并带有记下所得信息的策略与钩子。
async fn observed(session: Start, runs: usize) -> (Driven, Arc<ContextRecordingPolicy>, RecordingHook) {
    let provider = Arc::new(FauxProvider::new((0..runs).flat_map(|_| one_call())));
    let policy = Arc::new(ContextRecordingPolicy::default());
    let hook = RecordingHook::default();
    let mut config = config(provider, vec![Arc::new(EchoTool::new("echo"))]);
    config.policies.push("recording", policy.clone());
    config.hooks.push("hook", Arc::new(hook.clone()));
    let runner = driven_in(config, session).await;
    (runner, policy, hook)
}

/// `transcript` 中由人或钩子发出的每条消息所记录的 actor。
fn recorded_actors(transcript: &Transcript) -> Vec<Option<String>> {
    transcript
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message(entry) if matches!(entry.message, Message::User(_)) => Some(entry.actor.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_policy_is_told_the_labels_of_the_session_and_who_sent_the_input() {
    let labels = BTreeMap::from([("tenant".to_string(), "acme".to_string())]);
    let seed = Seed::in_memory(TranscriptHeader {
        labels: labels.clone(),
        ..header()
    })
    .await;
    let (session, policy, _) = observed(seed.into(), 1).await;

    let report = session.prompt(sent_by("alice", "go")).await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(*policy.0.lock().unwrap(), [(labels, Some("alice".to_string()))]);
    let actors = session.with_transcript(recorded_actors).unwrap();
    assert_eq!(actors, [Some("alice".to_string())]);
}

#[tokio::test]
async fn a_tool_is_told_who_sent_the_input_its_call_answers() {
    let tool = Arc::new(ActorRecordingTool::default());
    let provider = Arc::new(FauxProvider::new((0..2).flat_map(|_| one_call())));
    let session = driven_in(config(provider, vec![tool.clone()]), Start::default()).await;

    session.prompt(sent_by("alice", "go")).await.unwrap();
    session.prompt("and again").await.unwrap();

    assert_eq!(*tool.0.lock().unwrap(), [Some("alice".to_string()), None]);
}

#[tokio::test]
async fn hooks_and_policies_are_told_the_sender_of_the_latest_input_a_person_sent() {
    let (session, policy, hook) = observed(Start::default(), 1).await;
    // 在第一次请求之前取出：先是 Bob 的话，再是扩展的一条备注。
    session.queues().steer(sent_by("bob", "and this"));
    session.queues().steer(Input::Custom(CustomMessage {
        custom_type: custom_type("note"),
        content: "a reminder".into(),
        display: false,
        details: None,
    }));

    session.prompt(sent_by("alice", "go")).await.unwrap();

    let bob = Some("bob".to_string());
    assert_eq!(
        *hook.0.lock().unwrap(),
        [
            ("on_input", Some("alice".to_string())),
            ("on_input", bob.clone()),
            // 扩展的备注不是任何人的输入：运行仍然在回答 Bob。
            ("after_tool", bob.clone()),
        ]
    );
    let told = policy.0.lock().unwrap();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].1, bob);
    let actors = session.with_transcript(recorded_actors).unwrap();
    assert_eq!(actors, [Some("alice".to_string()), bob]);
}

#[tokio::test]
async fn an_input_that_names_nobody_is_answered_for_nobody() {
    let (session, policy, _) = observed(Start::default(), 2).await;
    session.prompt(sent_by("alice", "go")).await.unwrap();

    session.prompt("and again").await.unwrap();

    let alice = Some("alice".to_string());
    let told: Vec<Option<String>> = policy
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|(_, actor)| actor.clone())
        .collect();
    assert_eq!(told, [alice.clone(), None]);
    assert_eq!(session.with_transcript(recorded_actors).unwrap(), [alice, None]);
}

#[tokio::test]
async fn a_run_without_new_input_answers_whoever_sent_the_last_one() {
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message_from(Message::user("go"), Some("alice".into()))
        .await
        .unwrap();
    let (session, policy, hook) = observed(seed.into(), 1).await;

    let report = session.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(policy.0.lock().unwrap()[0].1.as_deref(), Some("alice"));
    assert_eq!(*hook.0.lock().unwrap(), [("after_tool", Some("alice".to_string()))]);
}
