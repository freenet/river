//! Recognise River room and invitation links in chat messages, descriptions and dialogs so
//! the desktop app handles them itself rather than opening a browser.

use ed25519_dalek::VerifyingKey;

use super::links;
use super::share_link;
use crate::rooms::grant::{RIVER_WEB_APP, RIVER_WEB_APP_NEXT};
use crate::short_handle::ShortHandle;

const OWNER_KEY_BYTES: usize = 32;
const SHORT_HANDLE_BYTES: usize = 16;

/// What a River link's `?room=` parameter names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomTarget {
    /// The room owner's Ed25519 verifying key (canonical room id).
    Key(VerifyingKey),
    /// A 16-byte short handle resolved via `short_handle`.
    Handle(ShortHandle),
}

impl RoomTarget {
    /// Parse a `?room=` parameter value: 32-byte Ed25519 owner key or 16-byte canonical short
    /// handle in Bitcoin-alphabet base58, matching `ui/src/public_room.rs::parse_room_link`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("This room link has no room key in it.".to_owned());
        }
        // A 32-byte key in base58 is at most 44 characters; cap length before quadratic decode.
        if raw.len() > 64 {
            return Err("This room link is not valid: the room key is too long.".to_owned());
        }
        let decoded = bs58::decode(raw)
            .with_alphabet(bs58::Alphabet::BITCOIN)
            .into_vec()
            .map_err(|_| {
                "This room link is not valid: the room key contains characters a key never has."
                    .to_owned()
            })?;
        match decoded.len() {
            OWNER_KEY_BYTES => {
                let bytes: [u8; OWNER_KEY_BYTES] = decoded
                    .try_into()
                    .map_err(|_| "This room link is not valid: it is not a room key.".to_owned())?;
                VerifyingKey::from_bytes(&bytes)
                    .map(RoomTarget::Key)
                    .map_err(|_| "This room link is not valid: it is not a room key.".to_owned())
            }
            SHORT_HANDLE_BYTES => ShortHandle::from_base58(raw)
                .map(RoomTarget::Handle)
                .map_err(|_| {
                    "This short link is not valid: it is not spelled the way a short link is."
                        .to_owned()
                }),
            n => Err(format!(
                "This room link is not valid: a room key decodes to {OWNER_KEY_BYTES} bytes, \
                 this one to {n}."
            )),
        }
    }

    /// Canonical Bitcoin-alphabet base58 representation of the key or handle.
    pub fn as_param(&self) -> String {
        match self {
            RoomTarget::Key(vk) => bs58::encode(vk.as_bytes())
                .with_alphabet(bs58::Alphabet::BITCOIN)
                .into_string(),
            RoomTarget::Handle(h) => h.to_base58(),
        }
    }

    /// Whether `self` names the room whose owner key is `owner_vk`.
    pub fn matches_owner(&self, owner_vk: &VerifyingKey) -> bool {
        match self {
            RoomTarget::Key(vk) => vk == owner_vk,
            RoomTarget::Handle(h) => ShortHandle::derive(owner_vk.as_bytes()) == *h,
        }
    }
}

/// A River action encoded in a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiverLink {
    /// A link to a River room (`?room=<key_or_handle>`).
    Room(RoomTarget),
    /// A link to River's `?room=` with an invalid room parameter.
    InvalidRoom(String),
    /// A link carrying a River invitation (`?invitation=<code>`).
    Invitation(String),
}

/// Parse `url` as a River room or invitation link if it targets either of River's addresses, whether
/// written as a `freenet.org/open#` share link, a `freenet:` link, a gateway URL on any host,
/// or a relative `/v1|v2/contract/web/<id>` path.
pub fn parse_river_link(url: &str) -> Option<RiverLink> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let share_local = share_link::parse_share_link(trimmed).map(|t| t.local_path());
    let (contract_id, suffix) = if let Some(ref local) = share_local {
        split_contract_path(local)?
    } else if let Some(parsed) = links::parse_freenet_web_url(trimmed) {
        (parsed.contract_id, parsed.suffix)
    } else if trimmed.starts_with("/v1/contract/web/") || trimmed.starts_with("/v2/contract/web/") {
        split_contract_path(trimmed)?
    } else {
        return None;
    };

    if contract_id != RIVER_WEB_APP && contract_id != RIVER_WEB_APP_NEXT {
        return None;
    }
    let path_before_query = suffix.split(['?', '#']).next().unwrap_or("");
    if !matches!(path_before_query, "" | "/") {
        return None;
    }
    if links::query_values(suffix, "invitation")
        .into_iter()
        .any(|v| !v.is_empty())
    {
        return Some(RiverLink::Invitation(trimmed.to_owned()));
    }
    let room_param = links::query_values(suffix, "room").into_iter().next()?;
    Some(match RoomTarget::parse(&room_param) {
        Ok(target) => RiverLink::Room(target),
        Err(msg) => RiverLink::InvalidRoom(msg),
    })
}

fn split_contract_path(path: &str) -> Option<(&str, &str)> {
    let after_marker = path
        .strip_prefix("/v1/contract/web/")
        .or_else(|| path.strip_prefix("/v2/contract/web/"))?;
    let id_end = after_marker
        .find(['/', '?', '#'])
        .unwrap_or(after_marker.len());
    let contract_id = &after_marker[..id_end];
    let suffix = &after_marker[id_end..];
    let path_only = suffix.split(['?', '#']).next().unwrap_or("");
    if path_only.split('/').any(share_link::is_dot_segment) || suffix.contains('\\') {
        return None;
    }
    Some((contract_id, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    const APP: &str = RIVER_WEB_APP;

    /// Links made after River moves to its new address (freenet/freenet-core#6568) open here too.
    #[test]
    fn links_to_rivers_next_address_are_river_links() {
        let next = RIVER_WEB_APP_NEXT;
        for url in [
            format!("https://freenet.org/open#{next}/?invitation=abc"),
            format!("http://127.0.0.1:7509/v1/contract/web/{next}/?invitation=abc"),
            format!("/v1/contract/web/{next}/?invitation=abc"),
        ] {
            assert!(
                matches!(parse_river_link(&url), Some(RiverLink::Invitation(_))),
                "{url}"
            );
        }
    }

    #[test]
    fn parses_example_room_share_links() {
        for key in [
            "AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA",
            "D7CBEs6oDj44ZYbiR1SW7XEoVsNkuz1CNpoVyu4Dn1SE",
            "hern9tdsBrixQ9GYTXzgAAXJ8WPFRrKKPqBurEZ1WYV",
        ] {
            for url in [
                format!("https://freenet.org/open#{APP}/?room={key}"),
                format!("freenet:{APP}/?room={key}"),
                format!("freenet://{APP}/?room={key}"),
                format!("http://127.0.0.1:7509/v1/contract/web/{APP}/?room={key}"),
                format!("https://gw.example/v2/contract/web/{APP}/?room={key}"),
                format!("/v1/contract/web/{APP}/?room={key}"),
                format!("https://freenet.org/open#{APP}?room={key}"),
            ] {
                let parsed = parse_river_link(&url).unwrap_or_else(|| panic!("expected {url}"));
                match parsed {
                    RiverLink::Room(RoomTarget::Key(vk)) => {
                        let encoded = bs58::encode(vk.as_bytes())
                            .with_alphabet(bs58::Alphabet::BITCOIN)
                            .into_string();
                        assert_eq!(encoded, key, "{url}");
                    }
                    other => panic!("unexpected {other:?} for {url}"),
                }
            }
        }
    }

    #[test]
    fn parses_short_handle_room_links_and_matches_owner() {
        let sk = SigningKey::from_bytes(&[9; 32]);
        let vk = sk.verifying_key();
        let handle = ShortHandle::derive(vk.as_bytes());
        let url = format!(
            "https://freenet.org/open#{APP}/?room={}",
            handle.to_base58()
        );
        assert_eq!(
            parse_river_link(&url),
            Some(RiverLink::Room(RoomTarget::Handle(handle)))
        );
        assert!(RoomTarget::Handle(handle).matches_owner(&vk));
        let other = SigningKey::from_bytes(&[10; 32]).verifying_key();
        assert!(!RoomTarget::Handle(handle).matches_owner(&other));
    }

    #[test]
    fn parses_invitation_links_with_priority_over_room() {
        let url = format!(
            "https://freenet.org/open#{APP}/?invitation=3mJr7AoUXx2Wqd&room=AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA"
        );
        assert_eq!(parse_river_link(&url), Some(RiverLink::Invitation(url)));
    }

    #[test]
    fn empty_invitation_param_falls_through_to_room() {
        let url = format!(
            "https://freenet.org/open#{APP}/?invitation=&room=AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA"
        );
        assert!(matches!(
            parse_river_link(&url),
            Some(RiverLink::Room(RoomTarget::Key(_)))
        ));
    }

    #[test]
    fn invalid_room_param_reports_invalid_room_not_none() {
        let bad = format!("https://freenet.org/open#{APP}/?room=not-a-key");
        assert!(matches!(
            parse_river_link(&bad),
            Some(RiverLink::InvalidRoom(_))
        ));
        let empty = format!("https://freenet.org/open#{APP}/?room=");
        assert!(matches!(
            parse_river_link(&empty),
            Some(RiverLink::InvalidRoom(_))
        ));
    }

    #[test]
    fn ignores_other_apps_and_non_room_river_links() {
        let other_app = "H95nuEskNdZkteREY4fVRVQyj3cjiG5iNJcQM64pFK8p";
        assert_eq!(
            parse_river_link(&format!(
                "https://freenet.org/open#{other_app}/?room=AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA"
            )),
            None
        );
        assert_eq!(
            parse_river_link(&format!("https://freenet.org/open#{APP}/")),
            None
        );
        assert_eq!(
            parse_river_link(&format!(
                "http://127.0.0.1:7509/v1/contract/web/{APP}/assets/app.js?room=AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA"
            )),
            None
        );
        assert_eq!(parse_river_link("https://freenet.org/"), None);
    }

    #[test]
    fn rejects_dot_segments_and_backslashes_in_contract_paths() {
        let key = "AcZWTTxzxjh3NQPYUgUhsqZ4Mcr2JCE9gXiGRY8nQ1qA";
        assert_eq!(
            parse_river_link(&format!("/v1/contract/web/{APP}/../x/?room={key}")),
            None
        );
        assert_eq!(
            parse_river_link(&format!("/v1/contract/web/{APP}/./?room={key}")),
            None
        );
        assert_eq!(
            parse_river_link(&format!(r"/v1/contract/web/{APP}\?room={key}")),
            None
        );
        assert_eq!(
            parse_river_link(&format!("https://freenet.org/open#{APP}/../?room={key}")),
            None
        );
    }

    #[test]
    fn rejects_overlong_room_param_before_decoding() {
        let long = "1".repeat(65);
        let url = format!("https://freenet.org/open#{APP}/?room={long}");
        assert!(matches!(
            parse_river_link(&url),
            Some(RiverLink::InvalidRoom(ref msg)) if msg.contains("too long")
        ));
    }

    #[test]
    fn river_web_app_matches_published_contract_id() {
        assert_eq!(
            RIVER_WEB_APP,
            include_str!("../../../../published-contract/contract-id.txt").trim()
        );
    }
}
