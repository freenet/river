import { test, expect, Page } from "@playwright/test";
import { waitForApp, panicsOf } from "./example-room";
import { callRiverTest } from "./river-test";

// What someone with no room open is offered: River Lobby, which anyone can
// write in, then the public rooms, then an invitation to Freenet Official. The
// example build stands in fixture contents for the two real room keys.

const OFFICIAL = "4uNUKFzZQCnzo4K2ecZ16cMsYEEfoaRS35z6exEsbvm4";
const INVITE_HREF = "https://freenet.org/quickstart#invite-form";

async function start(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.setRoomsLoadState === "function");
  // The example build seeds rooms; a newcomer has none.
  await callRiverTest(page, "setRoomsLoadState", "loaded");
  await expect(page.getByRole("heading", { name: "Welcome to River" })).toBeVisible();
}

for (const { label, viewport } of [
  { label: "desktop", viewport: { width: 1280, height: 800 } },
  { label: "phone", viewport: { width: 390, height: 844 } },
]) {
  test.describe(`First steps (${label})`, () => {
    test.use({ viewport });

    test("the main button opens River Lobby, where the newcomer can write at once", async ({ page }) => {
      const panics = panicsOf(page);
      await start(page);
      await expect(page.getByText("Group chat with no company behind it.")).toBeVisible();
      const lobby = page.getByTestId("welcome-lobby-button");
      await expect(lobby).toContainText("Open to everyone");
      expect((await lobby.boundingBox())!.height).toBeGreaterThanOrEqual(44);
      await lobby.click();
      await expect(page.getByTestId("viewed-room-message").first()).toBeVisible();
      await expect(page.getByText("Your first message joins you.")).toBeVisible();
      await expect(page.getByTestId("viewed-room-composer")).toBeVisible();
      expect(panics).toEqual([]);
    });

    test("Browse opens Discover", async ({ page }) => {
      await start(page);
      await page.getByTestId("welcome-browse-button").click();
      await expect(page.getByTestId("discover")).toBeVisible();
    });

    test("a room of their own and an invite code each open their dialog", async ({ page }) => {
      const panics = panicsOf(page);
      await start(page);
      await page.getByTestId("welcome-create-button").click();
      await expect(page.getByTestId("create-room-name-input")).toBeVisible();
      await page.keyboard.press("Escape");
      await expect(page.getByTestId("create-room-name-input")).toHaveCount(0);
      await page.getByTestId("welcome-code-button").click();
      await expect(page.getByRole("dialog")).toBeVisible();
      await page.keyboard.press("Escape");
      await expect(page.getByRole("dialog")).toHaveCount(0);
      // Back where the dialog was opened, on a phone too.
      await expect(page.getByTestId("welcome-lobby-button")).toBeVisible();
      expect(panics).toEqual([]);
    });

    test("Freenet Official, read without an invitation, offers one", async ({ page }) => {
      await page.goto(`/?room=${OFFICIAL}`);
      await waitForApp(page);
      await expect(page.getByTestId("viewed-room-composer-note")).toHaveText(
        "You're reading this room. You need an invitation to write here."
      );
      const get = page.getByTestId("viewed-room-get-invitation");
      await expect(get).toBeInViewport();
      await expect(get).toHaveAttribute("href", INVITE_HREF);
      await expect(get).toHaveAttribute("rel", /noopener/);
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
      expect(overflow).toBeLessThanOrEqual(0);
    });
  });
}

test.describe("First steps on a short phone", () => {
  test.use({ viewport: { width: 320, height: 480 } });

  test("everything can be reached by scrolling, the heading included", async ({ page }) => {
    await start(page);
    const heading = page.getByRole("heading", { name: "Welcome to River" });
    const panel = heading.locator("..");
    expect(await panel.evaluate((el) => el.scrollHeight > el.clientHeight), "premise: it does not fit").toBe(true);
    await expect(page.getByTestId("welcome-lobby-button")).toBeInViewport();
    const logoTop = await panel.evaluate((el) => {
      el.scrollTop = 0;
      return el.querySelector("img")!.getBoundingClientRect().top - el.getBoundingClientRect().top;
    });
    expect(logoTop, "nothing is cut off above the top").toBeGreaterThanOrEqual(0);
    await page.getByTestId("welcome-code-button").scrollIntoViewIfNeeded();
    await expect(page.getByTestId("welcome-code-button")).toBeInViewport();
  });
});
