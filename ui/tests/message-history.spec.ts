import { test, expect, Page } from "@playwright/test";
import { panicsOf, selectRoom, waitForApp } from "./example-room";

// The Message history dialog (`message_history_view.rs`). The example build
// keeps the history in memory and starts each room with 300 older messages
// (`message_history.rs`, `offline`). What is stored in the chat delegate is
// covered by river-core's `history` tests.

const items = (page: Page) => page.getByTestId("message-history-item");
const search = (page: Page) => page.getByTestId("message-history-search");

async function openHistory(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await selectRoom(page, "Team Chat Room");
  await page.getByTestId("message-history-button").click();
  await expect(items(page).first()).toBeVisible();
}

test("opens at the newest message and loads older ones as the reader scrolls up", async ({ page }) => {
  const panics = panicsOf(page);
  await openHistory(page);
  // The newest is first in the page and at the bottom of the list.
  await expect(items(page).first()).toBeInViewport();
  const before = await items(page).count();
  expect(before).toBeLessThan(200);
  const list = page.getByTestId("message-history-list");
  await expect(async () => {
    await list.evaluate((el) => el.scrollTo(0, -el.scrollHeight));
    await expect(items(page).filter({ hasText: /Older message 0$/ })).toBeInViewport({ timeout: 300 });
  }).toPass();
  await expect(page.getByTestId("message-history-more")).toHaveCount(0);
  await expect(page.getByTestId("message-history-day").last()).toBeVisible();
  const reply = items(page).filter({ hasText: /Older message 20$/ });
  await expect(reply.getByTestId("message-history-quote")).toContainText("The **pelican** brought a map");
  await expect(items(page).filter({ hasText: /Older message 290/ })).toContainText("(edited)");
  expect(panics).toEqual([]);
});

test("finds a message that is not loaded yet, and shows it among its neighbours", async ({ page }) => {
  const panics = panicsOf(page);
  await openHistory(page);
  await expect(items(page).filter({ hasText: "pelican" })).toHaveCount(0);
  await search(page).fill("MAP pelican");
  await expect(items(page)).toHaveCount(1);
  await expect(page.getByTestId("message-history-status")).toHaveText("1 match");
  await expect(items(page).locator("strong")).toHaveText("pelican");

  await page.getByTestId("message-history-show").click();
  await expect(search(page)).toHaveValue("");
  const found = items(page).filter({ hasText: "brought a map" }).and(page.locator("[data-marked=true]"));
  await expect(found).toBeInViewport();
  await expect(items(page).filter({ hasText: /Older message 13$/ })).toBeVisible();

  await search(page).fill("nothing says this");
  await expect(page.getByTestId("message-history-status")).toHaveText("No saved message matches.");
  await expect(items(page)).toHaveCount(0);
  expect(panics).toEqual([]);
});

test("a long search shows the newest matches first and more on request", async ({ page }) => {
  await openHistory(page);
  await search(page).fill("older message");
  await expect(items(page).first()).toContainText("Older message 299");
  const more = page.getByTestId("message-history-more");
  const status = page.getByTestId("message-history-status");
  await expect(status).toHaveText(/^The newest \d+ matches$/);
  const first = await items(page).count();
  expect(first).toBeLessThan(299);
  await more.click();
  await expect.poll(() => items(page).count()).toBeGreaterThan(first);
});

test("opens afresh for another room and closes with Escape", async ({ page }) => {
  await openHistory(page);
  await search(page).fill("pelican");
  await expect(items(page)).toHaveCount(1);
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("message-history")).toHaveCount(0);
  await selectRoom(page, "Public Discussion Room");
  await page.getByTestId("message-history-button").click();
  await expect(search(page)).toHaveValue("");
  await expect(page.getByTestId("message-history")).toContainText("Public Discussion Room");
  await expect(page.getByTestId("message-history-note")).toContainText("while it is open");
});
