import { test, expect } from "@playwright/test";
import {
  asTouchTablet,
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
//   (e.g. opening the DM thread modal) instead of dismissing MemberInfoModal.
// - Inline message edit textarea is labelled and pressing Enter on "Cancel (Esc)" cancels
//   rather than saving.
// - Composer emoji buttons have type="button" (picking an emoji does not submit the form)
//   and the emoji toggle exposes aria-expanded.
// - Active room exposes aria-current="page", notification modes expose aria-pressed,
//   and hidden QR file input is excluded from keyboard Tab order.

test.describe("Modal labels, ARIA state, and keyboard operability (freenet/river#1165)", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("sidebar, modals, and notification controls expose accessible names and ARIA state", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    // Stub BarcodeDetector so the QR scan button and its hidden file input mount on Linux desktop browsers.
    await page.addInitScript(() => {
      if (!("BarcodeDetector" in window)) {
        (window as unknown as { BarcodeDetector: unknown }).BarcodeDetector = class {
          static async getSupportedFormats() {
            return ["qr_code"];
          }
          async detect() {
            return [];
          }
        };
      }
    });

    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Public Discussion Room");

    // Create Room icon button has explicit accessible name and active room exposes aria-current="page".
    await expect(page.getByTestId("create-room-button")).toHaveAccessibleName("Create Room");
    const activeRooms = page.locator('[data-testid="room-list"] button[aria-current="page"]');
    await expect(activeRooms).toHaveCount(1);
    await expect(activeRooms.first()).toContainText("Public Discussion Room");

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

    // Notification modal close button and aria-pressed on mode options.
    await page.getByTestId("notification-bell-button").click();
    await expect(page.getByTestId("notification-modal")).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("notification-modal-close")).toHaveAccessibleName("Close dialog");
    const modeOptions = page.getByTestId("notification-mode-option");
    const modeCount = await modeOptions.count();
    expect(modeCount).toBeGreaterThanOrEqual(3);
    const pressedOptions = page.locator(
      '[data-testid="notification-mode-option"][aria-pressed="true"]',
    );
    await expect(pressedOptions).toHaveCount(1);
    await page.getByTestId("notification-modal-close").click();
    await expect(page.getByTestId("notification-modal")).toHaveCount(0);

    expect(panics).toEqual([]);
  });

  test("MemberInfoModal Enter activates focused child buttons instead of closing, and Escape closes", async ({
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
    await expect(page.getByTestId("member-info-close-button")).toHaveAccessibleName("Close dialog");

    // Focus the Direct Message button and press Enter: must open the DM thread modal
    // instead of being swallowed by MemberInfoModal's backdrop onkeydown.
    const dmBtn = page.getByTestId("member-info-dm-button");
    await expect(dmBtn).toBeVisible();
    await dmBtn.focus();
    await page.keyboard.press("Enter");
    const dmModal = page.getByTestId("dm-thread-modal");
    await expect(dmModal).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("dm-thread-close-button")).toHaveAccessibleName("Close dialog");
    await page.getByTestId("dm-thread-close-button").click();
    await expect(dmModal).toHaveCount(0);

    // Reopen MemberInfoModal and verify Escape still closes it cleanly.
    await memberRows(page)
      .filter({ has: page.getByTestId("member-list-owner") })
      .first()
      .click();
    await expect(modal).toBeVisible({ timeout: 5_000 });
    await page.keyboard.press("Escape");
    await expect(modal).toHaveCount(0, { timeout: 5_000 });
    expect(panics).toEqual([]);
  });

  test("inline edit textarea is labelled and pressing Enter on Cancel discards changes", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await asTouchTablet(page);
    await openRoomWithComposer(page);

    const original = "original text before keyboard cancel";
    const row = await submitMessage(page, original);
    await expect(row).toBeVisible();

    await keyboardFocus(page, row.getByTestId("message-edit-button"));
    await page.keyboard.press("Enter");
    const editTextarea = page.getByRole("textbox", { name: "Edit message" });
    await expect(editTextarea).toBeVisible();
    await editTextarea.fill("changed text that must not save");

    // Focus the Cancel button and activate it with Enter: must cancel, not save.
    const cancelBtn = page.getByTestId("edit-cancel-button");
    await cancelBtn.focus();
    await page.keyboard.press("Enter");

    await expect(editTextarea).toHaveCount(0, { timeout: 5_000 });
    await expect(committedRow(page, original)).toBeVisible();
    await expect(committedRow(page, "changed text that must not save")).toHaveCount(0);
    expect(panics).toEqual([]);
  });

  test("composer emoji button exposes aria-expanded and picking an emoji does not submit the form", async ({
    page,
  }) => {
    const panics = panicsOf(page);
    await asTouchTablet(page);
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
    await firstEmojiBtn.click();

    await expect(emojiBtn).toHaveAttribute("aria-expanded", "false");
    // Draft must still be in #message-input (with the emoji appended) and NOT sent as a message.
    await expect(input).toHaveValue(/^draft before emoji .+/);
    await expect(committedRow(page, "draft before emoji")).toHaveCount(0);
    expect(panics).toEqual([]);
  });
});
