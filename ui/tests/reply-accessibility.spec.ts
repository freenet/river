import { test, expect } from "@playwright/test";
import {
  asTouchTablet,
  committedRow,
  keyboardFocus,
  narrowLayout,
  openRoomWithComposer,
  submitMessage,
} from "./example-room";
import { callRiverTest } from "./river-test";

// Screen-reader users (e.g. Firefox + NVDA) navigate message controls by
// accessible name (button list or quick-navigation keys). Every per-message
// action button must identify which message it targets, starting a reply must
// announce the reply target via a polite live region, and cancelling a reply
// must be accessible by name and keyboard from the composer (freenet/river#1162).

test.describe("Message action accessible names and reply announcements", () => {
  test("desktop action buttons identify their target message in the accessibility tree", async ({ page }) => {
    await asTouchTablet(page);
    await openRoomWithComposer(page);

    await callRiverTest(page, "insertMessageBeforeLast", "question for Ian about NAT");
    const received = committedRow(page, "question for Ian about NAT");
    await expect(received).toBeVisible();

    const firstOwn = await submitMessage(page, "first own note");
    await expect(firstOwn).toBeVisible();
    const secondOwn = await submitMessage(page, "second own note");
    await expect(secondOwn).toBeVisible();

    // A screen-reader user searching buttons by name can find the exact Reply
    // button for a specific message without guessing from reading order.
    const targetReply = page.getByRole("button", { name: /^Reply to .+: question for Ian about NAT$/ });
    await expect(targetReply).toHaveCount(1);
    await expect(received.getByTestId("message-reply-button")).toHaveAccessibleName(/^Reply to .+: question for Ian about NAT$/);
    await expect(received.getByTestId("message-react-button")).toHaveAccessibleName(/^React to .+: question for Ian about NAT$/);

    // Every Reply button across the room is distinct when messages differ.
    const replyNames = await page.getByTestId("message-reply-button").evaluateAll((buttons) =>
      buttons.map((b) => b.getAttribute("aria-label") ?? ""),
    );
    expect(replyNames.length, "premise: multiple messages in the room").toBeGreaterThan(3);
    for (const name of replyNames) {
      expect(name, "every Reply button identifies an author").toMatch(/^Reply to .+/);
    }
    expect(
      replyNames.filter((n) => n.includes("first own note")).length,
      "first own message has its own Reply label",
    ).toBe(1);
    expect(
      replyNames.filter((n) => n.includes("second own note")).length,
      "second own message has its own Reply label",
    ).toBe(1);

    // Own-message Edit and Delete buttons distinguish between messages by the same author.
    await expect(firstOwn.getByTestId("message-edit-button")).toHaveAccessibleName("Edit message: first own note");
    await expect(secondOwn.getByTestId("message-edit-button")).toHaveAccessibleName("Edit message: second own note");
    await expect(firstOwn.getByTestId("message-delete-button")).toHaveAccessibleName("Delete message: first own note");
    await expect(secondOwn.getByTestId("message-delete-button")).toHaveAccessibleName("Delete message: second own note");

    // Check the browser's computed ARIA accessibility tree on the footer.
    const footerSnapshot = await received.getByTestId("message-footer").ariaSnapshot();
    expect(footerSnapshot).toMatch(/button "React to .+: question for Ian about NAT"/);
    expect(footerSnapshot).toMatch(/button "Reply to .+: question for Ian about NAT"/);
  });

  test("selecting a Reply button by accessible name announces the target and supports keyboard cancel and send", async ({
    page,
    browserName,
  }) => {
    await asTouchTablet(page);
    await openRoomWithComposer(page);

    await callRiverTest(page, "insertMessageBeforeLast", "specific message to answer");
    const targetRow = committedRow(page, "specific message to answer");
    await expect(targetRow).toBeVisible();

    const liveRegion = page.getByTestId("reply-status-announcement");
    await expect(liveRegion).toHaveAttribute("role", "status");
    await expect(liveRegion).toHaveAttribute("aria-live", "polite");
    await expect(liveRegion).toHaveText("");

    // Activate the target message's Reply button by its accessible name.
    const targetReply = page.getByRole("button", { name: /^Reply to .+: specific message to answer$/ });
    await expect(targetReply).toHaveCount(1);
    await keyboardFocus(page, targetReply);
    await page.keyboard.press("Enter");

    const input = page.getByTestId("message-input");
    await expect(input).toBeFocused();
    await expect(input).toHaveAccessibleName(/^Reply to .+/);
    await expect(liveRegion).toHaveText(/^Replying to .+: specific message to answer$/);

    // Cancel reply button has an explicit accessible name (not raw "×") and is reachable via Shift+Tab.
    const cancelBtn = page.getByRole("button", { name: "Cancel reply", exact: true });
    await expect(cancelBtn).toBeVisible();
    await expect(cancelBtn).toHaveAccessibleName("Cancel reply");
    const backTab = browserName === "webkit" ? "Alt+Shift+Tab" : "Shift+Tab";
    // From textarea -> emoji button -> Cancel reply button.
    let reachedCancel = false;
    for (let i = 0; i < 4; i++) {
      await page.keyboard.press(backTab);
      if (await cancelBtn.evaluate((el) => el === document.activeElement)) {
        reachedCancel = true;
        break;
      }
    }
    expect(reachedCancel, "Cancel reply is reachable from the composer via Shift+Tab").toBe(true);
    await page.keyboard.press("Enter");

    await expect(cancelBtn).toHaveCount(0);
    await expect(liveRegion).toHaveText("");
    await expect(input, "cancelling reply returns focus to the composer").toBeFocused();
    await expect(input).toHaveAccessibleName("Type your message");

    // Pressing Escape in the composer also cancels an active reply.
    await keyboardFocus(page, targetReply);
    await page.keyboard.press("Enter");
    await expect(cancelBtn).toBeVisible();
    await expect(input).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(cancelBtn).toHaveCount(0);
    await expect(liveRegion).toHaveText("");
    await expect(input).toBeFocused();

    // Completing the reply quotes the chosen message and clears the live region.
    await keyboardFocus(page, targetReply);
    await page.keyboard.press("Enter");
    await expect(liveRegion).toHaveText(/^Replying to .+: specific message to answer$/);
    const sent = await submitMessage(page, "here is the exact answer");
    await expect(sent).toBeVisible();
    await expect(sent.getByTestId("reply-strip")).toContainText("specific message to answer");
    await expect(liveRegion).toHaveText("");
    await expect(input).toHaveAccessibleName("Type your message");
  });

  test("narrow viewport keyboard entry identifies the target message", async ({ page }) => {
    test.skip(!(await narrowLayout(page)), "mobile actions entry is rendered below 48rem");
    await openRoomWithComposer(page);

    await callRiverTest(page, "insertMessageBeforeLast", "mobile target message");
    const row = committedRow(page, "mobile target message");
    await expect(row).toBeVisible();

    await expect(row.getByTestId("mobile-message-actions-entry")).toHaveAccessibleName(
      /^Message options for .+: mobile target message$/,
    );
    await expect(row.getByTestId("message-react-button")).toHaveAccessibleName(
      /^React to .+: mobile target message$/,
    );
  });
});
