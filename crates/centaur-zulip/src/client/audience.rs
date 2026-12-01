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
    members: Option<Vec<UserId>>,
    direct_subgroup_ids: Option<Vec<u64>>,
    can_join_group: Option<GroupSetting>,
    deactivated: Option<bool>,
}

#[derive(Deserialize)]
struct Account {
    user_id: UserId,
    is_guest: Option<bool>,
    role: u16,
    is_active: bool,
}

fn internal_system_group(group: &Group) -> bool {
    group.is_system_group
        && matches!(
            group.name.as_str(),
            "role:nobody"
                | "role:owners"
                | "role:administrators"
                | "role:moderators"
                | "role:fullmembers"
                | "role:members"
        )
}

// Resolve explicit users and built-in roles from the authoritative directory.
// A named custom group is verifiable here when its direct membership,
// subgroups and its own self-join rule can all be proved internal.
fn internal_setting(
    setting: &GroupSetting,
    accounts: &HashMap<UserId, bool>,
    groups: &HashMap<u64, Group>,
    allow_custom: bool,
) -> bool {
    let known_users = |users: &[UserId]| users.iter().all(|id| accounts.get(id) == Some(&true));
    let known_system_groups = |ids: &[u64]| {
        ids.iter()
            .all(|id| groups.get(id).is_some_and(internal_system_group))
    };
    match setting {
        GroupSetting::Inline {
            direct_members,
            direct_subgroups,
        } => {
            known_users(direct_members)
                && direct_subgroups.iter().all(|id| {
                    internal_setting(&GroupSetting::Named(*id), accounts, groups, allow_custom)
                })
        }
        GroupSetting::Named(id) => {
            let Some(group) = groups.get(id) else {
                return false;
            };
            if group.is_system_group {
                return internal_system_group(group);
            }
            allow_custom
                && group.deactivated != Some(true)
                && group.members.as_deref().is_some_and(known_users)
                && group
                    .direct_subgroup_ids
                    .as_deref()
                    .is_some_and(known_system_groups)
                && group
                    .can_join_group
                    .as_ref()
                    .is_some_and(|join| internal_setting(join, accounts, groups, false))
        }
    }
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
        let group_list: Groups = self.call(self.request(Method::GET, "user_groups")).await?;
        let mut groups = HashMap::new();
        for group in group_list.user_groups {
            if groups.insert(group.id, group).is_some() {
                return Ok(false);
            }
        }
        let users: Users = self.call(self.request(Method::GET, "users")).await?;
        let mut accounts = HashMap::with_capacity(users.members.len());
        for user in users.members {
            let internal = user.is_active
                && user.is_guest != Some(true)
                && matches!(user.role, 100 | 200 | 300 | 400);
            if accounts.insert(user.user_id, internal).is_some() {
                return Ok(false);
            }
        }
        if !internal_setting(&stream.can_subscribe_group, &accounts, &groups, true) {
            return Ok(false);
        }
        // Fetch the complete membership last. A subscriber missing from the
        // directory (including a newly created account) must deny access.
        let members: Subscribers = self
            .call(self.request(Method::GET, &format!("{path}/members")))
            .await?;
        Ok(members
            .subscribers
            .iter()
            .all(|id| accounts.get(id) == Some(&true)))
    }
}
