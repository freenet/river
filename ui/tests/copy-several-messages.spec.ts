import { test, expect, Page } from "@playwright/test";
import { waitForApp, selectRoom } from "./example-room";

// Copying a selection that spans several messages (freenet/river#1242).
//
// The browser copies a selection as drawn: only the first message of a group shows the author,
// and the reply's quote strip runs into the text. A `copy` listener
// (`ui/src/components/conversation/copy_selection.rs`) writes a transcript built from the
// messages instead:
//
//   Author (time):
//   > Quoted author: quoted text
//   text
//
// with a blank line between messages and one header per group. Example data has random names
// and times relative to now, so the expected text is assembled from what the page shows, in the
// literal format above.

const ROOM = "Team Chat Room";

type Shown = {
  author: string;
  time: string;
  /** The row that carries the group's header. */
  group: number;
  /** The text the listener copies (`data-copy-text`), from the row's data. */
  text: string;
  /** The body as drawn, and whether it is plain text (no mention chip). */
  drawn: string;
  plain: boolean;
  quote: { author: string; text: string } | null;
};

type Part = "body" | "strip" | "header";

/**
 * Select from the start of `fromPart` of row `from` to the end of `toPart` of row `to`;
 * `toPart` "composer" ends after the message box. `backward` makes the selection with its
 * anchor at the end, as a drag upwards does.
 */
async function selectRange(
  page: Page,
  from: [number, Part],
  to: [number, Part | "composer"],
  backward = false,
) {
  await page.evaluate(
    ([from, to, backward]) => {
      const rows = document.querySelectorAll('[data-testid="conversation-history"] [data-testid="message-row"]');
      const part = (row: number, p: string): Element => {
        if (p === "composer") return document.getElementById("message-input")!;
        const sel = {
          body: '[data-testid="message-body"]',
          strip: '[data-testid="reply-strip"], [data-testid="reply-strip-unavailable"]',
          header: '[data-testid="message-author-name"]',
        }[p]!;
        return rows[row].querySelector(sel)!;
      };
      const start = part(from[0] as number, from[1] as string);
      const end = part(to[0] as number, to[1] as string);
      const range = document.createRange();
      range.setStartBefore(start);
      range.setEndAfter(end);
      const sel = window.getSelection()!;
      sel.removeAllRanges();
      if (backward) {
        sel.setBaseAndExtent(range.endContainer, range.endOffset, range.startContainer, range.startOffset);
      } else {
        sel.addRange(range);
      }
    },
    [from, to, backward] as const,
  );
}

/** What the page shows for each row from `first` to `last`. */
async function shownRows(page: Page, first: number, last: number): Promise<Shown[]> {
  return page.evaluate(
    ([a, b]) => {
      const rows = Array.from(
        document.querySelectorAll('[data-testid="conversation-history"] [data-testid="message-row"]'),
      );
      const header = (i: number) => {
        let h = i;
        while (h > 0 && !rows[h].querySelector('[data-testid="message-author-name"]')) h--;
        return h;
      };
      const text = (el: Element | null) => (el as HTMLElement | null)?.innerText.trim() ?? "";
      const out = [];
      for (let i = a; i <= b; i++) {
        const row = rows[i];
        const h = header(i);
        const time =
          i === h
            ? text(row.querySelector('[data-testid="message-header-time"]'))
            : text(row.querySelector('[data-testid="message-gutter-time"]'));
        const strip = row.querySelector('[data-testid="reply-strip"]');
        const gone = row.querySelector('[data-testid="reply-strip-unavailable"]');
        const quote = gone
          ? { author: "", text: text(gone) }
          : strip
          ? {
              author: text(strip.querySelector(".font-bold")),
              // As written, not trimmed: a cut preview can end in a space.
              text: strip.querySelector(".reply-strip-text > span:last-child")?.textContent ?? "",
            }
          : null;
        const prose = row.querySelector('[data-testid="message-body"] .prose');
        out.push({
          // The name and, when another member's name looks the same, the tag beside it.
          author:
            text(rows[h].querySelector('[data-testid="message-author-name"]')) +
            (rows[h].querySelector('[data-testid="message-author-id-tag"]')?.textContent ?? ""),
          time,
          group: h,
          text: row.getAttribute("data-copy-text") ?? "",
          drawn: text(prose),
          plain: !prose?.querySelector(".river-mention"),
          quote,
        });
      }
      return out;
    },
    [first, last],
  );
}

/** The transcript the issue asks for, from what the page shows. */
function expectedTranscript(rows: Shown[]): string {
  let previous = -1;
  const messages = rows.map((r) => {
    const header = r.group === previous ? "" : `${r.author} (${r.time}):\n`;
    previous = r.group;
    const quote = r.quote ? `> ${r.quote.author ? `${r.quote.author}: ` : ""}${r.quote.text}\n` : "";
    return `${header}${quote}${r.text}`;
  });
  return messages.join("\n\n");
}

/** A line that is an author header: `Name (time):`. */
const HEADER_LINE = /^.+ \(~?[^()\n]+\):$/m;

async function openRoom(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await selectRoom(page, ROOM);
  await page.locator('[data-testid="reply-strip"]').first().waitFor({ state: "visible", timeout: 15_000 });
}

/** Index of the first reply among the history's message rows. */
function replyIndex(page: Page): Promise<number> {
  return page.evaluate(() =>
    Array.from(
      document.querySelectorAll('[data-testid="conversation-history"] [data-testid="message-row"]'),
    ).findIndex((r) => r.querySelector('[data-testid="reply-strip"]')),
  );
}

async function copy(page: Page): Promise<string> {
  await page.keyboard.press("ControlOrMeta+c");
  return page.evaluate(() => navigator.clipboard.readText());
}

test.describe("Copying several messages", { tag: "@chromium-only" }, () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test.beforeEach(async ({ context }) => {
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  });

  test("three messages including a reply copy with authors and the quote", async ({ page }) => {
    await openRoom(page);
    const reply = await replyIndex(page);
    expect(reply).toBeGreaterThan(0);
    const rows = await shownRows(page, reply - 1, reply + 1);
    expect(rows[1].quote, "the middle row is the reply").not.toBeNull();
    // The data a row carries is what its body shows, for rows with no mention chip.
    for (const r of rows.filter((r) => r.plain)) expect(r.text).toBe(r.drawn);
    await selectRange(page, [reply - 1, "body"], [reply + 1, "body"]);
    const copied = await copy(page);
    expect(copied).toBe(expectedTranscript(rows));
    // The shape, independent of the builder above: a header line first, one `> ` line per
    // quote, blank lines between messages.
    expect(copied).toMatch(/^.+ \(~?[^()\n]+\):\n/);
    expect(copied.split("\n\n").length).toBeGreaterThanOrEqual(3);
    expect(copied.split("\n").filter((l) => l.startsWith("> ")).length).toBe(rows.filter((r) => r.quote).length);
    // Text is as typed; only an empty quote line has no trailing space.
    expect(copied.split("\n").filter((l) => /^>\s+$/.test(l) || /^> .+: $/.test(l))).toEqual([]);
    expect(copied).toContain(`\n> ${rows[1].quote!.author}: ${rows[1].quote!.text}\n${rows[1].text}`);
  });

  test("a selection made upwards copies the same text", async ({ page }) => {
    await openRoom(page);
    const reply = await replyIndex(page);
    await selectRange(page, [reply - 1, "body"], [reply + 1, "body"]);
    const down = await copy(page);
    await selectRange(page, [reply - 1, "body"], [reply + 1, "body"], true);
    expect(await page.evaluate(() => window.getSelection()!.anchorNode === window.getSelection()!.focusNode)).toBe(false);
    expect(await copy(page)).toBe(down);
  });

  test("a selection inside one message copies as selected", async ({ page }) => {
    await openRoom(page);
    const reply = await replyIndex(page);
    await selectRange(page, [reply, "body"], [reply, "body"]);
    const picked = await page.evaluate(() => window.getSelection()!.toString());
    const copied = await copy(page);
    expect(copied.trim()).toBe(picked.trim());
    expect(copied).not.toMatch(HEADER_LINE);
    expect(copied).not.toMatch(/^> /m);
  });

  test("a triple-click on one message does not pull in the next one", async ({ page }) => {
    await openRoom(page);
    const reply = await replyIndex(page);
    const rows = await shownRows(page, reply, reply + 1);
    const body = page
      .locator('[data-testid="message-row"]')
      .nth(reply)
      .locator('[data-testid="message-body"] .prose');
    await body.click({ clickCount: 3 });
    const copied = await copy(page);
    expect(copied).toContain(rows[0].text);
    expect(copied).not.toContain(rows[1].text);
    expect(copied).not.toMatch(HEADER_LINE);
  });

  test("a message touched only by its author line or reply quote is not copied", async ({ page }) => {
    await openRoom(page);
    const reply = await replyIndex(page);
    expect(reply).toBeGreaterThan(1);
    const rows = await shownRows(page, reply - 2, reply);
    // From the body of the message two above the reply to the reply's quote strip: its body
    // is not touched, so the reply is left out and the two before it are copied.
    await selectRange(page, [reply - 2, "body"], [reply, "strip"]);
    expect(await copy(page)).toBe(expectedTranscript(rows.slice(0, 2)));
    // And the same ending on its author line, which for a reply that starts a group is its header.
    if (await page.locator('[data-testid="message-row"]').nth(reply).locator('[data-testid="message-author-name"]').count()) {
      await selectRange(page, [reply - 2, "body"], [reply, "header"]);
      expect(await copy(page)).toBe(expectedTranscript(rows.slice(0, 2)));
    }
  });

  test("a selection that runs into the composer is not a transcript", async ({ page }) => {
    await openRoom(page);
    const reply = await replyIndex(page);
    await selectRange(page, [reply - 1, "body"], [reply + 1, "composer"]);
    const rows = await shownRows(page, reply - 1, reply - 1);
    const copied = await copy(page);
    // The browser's own copy: the drawn text (so no `data-copy-text` transcript), whatever the
    // browser makes of the composer.
    expect(copied).toContain(rows[0].drawn);
    expect(copied).not.toMatch(HEADER_LINE);
    expect(copied).not.toMatch(/^> /m);
  });
});
