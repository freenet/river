//! What River offers someone who has no rooms yet, the same in every client:
//! one room they can talk in at once, then the other ways in. The web UI draws
//! it in `ui/src/components/first_steps.rs`, the native app in
//! `apps/river-app/src/chat/view.rs`.

/// River Lobby's owner key (its `?room=` value). Anyone can join it without an
/// invitation, so it is where a newcomer is sent first.
pub const LOBBY_OWNER_KEY: &str = "9Y8SCSHK8mAGfGmcWA8yBrJgDbnFszqHKT25gfNSS6aN";

pub const TITLE: &str = "Welcome to River";
pub const WHAT_RIVER_IS: &str = "Group chat with no company behind it. Rooms live on Freenet, \
     a network made of its users\u{2019} computers.";
pub const LOBBY_BUTTON: &str = "Say hello in River Lobby";
pub const LOBBY_NOTE: &str = "Open to everyone. No invitation or sign-up.";
pub const BROWSE_BUTTON: &str = "Browse public rooms";
pub const OFFICIAL_LINK: &str = "Get an invitation to Freenet Official, the busiest room";
pub const CREATE_LINK: &str = "Create your own room";
pub const CODE_LINK: &str = "Enter an invite code";

/// Where freenet.org gives out invitations to Freenet Official, for someone who
/// runs Freenet themselves.
pub const INVITE_FORM_URL: &str = "https://freenet.org/quickstart#invite-form";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lobby_key_is_a_room_key() {
        let bytes: [u8; 32] = bs58::decode(LOBBY_OWNER_KEY)
            .into_vec()
            .unwrap()
            .try_into()
            .unwrap();
        ed25519_dalek::VerifyingKey::from_bytes(&bytes).unwrap();
    }

    #[test]
    fn the_words_have_no_dashes_or_stray_spaces() {
        for s in [
            TITLE,
            WHAT_RIVER_IS,
            LOBBY_BUTTON,
            LOBBY_NOTE,
            BROWSE_BUTTON,
            OFFICIAL_LINK,
            CREATE_LINK,
            CODE_LINK,
        ] {
            assert!(!s.contains('\u{2014}') && !s.contains("  "), "{s}");
        }
    }
}
