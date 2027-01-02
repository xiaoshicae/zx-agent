//! 聊天平台为服务做的事 [`ImChannel`]、它放置收到内容的地方 [`Inlet`]，以及它报告的失败 [`ImError`]。

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use zx_core::events::ApprovalResult;

use crate::backlog::{self, Backlog, Keeper, Kept};
use crate::{
    ApprovalCard, ApprovalId, Attachment, Destination, ImageRef, Inbound, MessageRef, Received, Said, UserId, WorkCard,
    WorkId, WorkState,
};

/// 每条发出消息的字符数，超过时拆成几条。Slack 建议消息文本不超过 4,000
/// 个字符（chat.postMessage，“Truncating content”）；其他平台允许更多，但消息太长在哪里都不好读。
pub(crate) const MAX_TEXT_CHARS: usize = 4000;

/// 一个聊天平台，例如 Slack。
///
/// 实现拥有连接，并负责以下各项：
/// - 自行重连；
/// - 把平台的每次投递交给 [`Inlet::deliver`]，由它存入、确认并转交；
/// - 转交私聊消息、群里 @ 机器人的消息和群里线程中的回复，各自说明在哪种聊天里、发给谁、谁发的
///   （[`Received`](crate::Received)）；从不转交机器人自己的消息，也不转交直接发在群里、没有 @
///   机器人的消息。回答哪些由服务决定；
/// - 把消息附带的图片以 [`ImageRef`] 转交，只限 PNG、JPEG、GIF 与 WebP，
///   在服务要时才去取（[`image`](Self::image)）：只在那时取，backlog 的记录就能保持很小；
/// - 把发送排队，不超出平台的限频。
///
/// [`history`](Self::history)、[`display_name`](Self::display_name)、
/// [`acknowledge`](Self::acknowledge)、[`image`](Self::image)、[`send_file`](Self::send_file) 与
/// [`mention`](Self::mention) 的默认实现什么也不做，供做不到这些的平台或缺少权限的应用使用。
#[async_trait]
pub trait ImChannel: Send + Sync {
    /// 在配置与日志、其对话所属会话的标签（[`SessionKey::labels`](crate::SessionKey::labels)）
    /// 以及服务保存的记录名中使用的名字，例如 `"slack"`。在同一个服务的各通道中唯一。
    fn platform(&self) -> &str;

    /// 从平台接收内容放进 `inlet`，需要时重连。只因重试也无法修复的失败（例如凭据被拒）而返回，
    /// 服务随之停止；服务因别的原因停止时，直接丢弃这个 future。
    async fn run(&self, inlet: Inlet) -> ImError;

    /// `text` 中一条消息放得下的开头，以及其余：服务把长文本逐条发出。`text` 不为空时开头也不为空。
    /// 默认按字符数拆。
    fn split<'a>(&self, text: &'a str) -> (&'a str, &'a str) {
        split_text(text, MAX_TEXT_CHARS, |_| 1)
    }

    /// 把 `text`（一条消息放得下，可以含代码块）发到 `to`，设了 `to.thread` 时作为其中的回复。
    async fn send(&self, to: &Destination, text: &str) -> Result<MessageRef, ImError>;

    /// 与 [`send`](Self::send) 一样把 `text` 发到线程 `to`，同时让它出现在聊天本身，没打开线程的人也看得到。
    /// 默认只发到线程里。
    async fn announce(&self, to: &Destination, text: &str) -> Result<MessageRef, ImError> {
        self.send(to, text).await
    }

    /// 在 `to` 问 `question`（一条消息放得下），每个选项一个按钮；点击以带 [`Received::picked`](crate::Received::picked)
    /// 的消息传回。默认把选项列在问题下面，由人写出来。
    async fn ask(&self, to: &Destination, question: &str, options: &[String]) -> Result<(), ImError> {
        let options: String = options.iter().map(|option| format!("\n- {option}")).collect();
        self.send(to, &format!("{question}\n{options}")).await.map(drop)
    }

    /// 让点选 `pick` 所在的提问卡片说明谁选了什么，不再有按钮。默认什么也不做，适用于没有这种卡片的平台。
    async fn settle(&self, _pick: &Received) -> Result<(), ImError> {
        Ok(())
    }

    /// 把消息 `posted` 的文本换成 `text`（一条消息放得下）。平台不让换时失败，不改为另发：那由服务决定。
    async fn update(&self, posted: &MessageRef, text: &str) -> Result<(), ImError>;

    /// 把工作 `id` 的卡片 `card` 发到 `to`：它的标题、各步，进行中还有停止按钮。默认只发标题，
    /// 供显示不了各步的平台使用。
    async fn show_work(&self, to: &Destination, _id: &WorkId, card: &WorkCard) -> Result<MessageRef, ImError> {
        self.send(to, &card.title).await
    }

    /// 把工作 `id` 的卡片 `posted` 换成 `card` 现在的样子。进行中每隔几秒调用一次，默认什么也不做，
    /// 因为默认的卡片没有各步；结束时换成标题。
    async fn update_work(&self, posted: &MessageRef, _id: &WorkId, card: &WorkCard) -> Result<(), ImError> {
        match card.state {
            WorkState::Running => Ok(()),
            WorkState::Done | WorkState::Stopped => self.update(posted, &card.title).await,
        }
    }

    /// 删除消息 `posted`，不留痕迹；平台做不到时为 false，默认就是如此。
    async fn delete(&self, _posted: &MessageRef) -> Result<bool, ImError> {
        Ok(false)
    }

    /// 把审批请求 `id` 的卡片发到 `to`，与 [`send`](Self::send) 一样：显示 `card`，带“允许一次”与“拒绝”两个按钮，
    /// 点击以带这个 `id` 的 [`Inbound::Decision`] 传回。
    async fn send_card(&self, to: &Destination, id: &ApprovalId, card: &ApprovalCard) -> Result<MessageRef, ImError>;

    /// 把卡片 `posted` 的按钮换成审批的结局（文案见 [`CardLabels::outcome`](crate::CardLabels::outcome)），
    /// 仍显示 `card`；`user` 是点击的人，没有人决定时（超时、取消、失败）为 `None`。
    async fn close_card(
        &self,
        posted: &MessageRef,
        card: &ApprovalCard,
        user: Option<&UserId>,
        result: ApprovalResult,
    ) -> Result<(), ImError>;

    /// 把 `file` 作为大家能打开或下载的附件发到 `to`，设了 `to.thread` 时作为其中的回复。
    /// 默认实现什么也不发，并说明平台做不到：服务随后把长回答作为文本发出。
    async fn send_file(&self, _to: &Destination, file: &Attachment) -> Result<(), ImError> {
        Err(ImError::Transport(format!(
            "cannot post {}: {} posts no files",
            file.name,
            self.platform()
        )))
    }

    /// 通道能否与其他机器人往来：把它们 @ 本机器人的消息如实转交（[`Addressee::Bot`](crate::Addressee::Bot)），
    /// 也能 @ 它们（[`mention`](Self::mention)）。同伴（[`ServerConfig::peers`](crate::ServerConfig::peers)）
    /// 只能在这样的平台上。默认不能。
    fn talks_to_bots(&self) -> bool {
        false
    }

    /// 把 `text` 发到 `to`，并 @ `user`，使对方收到它。`text` 与 [`send`](Self::send) 的一样是文本，
    /// 其中写的 @ 不生效。默认实现什么也不发，并说明平台做不到。
    async fn mention(&self, _to: &Destination, user: &UserId, _text: &str) -> Result<(), ImError> {
        Err(ImError::Transport(format!(
            "cannot mention {user}: {} mentions nobody",
            self.platform()
        )))
    }

    /// 在 `mention` 之前、在它所在的地方说过的话，包括其他机器人的消息，从旧到新：最多是最新的 `limit` 条，
    /// 不含机器人自己的。`mention` 在线程里时是那个线程；直接发在聊天里时是聊天，不含其中的线程，
    /// 服务只保留其中最后一条发给机器人的消息之后的内容（[`Said::addressee`]）。
    /// 机器人在一个对话里第一次被 @ 时读取，可能比 `mention` 晚很多。默认实现什么也不读。
    async fn history(&self, _mention: &MessageRef, _limit: usize) -> Result<Vec<Said>, ImError> {
        Ok(Vec::new())
    }

    /// `user` 在别人眼中显示的名字，平台不提供时为 `None`。默认实现不知道任何名字；
    /// 服务随后显示用户的 ID。
    async fn display_name(&self, _user: &UserId) -> Result<Option<String>, ImError> {
        Ok(None)
    }

    /// 表示 `message` 收到了、会有回答，例如加一个表情回应：服务一收到就调用，先于状态卡片。
    /// 默认实现什么也不显示。
    async fn acknowledge(&self, _message: &MessageRef) -> Result<(), ImError> {
        Ok(())
    }

    /// `message` 附带的 `image` 在平台上保存的字节：服务回答这条消息时才来要。文件大于 `max_bytes`
    /// 时失败，不再继续读。默认实现什么也不取：适用于不转交图片的平台。
    async fn image(&self, _message: &MessageRef, image: &ImageRef, _max_bytes: usize) -> Result<Vec<u8>, ImError> {
        Err(ImError::Transport(format!(
            "{} cannot fetch the image {}",
            self.platform(),
            image.name
        )))
    }
}

/// `text` 中一条消息放得下的开头，以及其余：开头最多 `max` 个字符，但至少有一个，`width`
/// 是平台把一个字符写成几个。断在开头后一半里最后一个最好的地方：两段之间的空行，其次是换行，都不在代码块里；
/// 再次是代码块里的换行。断在代码块或表格中间，后一条就显示不成原来的样子。
pub(crate) fn split_text(text: &str, max: usize, width: fn(char) -> usize) -> (&str, &str) {
    let (mut count, mut line_start, mut in_code) = (0, 0, false);
    let mut best: Option<(Break, usize)> = None;
    for (at, c) in text.char_indices() {
        if count > 0 && count + width(c) > max {
            return text.split_at(best.map_or(at, |(_, at)| at));
        }
        count += width(c);
        if c != '\n' {
            continue;
        }
        let line = text[line_start..at].trim();
        in_code ^= line.starts_with("```");
        line_start = at + 1;
        let kind = match (in_code, line.is_empty()) {
            (true, _) => Break::InCode,
            (false, false) => Break::Line,
            (false, true) => Break::Paragraph,
        };
        if count > max / 2 && best.is_none_or(|(before, _)| kind >= before) {
            best = Some((kind, line_start));
        }
    }
    (text, "")
}

/// 在哪里断开，越往后越好。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Break {
    InCode,
    Line,
    Paragraph,
}

/// 通道放置收到内容的地方（[`ImChannel::run`]）。
pub struct Inlet {
    platform: String,
    events: mpsc::Sender<(String, Inbound)>,
    keeper: Keeper,
}

impl Inlet {
    /// 名为 `platform`（[`ImChannel::platform`]）的通道放置收到内容的地方：消息存入 `backlog`，
    /// 事件连同平台名转交给 `events`。
    pub fn new(
        platform: impl Into<String>,
        events: mpsc::Sender<(String, Inbound)>,
        backlog: Arc<dyn Backlog>,
    ) -> Self {
        Self {
            platform: platform.into(),
            events,
            keeper: Keeper::new(backlog),
        }
    }

    /// 把平台的一次投递 `events` 交给服务，返回 `acknowledge`（向平台确认这次投递）的结果：先把每条消息存入服务的
    /// backlog，再确认，然后才转交。平台会重发几秒内没有确认的投递，所以确认不等任何处理。
    ///
    /// - 有消息存不进时报告给 `on_error`，不确认，留给平台再次投递；其余内容照常转交；
    /// - backlog 里已有的消息是平台再次投递的，不转交，除非上次存入时报了错：那时没有转交过它；
    /// - 确认发不出去时也照样转交：平台随后会再次投递这些消息，但那时 backlog 已认得它们，就没有人会再转交了。
    ///
    /// 丢弃这个 future 等同于进程在那一刻崩溃：没确认的由平台再次投递，存入了的由下次启动处理。
    pub async fn deliver<E>(
        &self,
        events: Vec<Inbound>,
        on_error: &ErrorReport,
        acknowledge: impl Future<Output = Result<(), E>>,
    ) -> Result<(), E> {
        let mut new = Vec::with_capacity(events.len());
        let mut all_kept = true;
        for event in events {
            match self.keep(&event).await {
                Ok(Kept::New) => new.push(event),
                Ok(Kept::Again) => {}
                Err(error) => {
                    on_error(&error);
                    all_kept = false;
                }
            }
        }
        let acknowledged = if all_kept { acknowledge.await } else { Ok(()) };
        for event in new {
            // 服务不再读取时它正在停止，消息留在 backlog 里等下次启动。
            self.events.send((self.platform.clone(), event)).await.ok();
        }
        acknowledged
    }

    /// 把 `event` 存入 backlog，返回它是否要转交；点击不存，总要转交：审批随发起它的进程一起结束。
    async fn keep(&self, event: &Inbound) -> Result<Kept, ImError> {
        let Inbound::Message(message) = event else {
            return Ok(Kept::New);
        };
        let (key, record) = backlog::record(&self.platform, message);
        self.keeper
            .keep(key, &record)
            .await
            .map_err(|error| ImError::Transport(format!("cannot keep message {}: {error}", message.id)))
    }
}

/// 通道遇到问题但继续运行时调用的回调，传入发生的事，供运维人员查看：每次连接平台失败的尝试，
/// 以及它放弃了却没有让调用失败的事。
pub type ErrorReport = Arc<dyn Fn(&ImError) + Send + Sync>;

/// 通道调用或服务失败的原因。服务返回失败的通道的错误，以及它自己的错误：
/// 它拒绝的设置（例如两个通道用了同一个平台名），以及启动时读不出的存储。
#[derive(Debug, thiserror::Error)]
pub enum ImError {
    /// 平台或服务拒绝的设置或凭据；重试无济于事。
    #[error("configuration error: {0}")]
    Config(String),
    /// 平台连不上或拒绝了调用，或服务启动时读不出自己的存储；之后再试可能成功。
    #[error("{0}")]
    Transport(String),
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Mutex;

    use zx_util::sync::lock;

    use super::*;
    use crate::test_support::Full;
    use crate::{
        Addressee, ApprovalId, ChatId, ChatKind, Choice, EventKey, MemoryBacklog, MessageId, Received, SenderKind,
    };

    /// 某人在群里发的、@ 了机器人的消息 `id`。
    fn message(id: &str) -> Inbound {
        Inbound::Message(Received {
            id: MessageId(id.into()),
            at: Destination {
                chat: ChatId("C1".into()),
                thread: None,
            },
            chat_kind: ChatKind::Group,
            addressee: Addressee::Bot,
            sender: UserId("U1".into()),
            sender_kind: SenderKind::Person,
            text: "hello".into(),
            images: Vec::new(),
            picked: None,
        })
    }

    /// 新消息都存入了、却报错的 backlog，像提交了但回应没有及时到达的数据库。
    #[derive(Default)]
    struct Unanswered(MemoryBacklog);

    #[async_trait]
    impl Backlog for Unanswered {
        async fn keep(&self, key: &EventKey, record: &str) -> Result<Kept, String> {
            match self.0.keep(key, record).await? {
                Kept::New => Err("took longer than 30 seconds".into()),
                Kept::Again => Ok(Kept::Again),
            }
        }

        async fn amend(&self, key: &EventKey, record: &str) -> Result<(), String> {
            self.0.amend(key, record).await
        }

        async fn complete(&self, key: &EventKey) -> Result<(), String> {
            self.0.complete(key).await
        }

        async fn pending(&self) -> Result<Vec<Result<(EventKey, String), String>>, String> {
            self.0.pending().await
        }
    }

    /// 每条消息最多 `max` 个字符时，`text` 拆成的各条。
    fn parts(mut text: &str, max: usize) -> Vec<&str> {
        let mut parts = Vec::new();
        while !text.is_empty() {
            let (part, rest) = split_text(text, max, |_| 1);
            parts.push(part);
            text = rest;
        }
        parts
    }

    #[test]
    fn a_split_prefers_the_last_line_break_of_the_part() {
        assert_eq!(parts("aaaa\nbbbb", 7), ["aaaa\n", "bbbb"]);
        // 在前一半里换行会让一段太短；硬切。
        assert_eq!(parts("a\nbbbbbbb", 6), ["a\nbbbb", "bbb"]);
    }

    #[test]
    fn a_split_keeps_code_and_tables_whole_when_it_can() {
        // 空行好过后面的换行。
        assert_eq!(parts("aaaaa\n\n|b|\n|c|", 12), ["aaaaa\n\n", "|b|\n|c|"]);
        // 代码块外的换行好过里面更靠后的。
        assert_eq!(parts("aaaaaaaa\n```\nb\nc\n```", 16), ["aaaaaaaa\n", "```\nb\nc\n```"]);
        // 代码块自己就放不下时，断在里面的换行处。
        assert_eq!(parts("```\naaaa\nbbbb\n```", 10), ["```\naaaa\n", "bbbb\n```"]);
    }

    #[test]
    fn a_split_counts_characters_not_bytes() {
        assert_eq!(parts("界界界", 2), ["界界", "界"]);
    }

    #[tokio::test]
    async fn a_kept_message_is_passed_on_when_its_acknowledgement_cannot_be_sent() {
        let (events, mut passed) = mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(MemoryBacklog::default()));
        let on_error: ErrorReport = Arc::new(|error: &ImError| panic!("{error}"));

        let first = inlet
            .deliver(vec![message("m1")], &on_error, async { Err("closed") })
            .await;

        assert_eq!(first, Err("closed"));
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), message("m1"))));
        // 平台会再次投递没有确认的内容：那时它已被认出，不会再转交一次，
        // 所以第一次投递是它到达服务的唯一途径。
        let again = inlet.deliver(vec![message("m1")], &on_error, async { Ok::<(), &str>(()) });
        assert_eq!(again.await, Ok(()));
        assert!(passed.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_delivery_with_a_message_that_cannot_be_kept_is_reported_and_not_acknowledged() {
        let (events, mut passed) = mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(Full));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&reports);
        let on_error: ErrorReport = Arc::new(move |error: &ImError| lock(&seen).push(error.to_string()));
        let click = Inbound::Decision {
            at: Destination {
                chat: ChatId("C1".into()),
                thread: None,
            },
            user: UserId("U1".into()),
            approval: ApprovalId("A1".into()),
            choice: Choice::Deny,
        };
        let acknowledged = Cell::new(false);
        let acknowledge = async {
            acknowledged.set(true);
            Ok::<(), &str>(())
        };

        let delivered = inlet.deliver(vec![message("m1"), click.clone()], &on_error, acknowledge);

        assert_eq!(delivered.await, Ok(()));
        assert!(!acknowledged.get(), "an acknowledgement was sent");
        assert_eq!(*lock(&reports), ["cannot keep message m1: no space left on device"]);
        // 同一次投递中的其余内容照常转交。
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), click)));
        assert!(passed.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_message_kept_without_an_answer_is_passed_on_when_it_is_delivered_again() {
        let (events, mut passed) = mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(Unanswered::default()));
        let on_error: ErrorReport = Arc::new(|_: &ImError| {});
        let deliver = || inlet.deliver(vec![message("m1")], &on_error, async { Ok::<(), &str>(()) });

        deliver().await.unwrap();
        assert!(passed.try_recv().is_err(), "whether it was kept is not known");
        deliver().await.unwrap();
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), message("m1"))));
        // 从此与其他消息一样：再投递时认得它。
        deliver().await.unwrap();
        assert!(passed.try_recv().is_err());
    }
}
