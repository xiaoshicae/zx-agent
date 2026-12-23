//! 消息中的图片：机器人要回答的消息会下载图片并调整到合适大小，用不了时在正文里写出名字；
//! 它不回答的消息只写出名字。

use zx_ai::{Image, UserMessage};

use super::*;

/// `width` 乘 `height` 个黑色像素的 PNG。
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::DynamicImage::new_rgb8(width, height)
        .write_to(std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .unwrap();
    bytes
}

/// 平台以 `key` 保存的图片，名为 `name`。
fn attached(key: &str, name: &str) -> ImageRef {
    ImageRef {
        key: key.into(),
        name: name.into(),
    }
}

/// 附带 `images` 的 `message`。
fn with_images(mut message: Inbound, attached: Vec<ImageRef>) -> Inbound {
    if let Inbound::Message(message) = &mut message {
        message.images = attached;
    }
    message
}

/// 模型第 `index` 个请求中最后一条用户消息的文本与图片。
fn asked(h: &Harness, index: usize) -> (String, Vec<Image>) {
    let requests = h.sessions.provider.requests();
    let last = requests[index].messages.iter().rev().find_map(|message| match message {
        Message::User(UserMessage { content, images, .. }) => Some((content.clone(), images.clone())),
        _ => None,
    });
    last.expect("the request asks something")
}

#[tokio::test]
async fn the_images_of_a_message_the_bot_answers_reach_the_model() {
    let mut h = start(Setup {
        steps: vec![FauxStep::text("a black square")],
        images: HashMap::from([("k1".to_string(), Ok(png(2, 2)))]),
        ..Setup::default()
    });
    let said = message(CHAT, "m1", None, "what is this?");
    h.inject
        .send(with_images(said, vec![attached("k1", "shot.png")]))
        .await
        .unwrap();
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("a black square")).await;

    let (content, images) = asked(&h, 0);
    assert_eq!(content, "U-asker: what is this?");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].mime_type, "image/png");
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_image_that_cannot_be_used_is_named_in_the_text_and_reported() {
    let mut h = start(Setup {
        steps: vec![FauxStep::text("no picture")],
        images: HashMap::from([
            ("k1".to_string(), Err("HTTP 403".to_string())),
            ("k2".to_string(), Ok(b"not an image".to_vec())),
        ]),
        ..Setup::default()
    });
    let said = message(CHAT, "m1", None, "look");
    let images = vec![attached("k1", "shot.png"), attached("k2", "notes.png")];
    h.inject.send(with_images(said, images)).await.unwrap();
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("no picture")).await;

    let (content, images) = asked(&h, 0);
    assert_eq!(
        content,
        "U-asker: look\n[image shot.png could not be used: cannot fetch it: HTTP 403]\n\
         [image notes.png could not be used: not a PNG, JPEG, GIF or WebP image]"
    );
    assert!(images.is_empty());
    match h.event().await {
        ServerEvent::Failed { error, .. } => {
            assert_eq!(error, "image shot.png of message m1: cannot fetch it: HTTP 403");
        }
        other => panic!("expected the failed fetch, got {other:?}"),
    }
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_message_gives_the_model_at_most_four_images() {
    let mut h = start(Setup {
        steps: vec![FauxStep::text("five")],
        images: (1..=5).map(|n| (format!("k{n}"), Ok(png(1, 1)))).collect(),
        ..Setup::default()
    });
    let images = (1..=5)
        .map(|n| attached(&format!("k{n}"), &format!("{n}.png")))
        .collect();
    h.inject
        .send(with_images(message(CHAT, "m1", None, "all of them"), images))
        .await
        .unwrap();
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("five")).await;

    let (content, images) = asked(&h, 0);
    assert_eq!(images.len(), 4);
    assert!(
        content.ends_with("\n[image 5.png could not be used: the bot takes at most 4 images of a message]"),
        "{content}"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_image_larger_than_the_bot_fetches_is_refused() {
    let mut h = start(Setup {
        steps: vec![FauxStep::text("too large")],
        images: HashMap::from([("k1".to_string(), Ok(vec![0; 20 * 1024 * 1024 + 1]))]),
        ..Setup::default()
    });
    h.inject
        .send(with_images(
            message(CHAT, "m1", None, "huge"),
            vec![attached("k1", "big.png")],
        ))
        .await
        .unwrap();
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("too large")).await;

    let (content, images) = asked(&h, 0);
    assert!(images.is_empty());
    assert_eq!(
        content,
        "U-asker: huge\n[image big.png could not be used: cannot fetch it: the file is larger than 20971520 bytes]"
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_images_of_a_message_the_bot_does_not_answer_are_only_named() {
    let mut h = start(Setup {
        steps: vec![FauxStep::text("one"), FauxStep::text("two")],
        images: HashMap::from([("k1".to_string(), Ok(png(1, 1)))]),
        ..Setup::default()
    });
    let working: Post = text(&h.replies.working);
    h.say("m1", None, "first").await;
    let status = h.posted(&thread("m1"), working.clone()).await;
    h.updated(&status, text("one")).await;
    // 别人在线程里发了一张图，给其他人看。
    let heard = group_message(CHAT, "m2", Some("m1"), OTHER, Addressee::Others, "mine");
    h.inject
        .send(with_images(heard, vec![attached("k1", "theirs.png")]))
        .await
        .unwrap();
    h.say("m3", Some("m1"), "and now?").await;
    let status = h.posted(&thread("m1"), working).await;
    h.updated(&status, text("two")).await;

    assert!(
        h.requests()[1].contains(&"user:U-other: mine\n[image theirs.png not shown]".to_string()),
        "{:?}",
        h.requests()[1]
    );
    let requests = h.sessions.provider.requests();
    let fetched: usize = requests[1]
        .messages
        .iter()
        .map(|message| match message {
            Message::User(UserMessage { images, .. }) => images.len(),
            _ => 0,
        })
        .sum();
    assert_eq!(fetched, 0, "nothing is fetched for a message the bot does not answer");
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_message_whose_images_are_fetched_when_the_server_stops_waits_for_the_next_start() {
    let gate = Gate::disarmed();
    let mut h = start(Setup {
        steps: vec![FauxStep::text("one")],
        images: HashMap::from([("k1".to_string(), Ok(png(2, 2)))]),
        platform_gate: Some(gate.clone()),
        ..Setup::default()
    });
    h.say("m1", None, "first").await;
    let status = h.posted(&thread("m1"), text(&h.replies.working)).await;
    h.updated(&status, text("one")).await;
    gate.arm();
    let said = message(CHAT, "m2", Some("m1"), "what is this?");
    h.inject
        .send(with_images(said, vec![attached("k1", "shot.png")]))
        .await
        .unwrap();
    gate.entered.notified().await;
    h.cancel.cancel();
    gate.release.cancel();
    let backlog = h.backlog.clone();
    let (sent, _) = h.stop_and_take().await;
    assert!(sent.is_empty(), "work started after the stop: {sent:?}");
    assert_eq!(pending(&backlog).await, ["m2"]);
}
