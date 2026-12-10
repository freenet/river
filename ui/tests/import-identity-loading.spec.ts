import { expect, Page, test } from "@playwright/test";
import { waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";

// freenet/river#1219: the Import ID dialog could say "Loading your rooms. The
// import will be available in a moment." for the rest of the session, with
// Import disabled and nothing to press. That happens when the room load never
// becomes authoritative and no fetch failure is recorded (a recovery pass that
// left the load unresolved, or the 60 s backstop writing a failed state with
// no failure behind it). After a while, once no load work is left in flight
// (or after a longer ceiling, whatever is in flight), the dialog must offer
// Retry, and Retry must start a new load.

// The stall clock re-reads its waits on every tick, so a large value holds it
// (the dialog stays on plain "Loading" however slow the runner) and a small
// one releases it.
const HOLD_MS = 3_600_000;
const RELEASE_MS = 1_000;

// River with its rooms showing and a load that ended without becoming
// authoritative and recorded no failure. This build never lists the rooms, so
// no load worker or journal `begin` is in flight.
async function openStuck(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await expect(page.getByTestId("room-list").locator('[data-testid^="room-item-"]').first()).toBeVisible();
  await callRiverTest(page, "setImportLoadStallMs", HOLD_MS);
  await callRiverTest(page, "setRoomsLoadStateKeepingRooms", "failed");
}

async function openDialog(page: Page) {
  await page.getByTestId("import-id-button").click();
  const dialog = page.locator("#import-identity-modal");
  await expect(dialog).toBeVisible();
  return dialog;
}

test.describe("Import ID while the room load is stuck", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("offers Retry after waiting, and Retry starts a new load", async ({ page }) => {
    await openStuck(page);
    const dialog = await openDialog(page);
    const submit = dialog.getByTestId("import-identity-submit");
    const retry = dialog.getByTestId("import-identity-retry-load");

    // First the plain wait: no action yet, Import disabled.
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();
    await expect(retry).toHaveCount(0);
    await expect(submit).toBeDisabled();

    // Then the way out.
    await callRiverTest(page, "setImportLoadStallMs", RELEASE_MS);
    const stalled = dialog.getByTestId("import-identity-load-stalled");
    await expect(stalled).toBeVisible({ timeout: 10_000 });
    await expect(stalled).toHaveText("Still loading your rooms. If this doesn't finish, you can retry loading them.");
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toHaveCount(0);
    await expect(retry).toBeVisible();
    await expect(submit).toBeDisabled();

    // Retry begins a new load attempt. This build has no node, so the new
    // attempt's delegate registration fails at once and the dialog then shows
    // the recorded failure (with its own Retry) rather than the stall.
    const before = await callRiverTest(page, "loadAttempt");
    await retry.click();
    await expect.poll(() => callRiverTest(page, "loadAttempt")).toBeGreaterThan(before);
    await expect(stalled).toHaveCount(0);
    await expect(dialog.getByTestId("import-identity-load-failed")).toBeVisible();
    await expect(retry).toBeVisible();
  });

  // Every anchored effect re-runs on the app-wide nudge a contended read
  // anywhere sends. The clock must keep counting through those re-runs, or
  // under contention Retry never appears, or vanishes under the cursor.
  test("Retry appears and stays while the app nudges re-renders", async ({ page }) => {
    await openStuck(page);
    const dialog = await openDialog(page);
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();

    const nudging = await page.evaluateHandle(() => {
      const hooks = (window as unknown as { __riverTest: { scheduleNudge(): void } }).__riverTest;
      return window.setInterval(() => hooks.scheduleNudge(), 100);
    });
    await callRiverTest(page, "setImportLoadStallMs", RELEASE_MS);
    const retry = dialog.getByTestId("import-identity-retry-load");
    await expect(retry).toBeVisible({ timeout: 10_000 });
    // Still there after many more nudges.
    for (let i = 0; i < 10; i++) {
      await page.waitForTimeout(200);
      await expect(retry).toBeVisible({ timeout: 0 });
    }
    await page.evaluate((id) => window.clearInterval(id), nudging);
  });

  test("a load still working is not offered Retry early", async ({ page }) => {
    await openStuck(page);
    const dialog = await openDialog(page);
    const stalled = dialog.getByTestId("import-identity-load-stalled");
    const retry = dialog.getByTestId("import-identity-retry-load");
    // The wait has run out and nothing is in flight: Retry.
    await callRiverTest(page, "setImportLoadStallMs", RELEASE_MS);
    await expect(stalled).toBeVisible({ timeout: 10_000 });

    // A load worker starts (a slow but working migration): Retry goes away,
    // though the wait has still run out.
    await callRiverTest(page, "setRoomsLoadStateKeepingRooms", "migrating");
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();
    await expect(retry).toHaveCount(0);
    await page.waitForTimeout(1_000);
    await expect(retry).toHaveCount(0);

    // The worker finishes and the load is still not authoritative: Retry again.
    await callRiverTest(page, "releaseHeldLoadWorker");
    await expect(stalled).toBeVisible({ timeout: 10_000 });
    await expect(retry).toBeVisible();
  });

  // The early offer needs a quiet load. A worker count that leaks, a walk
  // that never ends, or a connection that keeps reconnecting is never quiet,
  // so after a ceiling counted from the start of the wait for Import (here,
  // the dialog opening) Retry is offered
  // whatever is in flight, and a new load attempt does not take it away.
  test("Retry appears at the ceiling while a load worker never finishes", async ({ page }) => {
    await openStuck(page);
    await callRiverTest(page, "setImportLoadCeilingMs", HOLD_MS);
    // A load worker held open for the rest of the test.
    await callRiverTest(page, "setRoomsLoadStateKeepingRooms", "migrating");
    const dialog = await openDialog(page);
    const stalled = dialog.getByTestId("import-identity-load-stalled");
    const retry = dialog.getByTestId("import-identity-retry-load");
    await callRiverTest(page, "setImportLoadStallMs", RELEASE_MS);
    await page.waitForTimeout(2_000);
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();
    await expect(retry).toHaveCount(0);

    await callRiverTest(page, "setImportLoadCeilingMs", RELEASE_MS);
    await expect(stalled).toBeVisible({ timeout: 10_000 });
    await expect(retry).toBeVisible();

    // A reconnect begins a new attempt; past the ceiling, Retry stays.
    await callRiverTest(page, "setImportLoadStallMs", HOLD_MS);
    await callRiverTest(page, "beginListedLoad");
    for (let i = 0; i < 10; i++) {
      await page.waitForTimeout(200);
      await expect(stalled).toBeVisible({ timeout: 0 });
    }

    // Retry hides the offer until the new attempt has had the stall wait, so
    // it cannot be pressed again at once. This build has no node, so the
    // retry's own attempt records a failure; a reconnect then clears it.
    await retry.click();
    await expect(dialog.getByTestId("import-identity-load-failed")).toBeVisible();
    await callRiverTest(page, "beginListedLoad");
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();
    for (let i = 0; i < 5; i++) {
      await page.waitForTimeout(200);
      await expect(stalled).toHaveCount(0);
      await expect(retry).toHaveCount(0);
    }
    // Once that wait has passed, it is offered again.
    await callRiverTest(page, "setImportLoadStallMs", RELEASE_MS);
    await expect(stalled).toBeVisible({ timeout: 10_000 });

    // Closing and reopening starts the ceiling's wait again.
    await callRiverTest(page, "setImportLoadStallMs", HOLD_MS);
    await callRiverTest(page, "setImportLoadCeilingMs", 5_000);
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toHaveCount(0);
    const reopened = await openDialog(page);
    // Well past 5 s since the first open, but not since this one.
    await page.waitForTimeout(2_000);
    await expect(reopened.getByTestId("import-identity-loading-rooms")).toBeVisible({ timeout: 0 });
    await expect(reopened.getByTestId("import-identity-load-stalled")).toBeVisible({ timeout: 10_000 });
  });

  test("a new load attempt, or reopening the dialog, restarts the wait", async ({ page }) => {
    await openStuck(page);
    let dialog = await openDialog(page);
    // Wait well past the stall on this attempt, then set the stall below
    // that, so the clock stays stalled until something resets its count.
    await page.waitForTimeout(6_000);
    await callRiverTest(page, "setImportLoadStallMs", 5_000);
    await expect(dialog.getByTestId("import-identity-load-stalled")).toBeVisible({ timeout: 10_000 });

    // A reconnect begins a new attempt: the count starts over, so the fresh
    // load reads as plain "Loading" until it has waited 5 s itself.
    await callRiverTest(page, "beginListedLoad");
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible({ timeout: 4_000 });
    await expect(dialog.getByTestId("import-identity-retry-load")).toHaveCount(0);
    await expect(dialog.getByTestId("import-identity-load-stalled")).toBeVisible({ timeout: 10_000 });

    // Closing and reopening starts the wait again.
    await callRiverTest(page, "setImportLoadStallMs", HOLD_MS);
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toHaveCount(0);
    dialog = await openDialog(page);
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();
    await expect(dialog.getByTestId("import-identity-retry-load")).toHaveCount(0);
    await callRiverTest(page, "setImportLoadStallMs", RELEASE_MS);
    await expect(dialog.getByTestId("import-identity-load-stalled")).toBeVisible({ timeout: 10_000 });
  });
});
