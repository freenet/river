import { test, expect, Page } from "@playwright/test";
import { closeViewer, selectListedRoom, waitForApp, panicsOf } from "./example-room";
import { callRiverTest } from "./river-test";
import { nonSelfMemberRows } from "./invite-picker";

// First-run wording and hints (freenet/river#1225): the empty rail does not
// say "No rooms yet" beside an open link room, Room Details says why its fields
// are greyed out for a non-owner, the member count says it excludes the owner,
// and the member-info Share invite button explains when it is disabled.

test.describe("First-run copy", { tag: "@chromium-only" }, () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  async function start(page: Page) {
    await page.goto("/");
    await waitForApp(page);
    await page.waitForFunction(() => typeof (window as any).__riverTest?.viewRoom === "function");
  }

  async function openEdit(page: Page) {
    await page.getByTestId("room-title-button").click();
    await expect(page.getByTestId("edit-room-modal")).toBeVisible({ timeout: 5_000 });
  }

  test("a viewed room replaces 'No rooms yet' but keeps the older-versions button", async ({ page }) => {
    const panics = panicsOf(page);
    await start(page);
    // The example build always seeds rooms; setRoomsLoadState clears them.
    await callRiverTest(page, "setRoomsLoadState", "loaded");
    await expect(page.getByTestId("room-list-empty")).toHaveCount(1);

    await callRiverTest(page, "viewRoom", "public");
    await expect(page.getByTestId("viewed-room-name")).toBeVisible({ timeout: 10_000 });
    await expect(page.getByTestId("room-list-empty")).toHaveCount(0);
    await expect(page.getByTestId("room-list-empty-older-rooms")).toBeVisible();

    await closeViewer(page);
    await expect(page.getByTestId("viewed-room")).toHaveCount(0);
    await expect(page.getByTestId("room-list-empty")).toHaveCount(1);
    await expect(page.getByTestId("room-list-empty-older-rooms")).toBeVisible();
    expect(panics).toEqual([]);
  });

  test("Room Details: only a non-owner sees the owner-only notice, and the member count excludes the owner", async ({ page }) => {
    await start(page);
    await selectListedRoom(page, "Team Chat Room");
    await openEdit(page);
    // Positive control: the modal rendered its contents.
    await expect(page.getByTestId("room-public-key-input")).toBeVisible();
    await expect(page.getByTestId("edit-room-not-owner-notice")).toHaveText(
      "Only the room owner can change the room name, description and limits."
    );
    await expect(page.getByTestId("edit-room-modal")).toContainText(/Members \(\d+\/\d+, plus the owner\)/);
    await page.keyboard.press("Escape");
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);

    // A room the user owns.
    await page.getByTestId("create-room-button").click();
    await page.getByTestId("create-room-name-input").fill("Mine Alone");
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await page.getByTestId("create-room-submit-button").click();
    await expect(page.getByRole("heading", { name: "Mine Alone" })).toBeVisible({ timeout: 10_000 });
    await openEdit(page);
    await expect(page.getByTestId("room-public-key-input")).toBeVisible();
    await expect(page.getByTestId("edit-room-not-owner-notice")).toHaveCount(0);
    await expect(page.getByTestId("edit-room-modal")).toContainText(/Members \(\d+\/\d+, plus the owner\)/);
  });

  // The hint's shown case (no other room, ROOMS readable) has no fixture: the
  // example build always seeds several rooms, and setRoomsLoadState clears the
  // list but leaves no member to open. The absent case is covered here.
  test("member info: Share invite enabled and no hint while another room exists", async ({ page }) => {
    await start(page);
    await selectListedRoom(page, "Team Chat Room");
    const row = nonSelfMemberRows(page).first();
    await expect(row).toBeVisible({ timeout: 5_000 });
    await row.click();
    const share = page.getByTestId("member-info-share-invite-button");
    await expect(share).toBeVisible({ timeout: 5_000 });
    await expect(share).toBeEnabled();
    await expect(page.getByTestId("member-info-share-invite-hint")).toHaveCount(0);
  });
});
