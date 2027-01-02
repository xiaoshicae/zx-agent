//! 人与同伴在对话里说的话，按模型读到、会话记下的形式：问 agent 的（[`Asked`]）、只是听到的（[`said`]），
//! 以及随消息附上的说明。

use serde::{Deserialize, Serialize};
use serde_json::json;
use zx_core::input::{Input, PendingInput};
use zx_core::transcript::{CustomMessage, CustomType};

use super::trigger::TriggerKind;
use crate::{ImageRef, MessageRef, SenderKind, UserId};

/// 记录人们所说、机器人未回答的内容的自定义消息的类型。
const SAID_TYPE: &str = "im_message";
/// 这类消息的 `details` 中写明说话的是人还是机器人的键。
const SENDER_KIND: &str = "senderKind";

/// 不必说话时，模型照约定写的回答：什么也不发。
pub(super) const NOTHING_NEW: &str = "NOTHING_NEW";

/// 一个人或一个同伴问机器人的内容。
pub(super) struct Asked {
    /// 模型读到的文本，以及发送者。
    pub(super) input: PendingInput,
    /// 提问的那条消息；从会话的队列收回的没有。
    pub(super) message: Option<MessageRef>,
    pub(super) asker: Asker,
}

/// 谁在问机器人，因而回答是给谁的。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Asker {
    /// 人，点名问机器人：总要回答。
    Person,
    /// 人，在机器人参与过的线程里说话，没有点名：是不是对它说的、要不要回，由模型判断，所以它动手之前不显示任何东西。
    Unnamed,
    /// 平台上的这个同伴：回答要 @ 它。
    Peer(UserId),
    /// 触发（[`Trigger`](super::Trigger)）：没有人在场，所以也没有人能审批。
    Trigger(TriggerKind),
}

impl Asker {
    pub(super) fn is_person(&self) -> bool {
        matches!(self, Self::Person | Self::Unnamed)
    }

    /// 是不是一定有人在等结果：做不成时要告诉他。
    pub(super) fn is_waiting(&self) -> bool {
        !matches!(self, Self::Unnamed | Self::Trigger(TriggerKind::Standing))
    }

    /// 是不是有人此刻在看着：从一开始就有状态卡片，排队时也告诉他。
    pub(super) fn is_watching(&self) -> bool {
        self.is_waiting() && *self != Self::Trigger(TriggerKind::CheckBack)
    }

    /// 人 `other` 接着插话、或一起提问之后，回答是给谁的：触发开始的，从此有人在场；有点名的就是给他的。
    pub(super) fn joined_by(self, other: Self) -> Self {
        match self {
            Self::Trigger(_) | Self::Unnamed => other,
            Self::Person | Self::Peer(_) => self,
        }
    }

    pub(super) fn is_trigger(&self) -> bool {
        matches!(self, Self::Trigger(_))
    }
}

impl Asked {
    /// 是不是与 `other` 同一来源的触发。
    pub(super) fn is_of_the_source_of(&self, other: &Self) -> bool {
        let source = |asked: &Self| match asked.input.input() {
            Input::User { actor, .. } if asked.asker.is_trigger() => actor.clone(),
            Input::User { .. } | Input::Custom(_) => None,
        };
        source(self).is_some_and(|mine| source(other) == Some(mine))
    }

    /// 把几条消息合成一个提示词，带上所有图片，并持有每条消息原本持有的东西，直到会话记录下它；
    /// 回答是给最后一条消息的发送人的。
    pub(super) fn joined(asked: Vec<Self>) -> PendingInput {
        let mut texts = Vec::with_capacity(asked.len());
        let mut images = Vec::new();
        let mut actor = None;
        let mut holds = Vec::with_capacity(asked.len());
        for Asked { input, .. } in asked {
            let (input, hold) = input.into_parts();
            if let Input::User {
                text,
                images: sent,
                actor: sender,
            } = input
            {
                texts.push(text);
                images.extend(sent);
                actor = sender;
            }
            holds.extend(hold);
        }
        let prompt = Input::User {
            text: texts.join("\n\n"),
            images,
            actor,
        };
        PendingInput::held(prompt, holds)
    }
}

/// 模型读到的、名为 `name` 的人在有好几个人说话的地方说的 `text`。
pub(super) fn by(name: &str, text: &str) -> String {
    format!("{name}: {text}")
}

/// 有人说了话而机器人没有回答，按会话记录的形式：模型在下一个提示词时读到它。`by`
/// 说明说话的是人还是机器人，模型看不到；从历史中读来的没有。
pub(super) fn said(content: String, by: Option<SenderKind>) -> CustomMessage {
    CustomMessage {
        custom_type: CustomType::new(SAID_TYPE).expect("the constant is not blank"),
        content,
        display: true,
        details: by.map(|by| json!({SENDER_KIND: by})),
    }
}

/// `message` 是不是听到的、由人说的话（[`said`]）。
pub(super) fn said_by_a_person(message: &CustomMessage) -> bool {
    let by = message.details.as_ref().and_then(|details| details.get(SENDER_KIND));
    message.custom_type.as_str() == SAID_TYPE && by == Some(&json!(SenderKind::Person))
}

/// 模型看不到 `image` 时读到的关于它的内容，以及原因。
pub(super) fn unusable(image: &ImageRef, reason: &str) -> String {
    format!("[image {} could not be used: {reason}]", image.name)
}

/// 模型读到的关于 `image` 的内容，该图片附在机器人不回答的消息上，这类消息的图片不取回。
pub(super) fn unshown(image: &ImageRef) -> String {
    format!("[image {} not shown]", image.name)
}

/// 没点名的话附上的说明：是不是对机器人说的，模型自己判断。
pub(super) fn naming_nobody() -> String {
    format!(
        "[This names nobody. If people are talking to each other, or it needs no answer, such as thanks, answer with \
         exactly {NOTHING_NEW}, and nothing is posted. If it is a question or a request you can help with, answer it.]"
    )
}

/// 没点名的话插进正在做的事时，另附的说明：没有它，一句“谢谢”会让模型把还没回答的问题也略过（实测 20 次里 18 次）。
pub(super) fn said_meanwhile() -> String {
    "[If you have not yet answered what you were asked before this, answer that instead.]".into()
}

/// 模型读到的、选项所回答的问题 `question`：它问过几次时分得出是哪一次。
pub(super) fn chosen_for(question: &str) -> String {
    format!("[chosen for the question: {question}]")
}

/// `text` 后接 `notes`，每条一行。
pub(super) fn with_notes(text: &str, notes: &[String]) -> String {
    if notes.is_empty() {
        return text.to_string();
    }
    let notes = notes.join("\n");
    if text.is_empty() {
        notes
    } else {
        format!("{text}\n{notes}")
    }
}
