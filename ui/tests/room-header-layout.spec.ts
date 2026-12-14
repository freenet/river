import { test, expect, Page, Locator } from "@playwright/test";
import { waitForApp, selectRoom } from "./example-room";

const EPS = 2; // sub-pixel rounding

async function openRoomAt(page: Page, viewport: { width: number; height: number }) {
  await page.setViewportSize(viewport);
  await page.goto("/");
  await waitForApp(page);
  await selectRoom(page, "Public Discussion Room");
  await expect(page.getByTestId("room-info-button")).toBeVisible({ timeout: 5_000 });
}

const box = async (l: Locator) => {
  const b = await l.boundingBox();
  expect(b).not.toBeNull();
  return b!;
};
const right = (b: { x: number; width: number }) => b.x + b.width;

// Not @chromium-only: flex geometry differs across engines, and this replaced
// the #402.2 hamburger-spacing test, which ran on every project.
test.describe("Room header layout", () => {
  test("at 1280px (i), the bell and the members toggle sit at the right edge, in that order", async ({ page }) => {
    await openRoomAt(page, { width: 1280, height: 800 });
    const row = await box(page.getByTestId("room-header-row"));
    const info = await box(page.getByTestId("room-info-button"));
    const bell = await box(page.getByTestId("notification-bell-button"));
    const members = await box(page.getByTestId("members-panel-toggle"));
    await expect(page.getByTestId("header-members-button")).toBeHidden();
    expect(info.x).toBeGreaterThan(row.x + row.width / 2);
    expect(bell.x).toBeGreaterThanOrEqual(right(info));
    expect(members.x).toBeGreaterThanOrEqual(right(bell));
    expect(Math.abs(right(members) - right(row))).toBeLessThanOrEqual(EPS);
  });

  test("at 320px the icons sit beside the members button, clear of the hamburger", async ({ page }) => {
    await openRoomAt(page, { width: 320, height: 568 });
    const row = await box(page.getByTestId("room-header-row"));
    const hamburger = await box(page.getByTestId("hamburger-rooms-button"));
    const title = await box(page.getByTestId("room-title-button"));
    const bell = await box(page.getByTestId("notification-bell-button"));
    const members = await box(page.getByTestId("header-members-button"));
    await expect(page.getByTestId("members-panel-toggle")).toBeHidden();
    expect(Math.abs(right(members) - right(row))).toBeLessThanOrEqual(EPS);
    expect(members.x - right(bell)).toBeGreaterThanOrEqual(4);
    // #402: reaching for the room list must not open room details.
    expect(title.x - right(hamburger)).toBeGreaterThanOrEqual(4);
  });
});

// freenet/river#1243: a long room name wraps to two lines before it is cut, and
// the whole name is the button's tooltip.
test.describe("Room header with a long room name", { tag: "@chromium-only" }, () => {
  const NAME =
    "The Freenet Community Lounge: announcements, support questions, release chatter and more talk";

  async function createRoom(page: Page, name: string) {
    await page.getByTestId("create-room-button").click();
    await expect(page.getByTestId("create-room-modal")).toBeVisible({ timeout: 10_000 });
    await page.getByTestId("create-room-name-input").fill(name);
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await page.getByTestId("create-room-submit-button").click();
    await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
    await expect(page.getByTestId("room-title-button")).toContainText("The Freenet Community");
  }

  test("the title takes two lines before it is cut, and its tooltip has the whole name", async ({ page }) => {
    // Made on the desktop layout, where the room list's Create button shows.
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.goto("/");
    await waitForApp(page);
    await createRoom(page, NAME);
    for (const viewport of [
      { width: 768, height: 800, cut: false },
      { width: 480, height: 800, cut: true },
    ]) {
      await page.setViewportSize(viewport);
      const button = page.getByTestId("room-title-button").filter({ visible: true });
      const h2 = button.locator("h2");
      await expect(button, `${viewport.width}px`).toHaveAttribute("title", `${NAME} (room details)`);
      const shown = await h2.evaluate((el) => {
        const lh = parseFloat(getComputedStyle(el).lineHeight);
        return { lines: Math.round(el.getBoundingClientRect().height / lh), cut: el.scrollHeight > el.clientHeight };
      });
      expect(shown, `${viewport.width}px`).toEqual({ lines: 2, cut: viewport.cut });
      // The controls stay in view beside it.
      const row = await box(page.getByTestId("room-header-row"));
      const members = await box(
        page.getByTestId(viewport.width >= 768 ? "members-panel-toggle" : "header-members-button"),
      );
      const bell = await box(page.getByTestId("notification-bell-button"));
      expect(Math.abs(right(members) - right(row)), `${viewport.width}px`).toBeLessThanOrEqual(EPS);
      expect(bell.x, `${viewport.width}px`).toBeGreaterThanOrEqual(right(await box(button)) - EPS);
    }
  });
});
