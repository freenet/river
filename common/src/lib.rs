pub mod chat_delegate;
pub mod crypto_values;
#[cfg(feature = "ecies")]
pub mod ecies;
/// The message history kept on the user's own node. Gated on the `history`
/// feature (client crates only), so the WASM builds keep byte-identical WASM.
#[cfg(feature = "history")]
pub mod history;
/// An invitation to a room as the web UI encodes it, for clients other than the
/// web UI. Gated on the `invitation` feature (client crates only), so the WASM
/// builds keep byte-identical WASM.
#[cfg(any(feature = "invitation", test))]
pub mod invitation;
pub mod key_derivation;
/// `@mention` codec (freenet/river @mentions feature). Gated on the `mentions`
/// feature so the room-contract / chat-delegate WASM builds (which do not
/// enable it) keep byte-identical WASM and stable keys. Pure client concern:
/// the contract treats message content as opaque bytes and never parses it.
#[cfg(feature = "mentions")]
pub mod mention;
/// Legacy room-contract migration registry (freenet/river#292). Gated on the
/// `migration` feature so the room-contract / chat-delegate WASM builds (which
/// do not enable it) keep byte-identical WASM and stable keys.
#[cfg(feature = "migration")]
pub mod migration;
/// A client's record of its own DM purges and the purge envelope it re-signs
/// when the room's winning envelope omits one. Gated on the `own-purges`
/// feature (client crates only), so the WASM builds keep byte-identical WASM.
#[cfg(any(feature = "own-purges", test))]
pub mod own_purges;
#[cfg(feature = "pq-kem")]
pub mod pq_dm;
/// Hybrid X25519 + ML-KEM-1024 key encapsulation. Gated on `pq-kem`.
#[cfg(feature = "pq-kem")]
pub mod pq_kem;
#[cfg(feature = "pq-kem")]
pub mod pq_secrets;
/// Algorithm tags and lengths of River's post-quantum fields, for the
/// contract's shape checks. No post-quantum code.
pub mod pq_wire;
pub mod room_state;
pub mod signed_time;
/// The rooms the web UI stores in the chat delegate: reading them, and adding a
/// room to them. Gated on the `stored-rooms` feature (client crates only), so
/// the WASM builds keep byte-identical WASM.
#[cfg(any(feature = "stored-rooms", test))]
pub mod stored_rooms;
pub mod util;
pub mod web_container;

pub use room_state::ChatRoomStateV1;
pub use signed_time::SignedTime;
pub use web_container::WebContainerMetadata;
