import { test, expect, Locator } from "@playwright/test";
import { DM_PEER, openThread, THREAD } from "./dm-thread";
import { colourOf, contrast, effectiveBackground, over, resolveColor, selectRoom, waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";

// Text in a message row sits on the conversation surface, the row's hover
// band, your own rows' tint (at rest and hovered), or a mention chip's fill
// over any of those. Links, mentions, the own name, quotes and times must
// clear WCAG AA (4.5:1) in both themes, measured from what the browser
// renders; a quote must also stay visibly dimmer than body text.
// blockquote-contrast.spec.ts covers the quote on the outgoing DM bubble.

const AA_TEXT = 4.5;

for (const scheme of ["light", "dark"] as const) {
  test(`${scheme}: links, mentions, quotes, times and reply strips clear 4.5:1`, { tag: "@chromium-only" }, async ({ page }) => {
    await page.emulateMedia({ colorScheme: scheme });
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Your Private Room");
    const c = (css: string) => resolveColor(page, css);
    const history = page.locator("#chat-scroll-container");
    const rendered = async (sel: string) => {
      const el = history.locator(sel).first();
      await expect(el, `premise: ${sel} is rendered`).toBeAttached();
      return el;
    };
    // A probe carrying real classes inside the history, so the cascade is the app's.
    const probe = async (html: string, read: (el: Locator) => Promise<number[]>) => {
      await page.evaluate((html) => {
        const host = document.querySelector('[data-message-self="false"] [data-testid="message-body"] .prose')!;
        host.insertAdjacentHTML("beforeend", `<div data-probe>${html}</div>`);
      }, html);
      try {
        return await read(history.locator("[data-probe] > *").first());
      } finally {
        await page.evaluate(() => document.querySelector("[data-probe]")?.remove());
      }
    };

    // The surfaces, as painted: a received row's background is the
    // conversation surface, not a token the test assumes.
    const bg = await effectiveBackground(await rendered('[data-message-self="false"]'));
    const ownRest = await effectiveBackground(await rendered('[data-message-self="true"]'));
    expect(ownRest, "premise: own rows are tinted").not.toEqual(bg);
    const band = over(await c("var(--color-row-hover)"), bg);
    const ownHover = over(await c("var(--color-row-self-hover)"), bg);
    const rows: Record<string, number[]> = { bg, band, "own row": ownRest, "own row hovered": ownHover };
    const surfaces: Record<string, number[]> = { ...rows };
    for (const cls of ["river-mention", "river-mention river-mention-self"]) {
      const fill = await probe(`<span class="${cls}">x</span>`, async (el) =>
        c(await el.evaluate((e) => getComputedStyle(e).backgroundColor)),
      );
      for (const [name, s] of Object.entries(rows)) surfaces[`${cls} on ${name}`] = over(fill, s);
    }

    // Link hover, read off a hovered link once its colour transition ends.
    const link = await rendered(".prose a");
    await link.scrollIntoViewIfNeeded();
    const linkRest = await colourOf(link);
    await link.hover();
    const linkHover = await link.evaluate(async (el) => {
      await Promise.all(el.getAnimations().map((a) => a.finished));
      return getComputedStyle(el).color;
    });
    expect(await c(linkHover), "premise: the hovered link changed colour").not.toEqual(linkRest);
    await page.mouse.move(0, 0);

    const linkLike: Record<string, number[]> = {
      link: linkRest,
      "hovered link": await c(linkHover),
      mention: await colourOf(await rendered(".river-mention")),
      "own name": await colourOf(await rendered('[data-message-self="true"] [data-testid="message-author-name"]')),
    };
    for (const [what, fg] of Object.entries(linkLike)) {
      for (const [name, s] of Object.entries(surfaces)) {
        expect(contrast(fg, s), `${what} on ${name}`).toBeGreaterThanOrEqual(AA_TEXT);
      }
    }

    const quote = await probe("<blockquote><p>quoted</p></blockquote>", colourOf);
    const time = await colourOf(await rendered('[data-testid="message-group-header"] span[title]:last-child'));
    const normal = await colourOf(await rendered('[data-testid="message-body"] .prose p'));
    for (const [name, s] of Object.entries(rows)) {
      expect(contrast(quote, s), `quote on ${name}`).toBeGreaterThanOrEqual(AA_TEXT);
      expect(contrast(time, s), `time on ${name}`).toBeGreaterThanOrEqual(AA_TEXT);
    }
    expect(contrast(quote, bg), "a quote stays dimmer than body text").toBeLessThan(contrast(normal, bg) * 0.8);

    // Every reply strip, received and own, against what is painted behind it.
    const strips = history.locator('[data-testid="reply-strip"]');
    expect(await strips.count(), "premise: reply strips are rendered").toBeGreaterThan(0);
    for (const strip of await strips.all()) {
      const behind = await effectiveBackground(strip);
      expect(contrast(over(await colourOf(strip), behind), behind), "reply strip").toBeGreaterThanOrEqual(AA_TEXT);
    }
  });
}

// Message text has a token of its own, `--color-text-message`: softer than
// names and the rest of the UI in the dark theme (full-strength text glares on
// the dark panel), the same as them in the light one. The desktop app draws
// the same values (apps/river-app/src/chat/style.rs).
const MESSAGE_TEXT = {
  light: { message: "#1a1a1a", name: "#1a1a1a" },
  dark: { message: "#d4d4d8", name: "#f0f0f2" },
} as const;

for (const scheme of ["light", "dark"] as const) {
  test(`${scheme}: message text has its own colour, in rooms and DMs`, { tag: "@chromium-only" }, async ({ page }) => {
    await page.emulateMedia({ colorScheme: scheme });
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Team Chat Room");
    const message = await resolveColor(page, MESSAGE_TEXT[scheme].message);
    const name = await resolveColor(page, MESSAGE_TEXT[scheme].name);

    const history = page.locator("#chat-scroll-container");
    for (const self of ["true", "false"]) {
      const body = history.locator(`[data-message-self="${self}"] [data-testid="message-body"] .prose p`).first();
      await expect(body, `premise: a message, own=${self}`).toBeAttached();
      expect(await colourOf(body), `room message, own=${self}`).toEqual(message);
    }
    const author = history.locator('[data-message-self="false"] [data-testid="message-author-name"]').first();
    expect(await colourOf(author), "an author's name").toEqual(name);

    await callRiverTest(page, "appendDmsForPeer", DM_PEER.index, 2);
    expect(await callRiverTest(page, "sendDmToPeer", DM_PEER.index, "my own reply")).toBe("Sent");
    await openThread(page, DM_PEER, "my own reply");
    for (const self of ["true", "false"]) {
      const row = page.locator(`[data-testid="dm-row"][data-message-self="${self}"]`).first();
      expect(await colourOf(row.getByTestId("dm-body").locator("p").first()), `DM, own=${self}`).toEqual(message);
    }
    const peer = page.locator('[data-testid="dm-row"][data-message-self="false"]').getByTestId("dm-group-header").locator("span").first();
    expect(await colourOf(peer), "the peer's name").toEqual(name);

    // The note you wrote on an invitation.
    await page.getByTestId("dm-thread-share-invite-button").click();
    await page.locator('button[aria-label^="Select room"]').first().click();
    await page.locator("#invite-via-dm-message-input").fill("come and join us");
    await page.getByRole("button", { name: /^send invite$/i }).click();
    const note = page.locator(THREAD).getByTestId("dm-sent-invite-card").getByText("come and join us");
    await expect(note).toBeAttached({ timeout: 15_000 });
    expect(await colourOf(note), "your invitation's note").toEqual(message);
  });
}

test("dark: a room you have not joined shows its messages in the message colour", { tag: "@chromium-only" }, async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.viewableRoomKey === "function");
  await page.goto(`/?room=${await callRiverTest(page, "viewableRoomKey", "hard")}`);
  await waitForApp(page);
  const message = await resolveColor(page, MESSAGE_TEXT.dark.message);
  const received = page.getByTestId("viewed-room-message").locator(".msg-body").first();
  await expect(received, "premise: the room has a message").toBeVisible();
  expect(await colourOf(received), "a message in the room").toEqual(message);

  // Your own, waiting for the (held) proof of work.
  await callRiverTest(page, "holdSolver", true);
  await page.getByTestId("viewed-room-composer").fill("Waiting to join");
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  const queued = page.getByTestId("viewed-room-pending-message").locator(".msg-body");
  await expect(queued).toHaveText("Waiting to join");
  expect(await colourOf(queued), "your queued message").toEqual(message);
});
