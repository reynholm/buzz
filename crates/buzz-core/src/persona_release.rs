//! Signed wire data for the NIP-AP EVENT-RELEASE operation.

use nostr::{Event, EventId};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::kind::{event_kind_u32, KIND_DELETION, KIND_MANAGED_AGENT, KIND_PERSONA};

/// Tag distinguishing the two release modes in the replacement definition.
pub const RELEASE_TAG: &str = "release";
/// Tag binding an owner-only deletion to its signed release definition.
pub const RELEASE_REVISION_TAG: &str = "release-revision";
const EXPECTED_REVISION: &str = "expected-revision";
const DEFINITION_HASH: &str = "definition-revision-sha256";

/// A validated release envelope. Transport authority and signatures are checked
/// by the relay before using the parsed operation.
pub struct Release<'a> {
    /// Signed definition to store.
    pub definition: &'a Event,
    /// Exact assigned revision being released.
    pub expected: EventId,
    /// Exact instance to delete in the signed `one` mode.
    pub deletion: Option<InstanceDeletion<'a>>,
}

/// A deletion and the single live instance it authorizes retiring.
pub struct InstanceDeletion<'a> {
    /// Signed owner-only NIP-09 deletion.
    pub event: &'a Event,
    /// The instance's addressable key.
    pub key: &'a str,
    /// Required live ID for that key.
    pub expected: EventId,
}

/// Returns whether the event is a component reserved for EVENT-RELEASE.
pub fn is_component(event: &Event) -> bool {
    let marker = match event_kind_u32(event) {
        KIND_PERSONA => RELEASE_TAG,
        KIND_DELETION => RELEASE_REVISION_TAG,
        _ => return false,
    };
    event
        .tags
        .iter()
        .any(|tag| has_name(tag.as_slice(), marker))
}

fn has_name(tag: &[String], name: &str) -> bool {
    tag.first().is_some_and(|value| value == name)
}

fn tag_value<'a>(tags: impl Iterator<Item = &'a [String]>, name: &str) -> Option<&'a str> {
    let mut matches = tags.filter(|tag| has_name(tag, name));
    match (matches.next(), matches.next()) {
        (Some([_, value]), None) => Some(value),
        _ => None,
    }
}

fn value<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    tag_value(event.tags.iter().map(|tag| tag.as_slice()), name)
}

fn canonical_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn id(value: &str) -> Option<EventId> {
    if !canonical_hex(value) {
        return None;
    }
    EventId::from_hex(value).ok()
}

impl<'a> Release<'a> {
    /// Parse the two signed components and validate their structural bindings.
    pub fn parse(definition: &'a Event, deletion: Option<&'a Event>) -> Option<Self> {
        if event_kind_u32(definition) != KIND_PERSONA {
            return None;
        }
        let expected = id(value(definition, EXPECTED_REVISION)?)?;
        let deletion = match (value(definition, RELEASE_TAG)?, deletion) {
            ("empty", None) => None,
            ("one", Some(event)) => {
                if event_kind_u32(event) != KIND_DELETION
                    || event.pubkey != definition.pubkey
                    || !event.content.is_empty()
                    || event.tags.len() != 3
                    || id(value(event, RELEASE_REVISION_TAG)?)? != definition.id
                {
                    return None;
                }
                let address = value(event, "a")?;
                let prefix = format!("{KIND_MANAGED_AGENT}:{}:", definition.pubkey.to_hex());
                let key = address.strip_prefix(&prefix)?;
                if !canonical_hex(key) {
                    return None;
                }
                Some(InstanceDeletion {
                    event,
                    key,
                    expected: id(value(event, EXPECTED_REVISION)?)?,
                })
            }
            _ => return None,
        };
        Some(Self {
            definition,
            expected,
            deletion,
        })
    }

    /// Check that the release changes only the released flag and operation
    /// tags on a single-device assignment, preserving unknown fields and tags.
    pub fn releases_assignment(&self, content: &str, tags: &[Vec<String>]) -> bool {
        let Some(Value::Object(mut old)) = crate::strict_json::from_slice(content.as_bytes()).ok()
        else {
            return false;
        };
        if old
            .get("share_across_devices")
            .is_some_and(|flag| !flag.is_null() && flag.as_bool() != Some(false))
            || old
                .get("origin_released")
                .is_some_and(|flag| !flag.is_null() && flag.as_bool() != Some(false))
            || !old
                .get("origin_device_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        {
            return false;
        }
        old.insert("origin_released".into(), Value::Bool(true));
        fn non_operation(tags: impl Iterator<Item = Vec<String>>) -> Vec<Vec<String>> {
            let mut tags: Vec<_> = tags
                .filter(|tag| !has_name(tag, EXPECTED_REVISION) && !has_name(tag, RELEASE_TAG))
                .collect();
            tags.sort_unstable();
            tags
        }
        crate::strict_json::from_slice(self.definition.content.as_bytes()).ok()
            == Some(Value::Object(old))
            && non_operation(
                self.definition
                    .tags
                    .iter()
                    .map(|tag| tag.as_slice().to_vec()),
            ) == non_operation(tags.iter().cloned())
    }

    /// Return the public instance binding for the assigned revision, including on replay.
    pub fn expected_instance_digest(&self) -> String {
        hex::encode(Sha256::digest(self.expected.as_bytes()))
    }

    /// Compare the signed public linkage without publishing the assigned event ID.
    pub fn instance_is_bound(&self, tags: &[Vec<String>], slug: &str, key: &str) -> bool {
        let address = format!("{KIND_PERSONA}:{}:{slug}", self.definition.pubkey.to_hex());
        let digest = self.expected_instance_digest();
        tag_value(tags.iter().map(Vec::as_slice), "a") == Some(address.as_str())
            && tag_value(tags.iter().map(Vec::as_slice), "d") == Some(key)
            && tag_value(tags.iter().map(Vec::as_slice), DEFINITION_HASH) == Some(digest.as_str())
    }
}

/// Whether a stored instance belongs to a definition. An inconsistent or
/// malformed linkage has no authoritative interpretation and fails closed.
pub fn instance_matches(
    content: &str,
    tags: &[Vec<String>],
    owner: &str,
    slug: &str,
    expected_digest: &str,
) -> Option<bool> {
    if !canonical_hex(tag_value(tags.iter().map(Vec::as_slice), "d")?) {
        return None;
    }
    let value = crate::strict_json::from_slice(content.as_bytes()).ok()?;
    let object = value.as_object()?;
    let mut digests = tags
        .iter()
        .map(Vec::as_slice)
        .filter(|tag| has_name(tag, DEFINITION_HASH));
    let digest = match (digests.next(), digests.next()) {
        (None, None) => None,
        (Some([_, digest]), None) if canonical_hex(digest) => Some(digest.as_str()),
        _ => return None,
    };
    let mut coordinates = tags
        .iter()
        .map(Vec::as_slice)
        .filter(|tag| has_name(tag, "a"));
    match (
        object.get("persona_id"),
        coordinates.next(),
        coordinates.next(),
    ) {
        (None | Some(Value::Null), None, None) if digest.is_none() => Some(false),
        (Some(Value::String(persona)), Some([_, coordinate]), None) => {
            // Desktop may export a local definition ID in persona_id. Only an
            // already canonical slug with a matching signed address resolves it.
            let (address_owner, address_slug) =
                coordinate.strip_prefix("30175:")?.split_once(':')?;
            let matches_slug = persona == slug;
            let contradicts_address = !matches_slug && digest == Some(expected_digest);
            (address_owner == owner
                && address_slug == persona
                && canonical_persona_slug(persona)
                && !contradicts_address)
                .then_some(matches_slug)
        }
        _ => None,
    }
}

fn canonical_persona_slug(slug: &str) -> bool {
    let Some((&first, rest)) = slug.as_bytes().split_first() else {
        return false;
    };
    slug.len() <= 64
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && rest
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    #[test]
    fn instance_set_requires_consistent_canonical_linkage() {
        let owner = Keys::generate().public_key().to_hex();
        let address = |slug: &str| format!("30175:{owner}:{slug}");
        let key = Keys::generate().public_key().to_hex();
        let digest = "0".repeat(64);
        let target = address("codereviewer");
        let other = address("other");
        let cases = [
            (
                r#"{"persona_id":"codereviewer"}"#,
                vec![target.clone()],
                Some(true),
            ),
            (
                r#"{"persona_id":"other"}"#,
                vec![other.clone()],
                Some(false),
            ),
            (r#"{"persona_id":"CodeReviewer"}"#, vec![], None),
            (
                r#"{"persona_id":"CodeReviewer"}"#,
                vec![target.clone()],
                None,
            ),
            (r#"{"persona_id":"codereviewer"}"#, vec![], None),
            (
                r#"{"persona_id":"76fa1642-662e-4a60-8e2c-c03db3e09d3f"}"#,
                vec![],
                None,
            ),
            (r#"{"persona_id":"other"}"#, vec![address("third")], None),
            (r#"{"persona_id":"_ops"}"#, vec![address("_ops")], None),
            (
                r#"{"persona_id":"other"}"#,
                vec![format!("30175:{key}:other")],
                None,
            ),
            (
                r#"{"persona_id":"other"}"#,
                vec![other.clone(), other],
                None,
            ),
            (r#"{"persona_id":null}"#, vec![target], None),
            (r#"{"persona_id":null}"#, vec![], Some(false)),
            (r#"{}"#, vec![], Some(false)),
        ];
        for (content, coordinates, expected) in cases {
            let mut tags = vec![vec!["d".into(), key.clone()]];
            tags.extend(coordinates.into_iter().map(|a| vec!["a".into(), a]));
            assert_eq!(
                instance_matches(content, &tags, &owner, "codereviewer", &digest),
                expected,
                "{content} {tags:?}"
            );
        }
        assert_eq!(
            instance_matches("{}", &[], &owner, "codereviewer", &digest),
            None
        );
    }

    #[test]
    fn instance_set_checks_signed_revision_before_excluding_other_addresses() {
        let owner = Keys::generate().public_key().to_hex();
        let digest = "0".repeat(64);
        let other_digest = "1".repeat(64);
        let base = [
            vec!["d".into(), Keys::generate().public_key().to_hex()],
            vec!["a".into(), format!("30175:{owner}:other")],
        ];
        for (values, expected) in [
            (vec![], Some(false)),
            (vec![other_digest.as_str()], Some(false)),
            (vec![digest.as_str()], None),
            (vec![other_digest.as_str(), digest.as_str()], None),
            (vec!["invalid"], None),
        ] {
            let mut tags = base.to_vec();
            tags.extend(
                values
                    .into_iter()
                    .map(|value| vec![DEFINITION_HASH.into(), value.into()]),
            );
            assert_eq!(
                instance_matches(r#"{"persona_id":"other"}"#, &tags, &owner, "agent", &digest),
                expected,
                "{tags:?}"
            );
        }
    }

    #[test]
    fn release_link_hashes_the_decoded_revision_id() {
        let owner = Keys::generate();
        let assigned = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let definition = EventBuilder::new(Kind::Custom(30175), "{}")
            .tags([
                Tag::parse(["d", "test"]).unwrap(),
                Tag::parse([EXPECTED_REVISION, assigned]).unwrap(),
                Tag::parse([RELEASE_TAG, "empty"]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        let release = Release::parse(&definition, None).unwrap();
        let tags = vec![
            vec!["d".into(), "key".into()],
            vec![
                "a".into(),
                format!("30175:{}:test", owner.public_key().to_hex()),
            ],
            vec![
                DEFINITION_HASH.into(),
                "630dcd2966c4336691125448bbb25b4ff412a49c732db2c8abc1b8581bd710dd".into(),
            ],
        ];
        assert!(release.instance_is_bound(&tags, "test", "key"));
        assert!(!release.instance_is_bound(&tags[..2], "test", "key"));
    }
}
