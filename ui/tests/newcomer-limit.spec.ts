import { test, expect, Page } from "@playwright/test";
import { waitForApp, selectListedRoom, panicsOf } from "./example-room";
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
  await expect(page.getByTestId("newcomer-dropped-message")).toHaveCount(0); // two fit
  await send(page, "My third message"); // the room keeps the newest two
  expect(await callRiverTest(page, "roomMessageCount", "My first message")).toBe(0);
  const dropped = page.getByTestId("newcomer-dropped-message");
  await expect(dropped).toHaveCount(1);
  await expect(dropped).toContainText("My first message");
  await expect(dropped).toContainText("Dropped for now");
  await expect(dropped).toContainText("until a member sponsors them");
  await expect(dropped).not.toContainText(/deleted|gone|lost|removed/i);
  // The next one drops the next oldest.
  await send(page, "My fourth message");
  await expect(dropped).toHaveCount(2);
  await expect(dropped.nth(1)).toContainText("My second message");
  expect(panics).toEqual([]);
});

test("members the room invited, and owners, see no newcomer note", async ({ page }) => {
  await page.goto("/");
  await waitForApp(page);
  await selectListedRoom(page, "Team Chat Room"); // you are a member
  await expect(page.getByTestId("message-input")).toBeVisible();
  await expect(page.getByTestId("newcomer-limit-note")).toHaveCount(0);
  await selectListedRoom(page, "Your Private Room"); // you are the owner
  await expect(page.getByTestId("message-input")).toBeVisible();
  await expect(page.getByTestId("newcomer-limit-note")).toHaveCount(0);
});
