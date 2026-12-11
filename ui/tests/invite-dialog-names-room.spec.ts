import { test, expect, Page } from "@playwright/test";
import { panicsOf, waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";

// The invitation dialog names the room, the inviter and the member count once
// the room has been read, and says so plainly while it has not. Accept never
// waits for any of it. The build has no network, so the tests answer the
// dialog's room lookup through the __riverTest hooks (the same
// `invite_preview::deliver_state` the response handler calls).

const LOADING = "Loading room details…";
const UNAVAILABLE = "Room details are not available right now. You can still accept.";
const FALLBACK_TITLE = "You have been invited to a room.";
const VISIBILITY = "Your name will be visible to all members of this room.";

type Kind = "public" | "private" | "private-nosecret";

async function openDialog(page: Page, kind: Kind): Promise<string> {
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.presentInviteFixture === "function");
  const title = await callRiverTest(page, "presentInviteFixture", kind);
  await expect(page.getByTestId("receive-invitation-modal")).toBeVisible();
  return title;
}

const titleOf = (page: Page) => page.getByTestId("receive-invitation-title");
const detailOf = (page: Page) => page.getByTestId("receive-invitation-detail");
const accept = (page: Page) => page.getByTestId("receive-invitation-accept-button");

// The lookup is asked for after the dialog's effect has run.
async function deliver(page: Page, hook: "deliverInvitePreview" | "failInvitePreview" | "expireInvitePreview") {
  await expect
    .poll(async () => callRiverTest(page, hook), { timeout: 10_000 })
    .toBe(true);
}

async function acceptJoins(page: Page) {
  await accept(page).click();
  await expect(accept(page)).toHaveCount(0);
  await expect(page.getByTestId("receive-invitation-modal")).toContainText(/Preparing to subscribe|Subscribing to room/);
}

test("the dialog names the room, the inviter and the member count", async ({ page }) => {
  const panics = panicsOf(page);
  const expected = await openDialog(page, "public");
  expect(expected).toBe("Alice invited you to Freenet Official (78 members)");

  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(detailOf(page)).toHaveText(LOADING);

  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  await expect(detailOf(page)).toHaveText("");
  await expect(page.getByTestId("receive-invitation-visibility-note")).toHaveText(VISIBILITY);
  await expect(accept(page)).toBeEnabled();
  expect(panics).toEqual([]);
});

test("the details arriving do not move the Accept button", async ({ page }) => {
  const expected = await openDialog(page, "public");
  await expect(detailOf(page)).toHaveText(LOADING);
  const before = await accept(page).boundingBox();
  const modalBefore = await page.getByTestId("receive-invitation-modal").boundingBox();
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  const after = await accept(page).boundingBox();
  const modalAfter = await page.getByTestId("receive-invitation-modal").boundingBox();
  expect(after).toEqual(before);
  expect(modalAfter).toEqual(modalBefore);
});

test("while the room is loading, Accept is usable and joins", async ({ page }) => {
  const panics = panicsOf(page);
  await openDialog(page, "public");
  await expect(detailOf(page)).toHaveText(LOADING);
  await expect(accept(page)).toBeEnabled();
  await acceptJoins(page);
  expect(panics).toEqual([]);
});

test("a lookup that fails shows the fallback and Accept still joins", async ({ page }) => {
  await openDialog(page, "public");
  await deliver(page, "failInvitePreview");
  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(detailOf(page)).toHaveText(UNAVAILABLE);
  await expect(accept(page)).toBeEnabled();
  await acceptJoins(page);
});

test("a lookup that times out shows the fallback, and a late answer still names the room", async ({ page }) => {
  const expected = await openDialog(page, "public");
  await deliver(page, "expireInvitePreview");
  await expect(detailOf(page)).toHaveText(UNAVAILABLE);
  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(accept(page)).toBeEnabled();
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
});

test("a private room is named with the secret the invitation carries", async ({ page }) => {
  const expected = await openDialog(page, "private");
  expect(expected).toBe("Alice invited you to Quiet Corner (78 members)");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
});

test("a private room without the secret shows only the fallback", async ({ page }) => {
  await openDialog(page, "private-nosecret");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(detailOf(page)).toHaveText(UNAVAILABLE);
  const modal = page.getByTestId("receive-invitation-modal");
  await expect(modal).not.toContainText("Quiet Corner");
  await expect(modal).not.toContainText("Alice");
  await expect(modal).not.toContainText("Encrypted");
  await expect(accept(page)).toBeEnabled();
  await acceptJoins(page);
});

test("once the user accepts, the dialog's lookup no longer takes the room's answer", async ({ page }) => {
  await openDialog(page, "public");
  await expect(detailOf(page)).toHaveText(LOADING);
  await acceptJoins(page);
  // The join's own response must reach the join, not the preview.
  expect(await callRiverTest(page, "deliverInvitePreview")).toBe(false);
  expect(await callRiverTest(page, "failInvitePreview")).toBe(false);
});
