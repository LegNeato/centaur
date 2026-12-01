//! Decide whether a channel can receive internal repository information using
//! the current channel and users in the configured Zulip realm.

use std::collections::HashMap;

use reqwest::Method;
use serde::Deserialize;

use super::{ChannelId, UserId, ZulipClient, ZulipError};

#[derive(Deserialize)]
struct Channel {
    stream_id: ChannelId,
    invite_only: bool,
    is_web_public: bool,
    is_archived: bool,
    can_subscribe_group: GroupSetting,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GroupSetting {
    Named(u64),
    Inline {
        direct_members: Vec<UserId>,
        direct_subgroups: Vec<u64>,
    },
}

#[derive(Deserialize)]
struct Group {
    id: u64,
    name: String,
    is_system_group: bool,
}

#[derive(Deserialize)]
struct Account {
    user_id: UserId,
    is_guest: bool,
    role: u16,
    is_active: bool,
}

impl ZulipClient {
    /// Return true only for a verified, active, organization-public channel
    /// with neither guest self-subscription nor any guest in its audience.
    /// A caller must deny access when a lookup fails.
    pub async fn internal_github_channel(&self, channel_id: ChannelId) -> Result<bool, ZulipError> {
        #[derive(Deserialize)]
        struct ChannelResponse {
            stream: Channel,
        }
        #[derive(Deserialize)]
        struct Groups {
            user_groups: Vec<Group>,
        }
        #[derive(Deserialize)]
        struct Subscribers {
            subscribers: Vec<UserId>,
        }
        #[derive(Deserialize)]
        struct Users {
            members: Vec<Account>,
        }

        let path = format!("streams/{channel_id}");
        let ChannelResponse { stream } = self.call(self.request(Method::GET, &path)).await?;
        if stream.stream_id != channel_id
            || stream.invite_only
            || stream.is_web_public
            || stream.is_archived
        {
            return Ok(false);
        }
        let no_self_subscription = match stream.can_subscribe_group {
            GroupSetting::Named(id) => {
                let groups: Groups = self.call(self.request(Method::GET, "user_groups")).await?;
                groups.user_groups.iter().any(|group| {
                    group.id == id && group.is_system_group && group.name == "role:nobody"
                })
            }
            GroupSetting::Inline {
                direct_members,
                direct_subgroups,
            } => direct_members.is_empty() && direct_subgroups.is_empty(),
        };
        if !no_self_subscription {
            return Ok(false);
        }
        let users: Users = self.call(self.request(Method::GET, "users")).await?;
        // Fetch the complete membership last. A subscriber missing from the
        // directory (including a newly created account) must deny access.
        let members: Subscribers = self
            .call(self.request(Method::GET, &format!("{path}/members")))
            .await?;
        let mut accounts = HashMap::with_capacity(users.members.len());
        for user in users.members {
            let internal =
                user.is_active && !user.is_guest && matches!(user.role, 100 | 200 | 300 | 400);
            if accounts.insert(user.user_id, internal).is_some() {
                return Ok(false);
            }
        }
        Ok(members
            .subscribers
            .iter()
            .all(|id| accounts.get(id) == Some(&true)))
    }
}
