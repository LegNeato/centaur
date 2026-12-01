use super::*;

#[tokio::test]
async fn an_unapproved_conversation_gets_no_answer_and_no_reaction() {
    let trigger = mention(10);
    let bot = bot(
        FakeZulip::default().with_messages([trigger.clone()]),
        FakeSessions::default().with_create_error(ClientError::api(
            StatusCode::FORBIDDEN,
            r#"{"error":"forbidden","code":"session_principal_not_preapproved"}"#.to_owned(),
        )),
    );

    bot.handle(trigger).await;

    assert!(bot.zulip.sent().is_empty());
    assert!(bot.zulip.reactions(10.into()).is_empty());
    assert!(bot.sessions.executed().is_empty());
}

#[tokio::test]
async fn a_formerly_internal_session_cannot_resume_in_a_guest_channel() {
    let trigger = mention(10);
    let bot = bot(
        FakeZulip::default().with_messages([trigger.clone()]),
        FakeSessions::default().with_github_access(),
    );
    bot.handle(trigger).await;
    assert!(bot.sessions.executed().is_empty());
    assert!(bot.zulip.sent().is_empty());
}

#[tokio::test]
async fn a_guest_joining_during_execution_blocks_the_final_answer() {
    let trigger = mention(10);
    let bot = bot(
        FakeZulip::default()
            .with_messages([trigger.clone()])
            .with_github_audiences([true, false]),
        FakeSessions::default().with_github_access(),
    );
    bot.handle(trigger).await;
    assert_eq!(bot.sessions.executed().len(), 1);
    assert!(bot.zulip.sent().is_empty());
}
