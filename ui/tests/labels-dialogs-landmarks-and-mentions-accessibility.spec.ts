import { test, expect, Locator, Page } from "@playwright/test";
import {
  committedRow,
  keyboardFocus,
  memberRows,
  openRoomWithComposer,
  panicsOf,
  selectListedRoom,
  selectRoom,
  waitForApp,
} from "./example-room";
import { INVITATION_CODE } from "./dialog-cases";
import { callRiverTest } from "./river-test";

// Guards freenet/river#1166:
// - Associated <label for>/<id> form controls across modals (EditRoomModal, CreateRoomModal,
//   InviteMemberModal, MemberInfoModal, ExportIdentityModal, ImportIdentityModal,
//   JoinWithCodeModal, InviteViaDmPickerModal, ReceiveInvitationModal).
// - Modal dialog ARIA (role="dialog", aria-modal="true", aria-labelledby), wrap-boundary
//   Tab/Shift+Tab focus trap, topmost-only Escape dismissal (including stacked dialogs),
//   and opener focus restoration.
// - Landmarks (<main> and named <aside> regions for Rooms and Members).
// - @mention autocomplete combobox ARIA (role="combobox", aria-expanded, aria-controls,
//   aria-activedescendant) on both message composer and inline message edit.
// - Keyboard activation (Enter/Space) on resolved @mention chips, and accessible roles
//   for icon-only badges (owner crown, deputy shield, impersonation warning, private lock).

async function expectDialogSemantics(dialog: Locator, expectedTitle: RegExp | string) {
  await expect(dialog).toBeVisible({ timeout: 5_000 });
  await expect(dialog).toHaveAttribute("role", "dialog");
  await expect(dialog).toHaveAttribute("aria-modal", "true");
  const labelledBy = await dialog.getAttribute("aria-labelledby");
  expect(labelledBy, "dialog must have non-empty aria-labelledby").toBeTruthy();
  const titleEl = dialog.locator(`#${labelledBy}`);
  await expect(titleEl).toHaveCount(1);
  await expect(titleEl).toContainText(expectedTitle);

  // Every <label> inside the dialog must either wrap a form control or reference
  // an existing form control id via `for` (zero orphaned <label> elements).
  const orphanedLabels = await dialog.evaluate((dlg) => {
    const bad: string[] = [];
    for (const lbl of Array.from(dlg.querySelectorAll("label"))) {
      const forId = lbl.getAttribute("for");
      if (forId) {
        if (!document.getElementById(forId)) {
          bad.push(`for="${forId}" missing target (${lbl.textContent?.trim()})`);
        }
      } else if (!lbl.querySelector("input, textarea, select")) {
        bad.push(`unassociated label (${lbl.textContent?.trim()})`);
      }
    }
    return bad;
  });
  expect(orphanedLabels, "dialog must not contain orphaned <label> elements").toEqual([]);
}

async function expectFocusTrappedInDialog(page: Page, dialog: Locator) {
  // 1. Focus enters the dialog on open.
  await expect
    .poll(
      () =>
        dialog.evaluate((dlg) => {
          const active = document.activeElement;
          return !!active && dlg.contains(active);
        }),
      { message: "focus should enter the dialog on open", timeout: 5_000 },
    )
    .toBe(true);

  // 2. Verify BOTH Tab wrap boundaries directly (last + Tab -> first, first + Shift+Tab -> last).
  const queryScript = (dlg: Element, action: "focus-last" | "is-first" | "is-last") => {
    const sel =
      'button:not([disabled]), a[href], summary, input:not([disabled]):not([type="hidden"]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';
    const isRendered = (el: HTMLElement) => {
      if (el.tabIndex < 0 || el.hidden || el.hasAttribute("disabled")) return false;
      if (el.closest('[inert], [hidden], [aria-hidden="true"], fieldset[disabled]')) return false;
      const cs = getComputedStyle(el);
      if (cs.display === "none" || cs.visibility === "hidden" || cs.visibility === "collapse") {
        return false;
      }
      let prev: Element = el;
      let cur = prev.parentElement;
      while (cur) {
        if (getComputedStyle(cur).display === "none") return false;
        if (cur.tagName === "DETAILS" && !cur.hasAttribute("open") && prev.tagName !== "SUMMARY") {
          return false;
        }
        prev = cur;
        cur = prev.parentElement;
      }
      return true;
    };
    const all = Array.from(dlg.querySelectorAll<HTMLElement>(sel)).filter(isRendered);
    if (action === "focus-last") {
      if (all.length < 2) return { count: all.length, ok: false };
      all[all.length - 1].focus();
      return { count: all.length, ok: document.activeElement === all[all.length - 1] };
    }
    if (action === "is-first") {
      return { count: all.length, ok: all.length >= 2 && document.activeElement === all[0] };
    }
    return {
      count: all.length,
      ok: all.length >= 2 && document.activeElement === all[all.length - 1],
    };
  };

  const focusedLast = await dialog.evaluate(queryScript, "focus-last" as const);
  expect(focusedLast.count, "dialog must expose at least 2 focusable controls").toBeGreaterThanOrEqual(2);
  expect(focusedLast.ok, "precondition: last focusable control must accept focus").toBe(true);

  await page.keyboard.press("Tab");
  const wrappedForward = await dialog.evaluate(queryScript, "is-first" as const);
  expect(wrappedForward.ok, "Tab on last control must wrap to first control").toBe(true);

  await page.keyboard.press("Shift+Tab");
  const wrappedBackward = await dialog.evaluate(queryScript, "is-last" as const);
  expect(wrappedBackward.ok, "Shift+Tab on first control must wrap to last control").toBe(true);
}

test.describe("Labels, dialog ARIA/focus traps, landmarks, combobox, mention chips, and icon badges (freenet/river#1166)", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("landmarks and icon-only badges expose semantic roles and accessible names", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Your Private Room");

    // 1. Landmarks: single named <main> and two named <aside> regions (Rooms & Members).
    const mainLandmark = page.locator("main");
    await expect(mainLandmark).toHaveCount(1);
    await expect(mainLandmark).toHaveAttribute("aria-label", "Conversation");
    const roomsAside = page.locator('aside[data-testid="rooms-rail"]');
    await expect(roomsAside).toHaveAttribute("aria-label", "Rooms");
    const membersAside = page.locator('aside[data-testid="members-rail"]');
    await expect(membersAside).toHaveAttribute("aria-label", "Members");

    // Unread badge uses explicit role="img" so its aria-label is valid ARIA 1.2.
    const unreadBadge = page.getByTestId("room-unread-badge").first();
    await expect(unreadBadge).toBeVisible();
    await expect(unreadBadge).toHaveAttribute("role", "img");
    await expect(unreadBadge).toHaveAttribute("aria-label", /unread/i);

    // 2. Icon-only badges use explicit role="img" (not aria-label on role-less <span>).
    const ownerBadge = page.getByTestId("member-list-owner").first();
    await expect(ownerBadge).toBeVisible();
    await expect(ownerBadge).toHaveAttribute("role", "img");
    await expect(ownerBadge).toHaveAttribute("aria-label", /.+/);

    const authorOwnerBadge = page.getByTestId("message-author-owner-tag").first();
    await expect(authorOwnerBadge).toBeVisible();
    await expect(authorOwnerBadge).toHaveAttribute("role", "img");
    await expect(authorOwnerBadge).toHaveAttribute("aria-label", "Room Owner");
    await expect(
      page.locator("main").getByRole("img", { name: "Room Owner" }).first(),
    ).toBeVisible();

    const authorDeputyBadge = page.getByTestId("message-author-deputy-badge").first();
    await expect(authorDeputyBadge).toBeVisible();
    await expect(authorDeputyBadge).toHaveAttribute("role", "img");
    await expect(
      page.locator("main").getByRole("img", { name: /Deputy/ }).first(),
    ).toBeVisible();

    const impersonationWarning = page.getByTestId("message-author-impersonation-warning").first();
    await expect(impersonationWarning).toBeVisible();
    await expect(impersonationWarning).toHaveAttribute("role", "img");
    await expect(
      page.locator("main").getByRole("img", { name: /Impersonation warning/ }).first(),
    ).toBeVisible();

    // Create an actual encrypted private room to verify the private-room lock badge
    // (role="img" aria-label="Private room") and the Secret Version label in EditRoomModal.
    await page.getByTestId("create-room-button").click();
    const createDialog = page.getByTestId("create-room-modal");
    await createDialog.getByLabel("Room Name", { exact: true }).fill("Encrypted A11y Room");
    await createDialog.getByTestId("create-room-private-checkbox").check();
    await createDialog.getByRole("button", { name: "Create Room" }).click();
    await expect(createDialog).toHaveCount(0);

    const privateRoomBtn = page
      .getByTestId("room-list")
      .getByRole("button", { name: /Encrypted A11y Room.*Private room/ });
    await expect(privateRoomBtn).toBeVisible();
    const privateLock = privateRoomBtn.locator('span[role="img"][aria-label="Private room"]');
    await expect(privateLock).toBeVisible();

    await page.getByTestId("room-info-button").click();
    const privateEditDialog = page.getByTestId("edit-room-modal");
    await expect(privateEditDialog.getByLabel("Secret Version", { exact: true })).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(privateEditDialog).toHaveCount(0);

    expect(panics).toEqual([]);
  });

  test("modal form labels, dialog ARIA, wrap focus traps, Escape, and opener focus restore", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Your Private Room");

    // 1. CreateRoomModal: labels, dialog ARIA, wrap trap, Escape + focus restore.
    const createRoomBtn = page.getByTestId("create-room-button");
    await createRoomBtn.focus();
    await expect(createRoomBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const createDialog = page.getByTestId("create-room-modal");
    await expectDialogSemantics(createDialog, "Create New Room");
    await expect(createDialog.getByLabel("Room Name", { exact: true })).toBeVisible();
    await expect(createDialog.getByLabel("Your Nickname", { exact: true })).toBeVisible();
    await expectFocusTrappedInDialog(page, createDialog);
    await page.keyboard.press("Escape");
    await expect(createDialog).toHaveCount(0);
    await expect(createRoomBtn).toBeFocused();

    // 2. EditRoomModal: all labels associated (owner fields + readonly keys), wrap trap, Escape + restore.
    const roomInfoBtn = page.getByTestId("room-info-button");
    await roomInfoBtn.focus();
    await expect(roomInfoBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const editDialog = page.getByTestId("edit-room-modal");
    await expectDialogSemantics(editDialog, "Room Details");
    await expect(editDialog.getByLabel("Room Name", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Room Description", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel(/^Members /)).toBeVisible();
    await expect(editDialog.getByLabel("Max Recent Messages", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Max Message Size (bytes)", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Max User Bans", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Max Nickname Size", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Max Room Name Size", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Max Room Description Size", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Room Public Key", { exact: true })).toBeVisible();
    await expect(editDialog.getByLabel("Contract ID", { exact: true })).toBeVisible();
    await expectFocusTrappedInDialog(page, editDialog);
    await page.keyboard.press("Escape");
    await expect(editDialog).toHaveCount(0);
    await expect(roomInfoBtn).toBeFocused();

    // 3. InviteMemberModal: labels associated, dialog ARIA, wrap trap, Escape + restore.
    const inviteBtn = page.getByTestId("invite-member-button");
    await inviteBtn.focus();
    await expect(inviteBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const inviteDialog = page.getByTestId("invite-member-modal");
    await expectDialogSemantics(inviteDialog, "Invite Member");
    await expect(inviteDialog.getByLabel("Invitation link:", { exact: true })).toBeVisible();
    await expect(inviteDialog.getByLabel("Portable invite code:", { exact: true })).toBeVisible();
    await expectFocusTrappedInDialog(page, inviteDialog);
    await page.keyboard.press("Escape");
    await expect(inviteDialog).toHaveCount(0);
    await expect(inviteBtn).toBeFocused();

    // 4. ExportIdentityModal: labeled textarea, dialog ARIA, wrap trap, Escape + restore.
    const exportBtn = page.getByTestId("export-id-button");
    await exportBtn.focus();
    await expect(exportBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const exportDialog = page.getByRole("dialog", { name: "Export Identity" });
    await expectDialogSemantics(exportDialog, "Export Identity");
    await expect(exportDialog.getByRole("textbox", { name: /identity token/i })).toBeVisible();
    await expectFocusTrappedInDialog(page, exportDialog);
    await page.keyboard.press("Escape");
    await expect(exportDialog).toHaveCount(0);
    await expect(exportBtn).toBeFocused();

    // 5. ImportIdentityModal: labeled textarea, dialog ARIA, wrap trap, Escape + restore.
    const importBtn = page.getByTestId("import-id-button");
    await importBtn.focus();
    await expect(importBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const importDialog = page.getByRole("dialog", { name: "Import Identity" });
    await expectDialogSemantics(importDialog, "Import Identity");
    await expect(importDialog.getByRole("textbox", { name: /identity token/i })).toBeVisible();
    await expectFocusTrappedInDialog(page, importDialog);
    await page.keyboard.press("Escape");
    await expect(importDialog).toHaveCount(0);
    await expect(importBtn).toBeFocused();

    // 6. JoinWithCodeModal: labeled textarea, dialog ARIA, wrap trap, Escape + restore.
    const joinBtn = page.getByTestId("join-with-code-button");
    await joinBtn.focus();
    await expect(joinBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const joinDialog = page.getByTestId("join-with-code-modal");
    await expectDialogSemantics(joinDialog, "Enter Invite Code");
    await expect(joinDialog.getByRole("textbox", { name: /invite code/i })).toBeVisible();
    await expectFocusTrappedInDialog(page, joinDialog);
    await page.keyboard.press("Escape");
    await expect(joinDialog).toHaveCount(0);
    await expect(joinBtn).toBeFocused();

    // 7. NotificationModal: dialog ARIA, wrap trap, Escape + restore.
    const notifBtn = page.getByTestId("notification-bell-button");
    await notifBtn.focus();
    await expect(notifBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const notifDialog = page.getByTestId("notification-modal");
    await expectDialogSemantics(notifDialog, "Notifications");
    await expectFocusTrappedInDialog(page, notifDialog);
    await page.keyboard.press("Escape");
    await expect(notifDialog).toHaveCount(0);
    await expect(notifBtn).toBeFocused();

    expect(panics).toEqual([]);
  });

  test("stacked member/DM dialogs, non-owner EditRoomModal, and modal handoff keep focus and labels intact", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Your Private Room");

    // 8. MemberInfoModal + stacked Confirm Ban modal + stacked InviteViaDmPickerModal.
    const otherMemberBtn = memberRows(page)
      .filter({ hasNot: page.getByTestId("member-list-self") })
      .first();
    await otherMemberBtn.focus();
    await expect(otherMemberBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const memberDialog = page.locator("#member-info-backdrop");
    await expectDialogSemantics(memberDialog, "Member Info");
    await expect(memberDialog.getByLabel("Nickname", { exact: true })).toBeVisible();
    await expect(memberDialog.getByLabel("Member ID", { exact: true })).toBeVisible();
    await expect(memberDialog.getByLabel("Verifying key", { exact: true })).toBeVisible();
    await expectFocusTrappedInDialog(page, memberDialog);

    // Open stacked Confirm Ban over MemberInfoModal: Confirm Ban must be a sibling
    // (never nested inside #member-info-backdrop) and first Escape closes ONLY Confirm Ban.
    const banBtn = memberDialog.getByRole("button", { name: "Ban User" });
    await banBtn.focus();
    await expect(banBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const confirmBanDialog = page.getByRole("dialog", { name: "Confirm Ban" });
    await expectDialogSemantics(confirmBanDialog, "Confirm Ban");
    await expect(memberDialog.locator("#confirm-ban-modal")).toHaveCount(0);
    await expectFocusTrappedInDialog(page, confirmBanDialog);
    await page.keyboard.press("Escape");
    await expect(confirmBanDialog).toHaveCount(0);
    await expect(memberDialog).toBeVisible();
    await expect(banBtn).toBeFocused();

    // Open stacked InviteViaDmPickerModal over MemberInfoModal.
    const shareInviteBtn = page.getByTestId("member-info-share-invite-button");
    await shareInviteBtn.focus();
    await expect(shareInviteBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const pickerDialog = page.getByRole("dialog", { name: /to another room/i });
    await expectDialogSemantics(pickerDialog, /to another room/i);
    await expect(pickerDialog.getByLabel("Add a personal message (optional)", { exact: true })).toBeVisible();
    await expectFocusTrappedInDialog(page, pickerDialog);
    await page.keyboard.press("Escape");
    await expect(pickerDialog).toHaveCount(0);
    await expect(memberDialog).toBeVisible();
    await expect(shareInviteBtn).toBeFocused();

    // Final Escape closes MemberInfoModal and restores focus to the triggering member row.
    await page.keyboard.press("Escape");
    await expect(memberDialog).toHaveCount(0);
    await expect(otherMemberBtn).toBeFocused();

    // 9. Delete Message confirmation modal: dialog ARIA, wrap trap, Escape + opener restore.
    const own = page.locator('[data-testid="message-row"][data-message-self="true"]').last();
    await own.scrollIntoViewIfNeeded();
    const deleteBtn = own.getByTestId("message-delete-button");
    await keyboardFocus(page, deleteBtn);
    await page.keyboard.press("Enter");
    const deleteMsgDialog = page.getByRole("dialog", { name: "Delete Message?" });
    await expectDialogSemantics(deleteMsgDialog, "Delete Message?");
    await expectFocusTrappedInDialog(page, deleteMsgDialog);
    await page.keyboard.press("Escape");
    await expect(deleteMsgDialog).toHaveCount(0);
    await expect(deleteBtn).toBeFocused();

    // 10. Non-owner EditRoomModal (Team Chat Room): zero orphaned labels + disabled fields skipped.
    await selectListedRoom(page, "Team Chat Room");
    const nonOwnerRoomInfoBtn = page.getByTestId("room-info-button");
    await nonOwnerRoomInfoBtn.focus();
    await expect(nonOwnerRoomInfoBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const nonOwnerEditDialog = page.getByTestId("edit-room-modal");
    await expectDialogSemantics(nonOwnerEditDialog, "Room Details");
    await expectFocusTrappedInDialog(page, nonOwnerEditDialog);
    await page.keyboard.press("Escape");
    await expect(nonOwnerEditDialog).toHaveCount(0);
    await expect(nonOwnerRoomInfoBtn).toBeFocused();

    // 11. DmThreadModal + nested Confirm Delete dialog (stacked Escape + composer aria-label).
    await callRiverTest(page, "appendDmsForPeer", 0, 3);
    const dmRowBtn = page.locator(".dm-rail-row-btn", { hasText: "DM Test Peer" });
    await dmRowBtn.focus();
    await expect(dmRowBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const dmDialog = page.getByTestId("dm-thread-panel");
    await expectDialogSemantics(dmDialog, /Direct messages with/);
    await expect(dmDialog.getByRole("textbox", { name: /Direct message to/i })).toBeVisible();
    await expectFocusTrappedInDialog(page, dmDialog);

    const dmDeleteTrigger = dmDialog.getByRole("button", { name: /delete their messages/i });
    await dmDeleteTrigger.focus();
    await expect(dmDeleteTrigger).toBeFocused();
    await page.keyboard.press("Enter");
    const dmConfirmDialog = page.getByRole("dialog", { name: /delete messages from/i });
    await expectDialogSemantics(dmConfirmDialog, /Delete messages from/);
    await expectFocusTrappedInDialog(page, dmConfirmDialog);
    await page.keyboard.press("Escape");
    await expect(dmConfirmDialog).toHaveCount(0);
    await expect(dmDialog).toBeVisible();
    await expect(dmDeleteTrigger).toBeFocused();

    await page.keyboard.press("Escape");
    await expect(dmDialog).toHaveCount(0);
    await expect(dmRowBtn).toBeFocused();

    // 12. NotMemberNotification public key field is labeled in Public Discussion Room.
    await selectListedRoom(page, "Public Discussion Room");
    await expect(page.getByLabel("Your public key", { exact: true })).toBeVisible();

    // 13. Modal-to-modal handoff: JoinWithCodeModal -> ReceiveInvitationModal must NOT
    // steal focus back to the sidebar opener when JoinWithCodeModal unmounts.
    const joinForHandoff = page.getByTestId("join-with-code-button");
    await joinForHandoff.focus();
    await page.keyboard.press("Enter");
    const handoffJoinDialog = page.getByTestId("join-with-code-modal");
    await expect(handoffJoinDialog).toBeVisible();
    await handoffJoinDialog.getByRole("textbox", { name: /invite code/i }).fill(INVITATION_CODE);
    await handoffJoinDialog.getByRole("button", { name: "Join", exact: true }).click();
    const handoffRecvDialog = page.getByTestId("receive-invitation-modal");
    await expectDialogSemantics(handoffRecvDialog, "Invitation Received");
    await expect(handoffJoinDialog).toHaveCount(0);
    await expect
      .poll(() =>
        handoffRecvDialog.evaluate((dlg) => {
          const active = document.activeElement;
          return !!active && dlg.contains(active);
        }),
      )
      .toBe(true);

    expect(panics).toEqual([]);
  });

  test("ReceiveInvitationModal has associated display-name label, dialog ARIA, and non-Escape trap", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await page.goto("/?invitation=" + INVITATION_CODE);
    await waitForApp(page);
    const recvDialog = page.getByTestId("receive-invitation-modal");
    await expectDialogSemantics(recvDialog, "Invitation Received");
    await expect(recvDialog.getByLabel("Your display name")).toBeVisible();
    await expectFocusTrappedInDialog(page, recvDialog);
    // Intentionally non-dismissable by Escape to avoid accidental invitation loss.
    await page.keyboard.press("Escape");
    await expect(recvDialog).toBeVisible();
    expect(panics).toEqual([]);
  });

  test("@mention autocomplete exposes combobox ARIA and resolved mention chips activate via Enter and Space", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await openRoomWithComposer(page);

    const input = page.locator("#message-input");
    await expect(input).toHaveAttribute("role", "combobox");
    await expect(input).toHaveAttribute("aria-autocomplete", "list");
    await expect(input).not.toHaveAttribute("aria-multiline", /.+/);
    await expect(input).toHaveAttribute("aria-expanded", "false");
    await expect(input).not.toHaveAttribute("aria-controls", /.+/);
    await expect(input).not.toHaveAttribute("aria-activedescendant", /.+/);

    // Type "@" to open the mention listbox.
    await input.click();
    await input.type("Hello @");
    await expect(input).toHaveAttribute("aria-expanded", "true");
    const controlsId = await input.getAttribute("aria-controls");
    expect(controlsId, "open mention combobox must reference listbox id").toBeTruthy();
    const listbox = page.locator(`#${controlsId}[role="listbox"]`);
    await expect(listbox).toBeVisible();

    const firstActive = await input.getAttribute("aria-activedescendant");
    expect(firstActive, "open mention combobox must expose aria-activedescendant").toBeTruthy();
    await expect(listbox.locator(`#${firstActive}[role="option"][aria-selected="true"]`)).toHaveCount(1);
    await expect(listbox.locator(`#${firstActive}`)).toHaveAttribute("tabindex", "-1");

    // ArrowDown updates aria-activedescendant to the next option (unconditional premise).
    const optionCount = await listbox.locator('[role="option"]').count();
    expect(optionCount, "example room must expose at least 2 mention candidates").toBeGreaterThanOrEqual(2);
    await page.keyboard.press("ArrowDown");
    const secondActive = await input.getAttribute("aria-activedescendant");
    expect(secondActive).toBeTruthy();
    expect(secondActive).not.toBe(firstActive);
    await expect(listbox.locator(`#${secondActive}[role="option"][aria-selected="true"]`)).toHaveCount(1);

    // Shift+Tab must NOT fire focusin on any option button inside the listbox, must dismiss
    // the dropdown, and must move focus to a real preceding control (not document.body).
    await page.evaluate((id) => {
      const lb = document.getElementById(id);
      (window as unknown as { __lbFocusCount: number }).__lbFocusCount = 0;
      lb?.addEventListener("focusin", () => {
        (window as unknown as { __lbFocusCount: number }).__lbFocusCount += 1;
      });
    }, controlsId);
    await page.keyboard.press("Shift+Tab");
    await expect(input).toHaveAttribute("aria-expanded", "false");
    const shiftTabResult = await page.evaluate(() => ({
      listboxFocusCount: (window as unknown as { __lbFocusCount: number }).__lbFocusCount,
      activeTag: document.activeElement?.tagName ?? "",
      activeId: document.activeElement?.id ?? "",
    }));
    expect(shiftTabResult.listboxFocusCount, "Shift+Tab must never focus an option in the listbox").toBe(0);
    expect(shiftTabResult.activeTag, "Shift+Tab must land on a real control, not body").not.toBe("BODY");
    expect(shiftTabResult.activeId).not.toBe("message-input");

    // Screen-reader browse-mode / focus-then-click on an option must keep the listbox open
    // while the option holds focus, dismiss if focus leaves the option without picking, and
    // insert the mention once on onclick.
    await input.click();
    await input.fill("");
    await input.type("Click @");
    await expect(input).toHaveAttribute("aria-expanded", "true");
    const focusedOption = await page.evaluate((id) => {
      const opt = document.querySelector<HTMLElement>(`#${id} [role="option"]`);
      opt?.focus();
      return !!opt && document.activeElement === opt;
    }, controlsId);
    expect(focusedOption, "precondition: mention option must accept programmatic focus").toBe(true);
    // Wait past a macrotask to confirm onfocusout did NOT unmount the listbox while an option holds focus.
    await page.evaluate(() => new Promise((r) => setTimeout(r, 30)));
    await expect(input).toHaveAttribute("aria-expanded", "true");
    // Moving focus out of the focused option to an external control must dismiss the listbox.
    await page.getByTestId("create-room-button").focus();
    await expect(input).toHaveAttribute("aria-expanded", "false");

    // Re-open, focus an option, and verify onclick selects the mention cleanly.
    await input.click();
    await input.fill("");
    await input.type("Click @");
    await expect(input).toHaveAttribute("aria-expanded", "true");
    await page.evaluate((id) => {
      const opt = document.querySelector<HTMLElement>(`#${id} [role="option"]`);
      opt?.focus();
    }, controlsId);
    await page.evaluate(() => new Promise((r) => setTimeout(r, 30)));
    await expect(input).toHaveAttribute("aria-expanded", "true");
    await page.evaluate((id) => {
      const opt = document.querySelector<HTMLElement>(`#${id} [role="option"]`);
      opt?.click();
    }, controlsId);
    await expect(input).toHaveAttribute("aria-expanded", "false");
    const afterClickVal = await input.inputValue();
    expect(afterClickVal).toMatch(/^Click @\S+/);

    // Re-open dropdown and verify Escape closes it and clears aria-controls / aria-activedescendant.
    await input.click();
    await input.fill("");
    await input.type("Check @");
    await expect(input).toHaveAttribute("aria-expanded", "true");
    await page.keyboard.press("Escape");
    await expect(input).toHaveAttribute("aria-expanded", "false");
    await expect(input).not.toHaveAttribute("aria-controls", /.+/);
    await expect(input).not.toHaveAttribute("aria-activedescendant", /.+/);

    // Select a real member via @mention autocomplete and send the message.
    await input.fill("");
    await input.type("Ping @");
    await expect(input).toHaveAttribute("aria-expanded", "true");
    await page.keyboard.press("Enter");
    await expect(input).toHaveAttribute("aria-expanded", "false");
    await page.keyboard.press("Enter");

    // Locate the rendered mention chip in the sent message and verify Enter + Space activation.
    const row = committedRow(page, "Ping @");
    await expect(row).toBeVisible({ timeout: 5_000 });
    const chip = row.locator('[data-river-mention="1"][data-member-id]').first();
    await expect(chip).toBeVisible();
    await expect(chip).toHaveAttribute("role", "button");
    await expect(chip).toHaveAttribute("tabindex", "0");

    // Activate via Enter -> opens MemberInfoModal; Escape closes and restores focus to chip.
    await chip.focus();
    await expect(chip).toBeFocused();
    await page.keyboard.press("Enter");
    const memberDialog = page.locator("#member-info-backdrop");
    await expect(memberDialog).toBeVisible({ timeout: 5_000 });
    await page.keyboard.press("Escape");
    await expect(memberDialog).toHaveCount(0);
    await expect(chip).toBeFocused();

    // Activate via Space -> opens MemberInfoModal; Escape closes and restores focus to chip.
    await page.keyboard.press("Space");
    await expect(memberDialog).toBeVisible({ timeout: 5_000 });
    await page.keyboard.press("Escape");
    await expect(memberDialog).toHaveCount(0);
    await expect(chip).toBeFocused();

    // Also verify inline message edit textarea exposes combobox ARIA when opening @mention dropdown.
    await keyboardFocus(page, row.getByTestId("message-edit-button"));
    await page.keyboard.press("Enter");
    const editBox = page.getByRole("combobox", { name: "Edit message" });
    await expect(editBox).toBeVisible();
    await expect(editBox).not.toHaveAttribute("aria-multiline", /.+/);
    await expect(editBox).toHaveAttribute("aria-expanded", "false");
    await editBox.click();
    await editBox.type(" @");
    await expect(editBox).toHaveAttribute("aria-expanded", "true");
    const editControls = await editBox.getAttribute("aria-controls");
    expect(editControls).toBeTruthy();
    const editListbox = page.locator(`#${editControls}[role="listbox"]`);
    await expect(editListbox).toBeVisible();
    const editActive = await editBox.getAttribute("aria-activedescendant");
    expect(editActive).toBeTruthy();
    await expect(editListbox.locator(`#${editActive}[role="option"][aria-selected="true"]`)).toHaveCount(1);
    await page.keyboard.press("Escape");
    await expect(editBox).toHaveAttribute("aria-expanded", "false");
    await page.getByTestId("edit-cancel-button").click();

    expect(panics).toEqual([]);
  });

  test("deferred modal focus restore does not steal focus if another live control took focus on unmount", async ({
    page,
  }) => {
    const panics = capturePanics(page);
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Public Discussion Room");

    const infoButton = page.getByTestId("room-info-button");
    await infoButton.focus();
    await infoButton.click();
    const editDialog = page.getByTestId("edit-room-modal");
    await expect(editDialog).toBeVisible();

    // Move focus to another live control synchronously in the microtask when
    // the modal unmounts (before DialogA11yGuard's setTimeout(0) restore fires).
    await page.evaluate(() => {
      const target = document.querySelector<HTMLElement>(
        '[data-testid="message-input"]',
      );
      if (!target) throw new Error("message-input not found");
      const observer = new MutationObserver(() => {
        if (!document.querySelector('[data-testid="edit-room-modal"]')) {
          observer.disconnect();
          target.focus();
        }
      });
      observer.observe(document.body, { childList: true, subtree: true });
    });

    await page.keyboard.press("Escape");
    await expect(editDialog).toHaveCount(0);
    // Wait past setTimeout(0) so DialogA11yGuard's deferred callback has run.
    await page.waitForTimeout(50);

    await expect(page.getByTestId("message-input")).toBeFocused();
    await expect(infoButton).not.toBeFocused();
    expect(panics).toEqual([]);
  });
});
