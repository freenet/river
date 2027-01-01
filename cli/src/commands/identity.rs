use crate::api::ApiClient;
use crate::output::OutputFormat;
use crate::storage::{SelfIdentity, Storage};
use anyhow::{anyhow, Result};
use clap::Subcommand;
use ed25519_dalek::{SigningKey, VerifyingKey};
use river_core::room_state::admission::{admission_status, AdmissionStatus, NeedsAdmissionReason};
use river_core::room_state::identity::IdentityExport;
use river_core::room_state::member::{AuthorizedMember, Member, MemberId};
use river_core::room_state::ChatRoomParametersV1;

#[derive(Subcommand)]
pub enum IdentityCommands {
    /// Show your own member ID for a room (offline; no node required)
    ///
    /// The reported `member_id` is exactly the `author` value that messages
    /// from this identity carry in `riverctl message list/stream --format
    /// json`, so a bridge can filter out its own echo without waiting for a
    /// message to arrive first (freenet/river#438).
    ///
    /// With no room, reports every room in local storage — River identities
    /// are per-room, so there is no single global member ID.
    Whoami {
        /// Room owner's verifying key (base58). Omit for all rooms.
        room: Option<String>,
        /// Signing key (base64-encoded 32-byte Ed25519 signing key), matching
        /// `message send --signing-key` / `RIVER_SIGNING_KEY`.
        ///
        /// Report the identity THIS key would send as. Because `message send`
        /// prefers its inline key over `--signing-key-file` and over
        /// `rooms.json`, whoami must do the same or it reports an ID that
        /// matches none of the bridge's own messages. With this set, the room
        /// need not be in local storage.
        #[arg(long, env = "RIVER_SIGNING_KEY")]
        signing_key: Option<String>,
    },
    /// Export your identity for a room as a portable token
    Export {
        /// Room owner's verifying key (base58)
        room: String,
    },
    /// Import an identity from a portable token
    Import {
        /// The armored identity token (reads from stdin if not provided)
        // A token starts with dashes, which clap would take for an option.
        #[arg(long, allow_hyphen_values = true)]
        token: Option<String>,
        /// Path to a file containing the armored identity token
        #[arg(long, conflicts_with = "token")]
        file: Option<String>,
        /// Replace an existing identity for the room instead of refusing.
        ///
        /// Overwriting loses the current identity's signing key locally unless
        /// it was exported first (`riverctl identity export`). The room's
        /// messages/members live on the network and re-sync (freenet/river#414).
        #[arg(long, visible_alias = "overwrite")]
        force: bool,
    },
}

pub async fn execute(
    command: IdentityCommands,
    api_client: ApiClient,
    format: OutputFormat,
) -> Result<()> {
    match command {
        // Reachable only by library callers: the binary short-circuits Whoami
        // in `main` BEFORE building the client (so it works offline). Kept so
        // `execute` stays total rather than growing an `unreachable!()`; a
        // library caller pays the client's connection for a lookup that does
        // not need it. Any change to the short-circuit's behaviour (new
        // options, new precedence) must be mirrored here — both call the same
        // `whoami`, so only argument plumbing can drift.
        IdentityCommands::Whoami { room, signing_key } => whoami(
            api_client.storage(),
            room.as_deref(),
            signing_key.as_deref(),
            format,
        ),
        IdentityCommands::Export { room } => export_identity(&api_client, &room, format).await,
        IdentityCommands::Import { token, file, force } => {
            import_identity(&api_client, token, file, force, format).await
        }
    }
}

/// `riverctl identity whoami [room]` — report the local user's own member ID
/// (freenet/river#438).
///
/// Deliberately **offline**: everything comes from local storage, so this
/// works with the node down and, more importantly, resolves before any message
/// has been observed. Takes `&Storage` rather than `&ApiClient` precisely so it
/// cannot acquire a node connection by accident — `main` short-circuits to it
/// before the client is built, and that short-circuit is only sound while this
/// signature keeps the node out of reach. (It is not strictly read-only: the
/// shared `Storage` loader takes the advisory lock and may rewrite `rooms.json`
/// when the bundled WASM's contract key has changed, so the config dir must be
/// writable.)
///
/// The reported ID reflects the identity that would actually SIGN, across all
/// three override mechanisms, in the same precedence `message send` uses:
/// an inline `--signing-key` / `RIVER_SIGNING_KEY` beats `--signing-key-file` /
/// `RIVER_SIGNING_KEY_FILE`, which beats the per-room key in `rooms.json`. The
/// winner is disclosed as `signing_key_source`.
pub fn whoami(
    storage: &Storage,
    room: Option<&str>,
    inline_signing_key: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let inline_key = inline_signing_key
        .map(parse_inline_signing_key)
        .transpose()?;

    let source = match (&inline_key, storage.has_signing_key_override()) {
        // `message send` takes its inline-key branch before consulting
        // storage, so an inline key wins even with a file override also set.
        (Some(_), _) => "inline",
        (None, true) => "override",
        (None, false) => "stored",
    };

    let entries: Vec<(String, SelfIdentity)> = match room {
        Some(room_key_str) => {
            let room_owner_key = parse_room_key(room_key_str)?;
            let room_key = bs58::encode(room_owner_key.as_bytes()).into_string();
            let stored = storage.self_identity_with(&room_owner_key, inline_key.as_ref())?;
            let identity = match (stored, &inline_key) {
                (Some(identity), _) => identity,
                // An inline key needs no local storage to yield a member ID —
                // `message send --signing-key` explicitly works without it, so
                // refusing here would leave that bot workflow unserved.
                // Nickname is unknowable without the room's state.
                (None, Some(key)) => crate::storage::self_identity_from_key(&room_owner_key, key),
                (None, None) => {
                    return Err(anyhow!(
                        "Room {} not found in local storage. Join it first, run \
                         `riverctl identity whoami` with no argument to list the \
                         rooms you do have, or pass `--signing-key` to report an \
                         identity without local storage.",
                        room_key_str
                    ))
                }
            };
            vec![(room_key, identity)]
        }
        None => {
            let mut all: Vec<_> = storage
                .list_rooms_as(inline_key.as_ref())?
                .into_iter()
                .map(|room| {
                    (
                        bs58::encode(room.owner_vk.as_bytes()).into_string(),
                        room.self_identity,
                    )
                })
                .collect();
            // Stable output: `rooms.json` is a HashMap, so iteration order
            // varies between runs and would churn any script diffing it.
            all.sort_by(|(a, _), (b, _)| a.cmp(b));
            all
        }
    };

    match format {
        OutputFormat::Json => {
            let json: Vec<_> = entries
                .iter()
                .map(|(room_key, identity)| whoami_json(room_key, identity, source))
                .collect();
            // A single named room reports one object, not a one-element array,
            // so `riverctl identity whoami <room> -f json | jq -r .member_id`
            // works without an index.
            match (room.is_some(), json.first()) {
                (true, Some(one)) => println!("{}", serde_json::to_string_pretty(one)?),
                _ => println!("{}", serde_json::to_string_pretty(&json)?),
            }
        }
        OutputFormat::Human => {
            if entries.is_empty() {
                println!("No rooms found. Use 'riverctl room create' or accept an invitation.");
            }
            for (room_key, identity) in &entries {
                println!("Room: {}", room_key);
                println!("  Member ID: {}", identity.member_id);
                println!(
                    "  Verifying key: {}",
                    bs58::encode(identity.verifying_key.as_bytes()).into_string()
                );
                println!(
                    "  Nickname: {}",
                    identity.nickname.as_deref().unwrap_or("(none)")
                );
                println!("  Owner: {}", if identity.is_owner { "yes" } else { "no" });
                println!("  Signing key source: {}", source);
                println!();
            }
        }
    }

    Ok(())
}

/// The `whoami --format json` payload for one room.
///
/// Pure, so the field names — the actual contract with a bridge, e.g. the
/// documented `| jq -r .member_id` — are unit-testable without a node or a
/// data dir (mirrors `room::join_requires_invitation_json`).
fn whoami_json(room_key: &str, identity: &SelfIdentity, source: &str) -> serde_json::Value {
    serde_json::json!({
        "room": room_key,
        "member_id": identity.member_id.to_string(),
        "verifying_key": bs58::encode(identity.verifying_key.as_bytes()).into_string(),
        "nickname": identity.nickname,
        "is_owner": identity.is_owner,
        "signing_key_source": source,
    })
}

/// Parse a base64 32-byte Ed25519 signing key, matching the encoding
/// `message send --signing-key` / `RIVER_SIGNING_KEY` accepts.
pub(crate) fn parse_inline_signing_key(encoded: &str) -> Result<SigningKey> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|e| anyhow!("Invalid --signing-key (base64 decode failed): {}", e))?;
    let bytes: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
        anyhow!(
            "Invalid --signing-key: expected 32 bytes, got {}",
            bytes.len()
        )
    })?;
    Ok(SigningKey::from_bytes(&bytes))
}

/// Why a newcomer the room still holds gets no export token (the web UI's
/// words, freenet/river#1218).
const EXPORT_NEWCOMER: &str = "You joined this room without an invitation, so you are a \
     newcomer here. You can back up your identity once a member sponsors you.";

/// Why a newcomer the room pushed out (#975) gets no export token: members
/// cannot see them to sponsor them until they send a message.
const EXPORT_PRUNED_NEWCOMER: &str = "You joined this room without an invitation. Send a \
     message so members can see you; once a member sponsors you, you can back up your identity.";

/// Why someone the room does not list as a member gets no export token.
const EXPORT_NO_MEMBERSHIP: &str =
    "Cannot export: this room does not list you as a member right now.";

/// Why export fails when nothing is stored and the room cannot be read.
const EXPORT_UNREADABLE: &str = "Cannot export: no membership record is stored for this room, \
     and the room could not be read from the network. Check that your node is running, then \
     try again.";

/// What export says to someone the room does not list, given where they stand
/// in it (`admission_status`). A newcomer, whether the room holds their entry
/// or pushed it out (an entry this device keeps that the room no longer
/// holds), has no membership record a token could carry until a member
/// sponsors them (the web UI's `RoomData::is_self_newcomer`).
///
/// Matches the web UI and the desktop app: a newcomer the room still holds
/// (`Provisional`) waits for a sponsor. One whose entry is gone (`Pruned`,
/// `RoomFull`, or `PolicyChanged` after the difficulty rose) must send a
/// message first so members can see them, but only while the room still
/// admits by proof of work (`room_admits_by_pow`), as the web UI's
/// `is_pruned_open_member` requires. A room gone invite-only, and a ban, give
/// the plain refusal.
fn export_refusal(status: &AdmissionStatus, room_admits_by_pow: bool) -> &'static str {
    match status {
        AdmissionStatus::Provisional => EXPORT_NEWCOMER,
        AdmissionStatus::NeedsAdmission {
            reason:
                NeedsAdmissionReason::Pruned
                | NeedsAdmissionReason::RoomFull
                | NeedsAdmissionReason::PolicyChanged(_),
            ..
        } if room_admits_by_pow => EXPORT_PRUNED_NEWCOMER,
        _ => EXPORT_NO_MEMBERSHIP,
    }
}

// BEGIN identity token check (freenet/river#1218). Kept byte-identical in
// ui/src/components/members.rs, apps/river-app/src/rooms/identity.rs and
// cli/src/commands/identity.rs: river-ui's
// `the_token_check_is_identical_in_the_web_ui_desktop_app_and_riverctl` test
// compares the three. It is not in river-core because that crate is compiled
// into the room contract and chat delegate, and riverctl pins its published
// version.

/// The words of a token's first and last lines (`-----BEGIN RIVER IDENTITY-----`
/// and `-----END RIVER IDENTITY-----`) without the spaces and dashes. Neither can
/// be part of the identity itself: base58 has no capital I.
const TOKEN_BEGIN_WORDS: &str = "BEGINRIVERIDENTITY";
const TOKEN_END_WORDS: &str = "ENDRIVERIDENTITY";

/// What import says when nothing was pasted.
pub const NO_IDENTITY_TOKEN: &str = "Paste an identity token.";

/// What import says about a token's first and last lines with no identity
/// between them.
pub const EMPTY_IDENTITY_TOKEN: &str = "There is nothing between the BEGIN and END lines. \
     Copy the whole token and try again.";

/// What import says about pasted text that is not an identity token, instead
/// of the decoder's Base58 error.
pub const NOT_AN_IDENTITY_TOKEN: &str = "This is not a River identity token. \
     A token starts with the line -----BEGIN RIVER IDENTITY-----.";

/// The base58 alphabet the token is encoded with (bs58's default, the Bitcoin
/// alphabet).
pub const BASE58_ALPHABET: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// The fewest characters a token pasted without its armor lines may have. The
/// smallest real token (an owner's, with no invite chain, name or nickname) is
/// several hundred, so this only keeps a short word that happens to be all
/// base58, such as "Thanks", from being taken for a token.
pub const MIN_BARE_TOKEN_LEN: usize = 100;

/// White space, and the characters that take no space on screen: a soft hyphen,
/// zero-width spaces and joiners, direction marks, and the byte order mark
/// Notepad writes at the start of a saved file.
fn is_blank(c: char) -> bool {
    c.is_whitespace()
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// A hyphen, or one of the longer dashes an app may turn hyphens into.
fn is_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2010}'..='\u{2015}' | '\u{2212}')
}

/// `text` without the characters that cannot be part of an identity: blanks and
/// dashes. Base58 has neither.
fn squeezed(text: &str) -> String {
    text.chars()
        .filter(|&c| !is_blank(c) && !is_dash(c))
        .collect()
}

/// The base58 text of a pasted token: what follows the BEGIN marker, up to the
/// END marker. Either marker may be missing.
///
/// The markers are found by their words, not by line, because a notes or chat
/// app can put the whole token on one line. Text with two BEGIN markers is
/// returned whole, which does not decode: it is not for us to pick a token.
fn identity_token_body(pasted: &str) -> String {
    let text = squeezed(pasted);
    if text.matches(TOKEN_BEGIN_WORDS).count() > 1 {
        return text;
    }
    let after = text
        .split_once(TOKEN_BEGIN_WORDS)
        .map_or(text.as_str(), |(_, after)| after);
    after
        .split_once(TOKEN_END_WORDS)
        .map_or(after, |(body, _)| body)
        .to_string()
}

/// Whether a line of the text starts with the BEGIN marker.
fn has_begin_line(pasted: &str) -> bool {
    pasted
        .lines()
        .any(|line| squeezed(line).starts_with(TOKEN_BEGIN_WORDS))
}

/// Whether text is all base58 and long enough to be a token's body.
fn is_bare_token(text: &str) -> bool {
    text.len() >= MIN_BARE_TOKEN_LEN && text.chars().all(|c| BASE58_ALPHABET.contains(c))
}

/// Whether pasted text could be an identity token, so is worth handing to the
/// decoder.
///
/// Text with a line that starts with the BEGIN marker always could. So could
/// text whose body ([`identity_token_body`]) is all base58 and at least
/// [`MIN_BARE_TOKEN_LEN`] long, such as a token pasted without its armor lines.
/// Anything else (a sentence, such as an old Export error copied by mistake) is
/// not a token.
pub fn could_be_identity_token(pasted: &str) -> bool {
    has_begin_line(pasted) || is_bare_token(&identity_token_body(pasted))
}

/// The text to hand to the decoder for a pasted token, or what import says when
/// there is no token in it. Every client reads a token through this.
///
/// Text the decoder takes as it is goes to it as it is. The decoder drops every
/// line that starts with `-----`, so for a token on one line it would drop all
/// of it; that token's body is found here ([`identity_token_body`]). The
/// decoder checks the keys and signatures either way.
pub fn identity_token_payload(pasted: &str) -> Result<String, &'static str> {
    if pasted.chars().all(is_blank) {
        return Err(NO_IDENTITY_TOKEN);
    }
    let whole = pasted.trim_matches(is_blank);
    if IdentityExport::from_armored_string(whole).is_ok() {
        return Ok(whole.to_string());
    }
    let body = identity_token_body(whole);
    if is_bare_token(&body) {
        return Ok(body);
    }
    let begins = has_begin_line(whole);
    if body.is_empty() && (begins || squeezed(whole) == TOKEN_END_WORDS) {
        return Err(EMPTY_IDENTITY_TOKEN);
    }
    if !begins {
        return Err(NOT_AN_IDENTITY_TOKEN);
    }
    // A damaged token. The decoder says what is wrong with it, from the whole
    // text unless it would drop every line of that and call it empty.
    let kept = whole
        .lines()
        .any(|line| !line.trim().is_empty() && !line.trim().starts_with("-----"));
    Ok(if kept { whole.to_string() } else { body })
}
// END identity token check

async fn export_identity(
    api_client: &ApiClient,
    room_key_str: &str,
    format: OutputFormat,
) -> Result<()> {
    let room_owner_key = parse_room_key(room_key_str)?;

    // Get signing key and stored data from local storage
    let room_data = api_client
        .storage()
        .get_room(&room_owner_key)?
        .ok_or_else(|| {
            anyhow!("Room not found in local storage. You must be a member of this room.")
        })?;
    let (signing_key, _, _contract_key_str) = room_data;

    // Get self_authorized_member and invite_chain from storage
    let storage = api_client.storage().load_rooms()?;
    let key_str = bs58::encode(room_owner_key.as_bytes()).into_string();
    let room_info = storage
        .rooms
        .get(&key_str)
        .ok_or_else(|| anyhow!("Room data not found in storage"))?;

    let is_owner = signing_key.verifying_key() == room_owner_key;

    // Resolve AuthorizedMember and invite chain:
    // 1. Use cached self_authorized_member if available
    // 2. For owners: create a self-signed AuthorizedMember
    // 3. For non-owners: look up from network state
    let (authorized_member, invite_chain) =
        if let Some(am) = room_info.self_authorized_member.clone() {
            (am, room_info.invite_chain.clone())
        } else if is_owner {
            let owner_id = MemberId::from(&room_owner_key);
            let member = Member {
                owner_member_id: owner_id,
                invited_by: owner_id,
                member_vk: room_owner_key,
            };
            (AuthorizedMember::new(member, &signing_key), vec![])
        } else {
            // Try fetching from network state
            let state = api_client
                .get_room(&room_owner_key, false)
                .await
                .map_err(|_| anyhow!("{}", EXPORT_UNREADABLE))?;
            let vk = signing_key.verifying_key();
            let params = ChatRoomParametersV1 {
                owner: room_owner_key,
            };
            let Some(m) = state
                .members
                .members
                .iter()
                .find(|m| m.member.member_vk == vk)
            else {
                // Not listed: a newcomer (held, or pushed out with an entry this
                // device keeps) is told what they need (freenet/river#1218). A
                // stored entry that cannot be read is said, not taken for none.
                let stored = api_client
                    .storage()
                    .get_provisional_entry(&room_owner_key, &vk)
                    .map_err(|e| {
                        anyhow!(
                            "Cannot export: this device's stored newcomer entry for the \
                             room could not be read ({e})."
                        )
                    })?;
                let status = admission_status(
                    &state,
                    &params,
                    &vk,
                    stored.as_ref(),
                    crate::signed_time::now(),
                );
                let admits = river_core::room_state::admission::admits_by_pow(
                    &state.configuration.configuration,
                );
                return Err(anyhow!("{}", export_refusal(&status, admits)));
            };
            let chain = state
                .members
                .get_invite_chain(m, &params)
                .map_err(|e| anyhow!("Could not resolve invite chain: {}", e))?;
            (m.clone(), chain)
        };

    // Fetch fresh state from network to get current member_info (nickname) and room name
    let (member_info, room_name) = match api_client.get_room(&room_owner_key, false).await {
        Ok(room_state) => {
            let self_id = MemberId::from(&signing_key.verifying_key());
            // `canonical`, not a bare `.find()` (#411 round 8 item A): a state
            // can hold more than one member_info record for self, and a bare
            // first-match could export a losing (revoked) duplicate.
            let info = room_state.member_info.canonical(self_id).cloned();
            let name = match &room_state.configuration.configuration.display.name {
                river_core::room_state::privacy::SealedBytes::Public { value } => {
                    Some(String::from_utf8_lossy(value).to_string())
                }
                _ => None, // Private rooms: can't decrypt without secrets
            };
            (info, name)
        }
        Err(_) => (None, None), // Network unavailable; export without extras
    };

    // Wire-format safety check. The export's signing_key MUST match the
    // authorized_member.member.member_vk; otherwise importing the token
    // produces an identity whose secret key signs nothing the room
    // contract accepts.
    check_export_coherence(
        &signing_key,
        &authorized_member,
        api_client.storage().has_signing_key_override(),
    )?;

    let export = IdentityExport {
        room_owner: room_owner_key,
        authorized_member,
        invite_chain,
        member_info,
        room_name,
        // Carry the chosen nickname in plaintext so an export taken before
        // the private-room join-heal sealed `member_info` doesn't lose it on
        // re-import (freenet/river#298).
        self_nickname: room_info.nickname_of(&signing_key),
        // Carry the invitation-carried room secrets so a non-owner of a
        // private room can still forward useful `room_secrets` via
        // `invitation create` after re-importing on another device
        // (freenet/river#306). Empty for public rooms and for owners.
        invitation_secrets: room_info.invitation_secrets.clone(),
        signing_key,
    };

    let armored = export.to_armored_string();

    match format {
        OutputFormat::Json => {
            let json = serde_json::json!({
                "room": key_str,
                "token": armored,
            });
            println!("{}", serde_json::to_string_pretty(&json)?);
        }
        OutputFormat::Human => {
            eprintln!("WARNING: This token contains your private key. Treat it like a password.");
            eprintln!();
            println!("{}", armored);
        }
    }

    Ok(())
}

/// Decode a token given to `identity import`. Text that is not a token at all
/// (such as an old Export error copied by mistake) is said to be one in plain
/// words, not with the decoder's Base58 error (freenet/river#1218).
fn parse_pasted_token(armored: &str) -> Result<IdentityExport> {
    let payload = identity_token_payload(armored).map_err(|why| {
        anyhow!(match why {
            // There is no box to paste into here.
            NO_IDENTITY_TOKEN =>
                "The identity token is empty. Give it with --token, --file or on stdin.",
            why => why,
        })
    })?;
    IdentityExport::from_armored_string(&payload)
        .map_err(|e| anyhow!("Invalid identity token: {}", e))
}

async fn import_identity(
    api_client: &ApiClient,
    token: Option<String>,
    file: Option<String>,
    force: bool,
    format: OutputFormat,
) -> Result<()> {
    // Read token from argument, file, or stdin
    let armored = if let Some(t) = token {
        t
    } else if let Some(path) = file {
        std::fs::read_to_string(&path)
            .map_err(|e| anyhow!("Failed to read file '{}': {}", path, e))?
    } else {
        // Read from stdin
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| anyhow!("Failed to read from stdin: {}", e))?;
        buf
    };

    let export = parse_pasted_token(&armored)?;

    let room_key_str = bs58::encode(export.room_owner.as_bytes()).into_string();

    // Fast-path pre-check (freenet/river#414): compare against the RAW persisted
    // key (NOT `get_room`'s `--signing-key-file` override-resolved key) so we can
    // skip a pointless network GET when we'd only refuse, and emit the replace
    // warning. This is ADVISORY — the authoritative new-vs-overwrite + key-changed
    // decision is re-made atomically INSIDE `import_room_atomic`'s lock AFTER the
    // GET, so a concurrent `riverctl` import during the await cannot make us
    // overwrite (or skip the DM prune) on a stale view (Codex round-6 P1-5).
    let persisted_old_key = api_client
        .storage()
        .persisted_signing_key_bytes(&export.room_owner)?;
    if let Some(refusal) =
        import_overwrite_refusal(persisted_old_key.is_some(), force, &room_key_str)
    {
        return Err(anyhow!(refusal));
    }
    if persisted_old_key.is_some() {
        // force && exists: proceeding to replace — warn about the lost key.
        eprintln!(
            "WARNING: replacing the existing identity for room {}. The previous \
             signing key is lost unless you exported it first.",
            room_key_str
        );
    }

    // Fetch room state from the network. This serves two purposes depending on
    // which arm `import_room_atomic` takes:
    //   - NEW room: the fetched state is the initial local copy that gets stored.
    //   - OVERWRITE (room already exists): the stored state is KEPT untouched
    //     (room state is identity-independent — see `import_room_atomic`), so
    //     the fetched state here is DISCARDED. The GET still matters: it
    //     validates the room is reachable and drives any migration/heal side
    //     effects (`get_room` re-attempts `member_info` heal, contract-key
    //     migration, etc.) before we swap in the replacement identity.
    let room_state = api_client
        .get_room(&export.room_owner, false)
        .await
        .map_err(|e| {
            anyhow!(
                "Failed to fetch room state from network: {}. Is your Freenet node running?",
                e
            )
        })?;

    // Compute the nickname to persist BEFORE the atomic write so it goes into the
    // same `StoredRoomInfo` under one lock (a later rejoin restores it instead of
    // "Member"). Prefer the public-plaintext `member_info` nickname; else the
    // plaintext `self_nickname` the export carries. A private room's sealed
    // `member_info` nickname renders as an "[Encrypted: …]" placeholder via
    // `to_string_lossy` (worse than the fallback), so it is excluded here.
    let public_member_info_nickname = export.member_info.as_ref().and_then(|info| {
        info.member_info
            .preferred_nickname
            .is_public()
            .then(|| info.member_info.preferred_nickname.to_string_lossy())
    });
    let nickname_to_persist = public_member_info_nickname
        .clone()
        .or_else(|| export.self_nickname.clone());

    // Atomic import (freenet/river#414 P1-5): re-check existence + key and write
    // the full record (room + authorized member + invite chain + nickname) under
    // ONE lock, pruning the old identity's DM cache on a key change — all inside
    // the lock, so a concurrent import can't interleave. Seeds `invitation_secrets`
    // from the export so a non-owner of a private room keeps the secret across a
    // device migration (freenet/river#306).
    // Read: the import itself is purely local (it writes `rooms.json`), and the
    // key it records must be the generation the network paths will address.
    let contract_key = api_client
        .contract_key_for(&export.room_owner, crate::pointer::KeyIntent::Read)
        .await?;
    let outcome = api_client.storage().import_room_atomic(
        &export.room_owner,
        &export.signing_key,
        room_state,
        &contract_key,
        export.invitation_secrets.clone(),
        &export.authorized_member,
        &export.invite_chain,
        nickname_to_persist.as_deref(),
        force,
    )?;

    if outcome == crate::storage::ImportOutcome::RefusedNeedsForce {
        // A concurrent import created this room during our network GET — refuse
        // rather than silently overwrite it (this is the TOCTOU we now catch).
        return Err(anyhow!(import_overwrite_refusal(
            true,
            false,
            &room_key_str
        )
        .expect(
            "refusal message is Some for an existing room without --force"
        )));
    }

    // For the human/JSON summary, show the real nickname: prefer the
    // public-plaintext `member_info` nickname, then the carried plaintext
    // `self_nickname`, then "unknown". (A sealed private `member_info`
    // nickname renders as an "[Encrypted: …]" placeholder via
    // `to_string_lossy`, so the `self_nickname` fallback is more useful.)
    let nickname = public_member_info_nickname
        .or_else(|| export.self_nickname.clone())
        .or_else(|| {
            export
                .member_info
                .as_ref()
                .map(|i| i.member_info.preferred_nickname.to_string_lossy())
        })
        .unwrap_or_else(|| "unknown".to_string());

    match format {
        OutputFormat::Json => {
            let json = serde_json::json!({
                "status": "imported",
                "room": room_key_str,
                "nickname": nickname,
            });
            println!("{}", serde_json::to_string_pretty(&json)?);
        }
        OutputFormat::Human => {
            println!("Identity imported successfully for room {}", room_key_str);
            println!("Nickname: {}", nickname);
        }
    }

    Ok(())
}

/// Decide whether an identity import must be refused because the room already
/// has a stored identity and the user did not opt into replacing it.
///
/// Returns the refusal message when the import should be blocked (an identity
/// exists and `force` is false), or `None` when the import may proceed —
/// either the room is new, or `--force`/`--overwrite` authorizes the replace
/// (freenet/river#414). Pure, so the guard is unit-testable without a node.
fn import_overwrite_refusal(room_exists: bool, force: bool, room_key_str: &str) -> Option<String> {
    if room_exists && !force {
        Some(format!(
            "You already have an identity for room {room}. \
             Re-run with `--force` (alias `--overwrite`) to replace it, or \
             remove it first with `riverctl room leave {room}`. Replacing loses \
             your current signing key for this room unless you exported it \
             first with `riverctl identity export {room}`.",
            room = room_key_str
        ))
    } else {
        None
    }
}

fn parse_room_key(s: &str) -> Result<VerifyingKey> {
    let bytes = bs58::decode(s)
        .into_vec()
        .map_err(|e| anyhow!("Invalid base58 room key: {}", e))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("Room key must be 32 bytes"))?;
    VerifyingKey::from_bytes(&bytes).map_err(|e| anyhow!("Invalid verifying key: {}", e))
}

/// Wire-format coherence guard for identity export.
///
/// The export's `signing_key` MUST match `authorized_member.member.member_vk`;
/// otherwise importing the token produces an identity whose secret key signs
/// nothing the room contract accepts. The guard itself is unconditional — only
/// the diagnostic hint adapts to context.
///
/// The hint branches on whether a signing-key override is active:
/// - **Override set**: the usual cause is `--signing-key-file` /
///   `RIVER_SIGNING_KEY_FILE` pointing at one identity while `rooms.json` still
///   holds another identity's cached `AuthorizedMember`. Tell the user to drop
///   or re-point the override.
/// - **No override**: the override hint would mislead — the check can also fire
///   when `rooms.json` is internally inconsistent (e.g. the chat-delegate sync
///   wrote `signing_key_bytes` for one identity but `self_authorized_member`
///   for another, the bug-class that motivated this guard). Point the user at
///   the corruption instead of an override they never set.
fn check_export_coherence(
    signing_key: &SigningKey,
    authorized_member: &AuthorizedMember,
    has_signing_key_override: bool,
) -> Result<()> {
    if signing_key.verifying_key() == authorized_member.member.member_vk {
        return Ok(());
    }

    let hint = if has_signing_key_override {
        "This usually happens when `--signing-key-file` / `RIVER_SIGNING_KEY_FILE` \
         overrides the signing identity but `rooms.json` still holds another \
         identity's cached membership state. Re-run without the override (or with \
         the override pointing at THIS identity) to produce a coherent token."
    } else {
        "`rooms.json` appears corrupted: its cached AuthorizedMember.member_vk does \
         not match the room's stored signing key. Try re-accepting the invitation, \
         or import a fresh identity token for this room."
    };

    Err(anyhow!(
        "Refusing to export an identity with mismatched signing key and \
         authorized member. The signing key's verifying key does not match the \
         cached AuthorizedMember.member_vk for this room. {hint}"
    ))
}

#[cfg(test)]
mod whoami_payload_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::member::MemberId;

    fn identity(nickname: Option<&str>) -> SelfIdentity {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let vk = sk.verifying_key();
        SelfIdentity {
            member_id: MemberId::from(&vk),
            verifying_key: vk,
            nickname: nickname.map(str::to_string),
            is_owner: false,
        }
    }

    /// The JSON field NAMES are the contract with a bridge — `cli/README.md`
    /// documents `| jq -r .member_id`. Renaming one silently breaks every
    /// consumer, so pin them.
    #[test]
    fn whoami_json_field_names_are_stable() {
        let id = identity(Some("bridge-bot"));
        let json = whoami_json("ROOMKEY", &id, "stored");

        assert_eq!(json["room"], "ROOMKEY");
        assert_eq!(json["member_id"], id.member_id.to_string());
        assert_eq!(
            json["verifying_key"],
            bs58::encode(id.verifying_key.as_bytes()).into_string()
        );
        assert_eq!(json["nickname"], "bridge-bot");
        assert_eq!(json["is_owner"], false);
        assert_eq!(json["signing_key_source"], "stored");

        let keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys.len(),
            6,
            "unexpected field count — adding a field is fine, but update this \
             pin and the README so consumers learn about it: {keys:?}"
        );
    }

    /// `member_id` must be the `Display` form (what `message list/stream` puts
    /// in `author`), not a debug or byte rendering.
    #[test]
    fn whoami_json_member_id_matches_author_display_form() {
        let id = identity(None);
        let json = whoami_json("ROOMKEY", &id, "stored");
        // `author` in message JSON is `msg.message.author.to_string()`.
        assert_eq!(json["member_id"], id.member_id.to_string());
        assert!(!json["member_id"].as_str().unwrap().contains("MemberId"));
    }

    /// A missing nickname is JSON `null`, not `"None"` or `""` — a bridge
    /// checking for absence should not have to string-match.
    #[test]
    fn whoami_json_absent_nickname_is_null() {
        let json = whoami_json("ROOMKEY", &identity(None), "override");
        assert_eq!(json["nickname"], serde_json::Value::Null);
        assert_eq!(json["signing_key_source"], "override");
    }
}

#[cfg(test)]
mod whoami_wiring_tests {
    /// `identity whoami` must be answered from local storage BEFORE the API
    /// client is constructed (freenet/river#438). `ApiClient::new*` opens a
    /// WebSocket eagerly, so routing whoami through it makes a pure
    /// `rooms.json` read fail outright when the node is down — which is
    /// exactly when a bridge most needs to know its own member ID. This pins
    /// the short-circuit; a refactor that folds whoami back into the general
    /// dispatch fails here.
    ///
    /// These scrapes are a backstop with a readable failure message; the
    /// BEHAVIOURAL proof is `cli/tests/whoami_offline.rs`, which runs the real
    /// binary against a dead node URL. Anchors here are deliberately short
    /// (`identity::whoami(`, not a full argument list) — an earlier version
    /// pinned the whole call and false-failed the moment an argument was
    /// added, which is noise, not signal.
    #[test]
    fn whoami_short_circuits_before_client_creation() {
        let main_src = include_str!("../main.rs");
        let whoami_at = main_src.find("identity::whoami(").expect(
            "main must dispatch `identity whoami` directly against Storage. Do \
             NOT route it through ApiClient — that opens a WebSocket and makes \
             an offline, node-free lookup impossible (freenet/river#438).",
        );
        // The short-circuit must come BEFORE the client is built, or it buys
        // nothing: the connection would already have been attempted.
        let client_at = main_src
            .find("ApiClient::new_with_signing_key_override(")
            .expect("client construction present");
        assert!(
            whoami_at < client_at,
            "the whoami short-circuit must precede ApiClient construction in \
             main; otherwise the WebSocket handshake still runs first."
        );
    }

    /// The short-circuit must honour `--signing-key-file`, or whoami would
    /// report the persisted identity while messages get signed by the
    /// override — reporting an id that matches none of the bridge's own
    /// messages, the precise failure this feature exists to prevent.
    #[test]
    fn whoami_short_circuit_passes_signing_key_override() {
        let main_src = include_str!("../main.rs");
        // Anchor BOTH ends on code, never on a comment: an earlier version
        // anchored the end on a `// Create API client` comment, so deleting
        // the comment was a false failure with a misdirecting message.
        let start = main_src
            .find("identity::whoami(")
            .expect("whoami short-circuit present");
        let end = main_src
            .find("ApiClient::new_with_signing_key_override(")
            .expect("client construction follows");
        // Search back from the dispatch to the Storage the short-circuit built.
        let block_start = main_src[..start]
            .rfind("Storage::new_with_override(")
            .expect("short-circuit builds its own Storage");
        let block = &main_src[block_start..end];
        assert!(
            block.contains("signing_key_override"),
            "the whoami short-circuit must pass `signing_key_override` into \
             Storage, so `--signing-key-file` / RIVER_SIGNING_KEY_FILE selects \
             the reported identity (freenet/river#438)."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::compute_contract_key;
    use crate::storage::Storage;
    use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
    use river_core::room_state::member::{Member, MemberId};
    use river_core::room_state::ChatRoomStateV1;
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn signing_key_from_seed(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    /// Minimal valid room state owned by `owner_sk` (matches the helper in
    /// `storage.rs` tests).
    fn create_test_state(owner_sk: &SigningKey) -> ChatRoomStateV1 {
        let owner_vk = owner_sk.verifying_key();
        let mut state = ChatRoomStateV1::default();
        let config = Configuration {
            owner_member_id: owner_vk.into(),
            ..Default::default()
        };
        state.configuration = AuthorizedConfigurationV1::new(config, owner_sk);
        state
    }

    /// End-to-end round-trip for freenet/river#306: a non-owner export that
    /// carries `invitation_secrets` must, after armor → decode → the
    /// storage-seeding step `import_identity` performs, leave the secrets
    /// retrievable via `get_invitation_secrets`. This is the exact wiring the
    /// issue asks for (export populates the field, import seeds storage via
    /// `add_room_with_invitation_secrets`), exercised without a live node by
    /// driving the same `Storage` call the import path uses.
    #[test]
    fn invitation_secrets_survive_export_armor_import_persist() {
        let owner_sk = signing_key_from_seed(7);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);

        // A non-owner member invited by the owner.
        let member_sk = signing_key_from_seed(8);
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: member_sk.verifying_key(),
        };
        let authorized_member = AuthorizedMember::new(member, &owner_sk);

        let mut invitation_secrets: HashMap<u32, [u8; 32]> = HashMap::new();
        invitation_secrets.insert(0, [0xABu8; 32]);
        invitation_secrets.insert(2, [0xCDu8; 32]);

        let export = IdentityExport {
            room_owner: owner_vk,
            signing_key: member_sk.clone(),
            authorized_member,
            invite_chain: vec![],
            member_info: None,
            room_name: None,
            self_nickname: None,
            invitation_secrets: invitation_secrets.clone(),
        };

        // Export → armor → wipe → decode, exactly as a device migration would.
        let armored = export.to_armored_string();
        let decoded = IdentityExport::from_armored_string(&armored).unwrap();

        // Import-persist step: a fresh storage (the "new device") seeds the
        // room from the decoded export, mirroring `import_identity`.
        let temp_dir = TempDir::new().unwrap();
        let storage = Storage::new(Some(temp_dir.path().to_str().unwrap())).unwrap();
        // bundled-wasm-ok: a test seeding local storage directly, with no node
        // connection and so no resolved generation to derive from.
        let contract_key = compute_contract_key(&decoded.room_owner);
        storage
            .add_room_with_invitation_secrets(
                &decoded.room_owner,
                &decoded.signing_key,
                create_test_state(&owner_sk),
                &contract_key,
                decoded.invitation_secrets.clone(),
            )
            .unwrap();

        // The persisted secrets must match the originals byte-for-byte. Before
        // the #306 fix the export dropped the field and this returned empty.
        let retrieved = storage.get_invitation_secrets(&owner_vk).unwrap();
        assert_eq!(
            retrieved, invitation_secrets,
            "invitation_secrets must survive export → import → persist"
        );
    }

    /// A public-room (or pre-#306) export carries no secrets; the import path
    /// must persist an empty map, not panic or invent entries.
    #[test]
    fn empty_invitation_secrets_round_trip_to_empty() {
        let owner_sk = signing_key_from_seed(9);
        let owner_vk = owner_sk.verifying_key();
        let owner_id = MemberId::from(&owner_vk);
        let member = Member {
            owner_member_id: owner_id,
            invited_by: owner_id,
            member_vk: owner_vk,
        };
        let authorized_member = AuthorizedMember::new(member, &owner_sk);

        let export = IdentityExport {
            room_owner: owner_vk,
            signing_key: owner_sk.clone(),
            authorized_member,
            invite_chain: vec![],
            member_info: None,
            room_name: None,
            self_nickname: None,
            invitation_secrets: HashMap::new(),
        };

        let armored = export.to_armored_string();
        let decoded = IdentityExport::from_armored_string(&armored).unwrap();
        assert!(decoded.invitation_secrets.is_empty());

        let temp_dir = TempDir::new().unwrap();
        let storage = Storage::new(Some(temp_dir.path().to_str().unwrap())).unwrap();
        // bundled-wasm-ok: a test seeding local storage directly, with no node
        // connection and so no resolved generation to derive from.
        let contract_key = compute_contract_key(&decoded.room_owner);
        storage
            .add_room_with_invitation_secrets(
                &decoded.room_owner,
                &decoded.signing_key,
                create_test_state(&owner_sk),
                &contract_key,
                decoded.invitation_secrets.clone(),
            )
            .unwrap();

        assert!(storage
            .get_invitation_secrets(&owner_vk)
            .unwrap()
            .is_empty());
    }

    /// Build an `AuthorizedMember` signed by `key` (the member is `key`'s own
    /// identity, mirroring an owner/self-signed membership).
    fn authorized_member_for(key: &SigningKey) -> AuthorizedMember {
        let vk = key.verifying_key();
        let id = MemberId::from(&vk);
        let member = Member {
            owner_member_id: id,
            invited_by: id,
            member_vk: vk,
        };
        AuthorizedMember::new(member, key)
    }

    #[test]
    fn coherence_passes_when_signing_key_matches_member() {
        let key = signing_key_from_seed(1);
        let am = authorized_member_for(&key);
        // Both override and no-override must accept a coherent pair.
        assert!(check_export_coherence(&key, &am, true).is_ok());
        assert!(check_export_coherence(&key, &am, false).is_ok());
    }

    #[test]
    fn coherence_error_mentions_override_when_override_set() {
        // AuthorizedMember signed by key A; export attempted with key B as the
        // active override → mismatch, override-set wording.
        let key_a = signing_key_from_seed(1);
        let key_b = signing_key_from_seed(2);
        assert_ne!(key_a.to_bytes(), key_b.to_bytes());
        let am = authorized_member_for(&key_a);

        let err =
            check_export_coherence(&key_b, &am, true).expect_err("mismatched keys must error");
        let msg = err.to_string();
        assert!(
            msg.contains("--signing-key-file") || msg.contains("RIVER_SIGNING_KEY_FILE"),
            "override-set hint should reference the override mechanism, got: {msg}"
        );
        assert!(
            !msg.contains("corrupted"),
            "override-set hint should not blame corruption, got: {msg}"
        );
    }

    #[test]
    fn coherence_error_mentions_corruption_when_no_override() {
        // Same mismatch, but no override active → corruption wording, and it
        // must NOT tell the user to drop an override they never set.
        let key_a = signing_key_from_seed(1);
        let key_b = signing_key_from_seed(2);
        let am = authorized_member_for(&key_a);

        let err =
            check_export_coherence(&key_b, &am, false).expect_err("mismatched keys must error");
        let msg = err.to_string();
        assert!(
            msg.contains("corrupted"),
            "no-override hint should point at corruption, got: {msg}"
        );
        assert!(
            !msg.contains("--signing-key-file") && !msg.contains("RIVER_SIGNING_KEY_FILE"),
            "no-override hint must not reference an override the user never set, got: {msg}"
        );
    }

    /// freenet/river#414: without `--force`, importing over an existing room
    /// refuses — and the refusal must name `--force`, its `--overwrite` alias,
    /// and the room. With `--force`, or for a brand-new room, it proceeds.
    #[test]
    fn import_overwrite_refusal_matrix() {
        let room = "ExampleRoomKey58";

        // Brand-new room: never refuse, force or not.
        assert!(import_overwrite_refusal(false, false, room).is_none());
        assert!(import_overwrite_refusal(false, true, room).is_none());

        // Existing room, no force: refuse with the improved message.
        let msg = import_overwrite_refusal(true, false, room).expect("must refuse without --force");
        assert!(
            msg.contains("--force"),
            "refusal must point at --force, got: {msg}"
        );
        assert!(
            msg.contains("--overwrite"),
            "refusal must mention the --overwrite alias, got: {msg}"
        );
        assert!(
            msg.contains(room),
            "refusal should name the room, got: {msg}"
        );

        // Existing room, force: proceed (no refusal).
        assert!(
            import_overwrite_refusal(true, true, room).is_none(),
            "--force must authorize replacing an existing identity"
        );
    }

    /// freenet/river#414: importing with `--force` and a new signing key must
    /// REPLACE the stored identity in place (not error, not duplicate). The real
    /// import path now does this atomically under one lock via
    /// `Storage::import_room_atomic` (exercised by the `import_room_atomic_*`
    /// tests, which the async `import_identity` needs a live node to drive
    /// end-to-end). This test instead drives the underlying `Storage` mutators
    /// directly to assert the in-place-overwrite CONTRACT they rely on: writing
    /// the same owner key twice keeps a single room entry and swaps the stored
    /// signing key.
    #[test]
    fn force_import_overwrites_stored_identity() {
        let owner_sk = signing_key_from_seed(21);
        let owner_vk = owner_sk.verifying_key();

        let old_sk = signing_key_from_seed(22);
        let new_sk = signing_key_from_seed(23);
        assert_ne!(old_sk.to_bytes(), new_sk.to_bytes());

        let temp_dir = TempDir::new().unwrap();
        let storage = Storage::new(Some(temp_dir.path().to_str().unwrap())).unwrap();
        // bundled-wasm-ok: a test seeding local storage directly, with no node
        // connection and so no resolved generation to derive from.
        let contract_key = compute_contract_key(&owner_vk);

        // First import establishes the OLD identity.
        storage
            .add_room(
                &owner_vk,
                &old_sk,
                create_test_state(&owner_sk),
                &contract_key,
            )
            .unwrap();
        let (stored, _, _) = storage.get_room(&owner_vk).unwrap().unwrap();
        assert_eq!(
            stored.to_bytes(),
            old_sk.to_bytes(),
            "precondition: OLD identity is stored"
        );

        // Re-write the same owner key with the NEW signing key via the storage
        // mutators (overwrite + authorized-member store). This is NOT the exact
        // sequence the import path runs today (that's the single-lock
        // `import_room_atomic`); it drives the same primitives directly to assert
        // the overwrite-in-place contract those upper layers depend on.
        storage
            .add_room_with_invitation_secrets(
                &owner_vk,
                &new_sk,
                create_test_state(&owner_sk),
                &contract_key,
                HashMap::new(),
            )
            .unwrap();
        storage
            .store_authorized_member(&owner_vk, &authorized_member_for(&new_sk), &[])
            .unwrap();

        let (stored, _, _) = storage.get_room(&owner_vk).unwrap().unwrap();
        assert_eq!(
            stored.to_bytes(),
            new_sk.to_bytes(),
            "force import must overwrite the stored signing key with the imported one"
        );
        assert_eq!(
            storage.load_rooms().unwrap().rooms.len(),
            1,
            "overwrite replaces in place — no duplicate room entry"
        );
    }
}

#[cfg(test)]
mod newcomer_export_tests {
    //! freenet/river#1218: what riverctl says to a newcomer on export, and to
    //! text that is not a token on import.
    use super::*;
    use river_core::room_state::admission::AdmissionRequirements;

    fn needs(reason: NeedsAdmissionReason) -> AdmissionStatus {
        AdmissionStatus::NeedsAdmission {
            reason,
            requirements: AdmissionRequirements::InviteOnly,
        }
    }

    #[test]
    fn a_newcomer_held_or_pushed_out_is_told_export_waits_for_a_sponsor() {
        let held = export_refusal(&AdmissionStatus::Provisional, true);
        assert_eq!(held, EXPORT_NEWCOMER);
        assert!(held.contains("once a member sponsors you"));
        let raised = || {
            needs(NeedsAdmissionReason::PolicyChanged(
                river_core::room_state::provisional::AdmissionError::InsufficientWork {
                    required: 22,
                    achieved: 20,
                },
            ))
        };
        for status in [
            needs(NeedsAdmissionReason::Pruned),
            needs(NeedsAdmissionReason::RoomFull),
            raised(),
        ] {
            let text = export_refusal(&status, true);
            assert_eq!(text, EXPORT_PRUNED_NEWCOMER, "{status:?}");
            assert!(text.contains("Send a message so members can see you"));
            // The room went invite-only: not a newcomer any more, as on the
            // web and in the desktop app.
            assert_eq!(
                export_refusal(&status, false),
                EXPORT_NO_MEMBERSHIP,
                "{status:?}"
            );
        }
        for status in [
            needs(NeedsAdmissionReason::NeverAdmitted),
            needs(NeedsAdmissionReason::Shadowed),
            AdmissionStatus::Banned,
        ] {
            assert_eq!(
                export_refusal(&status, true),
                EXPORT_NO_MEMBERSHIP,
                "{status:?}"
            );
        }
        for text in [
            EXPORT_NEWCOMER,
            EXPORT_PRUNED_NEWCOMER,
            EXPORT_NO_MEMBERSHIP,
            EXPORT_UNREADABLE,
        ] {
            assert!(!text.contains("Try sending a message"), "{text}");
            assert!(!text.contains('\u{2014}'), "{text}");
        }
    }

    fn real_token() -> String {
        let owner = SigningKey::from_bytes(&[7u8; 32]);
        let owner_id = MemberId::from(&owner.verifying_key());
        IdentityExport {
            room_owner: owner.verifying_key(),
            signing_key: owner.clone(),
            authorized_member: AuthorizedMember::new(
                Member {
                    owner_member_id: owner_id,
                    invited_by: owner_id,
                    member_vk: owner.verifying_key(),
                },
                &owner,
            ),
            invite_chain: vec![],
            member_info: None,
            room_name: None,
            self_nickname: None,
            invitation_secrets: Default::default(),
        }
        .to_armored_string()
    }

    #[test]
    fn import_says_a_sentence_is_not_a_token_and_still_takes_real_ones() {
        for text in [
            "Cannot export: membership data not available. Try sending a message first.",
            "Thanks",
        ] {
            let err = parse_pasted_token(text).unwrap_err().to_string();
            assert_eq!(err, NOT_AN_IDENTITY_TOKEN, "{text:?}");
            assert!(!err.contains("Base58"));
        }
        let token = real_token();
        parse_pasted_token(&token).expect("an armored token");
        // Saved by Notepad, with a byte order mark first.
        parse_pasted_token(&format!("\u{feff}{token}")).expect("a token after a BOM");
        let bare: String = token
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect::<Vec<_>>()
            .join("\n");
        parse_pasted_token(&bare).expect("a bare token, armor left off");
        // A damaged token keeps the decoder's own reason.
        assert!(parse_pasted_token(
            "-----BEGIN RIVER IDENTITY-----\nnot base58\n-----END RIVER IDENTITY-----"
        )
        .unwrap_err()
        .to_string()
        .starts_with("Invalid identity token:"));
    }

    /// `token` as other apps hand it back: a notes or chat app can lose or
    /// change the line breaks, swap in look-alike characters, or lose part of
    /// the marker lines.
    fn mangled(token: &str) -> Vec<(&'static str, String)> {
        let bare: Vec<&str> = token.lines().filter(|l| !l.starts_with("-----")).collect();
        assert!(bare.len() > 1, "premise: the token has line breaks to lose");
        vec![
            ("as exported", token.to_string()),
            ("flattened with spaces", token.replace('\n', " ")),
            ("flattened with nothing", token.replace('\n', "")),
            ("CRLF", token.replace('\n', "\r\n")),
            ("a blank line between lines", token.replace('\n', "\n\n")),
            ("no markers", bare.join("\n")),
            ("no markers, flattened with spaces", bare.join(" ")),
            ("no markers, flattened with nothing", bare.concat()),
            ("no-break spaces", token.replace(['\n', ' '], "\u{a0}")),
            ("zero-width spaces", token.replace('\n', "\u{200b}")),
            (
                "a marker split over two lines",
                token.replace("RIVER ", "RIVER\n"),
            ),
            ("dashes joined", token.replace("-----", "\u{2014}\u{2014}-")),
            ("last dashes missed", token[..token.len() - 3].to_string()),
            ("END cut short", token[..token.len() - 10].to_string()),
            (
                "byte order mark, flattened",
                format!("\u{feff}{}", token.replace('\n', " ")),
            ),
            ("rewrapped", token.replacen('\n', " ", 1)),
            ("text around it", format!("My token:\n{token} thanks")),
            (
                "text around it, flattened",
                format!("My token: {} (edited)", token.replace('\n', " ")),
            ),
            (
                "BEGIN's last dashes missed",
                token.replacen("IDENTITY-----", "IDENTITY", 1),
            ),
            (
                "END's first dashes missed",
                token.replace("-----END", "END"),
            ),
            ("no dashes", token.replace('-', "")),
            ("direction marks", format!("\u{202a}{token}\u{202c}")),
        ]
    }

    /// A notes app that lost the token's line breaks must not lose the
    /// identity: one line of it used to be read as an empty token.
    #[test]
    fn a_token_mangled_by_another_app_still_imports() {
        let token = real_token();
        let real = IdentityExport::from_armored_string(&token).unwrap();
        for (how, text) in mangled(&token) {
            let got = parse_pasted_token(&text).unwrap_or_else(|e| panic!("{how}: {e}"));
            assert_eq!(got.to_armored_string(), real.to_armored_string(), "{how}");
        }
    }

    /// Reading the text more leniently skips none of the decoder's checks.
    #[test]
    fn a_mangled_token_still_has_to_check_out() {
        let mut wrong_key = IdentityExport::from_armored_string(&real_token()).unwrap();
        wrong_key.signing_key = SigningKey::from_bytes(&[99; 32]);
        let mut forged = IdentityExport::from_armored_string(&real_token()).unwrap();
        forged.authorized_member.signature = ed25519_dalek::Signature::from_bytes(&[1; 64]);
        // An inviter in the chain whose own record nobody signed.
        let mut chain = IdentityExport::from_armored_string(&real_token()).unwrap();
        let mut link = chain.authorized_member.clone();
        link.signature = ed25519_dalek::Signature::from_bytes(&[1; 64]);
        chain.invite_chain.push(link);
        for (export, why) in [
            (wrong_key, "does not match"),
            (forged, "Invalid authorized_member signature"),
            (chain, "Invalid invite chain signature"),
        ] {
            for (how, text) in mangled(&export.to_armored_string()) {
                let err = parse_pasted_token(&text).unwrap_err().to_string();
                assert!(err.contains(why), "{how}: {err}");
            }
        }
        // Two tokens at once is not one token.
        let two = format!("{0} {0}", real_token());
        assert!(parse_pasted_token(&two).is_err());
    }

    /// Whatever the decoder took by itself still imports: it ignores any line that
    /// starts with five dashes, whatever the line says.
    #[test]
    fn everything_the_decoder_takes_still_imports() {
        let token = real_token();
        for text in [
            token.replace("-----BEGIN RIVER IDENTITY", "-----begin river identity"),
            token.replace("-----END RIVER IDENTITY-----", "-----END"),
            format!("{token} thanks"),
            format!("{token}\n----- sent from my phone"),
            format!("-----Original message-----\n{token}"),
        ] {
            IdentityExport::from_armored_string(&text).expect("premise: the decoder takes it");
            let got = parse_pasted_token(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(got.to_armored_string(), token);
        }
    }

    /// Text with dashes in it, or that names the markers, is still not a token.
    #[test]
    fn text_with_dashes_is_not_called_an_empty_token() {
        for text in [
            "-",
            "-----",
            "\u{2014}",
            "RIVER-ID",
            "T-R-Y",
            "END",
            "-----END RIVER IDENTITY-----\nsome words",
            NOT_AN_IDENTITY_TOKEN,
        ] {
            let err = parse_pasted_token(text).unwrap_err().to_string();
            assert_eq!(err, NOT_AN_IDENTITY_TOKEN, "{text:?}");
        }
        // A damaged token on one line gets the decoder's reason, not "empty".
        let damaged = "-----BEGIN RIVER IDENTITY----- not/base58 -----END RIVER IDENTITY-----";
        let err = parse_pasted_token(damaged).unwrap_err().to_string();
        assert!(err.contains("Base58"), "{err}");
    }

    /// `--token` takes a token, which starts with dashes, as its own argument.
    #[test]
    fn the_token_option_takes_an_armored_token() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(subcommand)]
            command: IdentityCommands,
        }
        for given in [real_token(), real_token().replace('\n', " ")] {
            let cli = <Cli as clap::Parser>::try_parse_from([
                "identity", "import", "--token", &given, "--force",
            ])
            .unwrap_or_else(|e| panic!("{e}"));
            match cli.command {
                IdentityCommands::Import { token, force, .. } => {
                    assert_eq!(token.as_deref(), Some(given.as_str()));
                    assert!(force);
                }
                _ => panic!("not import"),
            }
        }
    }

    /// An empty box and markers with nothing between them each say what to do.
    #[test]
    fn nothing_to_import_is_said_plainly() {
        for blank in ["", "  \n\t", "\u{feff}"] {
            let err = parse_pasted_token(blank).unwrap_err().to_string();
            assert_eq!(
                err, "The identity token is empty. Give it with --token, --file or on stdin.",
                "{blank:?}"
            );
        }
        for hollow in [
            "-----BEGIN RIVER IDENTITY-----\n-----END RIVER IDENTITY-----",
            "-----BEGIN RIVER IDENTITY----- -----END RIVER IDENTITY-----",
            "-----BEGIN RIVER IDENTITY-----",
        ] {
            let err = parse_pasted_token(hollow).unwrap_err().to_string();
            assert_eq!(
                err,
                "There is nothing between the BEGIN and END lines. \
                 Copy the whole token and try again.",
                "{hollow:?}"
            );
        }
    }
}
