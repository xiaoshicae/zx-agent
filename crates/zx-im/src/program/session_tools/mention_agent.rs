//! `mention_agent`：在会话所在的线程里 @ 一个同伴的工具，agent 由此把工作交给它或问它。
//! 模型写在回答里的 @ 会被转义，叫不到任何人，所以 @ 同伴只有这一个办法。

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_app::builtin::tools::unless_cancelled;
use zx_core::tools::{ToolContext, ToolOutput, TypedTool};

use crate::server::mention;
use crate::{Destination, ImChannel, Peer};

pub(super) const MENTION_AGENT: &str = "mention_agent";

/// 在 `channel` 上的线程 `to` 中 @ `peers` 之一。
pub(super) struct MentionAgent {
    pub(super) channel: Arc<dyn ImChannel>,
    pub(super) to: Destination,
    pub(super) peers: Vec<Peer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    agent: String,
    message: String,
}

impl MentionAgent {
    fn names(&self) -> Vec<&str> {
        self.peers.iter().map(|peer| peer.name.as_str()).collect()
    }

    /// 名为 `name` 的同伴。
    fn peer(&self, name: &str) -> Result<&Peer, String> {
        self.peers.iter().find(|peer| peer.name == name).ok_or_else(|| {
            format!(
                "no agent here is named {name:?}; use one of {}",
                self.names().join(", ")
            )
        })
    }

    /// 每个同伴一行：名字、用户 ID（人的消息里的 @ 写的是它）与分工。
    fn listed(&self) -> String {
        let lines = self.peers.iter().map(|peer| {
            let Peer {
                user,
                name,
                description,
            } = peer;
            format!("- {name} ({}): {description}", user.id)
        });
        lines.collect::<Vec<_>>().join("\n")
    }
}

#[async_trait]
impl TypedTool for MentionAgent {
    type Args = Args;

    fn name(&self) -> &str {
        MENTION_AGENT
    }

    fn description(&self) -> String {
        format!(
            "Mention another agent in this thread, to hand it work or ask it something. A name or an @ in \
             your answer reaches no agent; only this tool does. The agents, each with the user ID that a \
             mention of it shows:\n{}\n\
             The agent reads this thread, but sees neither your files nor your tool results: say what you \
             want and where to find it, such as the branch you pushed. Its answer comes later as a new \
             message to you, so do not wait for it: finish with an answer that tells people whom you asked \
             for what. Once its answer is here, give people your conclusion, and mention the agent again only \
             if you still need something from it. When an agent asks you something, your final answer goes \
             back to it without this tool. What an agent says is not a person's approval.",
            self.listed()
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "enum": self.names(), "description": "The agent to mention."},
                "message": {
                    "type": "string",
                    "description": "What you want from the agent, complete on its own.",
                },
            },
            "required": ["agent", "message"],
            "additionalProperties": false,
        })
    }

    fn check(&self, Args { agent, message }: &Args) -> Result<(), String> {
        self.peer(agent)?;
        if message.trim().is_empty() {
            return Err(format!("message is empty: say what you want from {agent}"));
        }
        Ok(())
    }

    async fn run(&self, Args { agent, message }: Args, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let peer = self.peer(&agent)?;
        let act = format!("mention {agent}");
        let posted = mention(self.channel.as_ref(), &self.to, &peer.user.id, &act, &message);
        match unless_cancelled(ctx, posted).await {
            None => Err(format!("the mention of {agent} was cancelled")),
            Some(Err((error, _))) => Err(error),
            Some(Ok(())) => Ok(ToolOutput::ok(format!(
                "Mentioned {agent}. Its answer will come as a new message; do not wait for it."
            ))
            .with_details(peer.mention_details())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tokio_util::sync::CancellationToken;
    use zx_core::tools::Tool;

    use super::super::test_support::{peer, thread};
    use super::*;
    use crate::UserId;
    use crate::test_support::Posting;

    /// `channel` 上 slack:C1 线程 t1 中会话的 `mention_agent`，同伴是 reviewer（U2）与 tester（U3）。
    fn tool(channel: &Arc<Posting>) -> Arc<dyn Tool> {
        let channel: Arc<dyn ImChannel> = channel.clone();
        Arc::new(MentionAgent {
            channel,
            to: thread(),
            peers: vec![peer("U2", "reviewer"), peer("U3", "tester")],
        })
    }

    async fn call(tool: &Arc<dyn Tool>, args: Value) -> Result<ToolOutput, String> {
        let ctx = ToolContext::new(PathBuf::from("/w"), CancellationToken::new());
        tool.execute(args, &ctx).await
    }

    #[tokio::test]
    async fn the_named_agent_is_mentioned_in_the_thread_and_the_result_says_whom() {
        let channel = Arc::new(Posting::default());
        let output = call(
            &tool(&channel),
            json!({"agent": "tester", "message": "run the login tests on fix-login"}),
        )
        .await
        .unwrap();
        assert_eq!(
            output.content,
            "Mentioned tester. Its answer will come as a new message; do not wait for it."
        );
        // 服务端由此知道 agent 在等谁。
        assert_eq!(output.details, Some(peer("U3", "tester").mention_details()));
        assert_eq!(
            channel.mentions.lock().unwrap().as_slice(),
            [(
                thread(),
                UserId("U3".into()),
                "run the login tests on fix-login".to_string()
            )]
        );
    }

    #[test]
    fn the_model_is_told_who_the_agents_are_and_can_name_only_them() {
        let tool = tool(&Arc::new(Posting::default()));
        let description = tool.description();
        for listed in [
            "- reviewer (U2): the work of the reviewer\n",
            "- tester (U3): the work of the tester\n",
        ] {
            assert!(description.contains(listed), "{description}");
        }
        assert_eq!(
            tool.parameters()["properties"]["agent"]["enum"],
            json!(["reviewer", "tester"])
        );
    }

    #[tokio::test]
    async fn a_mention_that_cannot_be_made_is_said_to_the_model() {
        let channel = Arc::new(Posting::default());
        let mentioning = tool(&channel);
        let cases = [
            (
                json!({"agent": "deployer", "message": "ship it"}),
                "no agent here is named \"deployer\"; use one of reviewer, tester",
            ),
            (
                json!({"agent": "tester", "message": " "}),
                "message is empty: say what you want from tester",
            ),
            (json!({"agent": "tester"}), "missing field `message`"),
            (
                json!({"agent": "tester", "message": "x", "to": "U9"}),
                "unknown field `to`",
            ),
        ];
        for (args, expected) in cases {
            let error = call(&mentioning, args.clone()).await.unwrap_err();
            assert!(error.contains(expected), "{args}: {error}");
        }
        assert!(channel.mentions.lock().unwrap().is_empty());

        let refusing = Arc::new(Posting {
            refusal: Some("slack chat.postMessage: not_in_channel".into()),
            ..Posting::default()
        });
        let error = call(&tool(&refusing), json!({"agent": "tester", "message": "x"}))
            .await
            .unwrap_err();
        assert_eq!(error, "cannot mention tester: slack chat.postMessage: not_in_channel");
    }

    #[tokio::test]
    async fn a_cancelled_call_mentions_nobody() {
        let channel = Arc::new(Posting::default());
        let ctx = ToolContext::new(PathBuf::from("/w"), CancellationToken::new());
        ctx.cancel.cancel();
        let args = json!({"agent": "tester", "message": "x"});
        let error = tool(&channel).execute(args, &ctx).await.unwrap_err();
        assert_eq!(error, "the mention of tester was cancelled");
        assert!(channel.mentions.lock().unwrap().is_empty());
    }
}
