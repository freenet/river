import { test, expect, Page } from "@playwright/test";
import { waitForApp, selectRoom, memberRows, panicsOf, committedRow, clickFooter, narrowLayout } from "./example-room";
import { callRiverTest } from "./river-test";

// freenet/river#1120: newcomers (provisional members, admitted with proof of
// work and not invited) have no member record, so the members panel never listed
// them. They now have their own group after the members, each with a "new" badge;
// the owner and owner deputies can ban one from there (the existing "Ban
// newcomer" dialog), a full member sees the group and no ban, a newcomer sees
// themselves, and a room with none shows no group. The conversation marks a
// newcomer's messages with the same badge.
//
// The example build has no network: the "open" fixture room admits at once, and
// joining as a visitor makes the visitor's key a newcomer there. Two hooks then
// change who is reading the same room (its owner, or an invited member).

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

// The members panel is beside the chat on a wide screen and a view of its own on
// a phone.
async function openMembers(page: Page) {
  const rail = page.getByTestId("members-rail");
  const button = page.getByTestId("header-members-button");
  // Wait for whichever way in is there: the rail itself, or the phone's button.
  await expect(rail.or(button).filter({ visible: true }).first()).toBeVisible();
  if (!(await rail.isVisible())) await button.click();
  await expect(rail).toBeVisible();
  // Positive control for every absence check below: the panel really rendered.
  await expect(memberRows(page).first()).toBeVisible();
}

const group = (page: Page) => page.getByTestId("newcomers-group-heading");
const rows = (page: Page) => page.locator('[data-testid^="newcomer-item-"]');

test("a newcomer sees themselves in the Newcomers group, marked new", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "I am new here");
  await openMembers(page);
  await expect(group(page)).toBeVisible();
  await expect(group(page)).toContainText("Newcomers");
  await expect(rows(page)).toHaveCount(1);
  await expect(rows(page).first().getByTestId("newcomer-badge")).toHaveText("new");
  await expect(rows(page).first()).toContainText("you");
  // Nobody can ban themselves: no ban action for the only reader who is the newcomer.
  await expect(page.getByTestId("newcomer-ban-button")).toHaveCount(0);
  expect(panics).toEqual([]);
});

test("the owner sees the group and can ban a newcomer from it", async ({ page }) => {
  await joinOpenRoom(page, "Watch me");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  await expect(group(page)).toBeVisible();
  await expect(rows(page)).toHaveCount(1);
  await expect(rows(page).first()).not.toContainText("you"); // the owner is reading, not that newcomer
  const ban = page.getByTestId("newcomer-ban-button");
  await expect(ban).toBeVisible();
  await ban.click();
  // The same confirmation the message menu uses.
  const dialog = page.getByTestId("newcomer-ban-dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog).toHaveAttribute("role", "dialog");
  await page.getByTestId("newcomer-ban-confirm").click();
  await expect(dialog).toHaveCount(0);
  // The room took the ban and says so; the newcomer is gone from the list, and with
  // none left the group goes too.
  await expect(page.getByTestId("toast-message")).toContainText("Banned newcomer");
  await expect(rows(page)).toHaveCount(0);
  await expect(group(page)).toHaveCount(0);
});

test("cancelling the ban, or pressing Escape, bans nobody", async ({ page }) => {
  await joinOpenRoom(page, "Not banned");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  const dialog = page.getByTestId("newcomer-ban-dialog");
  await page.getByTestId("newcomer-ban-button").click();
  await expect(dialog).toBeVisible();
  await page.getByTestId("newcomer-ban-cancel").click();
  await expect(dialog).toHaveCount(0);
  await page.getByTestId("newcomer-ban-button").click();
  await expect(dialog).toBeVisible();
  // Focus moves to Cancel a moment after the dialog opens (an async set_focus),
  // and Escape is handled inside the dialog: wait for it, or under load the key
  // can reach the page first and the dialog stays open.
  await expect(page.getByTestId("newcomer-ban-cancel")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  // Nothing happened: no toast, and the newcomer is still listed.
  await expect(page.getByTestId("toast-message")).toHaveCount(0);
  await expect(rows(page)).toHaveCount(1);
  await expect(page.getByTestId("newcomer-ban-button")).toBeVisible();
});

test("moving to another room closes the ban question", async ({ page }) => {
  await joinOpenRoom(page, "Room switch");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  await page.getByTestId("newcomer-ban-button").click();
  const dialog = page.getByTestId("newcomer-ban-dialog");
  await expect(dialog).toBeVisible();
  await callRiverTest(page, "switchRoom", "Team Chat Room");
  await expect(dialog).toHaveCount(0);
});

test("the owner can ban a newcomer from the message menu too, and the badge goes with them", async ({ page }) => {
  await joinOpenRoom(page, "Menu ban");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  // The owner's view of the conversation: the newcomer's message carries the badge.
  const row = committedRow(page, "Menu ban");
  await expect(row).toBeVisible();
  await expect(page.getByTestId("message-newcomer-badge").first()).toBeVisible();
  // The footer's Ban on a wide screen, the message sheet's on a phone.
  if (!(await narrowLayout(page))) {
    const banBtn = row.getByTestId("message-ban-newcomer-button");
    await expect(banBtn).toHaveAccessibleName(/^Ban newcomer .+/);
    await expect(banBtn).toHaveAttribute("title", "Ban newcomer");
  }
  await clickFooter(page, row, "message-ban-newcomer-button");
  const dialog = page.getByTestId("newcomer-ban-dialog");
  await expect(dialog).toBeVisible();
  await page.getByTestId("newcomer-ban-confirm").click();
  await expect(page.getByTestId("toast-message")).toContainText("Banned newcomer");
  await expect(page.getByTestId("message-newcomer-badge")).toHaveCount(0);
});

test("a full member sees the group but is offered no ban", async ({ page }) => {
  await joinOpenRoom(page, "Hello members");
  expect(await callRiverTest(page, "actAsInvitedMember")).toBe(true);
  await openMembers(page);
  await expect(group(page)).toBeVisible();
  // Proof the identity switch landed: the visitor's own row no longer says "you",
  // so the reader is someone else (a member, not a newcomer).
  await expect(rows(page)).toHaveCount(1);
  await expect(rows(page).first()).not.toContainText("you");
  await expect(rows(page).first().getByTestId("newcomer-badge")).toBeVisible();
  // So the missing button is a decision, not a page that has not caught up.
  await expect(page.getByTestId("newcomer-ban-button")).toHaveCount(0);
});

test("a room with no newcomers shows no Newcomers group", async ({ page }) => {
  await page.goto("/");
  await waitForApp(page);
  await selectRoom(page, "Team Chat Room");
  await openMembers(page); // members listed: the panel rendered
  await expect(group(page)).toHaveCount(0);
  await expect(rows(page)).toHaveCount(0);
});

test("a newcomer's messages carry the same new badge in the conversation", async ({ page }) => {
  await joinOpenRoom(page, "My first words");
  const badge = page.getByTestId("message-newcomer-badge");
  await expect(badge.first()).toBeVisible();
  await expect(badge.first()).toHaveText("new");
  // A room whose authors are all members has none: its messages are rendered.
  await selectRoom(page, "Team Chat Room");
  await expect(page.getByTestId("message-composer")).toBeVisible();
  await expect(page.locator('[data-testid="message-author-deputy-badge"], .msg-author-name').first()).toBeVisible();
  await expect(page.getByTestId("message-newcomer-badge")).toHaveCount(0);
});
