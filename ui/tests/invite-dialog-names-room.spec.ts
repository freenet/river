import { test, expect, Page } from "@playwright/test";
import { panicsOf, waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";

// The invitation dialog names the room, the inviter and the member count once
// the room has been read, and says so plainly while it has not. Accept never
// waits for any of it. The build has no network, so the tests answer the
// dialog's room lookup through the __riverTest hooks (the same
// `invite_preview::deliver_state` the response handler calls).

const LOADING = "Fetching room details from the network…";
const SLOW = "Still fetching. A new node can take a minute or two.";
const FAILED = "Couldn't fetch room details. You can still accept. Try again";
const UNAVAILABLE = "Room details unavailable. You can still accept.";
const FALLBACK_TITLE = "You have been invited to a room.";
const VISIBILITY = "Your name will be visible to all members of this room.";

type Kind = "public" | "private" | "private-nosecret" | "forged-inviter" | "long-inviter";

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
const spinner = (page: Page) => page.getByTestId("receive-invitation-spinner");
const retry = (page: Page) => page.getByTestId("receive-invitation-retry-button");

// The lookup is asked for after the dialog's effect has run.
async function deliver(
  page: Page,
  hook: "deliverInvitePreview" | "failInvitePreview" | "slowInvitePreview" | "expireInvitePreview"
) {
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
  expect(expected).toBe("Alice invited you to Freenet Official (78\u00a0members)");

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
  expectSameBox(after, before);
  expectSameBox(modalAfter, modalBefore);
});

test("while the room is loading, Accept is usable and joins", async ({ page }) => {
  const panics = panicsOf(page);
  await openDialog(page, "public");
  await expect(detailOf(page)).toHaveText(LOADING);
  await expect(accept(page)).toBeEnabled();
  await acceptJoins(page);
  expect(panics).toEqual([]);
});

test("a lookup that fails says so, offers a retry, and Accept still joins", async ({ page }) => {
  await openDialog(page, "public");
  await deliver(page, "failInvitePreview");
  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(detailOf(page)).toHaveText(FAILED);
  await expect(spinner(page)).toHaveCount(0);
  await expect(retry(page)).toBeVisible();
  await expect(accept(page)).toBeEnabled();
  await acceptJoins(page);
});

test("a lookup that times out says the fetch failed, and a late answer still names the room", async ({ page }) => {
  const expected = await openDialog(page, "public");
  await deliver(page, "expireInvitePreview");
  await expect(detailOf(page)).toHaveText(FAILED);
  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(accept(page)).toBeEnabled();
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
});

test("a private room is named with the secret the invitation carries", async ({ page }) => {
  const expected = await openDialog(page, "private");
  expect(expected).toBe("Alice invited you to Quiet Corner (78\u00a0members)");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
});

test("a private room without the secret shows only the fallback", async ({ page }) => {
  await openDialog(page, "private-nosecret");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(detailOf(page)).toHaveText(UNAVAILABLE);
  // Fetched but unreadable: retrying would read the same room, so no retry.
  await expect(retry(page)).toHaveCount(0);
  await expect(spinner(page)).toHaveCount(0);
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

// Every state keeps the block as tall as its tallest, so Accept stays put.
for (const width of [null, 320]) {
  test(`Loading, slow, failed and the named title leave Accept where it was${width ? ` at ${width}px` : ""}`, async ({ page }) => {
    if (width) await page.setViewportSize({ width, height: 700 });
    const expected = await openDialog(page, "public");
    await expect(detailOf(page)).toHaveText(LOADING);
    const loading = await accept(page).boundingBox();
    const modalLoading = await page.getByTestId("receive-invitation-modal").boundingBox();
    await deliver(page, "slowInvitePreview");
    await expect(detailOf(page)).toHaveText(SLOW);
    expectSameBox(await accept(page).boundingBox(), loading);
    expectSameBox(await page.getByTestId("receive-invitation-modal").boundingBox(), modalLoading);
    await deliver(page, "expireInvitePreview");
    await expect(detailOf(page)).toHaveText(FAILED);
    expectSameBox(await accept(page).boundingBox(), loading);
    expectSameBox(await page.getByTestId("receive-invitation-modal").boundingBox(), modalLoading);
    await deliver(page, "deliverInvitePreview");
    await expect(titleOf(page)).toHaveText(expected);
    expectSameBox(await accept(page).boundingBox(), loading);
  });
}

// A fresh node can take a minute or more to reach the room (#1265): the
// dialog says it is fetching, with a spinner, and never calls a slow lookup a
// failure.
test("while the lookup runs the dialog shows a spinner, and says so when it is slow", async ({ page }) => {
  const panics = panicsOf(page);
  const expected = await openDialog(page, "public");
  await expect(detailOf(page)).toHaveText(LOADING);
  await expect(spinner(page)).toBeVisible();
  await expect(retry(page)).toHaveCount(0);
  await deliver(page, "slowInvitePreview");
  await expect(detailOf(page)).toHaveText(SLOW);
  await expect(spinner(page)).toBeVisible();
  await expect(retry(page)).toHaveCount(0);
  await expect(accept(page)).toBeEnabled();
  if (process.env.RIVER_SHOT_DIR) {
    await page.screenshot({ path: `${process.env.RIVER_SHOT_DIR}/${test.info().project.name}-slow.png` });
  }
  // A slow lookup still takes its answer.
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  await expect(spinner(page)).toHaveCount(0);
  expect(panics).toEqual([]);
});

test("Try again starts the lookup over and its answer names the room", async ({ page }) => {
  const panics = panicsOf(page);
  const expected = await openDialog(page, "public");
  await deliver(page, "expireInvitePreview");
  await expect(detailOf(page)).toHaveText(FAILED);
  if (process.env.RIVER_SHOT_DIR) {
    await page.screenshot({ path: `${process.env.RIVER_SHOT_DIR}/${test.info().project.name}-failed.png` });
  }
  await retry(page).click();
  await expect(detailOf(page)).toHaveText(LOADING);
  await expect(spinner(page)).toBeVisible();
  await expect(retry(page)).toHaveCount(0);
  // Focus stays in the dialog, on the line that now says it is fetching.
  await expect(page.getByTestId("receive-invitation-status")).toBeFocused();
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  await expect(accept(page)).toBeEnabled();
  expect(panics).toEqual([]);
});

test("the visibility warning stands out and sits close under the named title", async ({ page }) => {
  const expected = await openDialog(page, "public");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  const note = page.getByTestId("receive-invitation-visibility-note");
  expect(Number(await note.evaluate((el) => getComputedStyle(el).fontWeight))).toBeGreaterThanOrEqual(500);
  const t = await titleOf(page).boundingBox();
  const n = await note.boundingBox();
  // One reserved line at most (the room name is one line here).
  expect(n!.y - (t!.y + t!.height)).toBeLessThan(32);
});

test("an invitation whose inviter cannot be verified names the room but not the inviter", async ({ page }) => {
  const expected = await openDialog(page, "forged-inviter");
  expect(expected).toBe("You have been invited to Freenet Official (78\u00a0members)");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  await expect(page.getByTestId("receive-invitation-modal")).not.toContainText("Alice");
  await expect(accept(page)).toBeEnabled();
});

test("a very long inviter name cannot push the room name out of the title", async ({ page }) => {
  const expected = await openDialog(page, "long-inviter");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  await expect(titleOf(page)).toContainText("invited you to Freenet Official (78");
  expect((await titleOf(page).boundingBox())!.height).toBeLessThan(50);
});

test("a new invitation to the same room replaces the lookup, with its own inviter", async ({ page }) => {
  const first = await openDialog(page, "public");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(first);
  const second = await callRiverTest(page, "presentInviteFixture", "forged-inviter");
  await expect(titleOf(page)).toHaveText(FALLBACK_TITLE);
  await expect(detailOf(page)).toHaveText(LOADING);
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(second);
  await expect(page.getByTestId("receive-invitation-modal")).not.toContainText("Alice");
});

// Both fixtures invite to the same room, with different invitee keys, so each
// has its own default name.
const nickname = (page: Page) => page.getByTestId("receive-invitation-nickname-input");

async function defaultNameOf(page: Page, kind: Kind): Promise<string> {
  await openDialog(page, kind);
  await expect(nickname(page)).not.toHaveValue("");
  return nickname(page).inputValue();
}

for (const typed of ["Typed for the first", null]) {
  for (const close of [true, false]) {
    test(`a second invitation ${close ? "after declining" : "replacing"} the first offers its own name, not the ${typed ? "typed" : "default"} one`, async ({ page }) => {
      const panics = panicsOf(page);
      const second = await defaultNameOf(page, "forged-inviter");
      // A new page load, so the first invitation really is the first.
      const first = await defaultNameOf(page, "public");
      expect(first).not.toBe(second);
      if (typed) await nickname(page).fill(typed);
      if (close) {
        await page.getByTestId("receive-invitation-decline-button").click();
        await expect(page.getByTestId("receive-invitation-modal")).toHaveCount(0);
      }
      await callRiverTest(page, "presentInviteFixture", "forged-inviter");
      await expect(nickname(page)).toHaveValue(second);
      expect(panics).toEqual([]);
    });
  }
}

test("a name the room refuses is still there to edit", async ({ page }) => {
  await openDialog(page, "public");
  await nickname(page).fill("Refused name");
  await acceptJoins(page);
  expect(await callRiverTest(page, "refuseInviteNickname", "Too long.")).toBe(true);
  await expect(page.getByTestId("receive-invitation-nickname-refused")).toHaveText("Too long.");
  await expect(nickname(page)).toHaveValue("Refused name");
  await expect(accept(page)).toBeDisabled();
  await nickname(page).fill("Short");
  await expect(accept(page)).toBeEnabled();
});

/** Equal to within 2px: a centred modal can differ by a sub-pixel fraction. */
function expectSameBox(
  a: { x: number; y: number; width: number; height: number } | null,
  b: { x: number; y: number; width: number; height: number } | null
) {
  expect(a).not.toBeNull();
  expect(b).not.toBeNull();
  for (const k of ["x", "y", "width", "height"] as const) {
    expect(Math.abs(a![k] - b![k]), k).toBeLessThanOrEqual(2);
  }
}

// A short screen (a phone in landscape, or with the on-screen keyboard open)
// must still reach Accept: the card scrolls inside the screen (#1233).
test("on a short screen the dialog scrolls and Accept is reachable", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 400 });
  const expected = await openDialog(page, "public");
  await deliver(page, "deliverInvitePreview");
  await expect(titleOf(page)).toHaveText(expected);
  const modal = await page.getByTestId("receive-invitation-modal").boundingBox();
  expect(modal!.y).toBeGreaterThanOrEqual(0);
  expect(modal!.y + modal!.height).toBeLessThanOrEqual(400);
  await accept(page).scrollIntoViewIfNeeded();
  const box = await accept(page).boundingBox();
  expect(box!.y).toBeGreaterThanOrEqual(0);
  expect(box!.y + box!.height).toBeLessThanOrEqual(400);
  if (process.env.RIVER_SHOT_DIR) {
    await page.screenshot({ path: `${process.env.RIVER_SHOT_DIR}/${test.info().project.name}-short.png` });
  }
  await acceptJoins(page);
});
