import { CDPSession, expect, Locator, Page, test } from "@playwright/test";
import { callRiverTest } from "./river-test";

export function visibleConnectionPill(scope: Page | Locator): Locator {
  return scope.locator('[data-testid="connection-status-indicator"]:visible');
}

export async function waitForApp(page: Page) {
  await page.waitForSelector(".app-root", { timeout: 30_000 });
  await expect(page.locator("aside, .app-root button")).not.toHaveCount(0);
  // App injects its stylesheets on first render; until they load every panel is visible and nothing is where it will be.
  await page.waitForFunction(
    () => {
      const links = Array.from(document.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"]'));
      return links.length > 0 && links.every((l) => l.sheet !== null);
    },
    undefined,
    { timeout: 30_000 }
  );
}

/// Two animation frames, so a patch's effects and the layout they cause land.
export function nextFrames(page: Page): Promise<void> {
  return page.evaluate(
    () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
  );
}

/// Let a patch, its effects and any deferred mark land, so that a geometry or
/// unread count read afterwards is not just early.
export async function settle(page: Page) {
  await nextFrames(page);
  await page.waitForTimeout(300);
}

/// Collect uncaught page errors and console panics (a Rust panic, a WASM
/// trap, a RefCell borrow failure) from now on. The caller asserts the
/// returned array is still empty at the end.
export function panicsOf(page: Page): string[] {
  const panics: string[] = [];
  page.on("pageerror", (e) => panics.push(e.message));
  page.on("console", (m) => {
    if (m.type() === "error" && /panicked|unreachable|already borrowed/.test(m.text())) panics.push(m.text());
  });
  return panics;
}

// Force the tab's visibility state: override the `document.hidden` and
// `document.visibilityState` getters and dispatch `visibilitychange`, the way
// Chromium, WebKit and Firefox do when the tab goes to the background or back.
export async function setTabVisibility(page: Page, state: "hidden" | "visible") {
  await page.evaluate((state) => {
    Object.defineProperty(document, "hidden", {
      configurable: true,
      get: () => state === "hidden",
    });
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => state,
    });
    document.dispatchEvent(new Event("visibilitychange"));
  }, state);
}

/// The (N) of the title while the tab is hidden: unread across every room and
/// DM thread, the open one included. Hides the tab if it is not hidden
/// already, and lets the hide's mark land first.
export async function hiddenTitleCount(page: Page): Promise<number> {
  if (await page.evaluate(() => document.visibilityState !== "hidden")) {
    await setTabVisibility(page, "hidden");
  }
  await settle(page);
  const counted = /^\((\d+)\) /.exec(await page.title());
  return counted ? Number(counted[1]) : 0;
}

// Scoped to the room list: once a room is open the header title has the same name.
export async function selectListedRoom(page: Page, roomName: string) {
  const roomBtn = page.getByTestId("room-list").getByRole("button", { name: roomName });
  await expect(roomBtn).toBeVisible({ timeout: 5_000 });
  await roomBtn.click();
  await expect(page.getByRole("heading", { name: roomName })).toBeVisible({ timeout: 5_000 });
}

// Any viewport: the list if it is on screen, else the hamburger, else widen for the click.
export async function selectRoom(page: Page, roomName: string) {
  const listed = page.getByTestId("room-list").getByRole("button", { name: roomName });
  if (await listed.isVisible()) return selectListedRoom(page, roomName);

  const hamburger = page.getByTestId("hamburger-rooms-button").filter({ visible: true });
  if ((await hamburger.count()) > 0) {
    await hamburger.click();
    return selectListedRoom(page, roomName);
  }

  const vp = page.viewportSize();
  if (!vp) throw new Error("selectRoom needs a fixed viewport");
  await page.setViewportSize({ width: 1280, height: vp.height });
  await selectListedRoom(page, roomName);
  await page.setViewportSize(vp);
  // Let layout settle after the resize round trip (mobile-safari measured too early).
  await nextFrames(page);
}

/// A room's unread badge in the room list. Absent for the current room while
/// the chat shows, so callers open another room first or hide the chat.
export function roomUnreadBadge(page: Page, roomName: string): Locator {
  return page.getByTestId("room-list").getByRole("button", { name: roomName }).getByTestId("room-unread-badge");
}

/// The unread badge on whichever hamburger is showing (room header or no-room panel).
export function hamburgerBadge(page: Page): Locator {
  return page.getByTestId("hamburger-rooms-button").filter({ visible: true }).getByTestId("hamburger-unread-badge");
}

export function memberRows(page: Page): Locator {
  return page.getByTestId("member-list").locator('[data-testid^="member-item-"] button');
}

// Opens the app at "/" and the room self owns, "Your Private Room" (in
// "Public Discussion Room" self is an observer with no composer).
export async function openRoomWithComposer(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await selectRoom(page, "Your Private Room");
  await expect(page.getByTestId("message-composer")).toBeVisible({ timeout: 5_000 });
}

/// `openRoomWithComposer`, then a received message with no reactions at the
/// end of the history. Returns its row.
export async function openRoomWithTarget(page: Page): Promise<Locator> {
  await openRoomWithComposer(page);
  await callRiverTest(page, "appendMessage", "react target");
  const row = committedRow(page, "react target");
  await expect(row).toBeVisible({ timeout: 5_000 });
  return row;
}

/// The signed message in the room history holding `text` (a send still being
/// signed stays in the composer rather than creating a history row).
export function committedRow(page: Page, text: string): Locator {
  return page.getByTestId("conversation-history").getByTestId("message-row").filter({ hasText: text });
}

/// Type `text` into the composer and press Enter. Returns the row it commits
/// to; the caller waits for whichever state it is testing (pending, failed or
/// committed).
export async function submitMessage(page: Page, text: string): Promise<Locator> {
  const input = page.getByTestId("message-input");
  await input.fill(text);
  await input.press("Enter");
  return committedRow(page, text);
}

/// `submitMessage`, then wait for the room to admit it: the message shows
/// once in the history and the draft clears, so the next send starts from an
/// empty composer. Returns the committed row. Tests that hold signing use
/// `submitMessage` instead.
export async function sendCommitted(page: Page, text: string): Promise<Locator> {
  const row = await submitMessage(page, text);
  await expect(row, "the room admits it once").toHaveCount(1);
  await expect(page.getByTestId("message-input"), "the draft clears once the room admits it").toHaveValue("");
  return row;
}

/// Focus `target` as a keyboard user would, so it is `:focus-visible`. A key
/// press first, so a scripted focus counts as keyboard focus (WebKit's Tab
/// skips buttons).
export async function keyboardFocus(page: Page, target: Locator) {
  await page.keyboard.press("Escape");
  await target.focus();
  if (!(await target.evaluate((el) => el.matches(":focus-visible")))) {
    await page.keyboard.press("Shift+Tab");
    await page.keyboard.press("Tab");
  }
  await expect
    .poll(() => target.evaluate((el) => el === document.activeElement && el.matches(":focus-visible")), {
      message: "premise: keyboard focus",
    })
    .toBe(true);
}

/// A signed message's footer controls, in footer order. Edit and Delete are
/// on your own messages only.
export const FOOTER_CONTROLS = ["message-react-button", "message-reply-button", "message-edit-button", "message-delete-button"];

// The edit form on an own message, through its footer Edit. Returns the edit
// textarea. Without a `message`, the first own message is scrolled into view
// first; a given `message` is used from wherever it already is.
export async function openOwnMessageEdit(page: Page, message?: Locator): Promise<Locator> {
  const ownRow = message ?? page.locator('[id^="msg-"][data-message-self="true"]').first();
  await expect(ownRow).toBeVisible();
  if (!message) await ownRow.scrollIntoViewIfNeeded();
  await clickFooter(page, ownRow, "message-edit-button");
  const editArea = page.locator('textarea[id^="edit-msg-"]');
  await expect(editArea).toBeVisible({ timeout: 5_000 });
  return editArea;
}

// Any CSS colour (tokens, color-mix, oklab) as sRGB [r, g, b, a], so engines compare equal.
export function resolveColor(page: Page, css: string): Promise<number[]> {
  return page.evaluate((value) => {
    const probe = document.createElement("div");
    probe.style.color = value;
    document.body.appendChild(probe);
    const computed = getComputedStyle(probe).color;
    probe.remove();
    const ctx = Object.assign(document.createElement("canvas"), { width: 1, height: 1 })
      .getContext("2d", { willReadFrequently: true })!;
    ctx.fillStyle = computed;
    ctx.fillRect(0, 0, 1, 1);
    const [r, g, b, a] = ctx.getImageData(0, 0, 1, 1).data;
    return [r, g, b, a / 255];
  }, css);
}

/// WCAG 2.x relative luminance of an 8-bit sRGB colour (alpha ignored).
function luminance(c: number[]): number {
  const [r, g, b] = c.slice(0, 3).map((v) => {
    const s = v / 255;
    return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

/// WCAG contrast ratio of two 8-bit sRGB colours, in either order.
export function contrast(a: number[], b: number[]): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

/// `fg` (an [r, g, b, a] from `resolveColor`) composited over an opaque `bg`.
export function over(fg: number[], bg: number[]): number[] {
  const a = fg[3] ?? 1;
  return [0, 1, 2].map((i) => fg[i] * a + bg[i] * (1 - a)).concat(1);
}

/// The opaque colour painted behind `el`: every ancestor's background (and its
/// own), composited from the page down, since some surfaces are translucent.
export async function effectiveBackground(el: Locator): Promise<number[]> {
  const layers = await el.evaluate((e) => {
    const out: string[] = [];
    for (let n: Element | null = e; n; n = n.parentElement) out.push(getComputedStyle(n).backgroundColor);
    return out.reverse();
  });
  let base = [255, 255, 255, 1];
  for (const css of layers) base = over(await resolveColor(el.page(), css), base);
  return base;
}

/// The element's computed text colour (or, given "backgroundColor", its own
/// background), as `resolveColor` returns it.
export async function colourOf(locator: Locator, property: "color" | "backgroundColor" = "color"): Promise<number[]> {
  return resolveColor(locator.page(), await locator.evaluate((el, p) => getComputedStyle(el)[p], property));
}

/// Whether a finger can be the pointer: the same query as main.css. Message
/// footer controls then show at rest; otherwise only on the row's hover or
/// keyboard focus.
export function coarsePointer(page: Page): Promise<boolean> {
  return page.evaluate(() => window.matchMedia("(hover: none), (any-pointer: coarse)").matches);
}

/// Whether a row with no reactions keeps no footer line: a desktop-width
/// window with a mouse puts its controls at the end of its last line instead
/// (main.css, "Controls at the end of the last line").
export async function inlineFooter(page: Page): Promise<boolean> {
  const wide = await page.evaluate(() => window.matchMedia("(min-width: 48rem)").matches);
  return wide && !(await coarsePointer(page));
}

/// Show `row`'s footer controls (React, Reply, Edit, Delete): a fine pointer
/// hovers the row, as a reader does; a touch or hybrid pointer already shows
/// them.
export async function revealFooter(page: Page, row: Locator) {
  if (!(await coarsePointer(page))) await row.hover({ position: { x: 4, y: 4 } });
}

/// For each of `row`'s controls in `ids` (test ids): its opacity once its
/// transitions end, and whether it takes a hit at its centre.
export function controlStates(row: Locator, ids: string[]) {
  return row.evaluate(async (el, ids) => {
    const out: Record<string, { opacity: string; hit: boolean }> = {};
    for (const id of ids) {
      const b = el.querySelector(`[data-testid="${id}"]`) as HTMLElement;
      await Promise.all(b.getAnimations().map((a) => a.finished));
      const r = b.getBoundingClientRect();
      const at = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      out[id] = { opacity: getComputedStyle(b).opacity, hit: !!at && b.contains(at) };
    }
    return out;
  }, ids);
}

/// A control `controlStates` found shown and taking its own hits.
export const SHOWN = { opacity: "1", hit: true };

/// Every chip and footer control of `row`, with where a hit at its centre and
/// 1px inside each corner lands, and the boxes it must stay clear of.
export function footerLayout(row: Locator) {
  return row.evaluate((el) => {
    const box = (e: Element) => {
      const r = e.getBoundingClientRect();
      return { left: r.left, right: r.right, top: r.top, bottom: r.bottom, width: r.width, height: r.height };
    };
    const hits = (e: Element) => {
      const r = e.getBoundingClientRect();
      const points = [
        [r.left + r.width / 2, r.top + r.height / 2],
        [r.left + 1, r.top + 1],
        [r.right - 1, r.top + 1],
        [r.left + 1, r.bottom - 1],
        [r.right - 1, r.bottom - 1],
      ];
      return points.filter(([x, y]) => {
        const at = document.elementFromPoint(x, y);
        return !(at && e.contains(at));
      });
    };
    const left = Array.from(el.querySelectorAll('[data-testid="message-reaction-row"] > *'))
      .map((wrapper) => wrapper.matches("button") ? wrapper : wrapper.querySelector('[data-testid="reaction-chip"]'))
      .filter((e): e is Element => !!e)
      .map((e) => ({ id: e.getAttribute("data-testid")!, box: box(e), misses: e.matches('[data-testid="reaction-chip"]') ? [] : hits(e) }));
    const cluster = Array.from(el.querySelectorAll('[data-testid="message-action-cluster"] button')).map((e) => ({
      id: e.getAttribute("data-testid")!,
      box: box(e),
      misses: hits(e),
    }));
    const chipCentreMisses = Array.from(el.querySelectorAll('[data-testid="reaction-chip"]')).filter((c) => {
      const r = c.getBoundingClientRect();
      const at = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
      return !(at && c.contains(at));
    }).length;
    return {
      left,
      cluster,
      chipCentreMisses,
      body: box(el.querySelector('[data-testid="message-body"]')!),
      content: box(el.querySelector('[data-testid="message-content"]')!),
      scroller: box(document.getElementById("chat-scroll-container")!),
      viewport: document.documentElement.clientWidth,
    };
  });
}

type Box = { left: number; right: number; top: number; bottom: number; width: number; height: number };
const overlaps = (a: Box, b: Box) =>
  Math.min(a.right, b.right) - Math.max(a.left, b.left) > 0.5 && Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top) > 0.5;

export type FooterLayout = Awaited<ReturnType<typeof footerLayout>>;
type FooterControl = FooterLayout["left"][number];

/// Targets of the footer's size, each taking every hit inside it.
export function expectTargets(controls: FooterControl[], what: string) {
  for (const c of controls) {
    expect(c.box.width, `${what}: ${c.id} width`).toBeGreaterThanOrEqual(26);
    expect(c.box.height, `${what}: ${c.id} height`).toBeGreaterThanOrEqual(26);
    expect(c.misses, `${what}: a hit anywhere in ${c.id} reaches it`).toEqual([]);
  }
}

/// None of `controls` overlaps another or the message, and each is inside
/// the content column and the screen.
export function expectClear(controls: FooterControl[], layout: FooterLayout, what: string) {
  for (let i = 0; i < controls.length; i++) {
    expect(overlaps(controls[i].box, layout.body), `${what}: ${controls[i].id} clear of the message`).toBe(false);
    for (let j = i + 1; j < controls.length; j++) {
      expect(overlaps(controls[i].box, controls[j].box), `${what}: ${controls[i].id} #${i} and ${controls[j].id} #${j} overlap`).toBe(false);
    }
    expect(controls[i].box.left).toBeGreaterThanOrEqual(layout.content.left - 0.5);
    expect(controls[i].box.right).toBeLessThanOrEqual(Math.min(layout.content.right, layout.scroller.right, layout.viewport) + 0.5);
  }
}

/// The footer's left group: React after its chips, a footer-sized target,
/// and every chip taking a hit at its centre.
export function expectUsableLeftGroup(layout: FooterLayout, what: string) {
  expect(layout.left.at(-1)!.id, `${what}: React ends the left group`).toBe("message-react-button");
  // React after its last chip: on the same line to its right, or below it.
  const chips = layout.left.slice(0, -1);
  const react = layout.left.at(-1)!.box;
  if (chips.length) {
    const last = chips.at(-1)!.box;
    const sameLine = react.top < last.bottom && react.bottom > last.top;
    expect(sameLine ? react.left >= last.right - 0.5 : react.top >= last.bottom - 0.5, `${what}: React follows the chips`).toBe(true);
  }
  expectTargets([layout.left.at(-1)!], what);
  expect(layout.chipCentreMisses, `${what}: every chip takes a hit at its centre`).toBe(0);
}

/// Footer test ids and the sheet action that replaces each below 48rem.
const SHEET_ACTIONS: Record<string, string> = {
  "message-reply-button": "mobile-message-action-reply",
  "message-edit-button": "mobile-message-action-edit",
  "message-delete-button": "mobile-message-action-delete",
  "message-ban-newcomer-button": "mobile-message-action-ban-newcomer",
};

/// Click one of `row`'s footer controls by its test id, revealing it first.
/// Below 48rem Reply, Edit and Delete are not in the footer: a tap on the
/// row opens them in the message sheet, and this goes that way.
export async function clickFooter(page: Page, row: Locator, testid: string) {
  const sheetAction = SHEET_ACTIONS[testid];
  if (sheetAction && (await narrowLayout(page))) {
    await openSheetFromRow(page, row);
    await press(page.getByTestId(sheetAction));
    await expect(sheet(page)).toBeHidden();
    return;
  }
  await revealFooter(page, row);
  await row.getByTestId(testid).click();
}

/// Open `row`'s reaction choices through its footer React, the only way in:
/// the anchored picker at 48rem and wider; below it, the message sheet and
/// its row of choices.
export async function openInlinePicker(page: Page, row: Locator) {
  if (await narrowLayout(page)) {
    await openSheetFromReact(page, row);
    await expect(palette(page)).toBeVisible();
    return;
  }
  await clickFooter(page, row, "message-react-button");
}

/// The emoji buttons of whichever reaction choices `openInlinePicker` opened.
export async function reactionChoices(page: Page): Promise<Locator> {
  return (await narrowLayout(page)) ? choices(page) : page.getByTestId("emoji-picker").getByRole("button");
}

/// React to `row` with the picker's first emoji. Expects the row to end with
/// exactly one reaction chip, so pass a row that has none.
export async function reactTo(page: Page, row: Locator): Promise<Locator> {
  await openInlinePicker(page, row);
  await press((await reactionChoices(page)).first());
  const chip = chips(row);
  await expect(chip).toHaveCount(1);
  return chip;
}

/// Below Tailwind's `md` (48rem), the query `main.css` and the app use: a
/// row's Reply, Edit and Delete are in its message sheet, which its + opens
/// too.
export function narrowLayout(page: Page): Promise<boolean> {
  return page.evaluate(() => window.matchMedia("not all and (min-width: 48rem)").matches);
}

/// A phone project's test of the desktop footer or the anchored reaction
/// picker runs at a touch tablet's width: below 48rem a row's actions and
/// reactions are in the mobile message sheet instead. Keeps the height, and
/// the device's touch input, so the wide coarse-pointer case stays covered.
export async function asTouchTablet(page: Page) {
  const vp = page.viewportSize();
  if (vp && vp.width < 768) await page.setViewportSize({ width: 834, height: vp.height });
}

/// Whether this test's context has touch input, so `tap()` works: the
/// project's device, whatever width a test sets.
export function hasTouch(): boolean {
  return test.info().project.use.hasTouch === true;
}

/// Press `target` as the reader would: a tap where touch is available, else
/// a click.
export async function press(target: Locator) {
  if (hasTouch()) await target.tap();
  else await target.click();
}

/// Press the page at a point as the reader would: a tap where touch is
/// available, else a click.
export async function pressAt(page: Page, { x, y }: { x: number; y: number }) {
  if (hasTouch()) await page.touchscreen.tap(x, y);
  else await page.mouse.click(x, y);
}

/// A pointer down on `chip`, held past the app's hold time (CHIP_HOLD_MS,
/// 500). Returns the lift, which also sends the click a browser sends when
/// the pointer lifts. Dispatched events: outside Chromium's input protocol
/// Playwright has no touch hold, and the app decides a hold on the
/// `pointerdown`'s type and a timer alone.
export async function holdChip(page: Page, chip: Locator): Promise<() => Promise<void>> {
  const fire = (type: string) =>
    chip.evaluate((el, type) => {
      const r = el.getBoundingClientRect();
      el.dispatchEvent(
        new PointerEvent(type, {
          bubbles: true,
          cancelable: true,
          composed: true,
          pointerId: 7,
          pointerType: "touch",
          isPrimary: true,
          clientX: r.left + r.width / 2,
          clientY: r.top + r.height / 2,
        }),
      );
    }, type);
  await chip.scrollIntoViewIfNeeded();
  await fire("pointerdown");
  await page.waitForTimeout(700);
  return async () => {
    await fire("pointerup");
    await chip.evaluate((el) => (el as HTMLElement).click());
  };
}

/// The mobile message sheet's id and test id: the one dialog a row tap, a
/// row's + or its keyboard entry opens below 48rem.
export const SHEET = "mobile-message-sheet";

export function sheet(page: Page): Locator {
  return page.getByTestId(SHEET);
}

/// The test id of the backdrop inside it: what a tap outside the panel lands
/// on.
export const BACKDROP = `${SHEET}-backdrop`;

/// Its panel, as a selector.
export const PANEL = `#${SHEET} .mobile-sheet-panel`;

/// The sheet's row of emoji choices.
export function palette(page: Page): Locator {
  return page.getByTestId("mobile-reaction-palette");
}

/// The 16 emoji buttons in it.
export function choices(page: Page): Locator {
  return palette(page).getByRole("button");
}

/// `row`'s reaction chips.
export function chips(row: Locator): Locator {
  return row.getByTestId("reaction-chip");
}

/// `row`'s chip for `emoji`, by its `data-emoji`. Only a quote and a
/// backslash are escaped: every caller passes a literal emoji.
export function chipFor(row: Locator, emoji: string): Locator {
  const quoted = emoji.replace(/["\\]/g, "\\$&");
  return row.locator(`[data-testid="reaction-chip"][data-emoji="${quoted}"]`);
}

/// The message key a row's id carries (`msg-<key>`), as the sheet's
/// `data-target-row` names it.
export async function rowKey(row: Locator): Promise<string> {
  return (await row.getAttribute("id"))!.replace(/^msg-/, "");
}

/// The middle of `target`'s box, in whole px: where a finger or the mouse
/// goes down on it.
export async function centreOf(target: Locator): Promise<[number, number]> {
  const box = (await target.boundingBox())!;
  return [Math.round(box.x + box.width / 2), Math.round(box.y + box.height / 2)];
}

/// A point on `row` where a tap lands on the row itself: inside it, on
/// nothing with a behaviour of its own (links, buttons, chips, the avatar).
export async function plainPointOf(row: Locator): Promise<{ x: number; y: number }> {
  await row.evaluate((el) => {
    const r = el.getBoundingClientRect();
    const view = document.getElementById("chat-scroll-container")!.getBoundingClientRect();
    if (r.top < view.top || r.bottom > view.bottom) el.scrollIntoView({ block: "center" });
  });
  const find = () => row.evaluate((el) => {
    const interactive =
      'a, button, input, textarea, [role="button"], [role="link"], [tabindex]:not([tabindex="-1"]), [data-row-actions="exclude"], [data-member-id]';
    const content = el.querySelector('[data-testid="message-content"]')!.getBoundingClientRect();
    const body = el.querySelector('[data-testid="message-body"]')?.getBoundingClientRect() ?? content;
    // Hover can reveal inline controls between measuring and pressing.
    const controlBoxes = Array.from(el.querySelectorAll(interactive)).map((e) => e.getBoundingClientRect());
    const candidates: [number, number][] = [];
    // The body's lines, then the empty end of the content column, then its edges.
    for (const fy of [0.5, 0.25, 0.75, 0.1, 0.9]) {
      for (const fx of [0.98, 0.9, 0.75, 0.5, 0.25, 0.05]) {
        candidates.push([body.left + body.width * fx, body.top + body.height * fy]);
      }
    }
    for (const fy of [0.05, 0.5, 0.95]) candidates.push([content.right - 3, content.top + content.height * fy]);
    for (const [x, y] of candidates) {
      if (controlBoxes.some((r) => x >= r.left && x < r.right && y >= r.top && y < r.bottom)) continue;
      const at = document.elementFromPoint(x, y);
      if (!at || !el.contains(at)) continue;
      const control = at.closest(interactive);
      if (control && el.contains(control)) continue;
      return { x, y };
    }
    return null;
  });
  // Still: a row that just committed, or a history still following, can
  // move between measuring the point and pressing it.
  await expect
    .poll(
      () =>
        row.evaluate(
          (el) =>
            new Promise<boolean>((resolve) => {
              const a = el.getBoundingClientRect().top;
              requestAnimationFrame(() => requestAnimationFrame(() => resolve(el.getBoundingClientRect().top === a)));
            }),
        ),
      { message: "the row holds still", timeout: 5_000 },
    )
    .toBe(true);
  // Polled: a dialog closing a moment ago may still cover it.
  let point: { x: number; y: number } | null = null;
  await expect.poll(async () => (point = await find()) !== null, { message: "a plain point on the row to tap", timeout: 5_000 }).toBe(true);
  return point!;
}

/// Tap (or click) `row` on a plain point, as a reader opening its sheet.
export async function tapRow(page: Page, row: Locator) {
  await pressAt(page, await plainPointOf(row));
}

/// How long after a pointer opens the sheet a pointer's click in it is
/// ignored (OPEN_GUARD_MS, mobile_sheet_drag.rs): a double tap's second tap.
export const SHEET_OPEN_GUARD_MS = 350;

/// The sheet is open for `row` and its opening slide has ended: until then
/// the panel is partly below the screen, so a point measured in it is not
/// where it will be, or is on nothing.
export async function expectSheetOpenFor(page: Page, row: Locator) {
  await expect(sheet(page)).toBeVisible();
  await expect(sheet(page)).toHaveAttribute("data-target-row", await rowKey(row));
  // Visible is never before shown, so this outlasts the guard.
  await page.waitForTimeout(SHEET_OPEN_GUARD_MS);
  await panelAtRest(page);
}

/// Below 48rem: open `row`'s sheet with a tap on the row, and wait until it
/// is open for that row and at rest.
export async function openSheetFromRow(page: Page, row: Locator) {
  await tapRow(page, row);
  await expectSheetOpenFor(page, row);
}

/// Below 48rem: open `row`'s sheet with its +, and wait until it is open
/// for that row and at rest.
export async function openSheetFromReact(page: Page, row: Locator) {
  await press(row.getByTestId("message-react-button"));
  await expectSheetOpenFor(page, row);
}

/// A point over the history's top, below the header.
export async function historyPoint(page: Page): Promise<{ x: number; y: number }> {
  const view = (await page.locator("#chat-scroll-container").boundingBox())!;
  return { x: view.x + 40, y: view.y + 30 };
}

/// How far the open sheet's panel sits below its rest position now, in px
/// (its computed `transform`; the opening slide's `translate` is not
/// counted).
export function panelOffset(page: Page): Promise<number> {
  return page.evaluate((panel) => new DOMMatrix(getComputedStyle(document.querySelector(panel)!).transform).m42, PANEL);
}

/// How far the open sheet's panel sits above the bottom of the viewport, in
/// px (0 at rest; the opening slide counts).
export function panelBottomGap(page: Page): Promise<number> {
  return page.evaluate((panel) => window.innerHeight - document.querySelector(panel)!.getBoundingClientRect().bottom, PANEL);
}

/// Wait until the open sheet's panel has no slide or transition running.
export async function panelAtRest(page: Page) {
  await page.waitForFunction(
    (panel) => document.querySelector(panel)?.getAnimations().every((a) => a.playState !== "running") ?? false,
    PANEL,
  );
}

/// Whether a one- (or two-) finger `touchmove` at the point is cancelled,
/// dispatched on whatever is there, as the browser would.
export function touchmovePrevented(page: Page, x: number, y: number, fingers = 1): Promise<boolean> {
  return page.evaluate(
    ({ x, y, fingers }) => {
      const target = document.elementFromPoint(x, y)!;
      const e = new Event("touchmove", { bubbles: true, cancelable: true });
      Object.defineProperty(e, "touches", { value: { length: fingers } });
      target.dispatchEvent(e);
      return e.defaultPrevented;
    },
    { x, y, fingers },
  );
}

/// Whether a synthetic, cancelable wheel dispatched where (x, y) lands was
/// cancelled: the hold's handler contract, not the browser's scroll or zoom.
export function wheelCancelled(page: Page, x: number, y: number, ctrlKey: boolean): Promise<boolean> {
  return page.evaluate(
    ([x, y, ctrlKey]) => {
      const at = document.elementFromPoint(x, y)!;
      const wheel = new WheelEvent("wheel", { deltaY: -100, clientX: x, clientY: y, ctrlKey, bubbles: true, cancelable: true });
      return !at.dispatchEvent(wheel);
    },
    [x, y, ctrlKey] as const,
  );
}

/// How far a test finger drags by default.
export const DRAG_PX = 80;

type Finger = { x: number; y: number };

/// Fingers on the screen, through Chromium's input protocol: the browser
/// hit-tests them, fires pointer and touch events, captures and scrolls as it
/// does for a real finger. Spelled out as touchStart, touchMove a frame apart,
/// touchEnd: `Input.synthesizeScrollGesture` with a touch source fires no
/// touchmove and scrolls nothing in Linux headless Chromium (CI), picker open
/// or not.
export class Fingers {
  private down = new Map<number, Finger>();
  constructor(readonly cdp: CDPSession) {}

  private send(type: "touchStart" | "touchMove" | "touchEnd" | "touchCancel") {
    const touchPoints = type === "touchEnd" || type === "touchCancel" ? [] : [...this.down].map(([id, p]) => ({ id, x: p.x, y: p.y }));
    return this.cdp.send("Input.dispatchTouchEvent", { type, touchPoints });
  }

  get anyDown(): boolean {
    return this.down.size > 0;
  }

  /// Put fingers down, together.
  async press(...fingers: [number, number, number][]) {
    for (const [id, x, y] of fingers) this.down.set(id, { x, y });
    await this.send("touchStart");
  }

  /// Move each finger by its own distance, vertical alone or `[dx, dy]`, in
  /// steps a frame apart.
  async move(moves: Record<number, number | [number, number]>, steps = 10) {
    const from = new Map([...this.down].map(([id, p]) => [id, { ...p }]));
    for (let i = 1; i <= steps; i++) {
      for (const [id, by] of Object.entries(moves)) {
        const [dx, dy] = typeof by === "number" ? [0, by] : by;
        const [f, at] = [from.get(Number(id))!, this.down.get(Number(id))!];
        at.x = f.x + (dx * i) / steps;
        at.y = f.y + (dy * i) / steps;
      }
      await this.send("touchMove");
      await new Promise((r) => setTimeout(r, 16));
    }
  }

  /// Every finger lifts.
  async lift() {
    this.down.clear();
    await this.send("touchEnd");
  }

  /// The browser cancels every finger.
  async cancel() {
    this.down.clear();
    await this.send("touchCancel");
  }

  /// One finger, down at (x, y), dragged `dy` and lifted.
  async drag(x: number, y: number, dy = DRAG_PX) {
    await this.press([1, x, y]);
    await this.move({ 1: dy });
    await this.lift();
  }
}

/// Run `body` with fingers on `page`, every one lifted and the session
/// detached afterwards, whatever happens.
export async function withFingers(page: Page, body: (fingers: Fingers) => Promise<void>) {
  const cdp = await page.context().newCDPSession(page);
  const fingers = new Fingers(cdp);
  try {
    await body(fingers);
  } finally {
    if (fingers.anyDown) await fingers.cancel().catch(() => {});
    await cdp.detach();
  }
}

// Leave a room opened from a link without joining it: the x on the room's rail
// row on a wide screen, the x in the room's header on a narrow one. Whichever
// of them is on screen, and it must say what it does.
export const CLOSE_VIEWER_LABEL = "Close this room (you haven't joined)";

export async function closeViewer(page: Page) {
  const close = page.locator('[data-testid^="viewed-room-close"]:visible').first();
  await expect(close).toHaveAttribute("aria-label", CLOSE_VIEWER_LABEL);
  await close.click();
}
