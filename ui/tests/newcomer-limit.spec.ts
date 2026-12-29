import { test, expect, Page } from "@playwright/test";
import { waitForApp, selectRoom, panicsOf, committedRow, clickFooter, openInlinePicker, openOwnMessageEdit, reactTo, holdChip, narrowLayout, coarsePointer } from "./example-room";
import { callRiverTest } from "./river-test";

// freenet/river#1119: a newcomer (joined an open room with proof of work, no
// invitation) keeps their 2 newest messages. The composer says so, and a
// message of theirs the room drops for that is marked instead of vanishing.
// The example build has no network: the "open" fixture room admits at once, and
// joining makes the visitor a provisional member of it in ROOMS.

async function joinOpenRoom(page: Page, firstMessage: string) {
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.viewableRoomKey === "function");
  const key = await callRiverTest(page, "viewableRoomKey", "open");
  await page.goto(`/?room=${key}`);
  await waitForApp(page);
  await page.getByTestId("viewed-room-composer").fill(firstMessage);
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  await expect(page.getByTestId("viewed-room")).toHaveCount(0, { timeout: 30_000 });
  await expect(page.getByTestId("send-message-button")).toBeVisible();
}

async function send(page: Page, text: string) {
  await page.getByTestId("message-input").fill(text);
  await page.getByTestId("send-message-button").click();
  await expect.poll(() => callRiverTest(page, "roomMessageCount", text)).toBe(1);
}

test("a newcomer is told the limit under the composer", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Hello from a newcomer");
  const note = page.getByTestId("newcomer-limit-note");
  await expect(note).toBeVisible();
  await expect(note).toHaveText("Newcomers keep their 2 latest messages until a member sponsors them.");
  // Nothing has been dropped yet.
  await expect(page.getByTestId("newcomer-dropped-message")).toHaveCount(0);
  expect(panics).toEqual([]);
});

// On a wide window the composer is a centred column, and the notice belongs over it,
// not against the left edge of the panel.
test("the newcomer notice lines up with the message box", async ({ page }) => {
  await joinOpenRoom(page, "Hello from a newcomer");
  const width = page.viewportSize()!.width;
  // A phone keeps its own size; a desktop is also checked wide enough to centre the column.
  for (const w of width >= 768 ? [width, 1920] : [width]) {
    await page.setViewportSize({ width: w, height: 900 });
    await expect(async () => {
      const box = (await page.getByTestId("message-composer-box").boundingBox())!;
      const notice = (await page.getByTestId("newcomer-limit-section").boundingBox())!;
      expect(Math.abs(notice.x - box.x), `left edges at ${w}px`).toBeLessThanOrEqual(1);
      expect(Math.abs(notice.width - box.width), `widths at ${w}px`).toBeLessThanOrEqual(1);
    }).toPass({ timeout: 5_000 });
  }
  // The column must not enlarge the small print.
  await expect(page.getByTestId("newcomer-limit-note")).toHaveCSS("font-size", "12px");
});

test("a message the cap drops is marked, not left to vanish, and never called deleted", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "My first message");
  await send(page, "My second message");
  // The note is rendered (the same section holds any dropped line), and two fit.
  await expect(page.getByTestId("newcomer-limit-note")).toBeVisible();
  await expect(page.getByTestId("newcomer-dropped-message")).toHaveCount(0);
  await send(page, "My third message"); // the room keeps the newest two
  await expect.poll(() => callRiverTest(page, "roomMessageCount", "My first message")).toBe(0);
  const dropped = page.getByTestId("newcomer-dropped-message");
  await expect(dropped).toHaveCount(1);
  await expect(dropped).toContainText("My first message");
  await expect(dropped).toContainText("No longer kept in the room");
  await expect(dropped).toContainText("until a member sponsors them");
  // No promise either way about the message.
  await expect(dropped).not.toContainText(/deleted|gone|lost|removed|back|again|will/i);
  // The next one drops the next oldest.
  await send(page, "My fourth message");
  await expect(dropped).toHaveCount(2);
  await expect(dropped.nth(1)).toContainText("My second message");
  expect(panics).toEqual([]);
});

test("members the room invited, and owners, see no newcomer note", async ({ page }) => {
  await page.goto("/");
  await waitForApp(page);
  await selectRoom(page, "Team Chat Room"); // you are a member
  await expect(page.getByTestId("message-input")).toBeVisible();
  await expect(page.getByTestId("newcomer-limit-note")).toHaveCount(0);
  await selectRoom(page, "Your Private Room"); // you are the owner
  await expect(page.getByTestId("message-input")).toBeVisible();
  await expect(page.getByTestId("newcomer-limit-note")).toHaveCount(0);
});

test("a member the room invited, in a room with open admission, sends three messages and is told nothing", async ({ page }) => {
  // The open fixture room has an admission policy, so a newcomer there is limited;
  // after a member sponsors the visitor, the visitor is not.
  await joinOpenRoom(page, "Sponsored one");
  await expect(page.getByTestId("newcomer-limit-note")).toBeVisible(); // a newcomer, for now
  await callRiverTest(page, "sponsorSelf");
  await expect(page.getByTestId("newcomer-limit-section")).toHaveCount(0);
  for (const text of ["Sponsored two", "Sponsored three", "Sponsored four"]) {
    await send(page, text);
  }
  // All four are in the room: the cap does not act on a member, and nothing explains one.
  for (const text of ["Sponsored one", "Sponsored two", "Sponsored three", "Sponsored four"]) {
    expect(await callRiverTest(page, "roomMessageCount", text)).toBe(1);
  }
  await expect(page.getByTestId("newcomer-limit-section")).toHaveCount(0);
  expect(await callRiverTest(page, "newcomerMarkerCount")).toBe(0);
});

test("a newcomer who is sponsored no longer sees the note or any marker", async ({ page }) => {
  await joinOpenRoom(page, "First of mine");
  await send(page, "Second of mine");
  await send(page, "Third of mine");
  await expect(page.getByTestId("newcomer-dropped-message")).toHaveCount(1);
  expect(await callRiverTest(page, "newcomerMarkerCount")).toBe(1);
  await callRiverTest(page, "sponsorSelf");
  await expect(page.getByTestId("newcomer-limit-section")).toHaveCount(0);
  // The composer is still there: the note is gone because the newcomer is, not the page.
  await expect(page.getByTestId("message-input")).toBeVisible();
  // And the markers are forgotten, not just hidden.
  await expect.poll(() => callRiverTest(page, "newcomerMarkerCount")).toBe(0);
});

const EXPLAINER =
  'A member can sponsor you in the members panel or by clicking the "new" tag next to your name. ' +
  "Once sponsored, you can post freely, invite people and back up your identity.";
const WARNING = "Sending this will remove your oldest message.";

test("a newcomer is told who can sponsor them, how, and what changes", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Hello from a newcomer");
  await expect(page.getByTestId("newcomer-sponsor-explainer")).toHaveText(EXPLAINER);
  // The tag on their own message is a plain label for them (they cannot sponsor).
  const tag = page.getByTestId("message-newcomer-badge").first();
  await expect(tag).toHaveAttribute(
    "title",
    "New member: joined without an invitation, so they're limited until a member sponsors them.",
  );
  // Sponsored: the explanation goes with the note.
  await callRiverTest(page, "sponsorSelf");
  await expect(page.getByTestId("newcomer-sponsor-explainer")).toHaveCount(0);
  expect(panics).toEqual([]);
});

test("the warning shows before the send that would drop a message, and not before", async ({ page }) => {
  const panics = panicsOf(page);
  const warning = page.getByTestId("newcomer-send-warning");
  await joinOpenRoom(page, "First of mine"); // one held: the next send drops nothing
  await expect(page.getByTestId("newcomer-limit-note")).toBeVisible(); // the notice is rendered
  await expect(warning).toHaveCount(0);
  await send(page, "Second of mine"); // two held: the next send drops the oldest
  await expect(warning).toHaveText(WARNING);
  // It is a line, not a gate: the third send goes through, dropping the first.
  await send(page, "Third of mine");
  await expect.poll(() => callRiverTest(page, "roomMessageCount", "First of mine")).toBe(0);
  await expect(warning).toHaveText(WARNING); // two held again: the fourth would drop the second
  // Sponsored: no limit, so no warning.
  await callRiverTest(page, "sponsorSelf");
  await expect(warning).toHaveCount(0);
  expect(panics).toEqual([]);
});

// An invitation from a newcomer is signed by a key the room does not list as a
// member, so the room would never accept the person who uses it. The control is
// dimmed with the reason beside it until a sponsor. The members panel is beside
// the chat on a wide screen and a view of its own on a phone.
async function openMembers(page: Page) {
  const rail = page.getByTestId("members-rail");
  const button = page.getByTestId("header-members-button");
  await expect(rail.or(button).filter({ visible: true }).first()).toBeVisible();
  if (!(await rail.isVisible())) await button.click();
  await expect(rail).toBeVisible();
  await expect(page.getByTestId("invite-member-button")).toBeVisible();
}

test("a newcomer's Invite someone is disabled with the reason, and works once sponsored", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Hello from a newcomer");
  await openMembers(page);
  const invite = page.getByTestId("invite-member-button");
  await expect(invite).toBeDisabled();
  await expect(invite).toHaveText(/Invite someone/);
  await expect(page.getByTestId("invite-member-newcomer-hint")).toHaveText(
    "Invite someone once a member sponsors you.",
  );
  await expect(invite).toHaveAttribute("title", "Invite someone once a member sponsors you.");
  await expect(invite).toHaveAttribute("aria-describedby", "invite-newcomer-hint");
  // The backup control says when it will work, too.
  await expect(page.getByTestId("backup-identity-hint")).toHaveText(
    "You can back up your identity once a member sponsors you.",
  );
  // Nothing opens: a forced click is not an invitation.
  await invite.click({ force: true });
  await expect(page.getByTestId("invite-member-newcomer")).toHaveCount(0);
  await expect(page.getByTestId("invite-link-input")).toHaveCount(0);

  await callRiverTest(page, "sponsorSelf");
  await expect(page.getByTestId("invite-member-newcomer-hint")).toHaveCount(0);
  await expect(invite).toBeEnabled();
  await expect(invite).not.toHaveAttribute("title", /.+/);
  await invite.click();
  await expect(page.getByTestId("invite-link-input")).toHaveValue(/\?invitation=/);
  expect(panics).toEqual([]);
});

test("a member the room invited has Invite someone enabled and no newcomer hint", async ({ page }) => {
  await page.goto("/");
  await waitForApp(page);
  await selectRoom(page, "Team Chat Room");
  await openMembers(page);
  await expect(page.getByTestId("invite-member-button")).toBeEnabled();
  await expect(page.getByTestId("invite-member-newcomer-hint")).toHaveCount(0);
});

test("sending in a browser without the Notifications API raises no page error", async ({ page }) => {
  // iOS Safari in a tab has no `Notification`: touching it raises a
  // ReferenceError that aborts the WASM module, so every use is behind a check.
  // Removing it here makes any engine behave like that one. panicsOf counts every
  // page error.
  await page.addInitScript(() => {
    delete (window as any).Notification;
  });
  const panics = panicsOf(page);
  await joinOpenRoom(page, "No notifications here");
  await send(page, "Second without the API");
  await send(page, "Third without the API");
  await expect(page.getByTestId("newcomer-limit-note")).toBeVisible();
  expect(await page.evaluate(() => typeof (window as any).Notification)).toBe("undefined");
  expect(panics).toEqual([]);
});

test("a newcomer is warned before reacting or deleting a newer message when it would evict their oldest", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "First of mine");
  await send(page, "Second of mine");

  const firstRow = committedRow(page, "First of mine");
  const secondRow = committedRow(page, "Second of mine");

  await openInlinePicker(page, firstRow);
  if (await narrowLayout(page)) {
    await expect(page.getByTestId("mobile-reaction-eviction-warning")).toHaveText(
      "Reacting will remove your oldest message.",
    );
    await page.keyboard.press("Escape");
    await expect(page.getByTestId("mobile-message-sheet")).toBeHidden();
  } else {
    const picker = page.getByTestId("emoji-picker");
    await expect(picker).toBeVisible();
    await expect(page.getByTestId("reaction-picker-eviction-warning")).toHaveText(
      "Reacting will remove your oldest message.",
    );
    await expect(picker.locator("button").first()).toHaveAttribute(
      "title",
      /Reacting will remove your oldest message\./,
    );
    await page.keyboard.press("Escape");
  }

  // Deleting the older message leaves the newer one visible: no extra eviction warning.
  await clickFooter(page, firstRow, "message-delete-button");
  const modal = page.locator("#delete-message-modal");
  await expect(modal).toBeVisible();
  await expect(page.getByTestId("delete-eviction-warning")).toHaveCount(0);
  await modal.getByRole("button", { name: "Cancel" }).click();
  await expect(modal).toHaveCount(0);

  // Deleting the newer message adds a delete record that evicts the older one too.
  await clickFooter(page, secondRow, "message-delete-button");
  await expect(modal).toBeVisible();
  await expect(page.getByTestId("delete-eviction-warning")).toHaveText(
    "Deleting this will also remove your oldest message.",
  );
  await modal.getByRole("button", { name: "Cancel" }).click();

  // Editing the oldest message evicts itself; editing the newer message evicts the oldest.
  await openOwnMessageEdit(page, firstRow);
  await expect(page.getByTestId("edit-eviction-warning")).toHaveText(
    "Editing this will remove this message.",
  );
  await page.getByTestId("edit-cancel-button").click();
  await openOwnMessageEdit(page, secondRow);
  await expect(page.getByTestId("edit-eviction-warning")).toHaveText(
    "Editing this will remove your oldest message.",
  );
  await page.getByTestId("edit-cancel-button").click();

  // Reacting on the newer message evicts the older one, leaving [secondRow, reaction];
  // opening the chip's owners dialog (used on touch) shows the unreact eviction warning.
  await reactTo(page, secondRow);
  await expect.poll(() => callRiverTest(page, "roomMessageCount", "First of mine")).toBe(0);
  const chip = secondRow.getByTestId("reaction-chip").first();
  await expect(chip).toBeVisible();
  await expect(chip).toHaveAttribute(
    "title",
    /Removing your reaction will remove your oldest message\./,
  );
  const chipBarWarning = secondRow.getByTestId("reaction-chips-eviction-warning");
  if (await coarsePointer(page)) {
    await expect(chipBarWarning).toBeVisible();
    await expect(chipBarWarning).toHaveText(
      "Removing your reaction will remove your oldest message.",
    );
  } else {
    await expect(chipBarWarning).toBeHidden();
  }
  const lift = await holdChip(page, chip);
  const owners = page.getByTestId("reaction-owners");
  await expect(owners).toBeVisible();
  await expect(owners.getByTestId("reaction-owners-eviction-warning")).toHaveText(
    "Removing your reaction will remove your oldest message.",
  );
  await page.keyboard.press("Escape");
  await lift();
  await callRiverTest(page, "sponsorSelf");
  await expect(chipBarWarning).toHaveCount(0);
  expect(panics).toEqual([]);
});
