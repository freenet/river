# River: group chat with no backend

River is a group chat app whose backend is a global peer-to-peer network instead of cloud servers.
Nobody runs a server for River, and nobody self-hosts. Every room lives on Freenet, a network
made up of the computers of the people who run it. The network caches and serves each room from
nodes near whoever is asking, so a busy room gets *more* capacity as it gets more popular. In the
server model, that traffic is a bill someone has to pay.

![Screenshot of chat interface](screenshot.png)

## Contents

- [Wait, no backend?](#wait-no-backend)
- [How it works](#how-it-works)
- [Why not Matrix, Discord, or Signal?](#why-not-matrix-discord-or-signal)
- [Features](#features)
- [Getting started](#getting-started)
- [Back up or move your rooms](#back-up-or-move-your-rooms)
- [Command-line client (optional)](#command-line-client-optional)
- [Building from source](#building-from-source)
- [Access control](#access-control)
- [Privacy model](#privacy-model)
- [Architecture](#architecture)
- [License](#license)

## Wait, no backend?

Most apps you use are shaped like this:

```
your browser  ──▶  servers you operate  ──▶  a database you operate
```

River is shaped like this:

```
your browser  ──▶  Freenet, a global peer-to-peer network
                   (that nobody operates for River)
```

There is no backend behind River that anyone runs or pays for. River is a chat app, and it also
shows that an application built this way needs no backend at all. You install Freenet once, and
any number of apps can run on it the same way.

River is decentralized in the original sense of the word: no servers, no company, and no
blockchain, token, or coins anywhere. It is code running on a shared network.

## How it works

On Freenet, the unit of deployment is a *contract*: a small piece of WebAssembly that defines what
valid state looks like and how it is allowed to change. A River room is one such contract. Its state
(members, messages, bans, encryption keys) lives on the network, replicated across the nodes that
care about it. Every change is cryptographically signed, so any node can verify it without
trusting anyone.

That design has three consequences:

- **A room outlives its creator's session.** It stays available on the network whether or not the
  person who made it is online.
- **Popularity adds capacity.** A room in demand is cached on more nodes, so it gets faster and more
  resilient as it grows, not slower.
- **State is self-validating.** Every message and membership change carries its own signature, so
  anyone can host or migrate a room's data without being able to forge it.

Freenet uses small-world routing, so any node can locate any contract in a logarithmic number of
hops. That is how River rooms scale without servers.

## Why not Matrix, Discord, or Signal?

Those systems decentralize to different degrees, but each keeps servers somewhere:

| System | Where the servers are | What River does instead |
|---|---|---|
| Discord, Slack, Signal | Central servers operated by a company | No company server. The Freenet network hosts each room |
| Matrix | Federated homeservers, each one run by someone | No homeserver to choose or operate |
| Nostr | Relays, which are servers | No relays. Nodes cache the rooms people ask for |
| Briar, Tox | None, but device to device, so both parties must be online | Rooms persist on the network when their creator is offline |

## Features

- Real-time group chat
- Public rooms and private rooms (end-to-end encrypted)
- One-click invite links
- Message history and search on your own node, for messages the room no longer holds (River saves
  what it sees while it is open)
- Invitation-tree moderation (manage or ban anyone you invited, or anyone downstream)
- Native desktop app (Windows, macOS, and Linux) and browser UI
- Scriptable from the command line with `riverctl` (useful for bots and AI agents)

## Getting started

There is no River server to sign up for and no account to create. Pick whichever way suits you:

- **Desktop app (Windows, macOS, Linux):** Download a prebuilt release from
  [freenet.org/river/#desktop](https://freenet.org/river/#desktop) (signed, notarized macOS DMG,
  signed Windows installer, or Linux `install.sh` and tarball). If Freenet is not running yet, the
  app offers to install it for you, and installed copies apply signed self-updates. See
  [apps/desktop/README.md](apps/desktop/README.md) for setup details and troubleshooting.
- **Browser on your own Freenet node:** Install Freenet by following the
  [quickstart guide](https://freenet.org/quickstart/), then click the invite link on that page to
  open River in your browser.
- **Try without installing:** Open [freenet.org/try/](https://freenet.org/try/) to join the
  official room in your browser on a hosted peer.

From River you can create your own rooms and share their invite links. To join someone else's room
you need an invitation from a current member.

## Back up or move your rooms

Your rooms, your identity in each one and your direct messages are kept by the Freenet node on your
computer, not in the browser. Copying the node's data folder backs up all of them at once, along
with the data of every other Freenet app you use.

| System | Data folder, unless you chose another |
|---|---|
| Linux | `~/.local/share/freenet` |
| macOS | `~/Library/Application Support/The-Freenet-Project-Inc.Freenet` |
| Windows | `%LOCALAPPDATA%\The Freenet Project Inc\Freenet\data` |

File managers hide some of these. Paste the path into the address bar on Windows, **Go > Go to
Folder** in the macOS Finder, or Ctrl+L in most Linux file managers.

### Stop and start Freenet

Stop Freenet before you copy or replace the folder. A copy made while it runs may be damaged.

If you have the River desktop app, quit it first (**Quit** in its tray icon's menu, or **Quit
River** in its settings), because closing the window may leave it running. Keep it closed while
Freenet is stopped: opening it can start Freenet.

| How Freenet runs | Stop | Start |
|---|---|---|
| With a Freenet icon in the menu bar or system tray (macOS, Windows) | **Stop** in the icon's menu | **Start** in the same menu |
| With no icon (Linux, some Macs) | `freenet service stop` | `freenet service start` |
| Linux, if `/etc/systemd/system/freenet.service` exists | `sudo systemctl stop freenet` | `sudo systemctl start freenet` |
| In a terminal, started by hand | Ctrl+C in that terminal | The command you used |

To check that it has stopped, reload <http://127.0.0.1:7509/> (or your own port, if you changed it).
The page must no longer open.

### Back up

1. Stop Freenet.
2. Copy the whole data folder somewhere safe. It contains your private keys, so anyone who has the
   copy can act as you.
3. Start Freenet again, unless you are moving to another computer.

Make a fresh copy now and then. A newer River may not be able to read a very old one.

If you moved Freenet's master key to the system keychain or a systemd credential with
`freenet secrets`, the folder does not contain that key and is not a complete backup. Use
**Back up identity** for each room instead. That covers River rooms only, not the data of other apps.

### Restore, or move to another computer

Use the same operating system on both computers. Keep your copy, the old computer's data and the
`.old` folder from step 2 until you have seen your rooms on the new one.

1. Install Freenet on the new computer, the same version or newer. If River there already has rooms,
   save them now with **Back up identity**: they will not be in the restored copy. The same goes for
   anything you have saved in other Freenet apps there. Then stop Freenet.
2. Rename its data folder (add `.old`), then copy your backup into its place under the original
   name. Do not merge the two folders: each is encrypted with its own key.
3. On macOS, delete `config.toml` from the restored folder. It names folders on the old computer, and
   Freenet does not start if they are missing. Freenet writes a new one with the default settings, so
   set again anything you had changed, such as an upload limit or telemetry.
4. Start Freenet and open River. Your rooms are in the list, with the same identities.
5. If you saved rooms in step 1, import only the ones that are not in the list, with **Import ID**
   (in the River desktop app, **Settings > Identity > Import identity**). Importing a room that is
   already there replaces your identity from the old computer.

If the Linux service runs as another user (`User=` in `freenet.service`), the data folder is in that
user's home folder, and the restored files must belong to that user.

### Keep Freenet off on the old computer

After a move, do not run Freenet on both computers. They would use the same network identity, and a
room you join on one would not appear on the other. Freenet starts by itself when you log in or
start the computer, so turn that off on the old one. None of these steps deletes your data.

If the old computer has the River desktop app, first untick **Start River when I log in** (in its
tray icon's menu or its settings), then quit it, and do not open it there again. Otherwise it can
start Freenet.

Then:

- **Mac with a Freenet icon in the menu bar:** choose **Quit** in its menu, then run
  `rm -f ~/Library/LaunchAgents/org.freenet.Freenet.plist` in Terminal. That file is what starts
  Freenet at login.
- **Linux, if `/etc/systemd/system/freenet.service` exists:** run
  `sudo systemctl disable --now freenet`.
- **Windows, other Linux computers, and Macs with no icon:** run
  `freenet service uninstall --keep-data`.

### Move one room, or leave a website

To move one room, use **Back up identity** in River and import the token on the other computer.

If you use River on a website without installing Freenet, there is no folder to copy. Use **Back up
identity** for each room.

To move every room at once, install Freenet on your computer and, **before you open River there**,
choose **Account > Move to my peer** in the Freenet bar on the website and confirm on the page that
opens. If you have already opened River on your computer, even with no rooms in it, the moved rooms do
not appear in its list, so use **Back up identity** for each room instead. Keep the website's access
key until you have seen all your rooms in River on your computer.

`riverctl` keeps its own rooms, separate from River's: see [its README](cli/README.md).

## Command-line client (optional)

`riverctl` drives River rooms from a terminal or a script, for automation, bots and AI agents. It
is a separate download: the desktop app does not include it. Get a prebuilt binary from the
[latest riverctl release](https://github.com/freenet/river/releases/latest), or build it with
`cargo install riverctl` if you have [Rust](https://rustup.rs/). See
[cli/README.md](cli/README.md) for its commands and JSON output.

## Building from source

You only need this to work on River itself. To use River, download the
[desktop app](https://freenet.org/river/#desktop) or install Freenet (above). For building the
native desktop app from source, see [apps/desktop/README.md](apps/desktop/README.md#building-from-source).

1. Install dependencies:

   ```bash
   # Install Rust using rustup
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

   # Add the wasm target
   rustup target add wasm32-unknown-unknown

   # Install the OpenSSL development library (Ubuntu shown; varies by system)
   sudo apt-get install libssl-dev

   # Install Node.js (v20+) and npm from https://nodejs.org/en/download.
   # System packages (e.g. `apt-get install npm`) may ship versions too old to work.

   # Install build tools. dx must be the exact dioxus version Cargo.lock
   # resolves (`cargo make check-dx-version` checks it; every build runs it).
   cargo install --locked dioxus-cli@0.7.10
   cargo install --locked cargo-make
   ```

2. Clone, install the Tailwind CSS dependencies, and start the development server:

   ```bash
   git clone git@github.com:freenet/river.git
   cd river
   cd ui && npm install && cd ..
   cargo make dev-example
   ```

3. Open http://localhost:8080 in your browser.

Two UI features control where the data comes from. `example-data` fills the UI with sample rooms
and messages. `no-sync` turns off the connection to Freenet. Each task below sets them:

| Task | Example data | Freenet sync |
|---|---|---|
| `cargo make dev` (development server) | No | On |
| `cargo make dev-example` (development server) | Yes | On |
| `cargo make build-ui-example` | Yes | On |
| `cargo make build-ui-no-sync` | No | Off |
| `cargo make build-ui-example-no-sync` | Yes | Off |

A third feature, `open-admission-ui`, is a default feature, so published builds and the tasks above
have it. It shows the owner controls that let anyone join a public room (the "Anyone can join"
checkbox when creating a room, and turning it on in room details). A build made with
`--no-default-features` omits it: a room that is already open (opened with `riverctl`) still shows
the checkbox ticked, so its owner can turn it off, and a room that is not open shows no control.
Opening a room raises its `max_user_bans` to at least 100.

## Access control

River manages room membership with an **invitation tree**. The room owner sits at the root, and
any member can invite others, creating branches. A member can manage or ban anyone they invited,
or anyone further down their branch, so authority cascades down the tree.

For example, alice invited bob, who then invited charlie. Alice can ban charlie directly, because
charlie is downstream of her in the tree:

```
Room: freenet (Owner: owner)
├─── User: alice
│    ├─── User: bob
│    │    └─── Banned User: charlie
│    ├─── User: dave
│    └─── User: eve
└─── User: frank
```

## Privacy model

Anyone with a public room's contract address can read it. Private rooms are end-to-end encrypted.

### What private rooms hide, and what they don't

Private rooms encrypt every message body, every member nickname, and the room's name and
description with a member-only AES-256-GCM secret. Without that secret, none of that content is
readable: not by the network, not by Freenet nodes, not by anyone who happens to be storing the
contract. The owner distributes the secret to each member with a hybrid key exchange (X25519 plus
the post-quantum ML-KEM-1024) and AES-256-GCM, so a secret sealed this way stays protected even if
X25519 is later broken. Direct messages use the same hybrid exchange, fresh for each message. The
owner's client rotates the room secret when the member set changes, immediately when a member is
banned, and on demand. Signatures are still Ed25519 only.

We use a shared room secret with rotation rather than a per-message ratcheting scheme like
Signal's double ratchet or MLS. The shared-secret design fits Freenet's state-based contract
model: any member can decrypt the room's current state and history on demand without needing to
be online for every message. The cost is the finer-grained forward secrecy those protocols provide
between rotations.

What private rooms *don't* hide is metadata. Anyone who can read the room's contract from the
network sees the visible column:

| Hidden | Visible |
|---|---|
| Message bodies | That the room exists |
| Member nicknames | How many members it has, and the shape of the invitation and ban tree |
| Room name and description | The size of each message and roughly when it was sent |
| | Overall activity volume and patterns |

Each member is identified by a per-room key, not a global identity, so those keys don't by
themselves link a member to anything outside the room. If your threat model requires
unobservability, not just confidentiality, River alone is not sufficient today.

## Architecture

### Project structure

| Directory | What it holds |
|---|---|
| [common](common/) | `river-core`: room state types and crypto helpers shared by the contracts, delegate, UI and CLI |
| [contracts](contracts/) | `room-contract` (one room's state) and `web-container-contract` (serves the compiled UI from Freenet) |
| [delegates/chat-delegate](delegates/chat-delegate/) | Private per-user storage on the user's own node: rooms, signing keys, and secret rotation |
| [ui](ui/) | Web UI, built with [Dioxus](https://dioxuslabs.com) and compiled to WebAssembly |
| [cli](cli/) | `riverctl`, the command-line client |
| [apps](apps/) | Native desktop app, in a separate Cargo workspace with its own `Cargo.lock` |

Contract state is composed with [freenet-scaffold](https://github.com/freenet/freenet-scaffold),
signed with elliptic-curve keys, and stored as CBOR (via [ciborium](https://crates.io/crates/ciborium)).

### Contract state

The room contract uses Freenet's composable state pattern. The core state structure is defined in
[common/src/room_state.rs](common/src/room_state.rs):

```rust
pub struct ChatRoomStateV1 {
    pub configuration: AuthorizedConfigurationV1, // Owner-signed room settings
    pub bans: BansV1,                             // Banned members
    pub members: MembersV1,                       // Members and who invited them
    pub ban_evidence: BanEvidenceV1,              // Absent members a stored ban still needs
    pub member_info: MemberInfoV1,                // Nicknames, set by each member
    pub secrets: RoomSecretsV1,                   // Secret distribution for private rooms
    pub recent_messages: MessagesV1,              // Recent messages, capped by configuration
    pub direct_messages: DirectMessagesV1,        // Encrypted direct messages between members
    pub upgrade: OptionalUpgradeV1,               // Pointer to a replacement contract
    pub version: StateVersion,                    // State format version
}
```

Each field's type has its own module under [common/src/room_state/](common/src/room_state/), in
field order: [configuration](common/src/room_state/configuration.rs),
[ban](common/src/room_state/ban.rs), [member](common/src/room_state/member.rs),
[ban_evidence](common/src/room_state/ban_evidence.rs),
[member_info](common/src/room_state/member_info.rs), [secret](common/src/room_state/secret.rs),
[message](common/src/room_state/message.rs),
[direct_messages](common/src/room_state/direct_messages.rs),
[upgrade](common/src/room_state/upgrade.rs) and [version](common/src/room_state/version.rs).

## License

River is open-source software licensed under the LGPL License. See [LICENSE](LICENSE) for details.
