import { test, expect, Page } from "@playwright/test";
import { closeViewer, openRoomWithComposer, panicsOf, selectRoom, settle, waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";

// Viewing a public room replaces the open room's conversation and member list,
// and closing the viewer mounts new ones. What the old ones registered must go
// with them, and a write they had queued must find its signal gone and do
// nothing: in the release build a panic ends the whole app.

/// Count, from page load on, the scroll listeners and the resize and
/// intersection observers still attached to an element that has left the page.
async function watchLeaks(page: Page) {
  await page.addInitScript(() => {
    type Entry = { target: Node; what: string };
    const listeners = new Map<string, Entry>();
    const ids = new WeakMap<object, number>();
    let next = 0;
    const id = (o: object) => {
      if (!ids.has(o)) ids.set(o, next++);
      return ids.get(o)!;
    };
    const add = EventTarget.prototype.addEventListener;
    const remove = EventTarget.prototype.removeEventListener;
    const key = (t: EventTarget, type: string, fn: object) => `${id(t)}/${type}/${id(fn)}`;
    EventTarget.prototype.addEventListener = function (type: string, fn: any, opts?: any) {
      if (fn && this instanceof Element && type.startsWith("scroll")) {
        listeners.set(key(this, type, fn), { target: this, what: `${type} on #${this.id}` });
      }
      return add.call(this, type, fn, opts);
    };
    EventTarget.prototype.removeEventListener = function (type: string, fn: any, opts?: any) {
      if (fn && this instanceof Element) listeners.delete(key(this, type, fn));
      return remove.call(this, type, fn, opts);
    };
    const observed = new Map<object, Set<Element>>();
    for (const name of ["ResizeObserver", "IntersectionObserver"] as const) {
      const Native = (window as any)[name];
      (window as any)[name] = class extends Native {
        observe(target: Element, opts?: any) {
          if (!observed.has(this)) observed.set(this, new Set());
          observed.get(this)!.add(target);
          return super.observe(target, opts);
        }
        unobserve(target: Element) {
          observed.get(this)?.delete(target);
          return super.unobserve(target);
        }
        disconnect() {
          observed.delete(this);
          return super.disconnect();
        }
      };
    }
    (window as any).__leaks = () => {
      const out = [...listeners.values()].filter((l) => !l.target.isConnected).map((l) => l.what);
      for (const [observer, targets] of observed) {
        for (const t of targets) {
          if (!t.isConnected) out.push(`${Object.getPrototypeOf(observer.constructor).name} on #${t.id}`);
        }
      }
      return out.sort();
    };
    (window as any).__watchedHistory = () =>
      [...listeners.values()].filter((l) => (l.target as Element).id === "chat-scroll-container").length;
  });
}

const leaks = (page: Page): Promise<string[]> => page.evaluate(() => (window as any).__leaks());

async function viewPublicRoom(page: Page) {
  await callRiverTest(page, "viewRoom", "public");
  await expect(page.getByTestId("viewed-room-name")).toBeVisible();
  await expect(page.getByTestId("chat-scroll-container")).toHaveCount(0);
}

test("opening and closing a public room leaves nothing behind, and keeps the draft", async ({ page }) => {
  const panics = panicsOf(page);
  await watchLeaks(page);
  await openRoomWithComposer(page);
  await page.getByTestId("message-input").fill("half a thought");
  const watching = () => page.evaluate(() => (window as any).__watchedHistory());
  await expect.poll(watching, { message: "premise: the history is listened to" }).toBeGreaterThan(0);
  const atFirst = await watching();

  for (let i = 0; i < 20; i++) {
    await callRiverTest(page, "appendMessage", `before view ${i}`);
    await viewPublicRoom(page);
    await callRiverTest(page, "appendMessage", `during view ${i}`);
    await closeViewer(page);
    await expect(page.getByTestId("chat-scroll-container")).toBeVisible();
  }
  await settle(page);

  expect([...new Set(await leaks(page))]).toEqual([]);
  // The mounted history is still listened to, once.
  expect(await watching()).toBe(atFirst);
  await expect(page.getByTestId("message-input")).toHaveValue("half a thought");
  expect(panics).toEqual([]);
});

// A click handled while the viewer's opening is still queued: both writes are
// deferred, so the click's runs after the conversation has gone. A page busy
// enough to queue two clicks does this; one script turn does it every time.
for (const [control, width] of [
  ["room-description-toggle", 390],
  ["reaction-chip", 1280],
  ["member-search-toggle", 1280],
] as const) {
  test(`a click on ${control} as a public room opens does not crash the app`, { tag: "@chromium-only" }, async ({ page }) => {
    const panics = panicsOf(page);
    await page.setViewportSize({ width, height: 844 });
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Public Discussion Room");
    await expect(page.getByTestId(control).first()).toBeVisible();
    await settle(page);

    await page.evaluate((testId) => {
      const control = document.querySelector<HTMLElement>(`[data-testid="${testId}"]`)!;
      (window as any).__riverTest.viewRoom("public");
      control.click();
    }, control);

    await expect(page.getByTestId("viewed-room-name")).toBeVisible();
    await settle(page);
    expect(panics).toEqual([]);
    // Still alive: the viewer closes and the room comes back.
    await closeViewer(page);
    await expect(page.getByTestId("chat-scroll-container")).toBeVisible();
    expect(panics).toEqual([]);
  });
}
