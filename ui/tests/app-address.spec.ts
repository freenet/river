import { test, expect, Page } from "@playwright/test";

// River moves to a new web address (freenet/freenet-core#6568). The page finds
// out which address it is at from its own path, which only a browser has, so
// the native tests cannot cover it. The example build has no node, so at the
// new address it can never learn that the older rooms were copied.
const FIRST = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
const NEXT = "GG5tGcBPGmRpGhNsyyo961pwxzjch4TmFBFkPtpvQacF";

/** Open the build under test at the path a node serves `id` from. */
async function openAt(page: Page, id: string, query = "") {
  const path = `/v1/contract/web/${id}/`;
  await page.route(
    (url) => url.pathname.startsWith(path),
    async (route) => {
      const url = new URL(route.request().url());
      url.pathname = url.pathname.slice(path.length - 1);
      url.search = "";
      await route.fulfill({ response: await route.fetch({ url: url.href }) });
    },
  );
  await page.goto(`${path}${query}`);
}

test.describe("River at its two web addresses", () => {
  test("the first address shows the rooms", async ({ page }) => {
    await openAt(page, FIRST);
    await expect(page.getByTestId("room-list")).toBeAttached();
    await expect(page.getByTestId("move-gate")).toHaveCount(0);
    await expect(page.getByTestId("move-banner")).toHaveCount(0);
  });

  test("the next address shows nothing until the older rooms are there", async ({
    page,
  }) => {
    await page.clock.install();
    await openAt(page, NEXT, "?invitation=broken");
    const gate = page.getByTestId("move-gate");
    await expect(gate).toContainText("Checking this node for your rooms");
    await expect(page.getByTestId("rooms-rail")).toHaveCount(0);
    await expect(page.getByTestId("create-room-button")).toHaveCount(0);
    await expect(page.getByRole("dialog")).toHaveCount(0);

    await page.clock.fastForward(46_000);
    await expect(gate).toContainText("Your node did not answer");
    // Still no node: trying again must not open River either.
    await page.getByTestId("move-gate-retry").click();
    await page.clock.fastForward(46_000);
    await expect(gate).toContainText("Your node did not answer");
    await expect(page.getByTestId("rooms-rail")).toHaveCount(0);
  });
});
