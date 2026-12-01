use std::{collections::HashMap, time::Duration};

use axum::http::StatusCode;
use centaur_session_core::{
    ThreadKey,
    destination::{ZulipDestination, ZulipDirect, ZulipTopic},
};
use centaur_zulip::{ChannelId, ErrorCode, Recipient, UserId, ZulipError};

use super::{
    ConfigError, client_from, file_message, markdown_link_text, recipient, zulip_destination,
    zulip_failure,
};
use crate::ApiError;

fn keys(keys: &[&str]) -> Vec<ThreadKey> {
    keys.iter()
        .map(|key| ThreadKey::parse(*key).unwrap())
        .collect()
}

fn api_error(status: StatusCode, code: ErrorCode) -> ZulipError {
    ZulipError::Api {
        status,
        code,
        message: "Message is too long".to_owned(),
        retry_after: None,
    }
}

mod destination {
    use super::*;

    #[test]
    fn the_one_zulip_conversation_of_the_sandbox_is_found() {
        let destination =
            zulip_destination(&keys(&["slack:C123:1.2", "zulip:channel:42:deploys"])).unwrap();
        assert_eq!(
            destination,
            ZulipDestination::Topic(ZulipTopic::new(42, "deploys"))
        );
    }

    #[test]
    fn a_sandbox_without_a_zulip_conversation_is_refused() {
        for thread_keys in [keys(&[]), keys(&["slack:C123:1.2", "zulip:dm:9,7"])] {
            assert!(
                matches!(zulip_destination(&thread_keys), Err(ApiError::Forbidden(_))),
                "{thread_keys:?}"
            );
        }
    }

    #[test]
    fn a_sandbox_with_two_zulip_conversations_is_refused() {
        let thread_keys = keys(&["zulip:channel:42:deploys", "zulip:dm:7"]);
        assert!(matches!(
            zulip_destination(&thread_keys),
            Err(ApiError::Forbidden(_))
        ));
    }

    #[tokio::test]
    async fn tool_host_and_unassigned_proxies_cannot_read_any_session() {
        let state = crate::AppState::unready(crate::auth::ApiAuthConfig::testing("test-secret"));
        for proxy in [
            None,
            Some(centaur_console_db::ConsoleProxy {
                id: 1,
                name: "test-sandbox".to_owned(),
                principal_id: None,
            }),
        ] {
            let context = crate::console::sandbox::SandboxContext {
                proxy,
                claims: serde_json::from_value(serde_json::json!({
                    "sandbox_id": "test-sandbox", "sub": "test-principal", "capabilities": ["zulip.proxy"]
                })).unwrap()
            };
            assert!(matches!(
                crate::zulip_proxy::bound_conversation(&state, &context).await,
                Err(ApiError::Forbidden(_))
            ));
        }
    }

    #[test]
    fn private_reads_require_one_thread_and_its_own_conversation_principal() {
        for candidates in [
            vec![],
            vec!["slack:C123:1.2"],
            vec!["zulip:channel:3:else", "slack:C123:1.2"],
            vec!["zulip:channel:3:first", "zulip:channel:3:second"],
        ] {
            assert!(crate::zulip_proxy::unique_conversation(&keys(&candidates)).is_none());
        }
        for (thread, kind, foreign_id, labels) in [
            (
                "zulip:channel:42:deploys",
                "zulip_channel",
                "zulip-channel-42",
                serde_json::json!({"zulip_channel_id":"42"}),
            ),
            (
                "zulip:dm:7",
                "zulip_user",
                "zulip-user-7",
                serde_json::json!({"zulip_user_id":"7"}),
            ),
            (
                "zulip:dm:7,9",
                "zulip_group_dm",
                "zulip-dm-7-9",
                serde_json::json!({"zulip_user_ids":"7,9"}),
            ),
        ] {
            let owned = keys(&[thread]);
            let (key, destination) = crate::zulip_proxy::unique_conversation(&owned).unwrap();
            assert_eq!(
                key.chat_destination().unwrap(),
                centaur_session_core::destination::ChatDestination::Zulip(destination)
            );
            let matches = crate::zulip_proxy::matches_zulip_principal;
            assert!(matches(key, kind, Some(foreign_id), &labels));
            assert!(!matches(key, "unrelated", Some(foreign_id), &labels));
            assert!(!matches(key, kind, Some("zulip-user-999"), &labels));
            assert!(!matches(
                key,
                kind,
                Some(foreign_id),
                &serde_json::json!({"zulip_user_ids":"7,80"})
            ));
        }
    }

    #[test]
    fn a_topic_and_a_direct_conversation_become_recipients() {
        assert_eq!(
            recipient(&ZulipDestination::Topic(ZulipTopic::new(42, "Deploys"))),
            Recipient::Topic {
                channel_id: ChannelId(42),
                topic: "deploys".to_owned(),
            }
        );
        assert_eq!(
            recipient(&ZulipDestination::Direct(ZulipDirect::new([9, 7]).unwrap())),
            Recipient::Direct {
                user_ids: vec![UserId(7), UserId(9)],
            }
        );
    }
}

mod file_messages {
    use super::*;

    #[test]
    fn link_text_escapes_brackets_and_backslashes() {
        assert_eq!(
            markdown_link_text("chart [v2]\\a.png"),
            "chart \\[v2\\]\\\\a.png"
        );
        assert_eq!(markdown_link_text("report.pdf"), "report.pdf");
    }

    #[test]
    fn a_comment_goes_above_the_link() {
        assert_eq!(
            file_message("a.png", "/user_uploads/2/a/b/a.png", Some(" The chart. ")),
            "The chart.\n\n[a.png](/user_uploads/2/a/b/a.png)"
        );
    }

    #[test]
    fn a_blank_or_missing_comment_leaves_only_the_link() {
        for comment in [None, Some(""), Some("  ")] {
            assert_eq!(
                file_message("a.png", "/user_uploads/2/a/b/a.png", comment),
                "[a.png](/user_uploads/2/a/b/a.png)"
            );
        }
    }
}

mod config {
    use super::*;

    const COMPLETE: [(&str, &str); 3] = [
        ("ZULIP_SITE", "https://chat.example.test"),
        ("ZULIP_EMAIL", "bot@example.test"),
        ("ZULIP_API_KEY", "key"),
    ];

    fn env(values: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let values: HashMap<_, _> = values.iter().copied().collect();
        move |name| values.get(name).map(|value| (*value).to_owned())
    }

    #[test]
    fn a_complete_environment_builds_a_client() {
        client_from(env(&COMPLETE)).unwrap();
    }

    #[test]
    fn each_missing_setting_is_named() {
        for missing in ["ZULIP_SITE", "ZULIP_EMAIL", "ZULIP_API_KEY"] {
            let values: Vec<_> = COMPLETE
                .into_iter()
                .filter(|(name, _)| *name != missing)
                .collect();
            let error = client_from(env(&values)).unwrap_err();
            assert!(
                matches!(error, ConfigError::Missing(name) if name == missing),
                "{error}"
            );
        }
    }

    #[test]
    fn a_site_that_is_not_a_url_is_rejected() {
        let mut values = COMPLETE;
        values[0].1 = "chat.example.test";
        let error = client_from(env(&values)).unwrap_err();
        assert!(matches!(error, ConfigError::InvalidSite(_)), "{error}");
    }
}

mod failures {
    use super::*;

    #[test]
    fn a_rejected_request_carries_the_zulip_reason() {
        let error = zulip_failure(api_error(StatusCode::BAD_REQUEST, ErrorCode::BadRequest));
        let ApiError::Unprocessable(message) = &error else {
            panic!("{error}");
        };
        assert!(message.contains("Message is too long"), "{message}");
        let error = zulip_failure(ZulipError::UnexpectedStatus {
            status: StatusCode::NOT_FOUND,
        });
        assert!(matches!(error, ApiError::Unprocessable(_)), "{error}");
    }

    #[test]
    fn a_file_over_the_server_limit_is_too_large() {
        let error = zulip_failure(ZulipError::UnexpectedStatus {
            status: StatusCode::PAYLOAD_TOO_LARGE,
        });
        assert!(matches!(error, ApiError::PayloadTooLarge(_)), "{error}");
    }

    #[test]
    fn a_rejected_bot_credential_is_not_a_fault_of_the_request() {
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            let error = zulip_failure(api_error(status, ErrorCode::Other));
            assert!(matches!(error, ApiError::ServiceUnavailable(_)), "{error}");
        }
    }

    #[test]
    fn a_rate_limit_names_the_wait() {
        let error = zulip_failure(ZulipError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: ErrorCode::RateLimitHit,
            message: "API usage exceeded rate limit".to_owned(),
            retry_after: Some(Duration::from_millis(2500)),
        });
        let ApiError::ServiceUnavailable(message) = &error else {
            panic!("{error}");
        };
        assert!(message.contains("Retry after 2 seconds"), "{message}");
    }

    #[test]
    fn a_server_error_is_unavailable() {
        let error = zulip_failure(ZulipError::UnexpectedStatus {
            status: StatusCode::BAD_GATEWAY,
        });
        assert!(matches!(error, ApiError::ServiceUnavailable(_)), "{error}");
    }
}
