import { test, expect, Page } from "@playwright/test";
import { panicsOf, selectRoom, waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";
import { captureClipboardWrites, clipboardWrites } from "./clipboard";

// The room's short ID (the #973 handle, base58 of the first 16 bytes of
// BLAKE3("freenet-shortkey/v1" || owner key)) is shown beside the room's name
// in the invitation dialog and in Room Details, so two rooms that share a name
// can be told apart. The golden values were worked out outside the app with
// b3sum and a base58 encoder, not copied from its output.

// The invitation fixture's room owner (ed25519 seed 0x5c repeated).
const INVITE_FIXTURE_ROOM_ID = "UDHHM9oAfskcy9br96yPDi";
// The example "Team Chat Room": owner key, then its room ID.
const TEAM_CHAT_OWNER_KEY = "Bincuik5v411CXzJaptVZu2xsMwQrcfc4D5epovrRa3R";
const TEAM_CHAT_ROOM_ID = "RCwxmU7tNgRxFhYaoP85s6";

const ID_SHAPE = /^[1-9A-HJ-NP-Za-km-z]{21,22}$/;

test("the invitation dialog shows the room's ID next to its name", async ({ page }) => {
  const panics = panicsOf(page);
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.presentInviteFixture === "function");
  await callRiverTest(page, "presentInviteFixture", "public");
  await expect(page.getByTestId("receive-invitation-modal")).toBeVisible();

  const label = page.getByTestId("receive-invitation-room-id");
  const id = page.getByTestId("receive-invitation-room-id-text");
  // Known from the invitation itself, so it shows before the lookup answers.
  await expect(id).toHaveText(INVITE_FIXTURE_ROOM_ID);
  await expect(label).toContainText("Room ID:");

  await expect
    .poll(async () => callRiverTest(page, "deliverInvitePreview"), { timeout: 10_000 })
    .toBe(true);
  await expect(page.getByTestId("receive-invitation-title")).toContainText("Freenet Official");
  await expect(id).toHaveText(INVITE_FIXTURE_ROOM_ID);

  // It wraps inside the dialog instead of overflowing it.
  const modal = await page.getByTestId("receive-invitation-modal").boundingBox();
  const box = await id.boundingBox();
  expect(box!.x + box!.width).toBeLessThanOrEqual(modal!.x + modal!.width + 1);
  expect(panics).toEqual([]);
});

test("Room Details shows the room's ID and copies it", async ({ page }) => {
  const panics = panicsOf(page);
  await page.goto("/");
  await waitForApp(page);
  await captureClipboardWrites(page);
  await selectRoom(page, "Team Chat Room");
  await page.getByTestId("room-title-button").click();
  await expect(page.getByTestId("edit-room-modal")).toBeVisible({ timeout: 5_000 });

  await expect(page.getByTestId("room-public-key-input")).toHaveValue(TEAM_CHAT_OWNER_KEY);
  const id = page.getByTestId("room-id-text");
  await expect(page.getByTestId("room-id")).toContainText("Room ID");
  await expect(id).toHaveText(ID_SHAPE);
  await expect(id).toHaveText(TEAM_CHAT_ROOM_ID);

  await page.getByTestId("room-id-copy-button").click();
  expect(await clipboardWrites(page)).toContain(TEAM_CHAT_ROOM_ID);
  expect(panics).toEqual([]);
});
