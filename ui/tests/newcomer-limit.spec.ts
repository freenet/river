import { test, expect, Page } from "@playwright/test";
import { waitForApp, selectRoom, panicsOf } from "./example-room";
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

// An invitation from a newcomer is signed by a key the room does not list as a
// member, so the room would never accept the person who uses it: the dialog
// says why instead of handing out one that cannot work, until a sponsor.
// Desktop width, where the members rail (and its Invite button) is on screen.
test.describe("a newcomer and invitations", { tag: "@chromium-only" }, () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("a newcomer is told they cannot invite yet, and can once sponsored", async ({ page }) => {
    const panics = panicsOf(page);
    await joinOpenRoom(page, "Hello from a newcomer");
    await page.getByTestId("invite-member-button").click();
    await expect(page.getByTestId("invite-member-newcomer")).toHaveText(
      "Newcomers can't invite people yet. Once a member sponsors you, you can.",
    );
    await expect(page.getByTestId("invite-link-input")).toHaveCount(0);
    await page.getByTestId("invite-member-close-button").click();

    await callRiverTest(page, "sponsorSelf");
    await expect(page.getByTestId("newcomer-limit-section")).toHaveCount(0);
    await page.getByTestId("invite-member-button").click();
    await expect(page.getByTestId("invite-member-newcomer")).toHaveCount(0);
    await expect(page.getByTestId("invite-link-input")).toHaveValue(/\?invitation=/);
    expect(panics).toEqual([]);
  });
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
