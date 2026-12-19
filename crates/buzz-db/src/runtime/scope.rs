//! The data a store call touches.

use buzz_core::CommunityId;
use nostr::PublicKey;
use uuid::Uuid;

/// The channel id of a community's home: the rows that belong to the
/// community but to no channel.
///
/// It is the all-zero UUID. Channel creation rejects it, so no real channel
/// should use it. An outbox [`Scope::Home`] key uses it as its channel part.
pub const HOME_CHANNEL_ID: Uuid = Uuid::nil();

/// A stored `channel_id` as the rest of the code sees it: `None` for a row
/// with no channel.
///
/// Channel-less rows in `events`, `event_mentions` and the moderation tables
/// store either NULL (older rows) or [`HOME_CHANNEL_ID`]. Both read as `None`,
/// so callers keep one representation while the stored one changes.
pub fn channel_from_db(channel_id: Option<Uuid>) -> Option<Uuid> {
    channel_id.filter(|id| *id != HOME_CHANNEL_ID)
}

/// SQL that matches a channel-less row on `{column}`: NULL or
/// [`HOME_CHANNEL_ID`]. For `QueryBuilder` callers; static queries spell the
/// same test inline.
pub(crate) fn channel_less_sql(column: &str) -> String {
    format!("({column} IS NULL OR {column} = '00000000-0000-0000-0000-000000000000'::uuid)")
}

/// The data a store call touches.
///
/// A store call names one scope, so the caller states which rows it reads or
/// writes. Each scope maps to one key, to an explicit list of keys, or to the
/// whole community:
///
/// | Scope | Rows | Key |
/// |---|---|---|
/// | [`Scope::Channel`] | One channel's rows: events, thread metadata, reactions, read state, channel membership | community + channel |
/// | [`Scope::User`] | One user's index rows in a community: mentions, notices, "my channels" | community + pubkey |
/// | [`Scope::Home`] | Small community-wide rows that are listed together: roster, bans, invites, tokens, channel-less events | community + [`HOME_CHANNEL_ID`] |
/// | [`Scope::Channels`] | An explicit list of channels, such as a REQ over the viewer's readable channels | the listed channel keys |
/// | [`Scope::Community`] | Rows in any channel of the community, found without a channel key: an unpinned query, a bulk scan, a cross-channel cleanup | every key in the community |
/// | [`Scope::Fleet`] | Operator and background work across communities | none; the call reads every community |
///
/// [`Scope::Home`] and [`Scope::Community`] are different. A home call
/// touches one key. A community call touches every key in the community, so
/// it is the list of calls that still need work before the data can be split
/// by channel.
///
/// A write transaction ([`crate::AdmittedTx`]) takes a [`WriteScope`], which
/// has no variant for [`Scope::Channels`] or [`Scope::Fleet`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// One channel in a community.
    Channel(CommunityId, Uuid),
    /// One user's rows in a community.
    User(CommunityId, PublicKey),
    /// The community's home: rows with no channel.
    Home(CommunityId),
    /// An explicit list of channels in a community.
    Channels(CommunityId, Vec<Uuid>),
    /// Rows in any channel of a community, found without a channel key.
    Community(CommunityId),
    /// Work across communities.
    Fleet,
}

impl Scope {
    /// The key for a store call pinned to a real channel.
    pub(crate) fn channel_key(&self) -> crate::Result<(CommunityId, Uuid)> {
        match self {
            Self::Channel(community, channel) if !channel.is_nil() => Ok((*community, *channel)),
            _ => Err(crate::DbError::InvalidData(
                "expected a channel scope".into(),
            )),
        }
    }

    /// The tenant key for a lookup by a row ID that already fixes its scope.
    pub(crate) fn community_key(&self) -> crate::Result<CommunityId> {
        self.community()
            .ok_or_else(|| crate::DbError::InvalidData("expected a community scope".into()))
    }

    /// The key for community-wide directories and other home data.
    pub(crate) fn home_key(&self) -> crate::Result<CommunityId> {
        match self {
            Self::Home(community) => Ok(*community),
            _ => Err(crate::DbError::InvalidData("expected a home scope".into())),
        }
    }

    /// The exact user key for a user-scoped store operation.
    pub(crate) fn user_key(&self) -> crate::Result<(CommunityId, PublicKey)> {
        match self {
            Self::User(community, pubkey) => Ok((*community, *pubkey)),
            _ => Err(crate::DbError::InvalidData("expected a user scope".into())),
        }
    }

    /// The community key for operations spanning its users and channels.
    pub(crate) fn whole_community_key(&self) -> crate::Result<CommunityId> {
        match self {
            Self::Community(community) => Ok(*community),
            _ => Err(crate::DbError::InvalidData(
                "expected a whole-community scope".into(),
            )),
        }
    }

    /// Require an explicitly fleet-wide store operation.
    pub(crate) fn fleet_key(&self) -> crate::Result<()> {
        match self {
            Self::Fleet => Ok(()),
            _ => Err(crate::DbError::InvalidData("expected a fleet scope".into())),
        }
    }

    /// Convert a channel-specific outbox scope to its community and optional channel.
    pub(crate) fn channel_or_home_key(&self) -> crate::Result<(CommunityId, Option<Uuid>)> {
        match self {
            Self::Channel(community, channel) if *channel != HOME_CHANNEL_ID => {
                Ok((*community, Some(*channel)))
            }
            Self::Home(community) => Ok((*community, None)),
            _ => Err(crate::DbError::InvalidData(
                "expected a channel or home scope".into(),
            )),
        }
    }

    /// Select the channel scope, or the home scope for a channel-less item.
    pub fn channel_or_home(community: CommunityId, channel: Option<Uuid>) -> Self {
        match channel {
            Some(channel) => Self::Channel(community, channel),
            None => Self::Home(community),
        }
    }

    /// The community this scope is inside, or `None` for [`Scope::Fleet`].
    pub fn community(&self) -> Option<CommunityId> {
        match self {
            Self::Channel(community, _)
            | Self::User(community, _)
            | Self::Home(community)
            | Self::Channels(community, _)
            | Self::Community(community) => Some(*community),
            Self::Fleet => None,
        }
    }
}

/// The scope of a write transaction ([`crate::AdmittedTx`]).
///
/// A write transaction writes inside one community, so this type has no
/// [`Scope::Fleet`] variant. It has no [`Scope::Channels`] variant either: a
/// list of channels is a read fan-out, not one write.
/// [`WriteScope::Community`] is for a write that touches more than one
/// channel, such as a cleanup.
///
/// These do not compile:
///
/// ```compile_fail
/// let _ = buzz_db::WriteScope::Fleet;
/// ```
///
/// ```compile_fail
/// let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::nil());
/// let _ = buzz_db::WriteScope::Channels(community, vec![]);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WriteScope {
    /// One channel in a community.
    Channel(CommunityId, Uuid),
    /// One user's rows in a community.
    User(CommunityId, PublicKey),
    /// The community's home: rows with no channel.
    Home(CommunityId),
    /// Rows in more than one channel of a community.
    Community(CommunityId),
}

impl WriteScope {
    /// The community this write is inside.
    pub fn community(&self) -> CommunityId {
        match self {
            Self::Channel(community, _)
            | Self::User(community, _)
            | Self::Home(community)
            | Self::Community(community) => *community,
        }
    }
}

impl From<WriteScope> for Scope {
    fn from(scope: WriteScope) -> Self {
        match scope {
            WriteScope::Channel(community, channel) => Self::Channel(community, channel),
            WriteScope::User(community, pubkey) => Self::User(community, pubkey),
            WriteScope::Home(community) => Self::Home(community),
            WriteScope::Community(community) => Self::Community(community),
        }
    }
}

impl From<CommunityId> for WriteScope {
    fn from(community: CommunityId) -> Self {
        Self::Community(community)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn community_is_set_for_every_scope_except_fleet() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        for scope in [
            Scope::Channel(community, channel),
            Scope::User(community, pubkey),
            Scope::Home(community),
            Scope::Channels(community, vec![channel]),
            Scope::Community(community),
        ] {
            assert_eq!(scope.community(), Some(community), "{scope:?}");
        }
        assert_eq!(Scope::Fleet.community(), None);
    }

    #[test]
    fn write_scope_converts_to_the_same_scope() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        for (write, scope) in [
            (
                WriteScope::Channel(community, channel),
                Scope::Channel(community, channel),
            ),
            (
                WriteScope::User(community, pubkey),
                Scope::User(community, pubkey),
            ),
            (WriteScope::Home(community), Scope::Home(community)),
            (
                WriteScope::Community(community),
                Scope::Community(community),
            ),
        ] {
            assert_eq!(write.community(), community, "{write:?}");
            assert_eq!(Scope::from(write), scope);
        }
    }

    #[test]
    fn home_channel_id_is_the_all_zero_uuid() {
        assert_eq!(HOME_CHANNEL_ID.as_bytes(), &[0u8; 16]);
    }

    #[test]
    fn channel_from_db_reads_null_and_home_as_no_channel() {
        let channel = Uuid::new_v4();
        assert_eq!(channel_from_db(None), None);
        assert_eq!(channel_from_db(Some(HOME_CHANNEL_ID)), None);
        assert_eq!(channel_from_db(Some(channel)), Some(channel));
    }

    #[test]
    fn channel_sql_spells_the_home_channel_id() {
        let home = HOME_CHANNEL_ID.hyphenated().to_string();
        assert!(channel_less_sql("e.channel_id").contains(&home));
    }
}
