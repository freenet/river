import { test, expect, Page } from "@playwright/test";
import { waitForApp, panicsOf } from "./example-room";
import { callRiverTest } from "./river-test";

// freenet/river#1251: the read-only viewer drew every avatar grey, because it
// left out the per-author `--avatar-hue` the member view sets. A room must look
// the same before and after joining, so the viewer uses the same hue source
// (this viewer's salt for the room, keyed on the author's key).

async function openViewer(page: Page, kind: "public" | "open") {
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.viewableRoomKey === "function");
  const key = await callRiverTest(page, "viewableRoomKey", kind);
  expect(key.length).toBeGreaterThan(30);
  await page.goto(`/?room=${key}`);
  await waitForApp(page);
  await expect(page.getByTestId("viewed-room-name")).toBeVisible();
}

/** `initials|hue` for every avatar the locator matches. */
async function discs(avatars: ReturnType<Page["locator"]>): Promise<string[]> {
  return avatars.evaluateAll((els) =>
    els.map((el) => `${(el.textContent ?? "").trim()}|${(el as HTMLElement).style.getPropertyValue("--avatar-hue").trim()}`),
  );
}

test("every viewer message and member-list avatar carries an author hue", async ({ page }) => {
  const panics = panicsOf(page);
  await openViewer(page, "public");

  const messageAvatars = page.getByTestId("viewed-room-message").locator(".msg-avatar");
  const memberAvatars = page.getByTestId("viewed-room-member").locator(".msg-avatar");
  expect(await messageAvatars.count()).toBeGreaterThan(3);
  expect(await memberAvatars.count()).toBeGreaterThan(1);

  for (const avatars of [messageAvatars, memberAvatars]) {
    await expect
      .poll(() => avatars.evaluateAll((els) => els.every((el) => /^\d+$/.test((el as HTMLElement).style.getPropertyValue("--avatar-hue").trim()))))
      .toBe(true);
    await expect(avatars.first()).toHaveClass(/msg-avatar-hued/);
  }

  // The same author has the same colour in the history and in the list.
  const byName = async (rows: string, name: string) =>
    page.getByTestId(rows).evaluateAll(
      (els, nameSel) =>
        els.map((row) => {
          const av = row.querySelector(".msg-avatar") as HTMLElement;
          return `${(row.querySelector(nameSel) as HTMLElement | null)?.textContent?.trim()}|${av.style.getPropertyValue("--avatar-hue").trim()}`;
        }),
      name,
    );
  const fromMessages = new Set(await byName("viewed-room-message", ".font-bold"));
  const fromList = new Set(await byName("viewed-room-member", ".truncate"));
  const listed = new Map([...fromList].map((s) => s.split("|") as [string, string]));
  for (const entry of fromMessages) {
    const [name, hue] = entry.split("|");
    if (listed.has(name)) expect(listed.get(name), `hue of ${name}`).toBe(hue);
  }

  // Not all one colour: authors differ.
  const hues = new Set((await discs(memberAvatars)).map((d) => d.split("|")[1]));
  expect(hues.size).toBeGreaterThan(1);
  expect(panics).toEqual([]);
});

test("a room's avatars keep their colours after the visitor joins it", async ({ page }) => {
  const panics = panicsOf(page);
  await openViewer(page, "open");
  const before = new Set(await discs(page.getByTestId("viewed-room-message").locator(".msg-avatar")));
  expect(before.size).toBeGreaterThan(1);
  for (const d of before) expect(d.split("|")[1], `viewer disc ${d}`).toMatch(/^\d+$/);

  await page.getByTestId("viewed-room-composer").fill("Joining");
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  await expect(page.getByTestId("viewed-room")).toHaveCount(0, { timeout: 30_000 });
  await expect(page.getByTestId("message-author-avatar").first()).toBeVisible();

  // Every (initials, hue) the viewer drew is drawn by the member view too.
  await expect
    .poll(async () => {
      const after = new Set(await discs(page.getByTestId("message-author-avatar")));
      return [...before].filter((d) => !after.has(d));
    })
    .toEqual([]);
  expect(panics).toEqual([]);
});
