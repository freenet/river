//! River's own web addresses, and the storage each calling app gets.
//!
//! Everything this delegate stores is filed under the address of the app that
//! stored it, so one app cannot read another's data. River moves once, to an
//! address signed with post-quantum keys (freenet/freenet-core#6568). Both of
//! its addresses must reach the same storage, or the move would show users no
//! rooms and no room keys.

use super::*;
use freenet_stdlib::prelude::ContractInstanceId;

/// The address River was first published at. Its data stays filed under this
/// one, whichever address River is opened from.
pub(crate) const RIVER_APP: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";

/// The address River moves to. It is the hash of the shared web container and
/// of River's first key set, so nobody without those keys can publish there.
pub(crate) const RIVER_APP_NEXT: &str = "GG5tGcBPGmRpGhNsyyo961pwxzjch4TmFBFkPtpvQacF";

/// The storage the app at `app` gets: its own, except that River's next
/// address gets the storage of its first one.
pub(crate) fn storage_origin(app: &ContractInstanceId) -> Origin {
    let home = if app.encode() == RIVER_APP_NEXT {
        bs58::decode(RIVER_APP).into_vec().ok()
    } else {
        None
    };
    Origin(home.unwrap_or_else(|| app.as_bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(b58: &str) -> ContractInstanceId {
        ContractInstanceId::try_from(b58.to_string()).expect("a contract address")
    }

    fn origin_of(app: ContractInstanceId) -> Origin {
        check_origin(Some(MessageOrigin::WebApp(app)), "test").expect("a web app is accepted")
    }

    #[test]
    fn both_river_addresses_reach_the_first_ones_storage() {
        assert_ne!(RIVER_APP, RIVER_APP_NEXT);
        assert_eq!(origin_of(id(RIVER_APP)).to_b58(), RIVER_APP);
        assert_eq!(origin_of(id(RIVER_APP_NEXT)).to_b58(), RIVER_APP);
    }

    #[test]
    fn every_other_app_keeps_its_own_storage() {
        // Addresses one bit away from either of River's are other apps too.
        let mut others = vec![[0u8; 32], [42; 32], [255; 32]];
        for river in [RIVER_APP, RIVER_APP_NEXT] {
            for byte in [0, 15, 31] {
                let mut near: [u8; 32] = id(river).as_bytes().try_into().expect("32 bytes");
                near[byte] ^= 1;
                others.push(near);
            }
        }
        for bytes in others {
            let origin = origin_of(ContractInstanceId::new(bytes));
            assert_eq!(origin.0, bytes, "an app must get storage of its own");
        }
    }
}
