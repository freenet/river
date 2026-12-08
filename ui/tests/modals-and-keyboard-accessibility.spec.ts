import { test, expect, Page } from "@playwright/test";
import {
  committedRow,
  keyboardFocus,
  memberRows,
  openRoomWithComposer,
  panicsOf,
  selectListedRoom,
  selectRoom,
  submitMessage,
  waitForApp,
} from "./example-room";

// Guards freenet/river#1165:
// - Unnamed/symbol-only modal close and create-room buttons expose explicit accessible names.
// - Pressing Enter on focused child controls inside MemberInfoModal activates them
//   (e.g. opening the DM thread modal or navigating via InvitedByField) instead of
//   dismissing MemberInfoModal, and Escape continues to close after navigation.
// - Inline message edit textarea is labelled; pressing Enter on "Cancel (Esc)" discards
//   changes and pressing Enter on "Save (Enter)" saves them.
// - Composer emoji buttons have type="button" (picking an emoji by click or Enter does
//   not submit the form) and the emoji toggle exposes aria-expanded.
// - Active room exposes aria-current="page", notification modes expose aria-pressed,
//   and hidden QR file input is excluded from keyboard Tab order.

async function waitForMemberInfoBackdropFocus(page: Page) {
  await expect
    .poll(
      () => page.evaluate(() => document.activeElement?.id === "member-info-backdrop"),
      { timeout: 5_000 },
    )
    .toBe(true);
}

test.describe("Modal labels, ARIA state, and keyboard operability (freenet/river#1165)", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("sidebar, modals, and notification controls expose accessible names and ARIA state", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    // Stub BarcodeDetector unconditionally (matching invite-qr.spec.ts) so the QR scan
    // button and its hidden file input always mount regardless of host browser support.
    await page.addInitScript(() => {
      (window as unknown as { BarcodeDetector: unknown }).BarcodeDetector = class {
        static async getSupportedFormats() {
          return ["qr_code"];
        }
        async detect() {
          return [];
        }
      };
    });

    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Public Discussion Room");

    // Create Room icon button has explicit aria-label (not just title fallback) and active room exposes aria-current="page".
    await expect(page.getByTestId("create-room-button")).toHaveAttribute(
      "aria-label",
      "Create Room",
    );
    await expect(page.getByTestId("create-room-button")).toHaveAccessibleName("Create Room");
    const activeRooms = page.locator('[data-testid="room-list"] button[aria-current="page"]');
    await expect(activeRooms).toHaveCount(1);
    await expect(activeRooms.first()).toContainText("Public Discussion Room");

    // Switching rooms transfers aria-current="page" cleanly.
    await selectListedRoom(page, "Team Chat Room");
    await expect(activeRooms).toHaveCount(1);
    await expect(activeRooms.first()).toContainText("Team Chat Room");
    await selectRoom(page, "Public Discussion Room");

    // Edit room modal close button.
    await page.getByTestId("room-info-button").click();
    await expect(page.getByTestId("edit-room-modal")).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("edit-room-close-button")).toHaveAccessibleName("Close dialog");
    await page.getByTestId("edit-room-close-button").click();
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);

    // Invite member modal close button.
    await page.getByTestId("invite-member-button").click();
    await expect(page.getByTestId("invite-member-modal")).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("invite-member-close-button")).toHaveAccessibleName("Close dialog");
    await page.getByTestId("invite-member-close-button").click();
    await expect(page.getByTestId("invite-member-modal")).toHaveCount(0);

    // Join with code modal hides its 1x1 file input from keyboard Tab order.
    await page.getByTestId("join-with-code-button").click();
    await expect(page.getByTestId("join-with-code-modal")).toBeVisible({ timeout: 5_000 });
    const hiddenFileInput = page.getByTestId("join-with-code-scan-file");
    await expect(hiddenFileInput).toHaveAttribute("tabindex", "-1");
    await expect(hiddenFileInput).toHaveAttribute("aria-hidden", "true");
    await page.getByTestId("join-with-code-modal").getByRole("button", { name: "Cancel" }).click();
    await expect(page.getByTestId("join-with-code-modal")).toHaveCount(0);

    // Notification modal close button and aria-pressed on all mode options.
    await page.getByTestId("notification-bell-button").click();
    await expect(page.getByTestId("notification-modal")).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("notification-modal-close")).toHaveAccessibleName("Close dialog");
    const modeOptions = page.getByTestId("notification-mode-option");
    const modeCount = await modeOptions.count();
    expect(modeCount).toBeGreaterThanOrEqual(3);
    await expect(
      page.locator('[data-testid="notification-mode-option"][aria-pressed="true"]'),
    ).toHaveCount(1);
    await expect(
      page.locator('[data-testid="notification-mode-option"][aria-pressed="false"]'),
    ).toHaveCount(modeCount - 1);
    // Selecting an inactive notification mode transfers aria-pressed="true".
    const inactiveOption = page
      .locator('[data-testid="notification-mode-option"][aria-pressed="false"]')
      .first();
    const chosenLabel = (await inactiveOption.textContent())?.trim() ?? "";
    expect(chosenLabel.length).toBeGreaterThan(0);
    await inactiveOption.click();
    await expect(page.getByTestId("notification-modal")).toHaveCount(0, { timeout: 5_000 });
    await page.getByTestId("notification-bell-button").click();
    await expect(page.getByTestId("notification-modal")).toBeVisible({ timeout: 5_000 });
    await expect(
      page.locator('[data-testid="notification-mode-option"][aria-pressed="true"]'),
    ).toHaveText(chosenLabel);
    await expect(
      page.locator('[data-testid="notification-mode-option"][aria-pressed="false"]'),
    ).toHaveCount(modeCount - 1);
    await page.getByTestId("notification-modal-close").click();
    await expect(page.getByTestId("notification-modal")).toHaveCount(0);

    expect(panics).toEqual([]);
  });

  test("MemberInfoModal Enter activates child buttons and InvitedByField, and Escape closes", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await page.goto("/");
    await waitForApp(page);
    await selectListedRoom(page, "Team Chat Room");
    await expect(memberRows(page).first()).toBeVisible({ timeout: 5_000 });

    // Open MemberInfoModal for the room owner.
    await memberRows(page)
      .filter({ has: page.getByTestId("member-list-owner") })
      .first()
      .click();
    const modal = page.getByTestId("member-info-modal");
    await expect(modal).toBeVisible({ timeout: 5_000 });
    await waitForMemberInfoBackdropFocus(page);
    await expect(page.getByTestId("member-info-close-button")).toHaveAccessibleName("Close dialog");

    // Focus the Direct Message button and press Enter: must open the DM thread modal
    // instead of being swallowed by MemberInfoModal's backdrop onkeydown.
    const dmBtn = page.getByTestId("member-info-dm-button");
    await expect(dmBtn).toBeVisible();
    await dmBtn.focus();
    await expect(dmBtn).toBeFocused();
    await page.keyboard.press("Enter");
    const dmModal = page.getByTestId("dm-thread-modal");
    await expect(dmModal).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("dm-thread-close-button")).toHaveAccessibleName("Close dialog");
    await page.getByTestId("dm-thread-close-button").click();
    await expect(dmModal).toHaveCount(0);

    // Open MemberInfoModal for a non-owner member so InvitedByField renders as a
    // native <button>, activate it via keyboard Enter, confirm the displayed member
    // switches to the inviter, confirm focus returns to #member-info-backdrop, and
    // confirm Escape dismisses the modal.
    await memberRows(page)
      .filter({ hasNot: page.getByTestId("member-list-owner") })
      .first()
      .click();
    await expect(modal).toBeVisible({ timeout: 5_000 });
    await waitForMemberInfoBackdropFocus(page);
    const memberIdInput = page.getByTestId("member-info-id-input");
    const beforeSwitchId = await memberIdInput.inputValue();
    const nicknameDisplayInput = modal.locator("input").first();
    const inviterBtn = modal
      .locator("div.mb-4")
      .filter({ hasText: "Invited by" })
      .getByRole("button")
      .first();
    await expect(inviterBtn).toBeVisible();
    const expectedInviterName = (await inviterBtn.textContent())?.trim() ?? "";
    expect(expectedInviterName.length).toBeGreaterThan(0);
    await inviterBtn.focus();
    await expect(inviterBtn).toBeFocused();
    await page.keyboard.press("Enter");
    // Wait for the member switch to commit (ID and NicknameField match the inviter) BEFORE checking focus return.
    await expect(memberIdInput).not.toHaveValue(beforeSwitchId, { timeout: 5_000 });
    await expect(nicknameDisplayInput).toHaveValue(expectedInviterName, { timeout: 5_000 });
    await waitForMemberInfoBackdropFocus(page);
    await page.keyboard.press("Escape");
    await expect(modal).toHaveCount(0, { timeout: 5_000 });

    // Open MemberInfoModal for self (editable NicknameField) in "Your Private Room"
    // where self is the room owner (never pruned by post_apply_cleanup even if random
    // example messages pick other authors): editing and pressing Enter saves the
    // nickname, keeps the modal open, and returns focus to #member-info-backdrop
    // so Escape still closes the modal.
    await selectListedRoom(page, "Your Private Room");
    await expect(memberRows(page).first()).toBeVisible({ timeout: 5_000 });
    await memberRows(page)
      .filter({ has: page.getByTestId("member-list-self") })
      .first()
      .click();
    await expect(modal).toBeVisible({ timeout: 5_000 });
    await waitForMemberInfoBackdropFocus(page);
    const nicknameInput = modal.locator('input:not([readonly])').first();
    await expect(nicknameInput).toBeVisible();
    const originalNickname = await nicknameInput.inputValue();
    const editedNickname = `${originalNickname} A11y`;
    await nicknameInput.fill(editedNickname);
    await expect(nicknameInput).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(modal).toBeVisible();
    await expect(nicknameInput).toHaveValue(editedNickname);
    await waitForMemberInfoBackdropFocus(page);
    await page.keyboard.press("Escape");
    await expect(modal).toHaveCount(0, { timeout: 5_000 });
    // Verify the Enter save persisted to room state (non-vacuous against local temp_nickname).
    await expect(
      memberRows(page).filter({ has: page.getByTestId("member-list-self") }).first(),
    ).toContainText(editedNickname, { timeout: 5_000 });
    expect(panics).toEqual([]);
  });

  test("inline edit textarea is labelled and Enter on Cancel/Save activates the focused button", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await openRoomWithComposer(page);

    const original = "original text before keyboard cancel";
    const row = await submitMessage(page, original);
    await expect(row).toBeVisible();

    await keyboardFocus(page, row.getByTestId("message-edit-button"));
    await page.keyboard.press("Enter");
    // Inline edit textarea exposes role="combobox" for @mention autocomplete (#1166).
    const editTextarea = page.getByRole("combobox", { name: "Edit message" });
    await expect(editTextarea).toBeVisible();
    await editTextarea.fill("changed text that must not save");

    // Focus the Cancel button and activate it with Enter: must cancel, not save.
    const cancelBtn = page.getByTestId("edit-cancel-button");
    await cancelBtn.focus();
    await expect(cancelBtn).toBeFocused();
    await page.keyboard.press("Enter");

    await expect(editTextarea).toHaveCount(0, { timeout: 5_000 });
    await expect(committedRow(page, original)).toBeVisible();
    await expect(committedRow(page, "changed text that must not save")).toHaveCount(0);

    // Reopen edit and verify pressing Enter on Save commits the updated text.
    await keyboardFocus(page, committedRow(page, original).getByTestId("message-edit-button"));
    await page.keyboard.press("Enter");
    await expect(editTextarea).toBeVisible();
    const savedText = "updated text saved via keyboard button";
    await editTextarea.fill(savedText);
    const saveBtn = page.getByTestId("edit-save-button");
    await saveBtn.focus();
    await expect(saveBtn).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(editTextarea).toHaveCount(0, { timeout: 5_000 });
    await expect(committedRow(page, savedText)).toBeVisible();
    expect(panics).toEqual([]);
  });

  test("composer emoji button exposes aria-expanded and picking an emoji does not submit the form", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await openRoomWithComposer(page);

    const input = page.locator("#message-input");
    const emojiBtn = page.getByTestId("composer-emoji-button");
    await expect(emojiBtn).toHaveAttribute("aria-expanded", "false");

    const draftPrefix = "draft before emoji ";
    await input.fill(draftPrefix);
    await emojiBtn.click();
    await expect(emojiBtn).toHaveAttribute("aria-expanded", "true");

    const picker = page.locator("#composer-emoji-picker");
    await expect(picker).toBeVisible();
    const firstEmojiBtn = picker.locator("button").first();
    await expect(firstEmojiBtn).toHaveAttribute("type", "button");
    await firstEmojiBtn.focus();
    await expect(firstEmojiBtn).toBeFocused();
    await page.keyboard.press("Enter");

    await expect(emojiBtn).toHaveAttribute("aria-expanded", "false");
    // Draft must still be in #message-input (with the emoji appended) and NOT sent as a message.
    await expect(input).toHaveValue(/^draft before emoji .+/);
    await expect(committedRow(page, "draft before emoji")).toHaveCount(0);
    expect(panics).toEqual([]);
  });
});
