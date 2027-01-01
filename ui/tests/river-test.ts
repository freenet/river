import { Frame, Page } from "@playwright/test";

export type RoomsLoadState = "loading" | "migrating" | "failed" | "loaded";

// Mirrors the window.__riverTest hooks ui/src/test_hooks.rs installs.
type RiverTestHooks = {
  // Resolves once the message is in the room's state (its row renders after); rejects without a current room.
  appendMessage(text: string): Promise<void>;
  insertMessageBeforeLast(text: string): void;
  // A run from timed identity 0 or 1, appended at once. Offsets are seconds from
  // now: the sender's clock and this client's arrival time. Returns [sentMs, receivedMs] per message.
  deliverTimedMessages(author: 0 | 1, entries: { text: string; sentSecs: number; receivedSecs: number }[]): [number, number][];
  appendMessages(count: number): void;
  // `count` join events from Test Sender A and B, alternating (two fold into one notice).
  appendJoinEvents(count: number): void;
  removeMessages(containing: string): void;
  // Each emoji as a reaction on the newest message, all held by one test author.
  addReactionsToNewest(emojis: string[]): void;
  // A signed reaction from a test member to the newest message; public rooms only.
  memberReactsToNewest(emoji: string): void;
  // The current room's avatar salt: 32 bytes of `fill`, or none (neutral avatars).
  setAvatarSalt(fill: number | null): void;
  // The seed is read (32 bytes of `fill`) but no salt is stored for the current room.
  setSeedReadUnstored(fill: number): void;
  makeRoomPrivateWithoutSecret(): void;
  // The current (owned) room becomes private with its name sealed under a secret this device does not hold (its field shows the [Encrypted ...] placeholder); its description ("Some description", 16 bytes) is sealed the same way.
  hideRoomSecret(): void;
  // Another device of the owner renames the current (public) room.
  renameRoomElsewhere(name: string): void;
  // The secret hideRoomSecret hid reaches this device.
  deliverRoomSecret(): void;
  // A number from the config of the room with this shown name ("max_recent_messages" | "max_nickname_size" | "max_user_bans" | "max_members" | "configuration_version" | "description_len"), -1 if none.
  roomConfigValue(name: string, field: string): Promise<number>;
  // Shown name of the current room, "" without one.
  currentRoomShownName(): Promise<string>;
  // Hold room-configuration signing (a slow delegate) until releaseConfigSigning.
  // Config edits handed to the edit queue so far (a no-op counts: it is decided when signed).
  configEditsSubmitted(): number;
  holdConfigSigning(): void;
  // Configuration signings waiting at the hold (the queue keeps it at most 1).
  heldConfigSignings(): number;
  // The next n config signings each have the room's config changed by another device (max_nickname_size + 1) after the edit was prepared and before it is signed; bumpVersion false changes it at the SAME version.
  raceConfigSignings(n: number, bumpVersion: boolean): void;
  releaseConfigSigning(): void;
  currentRoomMaxUserBans(): number;
  // Whether this build offers the actions that open admission (feature open-admission-ui).
  openAdmissionUi(): boolean;
  // Gives the current (owned) room the default open-admission policy, as riverctl would.
  openCurrentRoomAsOwner(): Promise<boolean>;
  // JSON of the current room's public_admission policy ("null" when none, "" without a room).
  currentRoomAdmission(): string;
  // Base58 owner key of an example room a ?room= link can open: "public" or "private"; "member" is a room in the list; "open", "hard" and "full" are public rooms that admit by proof of work (full has its one open slot held); "missing" is a valid key no room has. Only "member" is in the room list.
  viewableRoomKey(kind: "public" | "private" | "missing" | "member" | "open" | "hard" | "full"): string;
  // Base58 short-link handle of a viewable example room; "missing" has no resolver entry, "mismatch" has an entry that points at another room's key.
  shortHandle(kind: "public" | "private" | "open" | "hard" | "full" | "missing" | "mismatch"): string;
  // Make the fixture resolver hold the short-link entry of the room with this owner key (base58) and forget earlier existence checks.
  publishShortEntry(ownerKey: string): boolean;
  // Follow a short link (base58 handle) inside the page, as a link followed in place would, without closing the viewer.
  viewShortLink(handle: string): void;
  // Opens the invitation dialog on an invitation to a fixture room ("public", "private" with the secret in the invitation, "private-nosecret"), and returns the title the dialog shows once the room is read. The room lookup then waits for deliverInvitePreview, failInvitePreview, slowInvitePreview or expireInvitePreview.
  presentInviteFixture(kind: "public" | "private" | "private-nosecret" | "forged-inviter" | "long-inviter"): string;
  // The network answers the dialog's lookup with the fixture room; false if nothing was waiting.
  deliverInvitePreview(): boolean;
  // The network has no such room; false if nothing was waiting.
  failInvitePreview(): boolean;
  // The lookup times out; false if nothing was waiting.
  expireInvitePreview(): boolean;
  // The lookup has waited long enough that the dialog says it is still fetching (the timer's slow step).
  slowInvitePreview(): boolean;
  // The fixture room refuses the nickname of the join pending for it, with this reason; false if no join is pending.
  refuseInviteNickname(reason: string): boolean;
  // Resolver GETs this page has actually sent (retries included); a full link sends none.
  resolverLookups(): number;
  // Which solver the last join used: "workers" (Web Workers) or "main" (the fallback); "" before any join.
  powSolverMode(): string;
  // As retargetPolicy, for the room the user is a member of (the current room). False if there is none.
  raiseMemberRoomPolicy(kind: "open" | "hard" | "full", bits: number, epoch: number): boolean;
  // The current room's owner device signs a new open-admission policy as another device (or riverctl) would: `bits` in `epoch`, or none at all with `close`. False without such a room.
  editCurrentRoomPolicyElsewhere(bits: number, epoch: number, close: boolean): boolean;
  // The current room's owner signs new newcomer limits (max_provisional, max_provisional_messages) into its open policy; nothing is cleaned up. False without an owner key or an open policy.
  setCurrentRoomNewcomerLimits(slots: number, messages: number): boolean;
  // The open fixture room's owner signs this max_members into the current room's config (#1222). False without that key.
  setCurrentRoomMaxMembers(max: number): boolean;
  // Sponsorships this page has tried to sign (#1222).
  sponsorAttempts(): number;
  // `count` newcomers join the current room, each with a message dated `aheadSecs` ahead of now. False if one is refused.
  addFutureNewcomers(count: number, aheadSecs: number): boolean;
  // `count` provisional bans of distinct keys, signed by the owner and dated `agoSecs` ago (negative: ahead), are held by the current room. False without an owner key.
  addProvisionalBans(count: number, agoSecs: number): boolean;
  // One more newcomer (a key no earlier call used) joins the current room with a message dated now; a full pool pushes its oldest newcomer out.
  addCurrentNewcomer(): boolean;
  // Nonces the join's solver reports tried so far (0 when not solving).
  powTried(): number;
  // Whether the last worker pool was handed the page's compiled wasm module (workers then neither fetch nor compile it).
  powModuleShared(): boolean;
  // How many times the join's solver followed a changed room policy.
  powRetargets(): number;
  // The owner of that example room signs a new open-admission policy (`bits` in `epoch`). False if the viewed room is not public.
  retargetPolicy(kind: "open" | "hard" | "full", bits: number, epoch: number): boolean;
  // The owner of that open room bans the key the join in progress uses (a provisional ban). False if none.
  banJoiner(kind: "open" | "hard" | "full"): boolean;
  // The owner of that open room, shown in the viewer, takes the nickname `name`. False if none is viewed.
  renameViewedOwner(kind: "open" | "hard" | "full", name: string): boolean;
  // The owner of that open room, shown in the viewer, limits nicknames to `limit` bytes. False if none is viewed.
  setViewedNicknameLimit(kind: "open" | "hard" | "full", limit: number): boolean;
  // The room prunes the current room's open-admission member (entry, messages, member_info). `forget` also forgets the proof held this session, as a reload does.
  pruneJoiner(forget: boolean): boolean;
  // While true the join's solver does no work, so cancel and ban tests do not race a lucky proof.
  holdSolver(hold: boolean): void;
  // Base58 key the join in progress holds; "" when none (after a cancel, ban or failure).
  joinSessionKey(): string;
  // Base58 own member key of the current room; "" when none.
  currentRoomSelfKey(): string;
  // View another example room in place (as a link followed inside the page would), without closing the viewer.
  viewRoom(kind: "public" | "private" | "open" | "hard" | "full"): void;
  // The current room's own nickname; "" when none.
  // Base58 owner key of the current room; "" when none.
  currentRoomOwnerKey(): string;
  // One real chat delegate request through the production send path (this build has no node, so it never completes). A positive control for delegateRequestsSent.
  probeDelegateRequest(): void;
  // Everything in ROOMS as one string: keys, order, current room, and a hash of each room's serialised state.
  roomsFingerprint(): string;
  currentRoomSelfNickname(): string;
  // Base58 key of whoever authored the first message with this exact text in the current room; "" when unknown.
  messageAuthorKey(text: string): string;
  // How many times this exact text is in the rooms the user holds (every room, every message).
  roomMessageCount(text: string): number;
  // A member sponsors the visitor who joined the open fixture room (the newcomer entry becomes a member record).
  sponsorSelf(): void;
  // The visitor who joined the open fixture room now acts as its owner (the newcomer entry their key made stays).
  actAsFixtureOwner(): Promise<boolean>;
  // The same, as a full member the owner invited (not a deputy).
  actAsInvitedMember(): Promise<boolean>;
  // As actAsInvitedMember, but the member is an owner deputy: may ban newcomers, may not change the settings.
  actAsFixtureDeputy(): Promise<boolean>;
  // How many dropped-message markers the newcomer note holds for the current room.
  newcomerMarkerCount(): number;
  // Self, owning the current room, becomes a plain member of it under a new
  // identity the owner invited; the owner's key is kept for setSelfStanding.
  makeSelfPlainMember(): void;
  // Self's standing in that room: an owner-signed ban, or removed with no
  // stored invitation, or a member again.
  setSelfStanding(standing: "member" | "banned" | "not-member"): void;
  // The current room's identity (private and verifying key) taken off this
  // device, or given back.
  setRoomIdentityAvailable(available: boolean): void;
  // The current room under a new contract key, as a room-contract re-key leaves it.
  rekeyCurrentRoom(): void;
  // Show one mobile panel, as its buttons do, whatever covers them.
  setMobileView(view: "rooms" | "chat" | "members"): void;
  // The next own message signature arrives corrupted, so the room does not admit it.
  forgeNextSendSignature(): void;
  // Own-message signing requests wait (a slow chat delegate) until released.
  holdMessageSigning(): void;
  // Release the index-th held request (0 = first sent); returns how many were held.
  releaseMessageSign(index: number): number;
  // Release every held request and stop holding.
  releaseMessageSigning(): void;
  // Requests handed to the chat delegate since the page loaded, counted at every site that builds a DelegateOp.
  delegateRequestsSent(): number;
  // What the Discover index is served as, through the real session: "ready", "hidden", "empty", "unavailable" (fails verification); any other value is never answered ("Loading").
  setDiscoverFixture(kind: "ready" | "hidden" | "empty" | "unavailable" | "loading"): void;
  // Own-message signing results (signature or failure) recorded since the page loaded.
  messageSignsRecorded(): number;
  // The next own-message signing fails with no local key to fall back on.
  failNextMessageSign(): void;
  setRoomsLoadState(state: RoomsLoadState): void;
  // Same, without clearing ROOMS: the rail's note under a partly restored list.
  // "migrating" also holds a load worker open until the next call.
  setRoomsLoadStateKeepingRooms(state: RoomsLoadState): void;
  // A journaled walk that may still bring rooms back starts (true) or ends (false).
  setWalkRestoringRooms(on: boolean): void;
  // begin_load_attempt plus an outstanding current-delegate list.
  beginListedLoad(): void;
  // on_current_list_refused with LIST_REFUSED_MARKER. No-op unless the list is outstanding.
  refuseOutstandingList(): void;
  // Answers the outstanding list with only rooms_data; the blob read then fails (no node).
  deliverStoredRoomsBlobListing(): void;
  // Production room setup. false lists first; true is Retry (register first).
  // This build has no node, so the outgoing send fails.
  reloadRooms(registerFirst: boolean): void;
  // The migration journal answers as finished with nothing pending (the import gate opens).
  completeMigrationJournal(): void;
  // The identity-import dialog offers Retry after this long on "Loading your rooms" (default 30 s).
  setImportLoadStallMs(ms: number): void;
  // ...and offers it this long after opening whatever the load is doing (default 3 min).
  setImportLoadCeilingMs(ms: number): void;
  // Bump the app-wide re-render tick a contended read bumps; re-runs every anchored memo and effect.
  scheduleNudge(): void;
  // The current room-load attempt; Retry, setup and reconnect each begin a new one.
  loadAttempt(): number;
  // The held load worker settles; the load state is left as it is.
  releaseHeldLoadWorker(): void;
  switchRoom(name: string): void;
  // Peer 0 and peer 1 are two fixed test identities, each with its own thread. Others throw.
  appendDmsForPeer(peerIndex: 0 | 1, count: number): void;
  appendDmsAcrossDaysForPeer(peerIndex: 0 | 1, count: number): void;
  deliverDmForPeer(peerIndex: 0 | 1, text: string): void;
  // Admits the peer as a member with no DMs, for an empty thread.
  admitDmPeer(peerIndex: 0 | 1): void;
  // An own DM to the peer through the real send path; resolves to the outcome, "Sent" on success.
  sendDmToPeer(peerIndex: 0 | 1, text: string): Promise<string>;
  // How long a mouse click on the room description waits before toggling.
  setDescriptionClickWaitMs(ms: number): void;
  // A message from "Test Sender A" that @mentions the user arrives in the named room, open or not.
  deliverMention(room: string, text: string): void;
  // `count` messages "<text> NN" from the same sender arrive in the named room, open or not.
  deliverToRoom(room: string, count: number, text: string): void;
  // Message group renders since the last call (the count restarts at 0).
  takeMessageGroupRenders(): number;
  // Invite-via-DM sends wait before signing until releaseInviteSends.
  holdInviteSends(): void;
  releaseInviteSends(): void;
  // How long the invite picker waits for a send before closing itself.
  setInvitePickerWatchdogMs(ms: number): void;
  // The app toast, with an action button when actionLabel is given.
  showToast(message: string, actionLabel: string | null): void;
  // Runs of a showToast action since the last call (the count restarts at 0).
  takeToastActionRuns(): number;
  // The generation-update banner: "manual" (Reload), "countdown" (Reload, Not now) or none.
  showUpdateNotice(kind: "manual" | "countdown" | null): void;
  // The connection pill's status, through the app's deferred status setter.
  // "error" is a closed connection; "error:<message>" a Disconnected report with that text.
  setSyncStatus(status: SyncStatus): void;
  // The node rejects the auth token of a new connection, as it does after a restart.
  rejectAuthToken(): void;
  // A connection error report with one of the report labels.
  setSyncErrorReport(label: ReportLabel, summary: string, detail: string): void;
  // The current room as still subscribing, with the sync pass having skipped its unsent
  // changes; the room's current state is the last synced one, so later messages are unsent.
  holdRoomUpdates(errored: boolean): void;
  // The held changes go out: the room is subscribed and its state is the last synced one.
  releaseRoomUpdates(): void;
  // The current room as a placeholder subscribing to receive its signed state.
  showRoomInitialSync(): void;
  // The current room as a placeholder awaiting its initial sync that ended in this error.
  // With failBannerRead, the room banner's first read of it fails as a contended read does.
  showRoomSyncError(label: ReportLabel, summary: string, detail: string, failBannerRead: boolean): void;
  // Room banner sync-status reads that failed since the last call (the count restarts at 0).
  takeBannerReadFailures(): number;
  // The automatic generation reload's busy check, the production predicate.
  userIsBusy(): Promise<boolean>;
  // Room wait feedback (user_waits.rs), at its adapters: an UPDATE reply for the
  // current room's contract; an UPDATE error the socket could report, naming the
  // current room's contract ("keyed") or no contract ("unkeyed").
  deliverUpdateResponse(): void;
  deliverUpdateError(kind: "keyed" | "unkeyed"): void;
  // Rooms with a wait mark, read without rendering.
  userWaitRooms(): number;
  // An accepted invitation subscribing (true) or none (false).
  setPendingJoin(on: boolean): void;
  // The current room's identity replaced by another key, as an identity import does.
  replaceRoomIdentity(): void;
  // The current room (owned by this identity) made private, holding the secrets
  // for versions 0 to `version`, `version` current.
  makeRoomPrivate(version: number): void;
  // The current room's secret pointer set to `version`, as a merge that leaves
  // local state ahead of the contract's can.
  setSecretVersion(version: number): void;
};

export type SyncStatus = "connected" | "connecting" | "disconnected" | "error" | `error:${string}`;
type ReportLabel =
  | "Disconnected"
  | "Invalid operation"
  | "Unexpected message"
  | "Refreshing"
  | "Room not found"
  | "Room is full";

// One hook per round trip.
export async function callRiverTest<K extends keyof RiverTestHooks>(
  page: Page | Frame,
  name: K,
  ...args: Parameters<RiverTestHooks[K]>
): Promise<ReturnType<RiverTestHooks[K]>> {
  return page.evaluate(
    ({ name, args }) => {
      const hooks = (window as { __riverTest?: Record<string, unknown> }).__riverTest;
      const hook = hooks?.[name];
      if (typeof hook !== "function") {
        throw new Error(`window.__riverTest.${name} is not available in this build`);
      }
      return hook.apply(hooks, args);
    },
    { name: name as string, args: args as unknown[] }
  ) as Promise<ReturnType<RiverTestHooks[K]>>;
}

/// Re-key the current room and click the first control matching `selector`
/// in one task, the re-key first, so the click is queued across it.
export async function rekeyThenClick(page: Page, selector: string) {
  await page.evaluate((selector) => {
    (window as unknown as { __riverTest: RiverTestHooks }).__riverTest.rekeyCurrentRoom();
    document.querySelector<HTMLElement>(selector)!.click();
  }, selector);
}
