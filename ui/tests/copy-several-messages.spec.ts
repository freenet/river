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
  text: string;
  quote: { author: string; text: string } | null;
};

/** Select from the start of the body of `first` through the end of the body of `last`. */
async function selectRows(page: Page, first: number, last: number) {
  await page.evaluate(
    ([a, b]) => {
      const rows = document.querySelectorAll('[data-testid="conversation-history"] [data-testid="message-row"]');
      const from = rows[a].querySelector('[data-testid="message-body"]')!;
      const to = rows[b].querySelector('[data-testid="message-body"]')!;
      const range = document.createRange();
      range.setStartBefore(from);
      range.setEndAfter(to);
      const sel = window.getSelection()!;
      sel.removeAllRanges();
      sel.addRange(range);
    },
    [first, last],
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
              text: text(strip.querySelector(".reply-strip-text > span:last-child")),
            }
          : null;
        out.push({
          // The name and, when another member's name looks the same, the tag beside it.
          author:
            text(rows[h].querySelector('[data-testid="message-author-name"]')) +
            (rows[h].querySelector('[data-testid="message-author-id-tag"]')?.textContent ?? ""),
          time,
          group: h,
          text: text(row.querySelector('[data-testid="message-body"] .prose')),
          quote,
        });
      }
      return out;
    },
    [first, last],
  );
}

/** The transcript the issue asks for. */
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
    await selectRows(page, reply - 1, reply + 1);
    const copied = await copy(page);
    expect(copied).toBe(expectedTranscript(rows));
    // The format itself: each author named, and the reply's quote as a markdown quote.
    expect(copied).toContain(`\n> ${rows[1].quote!.author}: ${rows[1].quote!.text}\n${rows[1].text}`);
    expect(copied).toContain(`${rows[0].author} (${rows[0].time}):\n${rows[0].text}\n\n`);
  });

  test("a selection inside one message copies as selected", async ({ page }) => {
    await openRoom(page);
    const reply = await replyIndex(page);
    await selectRows(page, reply, reply);
    const picked = await page.evaluate(() => window.getSelection()!.toString());
    const copied = await copy(page);
    expect(copied.trim()).toBe(picked.trim());
    expect(copied).not.toContain(" (");
    expect(copied).not.toContain("\n> ");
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
    expect(copied).not.toContain(" (");
  });
});
