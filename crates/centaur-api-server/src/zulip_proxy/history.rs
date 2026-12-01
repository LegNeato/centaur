use axum::{
    Json,
    extract::{Query, State},
};
use centaur_session_core::destination::{ZulipDestination, ZulipDirect, ZulipTopic};
use centaur_zulip::{MessageId, MessageRecipient, UserId, ZulipApi};
use serde::{Deserialize, Serialize};

use super::{bound_conversation, client, recipient, zulip_failure};
use crate::{ApiError, console::sandbox::SandboxContext, routes::AppState};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryQuery {
    before_message_id: Option<MessageId>,
    limit: Option<u32>,
}

impl HistoryQuery {
    fn page(&self) -> Result<(Option<MessageId>, u32), ApiError> {
        let limit = self.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err(ApiError::BadRequest(
                "limit must be between 1 and 100".to_owned(),
            ));
        }
        if self.before_message_id == Some(MessageId(0)) {
            return Err(ApiError::BadRequest(
                "before_message_id must be positive".to_owned(),
            ));
        }
        Ok((self.before_message_id, limit))
    }
}

#[derive(Serialize)]
pub(super) struct HistoryResponse {
    messages: Vec<HistoryMessage>,
}

#[derive(Serialize)]
struct HistoryMessage {
    id: MessageId,
    sender_id: UserId,
    sender_full_name: String,
    timestamp: u64,
    content: String,
}

pub(super) async fn read_messages(
    State(state): State<AppState>,
    context: SandboxContext,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<HistoryResponse>, ApiError> {
    let (before, limit) = query.page()?;
    let binding = bound_conversation(&state, &context).await?;
    let client = client()?;
    let bot = match &binding.1 {
        ZulipDestination::Topic(_) => None,
        ZulipDestination::Direct(_) => {
            Some(client.own_user().await.map_err(zulip_failure)?.user_id)
        }
    };
    let messages = client
        .conversation_messages(&recipient(&binding.1), before, limit)
        .await
        .map_err(zulip_failure)?;
    if messages.len() > limit as usize
        || messages.iter().any(|message| {
            !matches_audience(&message.recipient, &binding.1, bot)
                || before.is_some_and(|cursor| message.id >= cursor)
        })
        || messages.windows(2).any(|pair| pair[0].id >= pair[1].id)
    {
        return Err(ApiError::ServiceUnavailable(
            "Zulip returned an inconsistent conversation page".to_owned(),
        ));
    }
    // A warm sandbox may be reassigned while the upstream request is in flight.
    let live_proxy = centaur_console_db::find_console_proxy(
        &state.console_session_db()?,
        &context.claims.proxy_id,
    )
    .await?;
    if live_proxy != context.proxy || bound_conversation(&state, &context).await? != binding {
        return Err(ApiError::Forbidden(
            "the sandbox conversation changed".to_owned(),
        ));
    }
    Ok(Json(HistoryResponse {
        messages: messages
            .into_iter()
            .map(|message| HistoryMessage {
                id: message.id,
                sender_id: message.sender_id,
                sender_full_name: message.sender_full_name,
                timestamp: message.timestamp,
                content: message.content,
            })
            .collect(),
    }))
}

fn matches_audience(
    message: &MessageRecipient,
    destination: &ZulipDestination,
    bot: Option<UserId>,
) -> bool {
    match (message, destination) {
        (
            MessageRecipient::Topic {
                channel_id, topic, ..
            },
            ZulipDestination::Topic(expected),
        ) => &ZulipTopic::new(channel_id.0, topic) == expected,
        (MessageRecipient::Direct { participants }, ZulipDestination::Direct(expected)) => {
            let Some(bot) = bot else { return false };
            participants.iter().any(|user| user.id == bot)
                && ZulipDirect::new(
                    participants
                        .iter()
                        .filter(|user| user.id != bot)
                        .map(|user| user.id.0),
                )
                .as_ref()
                    == Some(expected)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_must_match_the_exact_topic_or_the_full_dm_membership() {
        let topic = |channel, name| MessageRecipient::Topic {
            channel_id: centaur_zulip::ChannelId(channel),
            channel_name: "channel".into(),
            topic: String::from(name),
        };
        let direct = |ids: &[u64]| MessageRecipient::Direct {
            participants: ids
                .iter()
                .map(|&id| centaur_zulip::Participant {
                    id: UserId(id),
                    full_name: String::new(),
                })
                .collect(),
        };
        let expected = ZulipDestination::Topic(ZulipTopic::new(1, "Tést"));
        assert!(matches_audience(&topic(1, "TÉST"), &expected, None));
        assert!(!matches_audience(&topic(2, "Tést"), &expected, None));
        assert!(!matches_audience(&topic(1, "other"), &expected, None));
        assert!(!matches_audience(
            &direct(&[9, 7]),
            &expected,
            Some(UserId(9))
        ));
        let expected = ZulipDestination::Direct(ZulipDirect::new([3, 7]).unwrap());
        for (ids, allowed) in [
            (&[9, 7, 3][..], true),
            (&[9, 7, 6][..], false),
            (&[9, 3, 7, 6][..], false),
            (&[3, 7][..], false),
            (&[9, 7][..], false),
        ] {
            assert_eq!(
                matches_audience(&direct(ids), &expected, Some(UserId(9))),
                allowed,
                "{ids:?}"
            );
        }
        assert!(!matches_audience(
            &topic(1, "Tést"),
            &expected,
            Some(UserId(9))
        ));
    }

    #[test]
    fn accepts_bounded_pages_and_rejects_caller_selected_destinations() {
        for (query, expected) in [
            ("", (None, 20)),
            ("before_message_id=7&limit=100", (Some(MessageId(7)), 100)),
        ] {
            assert_eq!(
                Query::<HistoryQuery>::try_from_uri(&format!("/?{query}").parse().unwrap())
                    .unwrap()
                    .page()
                    .unwrap(),
                expected
            );
        }
        for query in [
            "limit=0",
            "limit=101",
            "before_message_id=0",
            "limit=-1",
            "topic=x",
            "channel=42",
            "user_ids=7",
            "narrow=[]",
            "limit=1&limit=2",
        ] {
            let uri = format!("/?{query}").parse().unwrap();
            assert!(
                Query::<HistoryQuery>::try_from_uri(&uri)
                    .ok()
                    .and_then(|q| q.page().ok())
                    .is_none(),
                "{query}"
            );
        }
    }
}
