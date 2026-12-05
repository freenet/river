import { test, expect } from "@playwright/test";
import {
  asTouchTablet,
  committedRow,
  expectSheetOpenFor,
  keyboardFocus,
  openRoomWithComposer,
  panicsOf,
  press,
  submitMessage,
} from "./example-room";
import { callRiverTest } from "./river-test";

// Screen-reader users (e.g. Firefox + NVDA) navigate message controls by
// accessible name (button list or quick-navigation keys). Every per-message
// action button must identify which message it targets, starting/switching/
// cancelling a reply must announce via a polite live region, focus must move
// only after the composer's updated aria-label is flushed to the DOM, and
// Escape must follow mention dropdown -> emoji picker -> active reply order
// while preserving focus (freenet/river#1162).

test.describe("Message action accessible names and reply announcements", () => {
  test("desktop action buttons identify their target message in the accessibility tree", async ({ page }) => {
    const panics = panicsOf(page);
    await asTouchTablet(page);
    await openRoomWithComposer(page);

    await callRiverTest(page, "insertMessageBeforeLast", "question for Ian about NAT");
    const received = committedRow(page, "question for Ian about NAT");
    await expect(received).toBeVisible();

    const longBody =
      "this is a very long message that exceeds sixty characters altogether so it backtracks cleanly";
    await callRiverTest(page, "insertMessageBeforeLast", longBody);
    const longRow = committedRow(page, "this is a very long message");
    await expect(longRow).toBeVisible();

    const firstOwn = await submitMessage(page, "first own note");
    await expect(firstOwn).toBeVisible();
    const secondOwn = await submitMessage(page, "second own note");
    await expect(secondOwn).toBeVisible();

    // A screen-reader user searching buttons by name can find the exact Reply
    // button for a specific message without guessing from reading order.
    const targetReply = page.getByRole("button", {
      name: "Reply to Test Sender Insert: question for Ian about NAT",
      exact: true,
    });
    await expect(targetReply).toHaveCount(1);
    await expect(received.getByTestId("message-reply-button")).toHaveAccessibleName(
      "Reply to Test Sender Insert: question for Ian about NAT",
    );
    await expect(received.getByTestId("message-react-button")).toHaveAccessibleName(
      "React to Test Sender Insert: question for Ian about NAT",
    );

    // Long messages are truncated on a word boundary with an ellipsis.
    await expect(longRow.getByTestId("message-reply-button")).toHaveAccessibleName(
      "Reply to Test Sender Insert: this is a very long message that exceeds sixty characters…",
    );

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
    expect(footerSnapshot).toContain('button "React to Test Sender Insert: question for Ian about NAT"');
    expect(footerSnapshot).toContain('button "Reply to Test Sender Insert: question for Ian about NAT"');
    expect(panics).toEqual([]);
  });

  test("replying, switching targets, cancelling, and Escape precedence work cleanly for screen readers", async ({
    page,
    browserName,
  }) => {
    const panics = panicsOf(page);
    await asTouchTablet(page);
    await openRoomWithComposer(page);

    await callRiverTest(page, "insertMessageBeforeLast", "specific message to answer");
    const targetRow = committedRow(page, "specific message to answer");
    await expect(targetRow).toBeVisible();

    const secondOwn = await submitMessage(page, "other reply target");
    await expect(secondOwn).toBeVisible();

    const liveRegion = page.getByTestId("reply-status-announcement");
    await expect(liveRegion).toHaveAttribute("role", "status");
    await expect(liveRegion).toHaveAttribute("aria-live", "polite");
    await expect(liveRegion).toHaveAttribute("aria-atomic", "true");
    await expect(liveRegion).toHaveText("");

    // Record the DOM aria-label on #message-input at the exact instant focus
    // fires so we verify focus moves strictly AFTER Dioxus flushes the label.
    const input = page.getByTestId("message-input");
    await expect(input).toHaveAccessibleName("Message");
    await input.evaluate((el) => {
      (window as unknown as { __focusLabels: string[] }).__focusLabels = [];
      el.addEventListener("focus", () => {
        (window as unknown as { __focusLabels: string[] }).__focusLabels.push(el.getAttribute("aria-label") ?? "");
      });
    });

    // Activate the target message's Reply button by its accessible name.
    const targetReply = page.getByRole("button", {
      name: "Reply to Test Sender Insert: specific message to answer",
      exact: true,
    });
    await expect(targetReply).toHaveCount(1);
    await keyboardFocus(page, targetReply);
    await page.keyboard.press("Enter");

    await expect(input).toBeFocused();
    await expect(input).toHaveAccessibleName("Reply to Test Sender Insert");
    await expect(liveRegion).toHaveText("Replying to Test Sender Insert: specific message to answer");
    const afterReplyFocus = await page.evaluate(
      () => (window as unknown as { __focusLabels: string[] }).__focusLabels,
    );
    expect(afterReplyFocus.at(-1), "aria-label is already flushed when focus arrives on Reply").toBe(
      "Reply to Test Sender Insert",
    );
    const focusCountAfterFirstReply = afterReplyFocus.length;

    // Switching directly to a different message's Reply button updates the live
    // region and composer label without cancelling first, and flushes aria-label
    // before focusing.
    const otherReply = secondOwn.getByTestId("message-reply-button");
    await otherReply.focus();
    await page.keyboard.press("Enter");
    await expect(input).toBeFocused();
    await expect(liveRegion).toHaveText(/^Replying to .+: other reply target$/);
    await expect(input).toHaveAccessibleName(/^Reply to (?!Test Sender Insert$).+/);
    const afterSwitchFocus = await page.evaluate(
      () => (window as unknown as { __focusLabels: string[] }).__focusLabels,
    );
    expect(afterSwitchFocus.length).toBeGreaterThan(focusCountAfterFirstReply);
    expect(afterSwitchFocus.at(-1), "switched reply label is flushed before focus").toMatch(
      /^Reply to (?!Test Sender Insert$).+/,
    );

    // Switch back to the received target.
    await targetReply.focus();
    await page.keyboard.press("Enter");
    await expect(input).toBeFocused();
    await expect(input).toHaveAccessibleName("Reply to Test Sender Insert");
    await expect(liveRegion).toHaveText("Replying to Test Sender Insert: specific message to answer");

    // Cancel reply button has an explicit accessible name (not raw "×") and is reachable via Shift+Tab.
    const cancelBtn = page.getByRole("button", { name: "Cancel reply", exact: true });
    await expect(cancelBtn).toBeVisible();
    await expect(cancelBtn).toHaveAccessibleName("Cancel reply");
    const backTab = browserName === "webkit" ? "Alt+Shift+Tab" : "Shift+Tab";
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
    await expect(liveRegion).toHaveText("Reply cancelled");
    await expect(input, "cancelling reply returns focus to the composer").toBeFocused();
    await expect(input).toHaveAccessibleName("Message");
    const afterCancelFocus = await page.evaluate(
      () => (window as unknown as { __focusLabels: string[] }).__focusLabels.at(-1),
    );
    expect(afterCancelFocus, "aria-label is already reset to Message when focus returns on Cancel").toBe("Message");

    // Typing clears the old "Reply cancelled" live-region notice.
    await input.fill("draft");
    await expect(liveRegion).toHaveText("");
    await input.fill("");

    // Escape precedence 1: active reply + open @mention dropdown -> first Escape closes mention, second cancels reply.
    await targetReply.focus();
    await page.keyboard.press("Enter");
    await expect(cancelBtn).toBeVisible();
    await expect(input).toBeFocused();
    await input.fill("@");
    const mentionList = page.getByRole("listbox");
    await expect(mentionList).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(mentionList).toHaveCount(0);
    await expect(cancelBtn, "first Escape closed mention dropdown, not reply").toBeVisible();
    await page.keyboard.press("Escape");
    await expect(cancelBtn, "second Escape cancelled the reply").toHaveCount(0);
    await expect(liveRegion).toHaveText("Reply cancelled");
    await expect(input).toHaveAccessibleName("Message");
    await input.fill("");

    // Escape precedence 2a: open composer emoji picker via keyboard, focus inside the picker,
    // press Escape -> closes picker and restores focus to composer-emoji-button (not document.body);
    // pressing Escape a second time right there cancels the active reply and returns focus to #message-input.
    const emojiBtn = page.getByTestId("composer-emoji-button");
    const composerPicker = page.getByTestId("composer-emoji-picker");
    await targetReply.focus();
    await page.keyboard.press("Enter");
    await expect(cancelBtn).toBeVisible();
    await expect(input).toBeFocused();
    await emojiBtn.focus();
    await page.keyboard.press("Enter");
    await expect(composerPicker).toBeVisible();
    await composerPicker.getByRole("button").first().focus();
    await page.keyboard.press("Escape");
    await expect(composerPicker).toHaveCount(0);
    await expect(emojiBtn, "Escape from inside emoji picker restores focus to the emoji button").toBeFocused();
    await expect(cancelBtn, "first Escape closed emoji picker, not reply").toBeVisible();
    await page.keyboard.press("Escape");
    await expect(cancelBtn, "second Escape from emoji button cancels the active reply").toHaveCount(0);
    await expect(liveRegion).toHaveText("Reply cancelled");
    await expect(input, "cancelling reply from outside textarea moves focus to textarea").toBeFocused();
    await expect(input).toHaveAccessibleName("Message");

    // Escape precedence 2b: active reply + open composer emoji picker with focus in #message-input ->
    // first Escape closes the emoji picker (keeping focus in textarea and keeping reply active),
    // second Escape cancels the reply.
    await targetReply.focus();
    await page.keyboard.press("Enter");
    await expect(cancelBtn).toBeVisible();
    await expect(input).toBeFocused();
    await emojiBtn.focus();
    await page.keyboard.press("Enter");
    await expect(composerPicker).toBeVisible();
    await input.focus();
    await page.keyboard.press("Escape");
    await expect(composerPicker).toHaveCount(0);
    await expect(input, "focus stays in textarea").toBeFocused();
    await expect(cancelBtn, "textarea Escape closed emoji picker before reply").toBeVisible();
    await page.keyboard.press("Escape");
    await expect(cancelBtn).toHaveCount(0);
    await expect(liveRegion).toHaveText("Reply cancelled");
    await expect(input).toBeFocused();
    await expect(input).toHaveAccessibleName("Message");

    // Completing the reply quotes the chosen message and clears the live region.
    await targetReply.focus();
    await page.keyboard.press("Enter");
    await expect(liveRegion).toHaveText("Replying to Test Sender Insert: specific message to answer");
    const sent = await submitMessage(page, "here is the exact answer");
    await expect(sent).toBeVisible();
    await expect(sent.getByTestId("reply-strip")).toContainText("specific message to answer");
    await expect(liveRegion).toHaveText("");
    await expect(input).toHaveAccessibleName("Message");
    expect(panics).toEqual([]);
  });
});

test.describe("Below 48rem reply accessibility", () => {
  test.use({ viewport: { width: 390, height: 760 } });

  test("narrow viewport keyboard entry identifies the target message and announces sheet reply", async ({ page }) => {
    const panics = panicsOf(page);
    await openRoomWithComposer(page);

    await callRiverTest(page, "insertMessageBeforeLast", "mobile target message");
    const row = committedRow(page, "mobile target message");
    await expect(row).toBeVisible();

    const entry = row.getByTestId("mobile-message-actions-entry");
    await expect(entry).toHaveAccessibleName("Message options for Test Sender Insert: mobile target message");
    await expect(row.getByTestId("message-react-button")).toHaveAccessibleName(
      "React to Test Sender Insert: mobile target message",
    );

    // Open the sheet via the keyboard entry, wait for the sheet animation, and pick Reply.
    await keyboardFocus(page, entry);
    await page.keyboard.press("Enter");
    await expectSheetOpenFor(page, row);
    await press(page.getByTestId("mobile-message-action-reply"));

    await expect(page.getByTestId("reply-status-announcement")).toHaveText(
      "Replying to Test Sender Insert: mobile target message",
    );
    await expect(page.getByTestId("message-input")).toHaveAccessibleName("Reply to Test Sender Insert");
    await expect(page.getByTestId("message-input")).toBeFocused();
    expect(panics).toEqual([]);
  });
});
