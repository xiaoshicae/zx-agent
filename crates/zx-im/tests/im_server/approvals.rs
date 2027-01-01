//! 审批：卡片、审批人或其他人的点击、无人回应的审批、卡片之后的回答，以及每次审批的记录。

use zx_util::time::now_ms;

use super::*;

#[tokio::test]
async fn an_answer_that_cannot_be_posted_below_a_card_takes_the_place_of_the_status() {
    let mut h = start(Setup {
        refused: Some("finished".into()),
        ..answering(vec![echo_call(), FauxStep::text("finished")])
    });
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, Some(APPROVER), ApprovalResult::AllowOnce).await;
    // 在卡片下面尝试，在那里被拒绝。
    h.posted(&thread("m1"), "finished").await;
    h.updated(&status, "finished").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_status_that_cannot_be_replaced_leaves_the_answer_below_the_card_as_the_last_message() {
    let mut h = start(Setup {
        updates: Updates::Refused,
        ..answering(vec![echo_call(), FauxStep::text("finished")])
    });
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, Some(APPROVER), ApprovalResult::AllowOnce).await;
    h.posted(&thread("m1"), "finished").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    // “回答在下面”没有另发：它会落到回答下面。
    let (sent, _) = h.stop_and_take().await;
    assert_eq!(sent, []);
}

#[tokio::test]
async fn an_answer_after_a_card_that_the_run_goes_on_from_is_posted_below_the_card() {
    let gate = Gate::new();
    let mut h = start(Setup {
        answer_gate: Some(gate.clone()),
        ..answering(vec![
            echo_call(),
            FauxStep::text("first answer"),
            FauxStep::text("second answer"),
        ])
    });
    h.say("m1", None, "run echo").await;
    let first = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, Some(APPROVER), ApprovalResult::AllowOnce).await;
    gate.reached().await;
    h.say("m2", Some("m1"), "and one more thing").await;
    h.acknowledged(&thread("m1"), "m2").await;
    gate.release.cancel();
    h.posted(&thread("m1"), "first answer").await;
    h.updated(&first, h.replies.answer_below.clone()).await;
    // 新的状态消息在卡片之后：下一个回答替换它。
    h.answered(&thread("m1"), "second answer").await;
    h.stop().await.unwrap();
}

#[tokio::test]
async fn the_approval_record_has_the_time_it_ended_not_when_its_card_closed() {
    let release = CancellationToken::new();
    let mut h = start(Setup {
        updates: Updates::Held(release.clone()),
        ..answering(vec![echo_call(), FauxStep::text("finished")])
    });
    h.say("m1", None, "run echo").await;
    h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    match h.next().await {
        Sent::Closed { posted, .. } => assert_eq!(posted, card),
        other => panic!("expected the card to close, got {other:?}"),
    }
    // 卡片要等放行后才关闭，比审批结束晚一会儿：长到时钟足以区分这两个时刻。
    tokio::time::sleep(Duration::from_millis(20)).await;
    let closing = now_ms();
    release.cancel();
    match h.event().await {
        ServerEvent::Approval(record) => assert!(
            record.ended_ms < closing,
            "ended at {}, not before the card closed at {closing}",
            record.ended_ms
        ),
        other => panic!("expected the approval record, got {other:?}"),
    }
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_approver_allows_a_call_and_the_card_shows_the_decision() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("finished")]));
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.click("m1", APPROVER, &id, Choice::AllowOnce).await;
    h.closed(&card, Some(APPROVER), ApprovalResult::AllowOnce).await;
    h.posted(&thread("m1"), "finished").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    assert_eq!(h.sessions.echo.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.requests()[1],
        ["user:U-asker: run echo", "assistant:calls[c1]", "tool:c1=done"]
    );
    match h.event().await {
        ServerEvent::Approval(record) => {
            assert_eq!(
                (
                    record.tool_call_id.as_str(),
                    record.tool.as_str(),
                    record.approval_id,
                    record.user,
                    record.result
                ),
                (
                    "c1",
                    "echo",
                    Some(id),
                    Some(UserId(APPROVER.into())),
                    ApprovalResult::AllowOnce
                )
            );
            assert!(record.ended_ms > 0);
        }
        other => panic!("expected the approval record, got {other:?}"),
    }
    h.stop().await.unwrap();
}

#[tokio::test]
async fn someone_who_is_not_an_approver_is_told_so_once_per_card() {
    let mut h = start(answering(vec![echo_call(), FauxStep::text("not run")]));
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (id, card) = h.card(&thread("m1")).await;
    h.click("m1", OTHER, &id, Choice::AllowOnce).await;
    h.posted(&thread("m1"), h.replies.not_approver.clone()).await;

    // 再次点击，或平台重投。
    h.click("m1", OTHER, &id, Choice::AllowOnce).await;
    h.click("m1", APPROVER, &id, Choice::Deny).await;

    // 接下来是决定，而不是再回复一次。
    h.closed(&card, Some(APPROVER), ApprovalResult::Denied).await;
    h.posted(&thread("m1"), "not run").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    assert_eq!(h.sessions.echo.calls.load(Ordering::SeqCst), 0);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn an_unanswered_approval_times_out_and_its_card_says_so() {
    let mut h = start(Setup {
        approval_timeout: Duration::from_millis(50),
        ..answering(vec![echo_call(), FauxStep::text("gave up")])
    });
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    let (_, card) = h.card(&thread("m1")).await;
    h.closed(&card, None, ApprovalResult::TimedOut).await;
    h.posted(&thread("m1"), "gave up").await;
    h.updated(&status, h.replies.answer_below.clone()).await;
    assert_eq!(h.sessions.echo.calls.load(Ordering::SeqCst), 0);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_call_whose_card_cannot_be_posted_is_denied_and_the_model_is_told_why() {
    let mut h = start(Setup {
        refused: Some("echo".into()),
        ..answering(vec![echo_call(), FauxStep::text("not run")])
    });
    h.say("m1", None, "run echo").await;
    let status = h.posted(&thread("m1"), h.replies.working.clone()).await;
    h.card(&thread("m1")).await;
    // 状态消息之后没有卡片，所以回答替换它。
    h.updated(&status, "not run").await;
    assert_eq!(h.sessions.echo.calls.load(Ordering::SeqCst), 0);
    let told = h.requests()[1].join("\n");
    assert!(
        told.contains("cannot post the approval request: card refused"),
        "{told}"
    );
    // 运维人员也要知道：应用缺少发卡片的权限时，每个要审批的调用都会这样被拒。
    match h.event().await {
        ServerEvent::Failed { key, error } => {
            assert_eq!(key, Some(self::key("m1")));
            assert!(error.contains("card refused"), "{error}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    h.stop().await.unwrap();
}
