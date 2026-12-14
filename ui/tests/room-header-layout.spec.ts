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
// the whole name is the button's tooltip. Every project: `line-clamp-2` inside a
// flex button is where engines differ.
test.describe("Room header with a long room name", () => {
  const NAME =
    "The Freenet Community Lounge: announcements, support questions, release chatter and more talk";
  // 100 characters, the room-name limit, with nowhere to break.
  const NO_SPACES = "W".repeat(100);

  async function createRoom(page: Page, name: string) {
    await page.getByTestId("create-room-button").click();
    await expect(page.getByTestId("create-room-modal")).toBeVisible({ timeout: 10_000 });
    await page.getByTestId("create-room-name-input").fill(name);
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await page.getByTestId("create-room-submit-button").click();
    await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
    await expect(page.getByTestId("room-title-button")).toContainText(name.slice(0, 12));
  }

  type Rect = { x: number; y: number; width: number; height: number };
  const inside = (inner: Rect, outer: Rect) =>
    inner.x >= outer.x - EPS &&
    inner.y >= outer.y - EPS &&
    right(inner) <= right(outer) + EPS &&
    inner.y + inner.height <= outer.y + outer.height + EPS;
  // The button's left hover edge is pulled 12px out on desktop (`md:-ml-3`), so only the
  // right and vertical edges must stay inside.
  const titleFits = (t: Rect, outer: Rect) =>
    t.y >= outer.y - EPS && t.y + t.height <= outer.y + outer.height + EPS && right(t) <= right(outer) + EPS;
  const overlap = (a: Rect, b: Rect) =>
    a.x < right(b) - EPS && b.x < right(a) - EPS && a.y < b.y + b.height - EPS && b.y < a.y + a.height - EPS;

  async function checkHeader(page: Page, name: string, viewport: { width: number; height: number }, cut: boolean) {
    await page.setViewportSize(viewport);
    const at = `${viewport.width}px`;
    const button = page.getByTestId("room-title-button").filter({ visible: true });
    const h2 = button.locator("h2");
    await expect(button, at).toHaveAttribute("title", `${name} (room details)`);
    const shown = await h2.evaluate((el) => {
      const lh = parseFloat(getComputedStyle(el).lineHeight);
      return {
        lines: Math.round(el.getBoundingClientRect().height / lh),
        cut: el.scrollHeight > el.clientHeight || el.scrollWidth > el.clientWidth,
      };
    });
    expect(shown, at).toEqual({ lines: 2, cut });
    // The controls lie inside the header and clear of the title.
    const row = await box(page.getByTestId("room-header-row"));
    const titleBox = await box(button);
    const members = await box(
      page.getByTestId(viewport.width >= 768 ? "members-panel-toggle" : "header-members-button"),
    );
    const bell = await box(page.getByTestId("notification-bell-button"));
    expect(Math.abs(right(members) - right(row)), at).toBeLessThanOrEqual(EPS);
    for (const [what, c] of [["bell", bell], ["members", members]] as const) {
      expect(inside(c, row), `${at} ${what} inside the header`).toBe(true);
      expect(overlap(c, titleBox), `${at} ${what} clear of the title`).toBe(false);
    }
    expect(titleFits(titleBox, row), `${at} title inside the header`).toBe(true);
  }

  test("the title takes two lines before it is cut, and its tooltip has the whole name", async ({ page }) => {
    // Made on the desktop layout, where the room list's Create button shows.
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.goto("/");
    await waitForApp(page);
    await createRoom(page, NAME);
    await checkHeader(page, NAME, { width: 768, height: 800 }, false);
    await checkHeader(page, NAME, { width: 480, height: 800 }, true);
  });

  test("a name with no spaces stays within two lines, cut by the two-line clamp, inside the header", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.goto("/");
    await waitForApp(page);
    await createRoom(page, NO_SPACES);
    for (const viewport of [
      { width: 768, height: 800 },
      { width: 480, height: 800 },
    ]) {
      await page.setViewportSize(viewport);
      const h2 = page.getByTestId("room-title-button").filter({ visible: true }).locator("h2");
      const shown = await h2.evaluate((el) => {
        const lh = parseFloat(getComputedStyle(el).lineHeight);
        return {
          lines: Math.round(el.getBoundingClientRect().height / lh),
          cut: el.scrollHeight > el.clientHeight,
          clamp: getComputedStyle(el).webkitLineClamp,
        };
      });
      expect(shown, `${viewport.width}px`).toEqual({ lines: 2, cut: true, clamp: "2" });
      const row = await box(page.getByTestId("room-header-row"));
      const button = page.getByTestId("room-title-button").filter({ visible: true });
      const titleBox = await box(button);
      const bell = await box(page.getByTestId("notification-bell-button"));
      expect(titleFits(titleBox, row), `${viewport.width}px title inside the header`).toBe(true);
      expect(overlap(bell, titleBox), `${viewport.width}px bell clear of the title`).toBe(false);
      expect(inside(bell, row), `${viewport.width}px bell inside the header`).toBe(true);
      await expect(button).toHaveAttribute("title", `${NO_SPACES} (room details)`);
    }
  });
});
