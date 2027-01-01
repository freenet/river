import { expect, Frame, Page, test } from "@playwright/test";
import { waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";

// What someone with River open sees when the node behind the page restarts:
// the page is loaded again from a slow node, and the old auth token is rejected
// (freenet/river#522).

const BASE = process.env.PLAYWRIGHT_BASE_URL ?? "http://localhost:8082";

test.describe("Before the app starts", () => {
  const boot = (page: Page) => page.getByTestId("boot-message");

  for (const [scheme, background, color] of [
    ["light", "rgb(245, 245, 247)", "rgb(26, 26, 26)"],
    ["dark", "rgb(10, 10, 11)", "rgb(240, 240, 242)"],
  ] as const) {
    test(`the page says it is loading until the WASM arrives (${scheme})`, async ({ page }) => {
      await page.emulateMedia({ colorScheme: scheme });
      let arrive = () => {};
      const arrived = new Promise<void>((resolve) => (arrive = resolve));
      await page.route("**/*river-ui*.wasm", async (route) => {
        await arrived;
        await route.continue();
      });
      await page.goto("/", { waitUntil: "commit" });
      await expect(boot(page)).toBeVisible();
      await expect(boot(page)).toHaveText("Loading River...");
      await expect(page).toHaveTitle("River");
      await expect(boot(page)).toHaveCSS("background-color", background);
      await expect(boot(page)).toHaveCSS("color", color);
      const viewport = page.viewportSize()!;
      expect(await boot(page).boundingBox()).toEqual({ x: 0, y: 0, ...viewport });

      arrive();
      await waitForApp(page);
      await expect(boot(page)).toBeHidden();
    });
  }

  for (const [what, files] of [
    ["script", "**/*river-ui*.js"],
    ["WASM", "**/*river-ui*.wasm"],
  ]) {
    test(`the page says so when the ${what} fails to load`, async ({ page }) => {
      await page.route(files, (route) => route.fulfill({ status: 503, body: "restarting" }));
      await page.goto("/", { waitUntil: "commit" });
      await expect(boot(page)).toHaveText("River could not load. Refresh the page to try again.");
      await expect(boot(page)).toBeVisible();
    });
  }

  test("a long wait offers a refresh", { tag: "@chromium-only" }, async ({ page }) => {
    await page.clock.install();
    await page.route("**/*river-ui*.wasm", () => {});
    await page.goto("/", { waitUntil: "commit" });
    await expect(boot(page)).toHaveText("Loading River...");
    await page.clock.fastForward(21_000);
    await expect(boot(page)).toHaveText("Still loading River. If nothing happens, refresh the page.");
  });
});

test.describe("A rejected auth token", () => {
  const pill = (frame: Frame) => frame.locator('[data-testid="connection-status-indicator"]:visible').first();
  const status = (label: string) => `WebSocket connection status: ${label}`;

  test("framed, River leaves the reload to the shell", async ({ page }) => {
    // allow-same-origin as in notification-shell-status.spec.ts.
    await page.setContent(
      `<iframe id="river" sandbox="allow-scripts allow-same-origin" src="${BASE}/" style="width:100%;height:90vh"></iframe>`,
    );
    await page.frameLocator("#river").locator(".app-root").waitFor({ timeout: 30_000 });
    const frame = (await (await page.$("#river"))!.contentFrame())!;
    const navigations: string[] = [];
    page.on("framenavigated", (f) => navigations.push(f.url()));

    await callRiverTest(frame, "rejectAuthToken");
    await expect(pill(frame)).toHaveAccessibleName(status("Refreshing"));
    // River's own reload came 500 ms after the rejection.
    await page.waitForTimeout(1500);
    expect(navigations).toEqual([]);

    // The shell did not reload, and the reconnect was rejected too.
    await callRiverTest(frame, "rejectAuthToken");
    await expect(pill(frame)).toHaveAccessibleName(status("Disconnected"));
    await expect(pill(frame)).toContainText("Please refresh the page");
    await page.waitForTimeout(1500);
    expect(navigations).toEqual([]);
  });

  test("unframed, River reloads itself once", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    await callRiverTest(page, "rejectAuthToken");
    await page.waitForURL(/[?]_reload=[0-9]+$/);
    await waitForApp(page);

    const reloaded = page.url();
    expect(await page.evaluate(() => localStorage.getItem("river_last_auth_reload"))).not.toBeNull();
    // As if the reload had only just happened, however slow this run is.
    await page.evaluate(() => localStorage.setItem("river_last_auth_reload", String(Date.now())));
    await callRiverTest(page, "rejectAuthToken");
    await expect(pill(page.mainFrame())).toHaveAccessibleName(status("Disconnected"));
    await page.waitForTimeout(1500);
    expect(page.url()).toBe(reloaded);
  });
});
