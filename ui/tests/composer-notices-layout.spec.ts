import { test, expect, Locator, Page } from "@playwright/test";
import { openRoomWithComposer, settle, submitMessage } from "./example-room";
import { callRiverTest } from "./river-test";

// The notices that replace the message box, and a failed send shown above
// them, stand where the box stood: in the centred conversation column on a
// wide window, and 16px from each edge on a phone.

type Shown = { box: Locator; text: Locator; fontSize: string };
type Case = { name: string; prepare?: (page: Page) => Promise<void>; show: (page: Page) => Promise<void>; notices: (page: Page) => Shown[] };

const notice = (page: Page, testId: string, text: string | RegExp, fontSize = "14px"): Shown => {
  const box = page.getByTestId(testId);
  return { box, text: box.getByText(text), fontSize };
};

const becomePlainMember = async (page: Page) => {
  await callRiverTest(page, "makeSelfPlainMember");
  await settle(page);
};

/// A send that fails once `replaceComposer` has put a notice in the composer's place.
async function failSendBehind(page: Page, replaceComposer: () => Promise<void>) {
  await callRiverTest(page, "holdMessageSigning");
  await submitMessage(page, "never sent");
  await expect(page.getByTestId("message-composer-box")).toHaveAttribute("data-sending", "true");
  await replaceComposer();
  await expect(page.getByTestId("message-composer")).toHaveCount(0);
  await callRiverTest(page, "failNextMessageSign");
  await callRiverTest(page, "releaseMessageSigning");
}

const CASES: Case[] = [
  {
    name: "the sync error",
    show: (page) => callRiverTest(page, "showRoomSyncError", "Room not found", "The network has no such room", "NotFound", false),
    notices: (page) => [notice(page, "room-sync-error", "Room not found")],
  },
  {
    name: "the syncing notice",
    show: (page) => callRiverTest(page, "showRoomInitialSync"),
    notices: (page) => {
      const text = page.getByText("Syncing room state from the network.");
      return [{ box: text.locator(".."), text, fontSize: "14px" }];
    },
  },
  {
    name: "the missing key notice",
    show: (page) => callRiverTest(page, "makeRoomPrivateWithoutSecret"),
    notices: (page) => [{ box: page.getByTestId("missing-room-secret-notice"), text: page.getByTestId("missing-room-secret-notice"), fontSize: "14px" }],
  },
  {
    name: "the not-a-member notice",
    prepare: becomePlainMember,
    show: (page) => callRiverTest(page, "setSelfStanding", "not-member"),
    notices: (page) => [notice(page, "not-member-notice", "You're not a member of this room yet.")],
  },
  {
    name: "the banned notice and a failed send",
    prepare: becomePlainMember,
    show: (page) => failSendBehind(page, () => callRiverTest(page, "setSelfStanding", "banned")),
    notices: (page) => [
      { box: page.getByTestId("banned-notice"), text: page.getByTestId("banned-notice"), fontSize: "14px" },
      notice(page, "failed-send-notice", "never sent"),
      notice(page, "failed-send-notice", /^Not sent:/, "12px"),
    ],
  },
  {
    name: "the missing identity notice and an unattributed failed send",
    show: (page) => failSendBehind(page, () => callRiverTest(page, "setRoomIdentityAvailable", false)),
    notices: (page) => [
      { box: page.getByTestId("identity-unavailable-notice"), text: page.getByTestId("identity-unavailable-notice"), fontSize: "14px" },
      notice(page, "failed-send-notice", "A message written here could not be sent."),
    ],
  },
];

for (const { name, prepare, show, notices } of CASES) {
  test(`${name} lines up with the message box it replaces`, async ({ page }) => {
    await openRoomWithComposer(page);
    await prepare?.(page);

    // The box is gone once a notice shows, so measure it first.
    const viewport = page.viewportSize()!;
    const phone = viewport.width < 768;
    const expected = new Map<number, { x: number; width: number }>();
    for (const w of phone ? [viewport.width] : [1280, 1920]) {
      await page.setViewportSize({ width: w, height: viewport.height });
      await settle(page);
      const box = (await page.getByTestId("message-composer-box").boundingBox())!;
      expected.set(w, phone ? { x: 16, width: w - 32 } : box);
    }

    await show(page);
    for (const { box } of notices(page)) await expect(box).toBeVisible();
    await expect(page.getByTestId("message-composer")).toHaveCount(0);

    for (const [w, { x, width }] of expected) {
      await page.setViewportSize({ width: w, height: viewport.height });
      for (const { box, text, fontSize } of notices(page)) {
        await expect(async () => {
          const at = (await box.boundingBox())!;
          expect(Math.abs(at.x - x), `left edges at ${w}px`).toBeLessThanOrEqual(1);
          expect(Math.abs(at.width - width), `widths at ${w}px`).toBeLessThanOrEqual(1);
        }).toPass({ timeout: 5_000 });
        // The column must not enlarge the text.
        await expect(text).toHaveCSS("font-size", fontSize);
      }
    }
  });
}
