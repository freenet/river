import { test, expect, Frame, Page } from "@playwright/test";
import { waitForApp, panicsOf } from "./example-room";
import { callRiverTest } from "./river-test";

// Getting back to the Discover list from a room opened there: the "Back to
// Discover" control and the browser's own Back and Forward. Fixtures as in
// discover-rooms.spec.ts.

const BASE = process.env.PLAYWRIGHT_BASE_URL ?? "http://localhost:8082";

const titles = (scope: Page | Frame) => scope.getByTestId("discover-card-title");
const card = (scope: Page | Frame, title: string) => scope.getByTestId("discover-card").filter({ hasText: title });
const back = (scope: Page | Frame) => scope.getByTestId("back-to-discover");
const tag = (scope: Page | Frame, name: string) => scope.getByTestId("discover-tag").filter({ hasText: new RegExp(`^${name}$`) });

async function openDiscover(scope: Page | Frame, fixture = "ready", rooms = 4) {
  await scope.waitForFunction(() => typeof (window as any).__riverTest?.setDiscoverFixture === "function");
  await scope.evaluate((kind) => {
    (window as any).__riverTest.setDiscoverFixture(kind);
    (window as any).__riverTest.setMobileView("rooms");
  }, fixture);
  await scope.getByTestId("discover-rooms-button").click();
  await expect(titles(scope)).toHaveCount(rooms);
}

async function start(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await openDiscover(page);
}

for (const [name, viewport] of [
  ["wide", { width: 1280, height: 420 }],
  ["phone", { width: 360, height: 480 }],
] as const) {
  test.describe(`${name} layout`, () => {
    test.use({ viewport });

    test("Back to Discover returns to the same search, tags and scroll position", async ({ page }) => {
      const panics = panicsOf(page);
      await start(page);
      await page.getByTestId("discover-tags-more").click();
      await tag(page, "chat").click();
      await page.getByTestId("discover-search").fill("room");
      await expect(titles(page)).toHaveCount(2);
      const scroller = page.getByTestId("discover-scroll");
      // The position is recorded from the scroll event, which comes a frame later.
      await scroller.evaluate(
        (el) =>
          new Promise((done) => {
            el.addEventListener("scroll", () => requestAnimationFrame(done), { once: true });
            el.scrollTop = el.scrollHeight;
          }),
      );
      const top = await scroller.evaluate((el) => el.scrollTop);
      expect(top).toBeGreaterThan(20);

      // A plain click: the last card is on screen, so nothing scrolls first.
      await titles(page).last().click();
      await expect(page.getByTestId("viewed-room")).toBeVisible();
      await expect(back(page)).toBeInViewport();
      await expect(back(page)).toHaveText("Back to Discover");
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
      expect(overflow).toBeLessThanOrEqual(0);

      await back(page).click();
      await expect(page.getByTestId("viewed-room")).toHaveCount(0);
      await expect(page.getByTestId("discover-search")).toHaveValue("room");
      await expect(tag(page, "chat")).toHaveAttribute("aria-pressed", "true");
      await expect(page.getByTestId("discover-tags-more")).toHaveAttribute("aria-expanded", "true");
      await expect(titles(page)).toHaveCount(2);
      // Within a pixel: it is restored as a whole number.
      await expect.poll(() => scroller.evaluate((el, was) => Math.abs(el.scrollTop - was), top)).toBeLessThanOrEqual(1);
      expect(panics).toEqual([]);
    });
  });
}

test("browser Back and Forward move between the list and the room, and Back then leaves River", async ({ page }) => {
  const panics = panicsOf(page);
  await page.goto("about:blank");
  await start(page);
  await page.evaluate(() => ((window as any).__sameDocument = true));
  await page.getByTestId("discover-search").fill("software");
  await card(page, "Atlas Open Room").click();
  await expect(page.getByTestId("viewed-room-name")).toHaveText("Open Public Room");

  await page.goBack();
  await expect(page.getByTestId("discover-search")).toHaveValue("software");
  await expect(page.getByTestId("viewed-room")).toHaveCount(0);
  await page.goForward();
  await expect(page.getByTestId("viewed-room-name")).toHaveText("Open Public Room");
  await expect(back(page)).toBeVisible();

  await page.goBack();
  await expect(titles(page)).toHaveText(["Atlas Open Room"]);
  expect(await page.evaluate(() => (window as any).__sameDocument)).toBe(true);
  expect(panics).toEqual([]);
  await page.goBack();
  expect(page.url()).toBe("about:blank");
});

test("using the control over and over, even with a double click, adds nothing to go back through", async ({ page }) => {
  await page.goto("about:blank");
  await start(page);
  const before = await page.evaluate(() => history.length);
  await page.getByTestId("discover-search").fill("software");
  for (let visit = 0; visit < 2; visit++) {
    await card(page, "Atlas Open Room").click();
    await back(page).evaluate((el: HTMLElement) => {
      el.click();
      el.click();
    });
    await expect(titles(page)).toHaveText(["Atlas Open Room"]);
    await expect(page.getByTestId("discover-search")).toHaveValue("software");
  }
  expect(await page.evaluate(() => history.length)).toBe(before + 1);
  // The list's own entry, then out.
  await page.goBack();
  await expect(titles(page)).toHaveText(["Atlas Open Room"]);
  await page.goBack();
  expect(page.url()).toBe("about:blank");
});

test("Discover opened again from the rail adds no second step to go back through", async ({ page }) => {
  await page.goto("about:blank");
  await start(page);
  await card(page, "Atlas Open Room").click();
  await expect(page.getByTestId("viewed-room")).toBeVisible();
  const entries = await page.evaluate(() => history.length);
  await openDiscover(page);
  await card(page, "Atlas Faraway Room").click();
  await expect(page.getByTestId("viewed-room-not-found")).toBeVisible();
  expect(await page.evaluate(() => history.length)).toBe(entries);
  await page.goBack();
  await expect(titles(page)).toHaveCount(4);
  await page.goForward();
  await expect(page.getByTestId("viewed-room-not-found")).toBeVisible();
  await page.goBack();
  await expect(titles(page)).toHaveCount(4);
  await page.goBack();
  expect(page.url()).toBe("about:blank");
});

test("browser Back keeps the search typed after opening Discover again from the rail", async ({ page }) => {
  await start(page);
  await card(page, "Atlas Open Room").click();
  await expect(page.getByTestId("viewed-room")).toBeVisible();
  await openDiscover(page);
  await page.getByTestId("discover-search").fill("software");
  await page.goBack();
  await expect.poll(() => page.evaluate(() => history.state)).toBe("river:discover");
  // What the step back does, it does in a few tasks' time.
  await page.waitForTimeout(300);
  await expect(page.getByTestId("discover-search")).toHaveValue("software");
  await card(page, "Atlas Open Room").click();
  await back(page).click();
  await expect(page.getByTestId("discover-search")).toHaveValue("software");
});

test("joining the room with a first message keeps the way back", async ({ page }) => {
  await page.goto("/");
  await waitForApp(page);
  await openDiscover(page, "joinable", 1);
  await card(page, "Atlas Joinable Room").click();
  await page.getByTestId("viewed-room-composer").fill("Hello from Discover");
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  await expect(page.getByTestId("viewed-room")).toHaveCount(0, { timeout: 30_000 });
  await expect(page.getByTestId("send-message-button")).toBeVisible();
  await expect(back(page)).toBeVisible();
  await back(page).click();
  await expect(titles(page)).toHaveText(["Atlas Joinable Room"]);
});

test("a room that cannot be shown still has the way back", async ({ page }) => {
  await start(page);
  await card(page, "Atlas Faraway Room").click();
  await expect(page.getByTestId("viewed-room-not-found")).toBeVisible();
  await back(page).click();
  await expect(titles(page)).toHaveCount(4);
});

test("the user's own room, opened from a card, has the way back until another room is picked", async ({ page }) => {
  await start(page);
  await card(page, "Atlas Team Room").click();
  await expect(page.getByTestId("message-composer").first()).toBeVisible();
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  expect(overflow).toBeLessThanOrEqual(0);
  await back(page).click();
  await expect(titles(page)).toHaveCount(4);
  await card(page, "Atlas Team Room").click();
  await expect(back(page)).toBeVisible();
  await callRiverTest(page, "setMobileView", "rooms");
  await page.getByTestId("room-list").locator("li").first().click();
  await expect(back(page)).toHaveCount(0);
});

test("a room opened by link has no Back to Discover", async ({ page }) => {
  await page.goto("/");
  await waitForApp(page);
  const key = await callRiverTest(page, "viewableRoomKey", "public");
  await page.goto(`/?room=${key}`);
  await expect(page.getByTestId("viewed-room-name")).toBeVisible();
  await expect(back(page)).toHaveCount(0);
});

test("closing Discover starts the next visit over", async ({ page }) => {
  await start(page);
  await page.getByTestId("discover-search").fill("software");
  await page.getByTestId("discover-close").click();
  await openDiscover(page);
  await expect(page.getByTestId("discover-search")).toHaveValue("");
});

test("choosing a room in the rail starts the next visit over", async ({ page }) => {
  await start(page);
  await page.getByTestId("discover-search").fill("software");
  await callRiverTest(page, "setMobileView", "rooms");
  await page.getByTestId("room-list").locator("li").first().click();
  await expect(page.getByTestId("discover")).toHaveCount(0);
  await openDiscover(page);
  await expect(page.getByTestId("discover-search")).toHaveValue("");
});

// Dioxus replaces the entry's state as it starts, so the card opened after the
// reload adds a pair of entries of its own.
test("after a reload on a room's history entry, the way back still works", async ({ page }) => {
  await start(page);
  await card(page, "Atlas Open Room").click();
  await expect(page.getByTestId("viewed-room")).toBeVisible();
  await page.reload();
  await waitForApp(page);
  await openDiscover(page);
  await card(page, "Atlas Faraway Room").click();
  await back(page).click();
  await expect(titles(page)).toHaveCount(4);
});

// The gateway's sandbox: an opaque origin, which may not change the address.
// Unlike the other iframe specs there is no `allow-same-origin`, because that
// is what decides whether a history entry may be added; the files get the CORS
// header the gateway sends. Like the gateway's shell, the page starts the iframe
// blank and points it at River from script.
test("Back works in the gateway's sandboxed iframe without reloading it", async ({ page }) => {
  await page.route(`${BASE}/**`, async (route) => {
    const response = await route.fetch();
    await route.fulfill({ response, headers: { ...response.headers(), "access-control-allow-origin": "*" } });
  });
  await page.route(`${BASE}/shell-stand-in`, (route) =>
    route.fulfill({
      contentType: "text/html",
      body: `<!DOCTYPE html><body style="margin:0"><script>window.pops = 0; addEventListener("popstate", () => window.pops++);</script>
<iframe id="river" sandbox="allow-scripts allow-forms allow-popups" style="border:0;width:100%;height:100vh"></iframe>
<script>document.getElementById("river").contentWindow.location.replace("${BASE}/");</script>`,
    }),
  );
  await page.goto(`${BASE}/shell-stand-in`);
  const frame = (await (await page.waitForSelector("#river")).contentFrame())!;
  await frame.waitForSelector(".app-root");
  expect(await frame.evaluate(() => window.origin)).toBe("null");
  await openDiscover(frame);
  await frame.evaluate(() => ((window as any).__sameDocument = true));
  await card(frame, "Atlas Open Room").click();
  await expect(frame.getByTestId("viewed-room-name")).toHaveText("Open Public Room");
  await page.evaluate(() => history.back());
  await expect(titles(frame)).toHaveCount(4);
  await page.evaluate(() => history.forward());
  await expect(frame.getByTestId("viewed-room-name")).toHaveText("Open Public Room");
  await back(frame).click();
  await expect(titles(frame)).toHaveCount(4);
  expect(await frame.evaluate(() => (window as any).__sameDocument)).toBe(true);
  // The shell saw no step of its own, so it has nothing to restore.
  expect(await page.evaluate(() => (window as any).pops)).toBe(0);

  // After a reload in a room, the browser's own Back leaves WebKit with a blank
  // iframe (see discover_return.rs). The control must not take that step.
  await card(frame, "Atlas Open Room").click();
  await expect(frame.getByTestId("viewed-room")).toBeVisible();
  await page.reload();
  const reloaded = (await (await page.waitForSelector("#river")).contentFrame())!;
  await reloaded.waitForSelector(".app-root");
  await openDiscover(reloaded);
  await card(reloaded, "Atlas Faraway Room").click();
  await back(reloaded).click();
  await expect(titles(reloaded)).toHaveCount(4);
});
