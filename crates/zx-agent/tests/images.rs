//! 经由公开 SDK 的图片：人的图片与工具的图片随所在的消息一起到达模型、一起记录，
//! 每个请求都说明它的模型是否接受图片。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use zx_agent::AgentConfig;
use zx_agent::ai::faux::{FauxProvider, FauxStep};
use zx_agent::ai::{Image, Message, ModelMeta, ToolDef, UserMessage};
use zx_agent::events::RunOutcome;
use zx_agent::input::Input;
use zx_agent::tools::{Effects, Tool, ToolContext, ToolOutput};
use zx_agent::transcript::Transcript;
use zx_testing::{RunnerSetup, config};

/// 一张图片，数据用替身代替，内核不读取图片数据。
fn png() -> Image {
    Image {
        mime_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    }
}

/// 返回一张截图的工具。
struct Screenshot;

#[async_trait]
impl Tool for Screenshot {
    fn name(&self) -> &str {
        "screenshot"
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: "screenshot".into(),
            description: "Take a screenshot.".into(),
            parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }
    }

    fn effects(&self) -> Effects {
        Effects::ReadOnly
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        Ok(ToolOutput::ok("the screen").with_images(vec![png()]))
    }
}

/// 一个会话的角色，其模型 `test-model` 按 `provider` 编排的内容作答，`takes_images`
/// 为真时接受图片。
fn role(provider: &Arc<FauxProvider>, takes_images: bool) -> AgentConfig {
    let mut config = config(provider.clone(), vec![Arc::new(Screenshot)]);
    let meta = ModelMeta {
        takes_images,
        ..ModelMeta::default()
    };
    config.models.insert("test-model".into(), meta);
    config
}

/// 一个人带图片的提问。
fn asked_with_a_picture() -> Input {
    Input::User {
        text: "what is this?".into(),
        images: vec![png()],
        actor: None,
    }
}

#[tokio::test]
async fn a_persons_images_reach_the_model_and_are_recorded_with_the_question() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("a cat")]));
    let (session, _) = RunnerSetup::new(role(&provider, true)).build().await;

    let report = session.run(asked_with_a_picture()).await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    let requests = provider.requests();
    assert!(requests[0].takes_images);
    let Some(Message::User(UserMessage { content, images, .. })) = requests[0].messages.last() else {
        panic!("the question is the last message: {:?}", requests[0].messages);
    };
    assert_eq!((content.as_str(), images.as_slice()), ("what is this?", &[png()][..]));
    let recorded = session.with_transcript(Transcript::messages).unwrap();
    assert!(
        recorded
            .iter()
            .any(|message| matches!(message, Message::User(UserMessage { images, .. }) if *images == [png()])),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn a_tools_images_reach_the_model_in_its_result() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "screenshot", json!({})),
        FauxStep::text("done"),
    ]));
    let (session, _) = RunnerSetup::new(role(&provider, true)).build().await;

    let report = session.run("look at the screen").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    let requests = provider.requests();
    let Some(Message::ToolResult(result)) = requests[1].messages.last() else {
        panic!("the result is the last message: {:?}", requests[1].messages);
    };
    assert_eq!(result.content, "the screen");
    assert_eq!(result.images, [png()]);
}

#[tokio::test]
async fn a_model_that_takes_no_images_is_asked_so_and_the_session_keeps_them() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("cannot see it")]));
    let (session, _) = RunnerSetup::new(role(&provider, false)).build().await;

    session.run(asked_with_a_picture()).await;

    // provider 发送一条说明代替图片；记录里保留图片。
    assert!(!provider.requests()[0].takes_images);
    let recorded = session.with_transcript(Transcript::messages).unwrap();
    assert!(
        recorded
            .iter()
            .any(|message| matches!(message, Message::User(UserMessage { images, .. }) if *images == [png()]))
    );
}
