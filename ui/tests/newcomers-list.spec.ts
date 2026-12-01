import { test, expect, Page } from "@playwright/test";
import { waitForApp, selectRoom, memberRows, panicsOf } from "./example-room";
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
  if (!(await rail.isVisible())) await page.getByTestId("header-members-button").click();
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
  await callRiverTest(page, "actAsFixtureOwner");
  await openMembers(page);
  await expect(group(page)).toBeVisible();
  await expect(rows(page)).toHaveCount(1);
  await expect(rows(page).first()).not.toContainText("you"); // the owner is reading, not that newcomer
  const ban = page.getByTestId("newcomer-ban-button");
  await expect(ban).toBeVisible();
  await ban.click();
  // The same confirmation the message menu uses.
  await expect(page.getByTestId("newcomer-ban-dialog")).toBeVisible();
  await page.getByTestId("newcomer-ban-confirm").click();
  // The newcomer is gone from the list, and with no newcomers left the group goes too.
  await expect(rows(page)).toHaveCount(0);
  await expect(group(page)).toHaveCount(0);
});

test("a full member sees the group but is offered no ban", async ({ page }) => {
  await joinOpenRoom(page, "Hello members");
  await callRiverTest(page, "actAsInvitedMember");
  await openMembers(page);
  await expect(group(page)).toBeVisible();
  // Positive control: the newcomer row is there, so the missing button is a decision.
  await expect(rows(page)).toHaveCount(1);
  await expect(rows(page).first().getByTestId("newcomer-badge")).toBeVisible();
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
