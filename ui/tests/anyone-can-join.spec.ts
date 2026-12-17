import { test, expect, Page, Locator } from "@playwright/test";
import { waitForApp, selectListedRoom } from "./example-room";
import { callRiverTest } from "./river-test";

// "Anyone can join" is the owner's one control for open admission
// (public_admission, proof-of-work joining). Create modal: off by default,
// hidden for a private room, asks before opening. Edit modal: owners of public
// rooms only; opening and closing both ask first.
//
// The controls that OPEN a room exist in a build with the `open-admission-ui`
// feature, which is a default feature, so published builds have it. CI serves a
// bundle built with only `example-data,no-sync` (the release feature set plus
// fixtures) and sets RIVER_EXPECT_OPEN_ADMISSION_UI=1, so a bundle without it
// fails the ON cases instead of skipping them. Against a `--no-default-features`
// bundle the ON cases skip and the "gated-off build" case runs.

const EXPECT_OPEN_UI = process.env.RIVER_EXPECT_OPEN_ADMISSION_UI === "1";

test.describe("Anyone can join", { tag: "@chromium-only" }, () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  async function openUi(page: Page): Promise<boolean> {
    await page.waitForFunction(() => typeof (window as any).__riverTest?.openAdmissionUi === "function");
    return (await callRiverTest(page, "openAdmissionUi")) === true;
  }

  // For the cases that need the open controls.
  async function needOpenUi(page: Page) {
    const on = await openUi(page);
    if (EXPECT_OPEN_UI) expect(on, "CI expects a build with open-admission-ui").toBe(true);
    else test.skip(!on, "build without open-admission-ui");
  }

  async function start(page: Page) {
    await page.goto("/");
    await waitForApp(page);
    await page.waitForFunction(() => typeof (window as any).__riverTest?.currentRoomAdmission === "function");
  }

  async function openCreate(page: Page) {
    await page.getByTestId("create-room-button").click();
    await expect(page.getByTestId("create-room-modal")).toBeVisible({ timeout: 10_000 });
  }

  async function createRoom(page: Page, name: string, opts: { anyone?: boolean; priv?: boolean }) {
    await openCreate(page);
    await page.getByTestId("create-room-name-input").fill(name);
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    if (opts.priv) await page.getByTestId("create-room-private-checkbox").check();
    if (opts.anyone) await page.getByTestId("create-room-anyone-can-join-checkbox").check();
    await page.getByTestId("create-room-submit-button").click();
    if (opts.anyone) await page.getByTestId("create-room-anyone-can-join-confirm-button").click();
    await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
    await expect(page.getByRole("heading", { name })).toBeVisible({ timeout: 10_000 });
  }

  // Lets work queued in the page run, so "nothing was written" is a real check
  // (a write that is still on its way would pass an immediate snapshot).
  const settle = (page: Page) => page.evaluate(() => new Promise((r) => setTimeout(r, 400)));

  const admission = async (page: Page) => JSON.parse(await callRiverTest(page, "currentRoomAdmission"));

  async function openEdit(page: Page) {
    await page.getByTestId("room-title-button").click();
    await expect(page.getByTestId("edit-room-modal")).toBeVisible({ timeout: 5_000 });
  }

  test("create modal: off by default, hidden and reset by Private", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await openCreate(page);
    const box = page.getByTestId("create-room-anyone-can-join-checkbox");
    await expect(box).toBeVisible();
    await expect(box).not.toBeChecked();
    await expect(page.getByTestId("create-room-anyone-can-join-warning")).toHaveCount(0);

    await box.check();
    await expect(page.getByTestId("create-room-anyone-can-join-warning")).toBeVisible();

    await page.getByTestId("create-room-private-checkbox").check();
    await expect(box).toHaveCount(0);
    await page.getByTestId("create-room-private-checkbox").uncheck();
    await expect(box).toBeVisible();
    await expect(box).not.toBeChecked();
  });

  test("cancelling the create modal drops the choice", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await openCreate(page);
    await page.getByTestId("create-room-anyone-can-join-checkbox").check();
    await page.getByTestId("create-room-cancel-button").click();
    await openCreate(page);
    await expect(page.getByTestId("create-room-anyone-can-join-checkbox")).not.toBeChecked();
  });

  test("a room created with it off has no policy; with it on (after confirming), the defaults", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await createRoom(page, "Closed Room", {});
    expect(await admission(page)).toBeNull();

    // Ticking is not enough: the owner is asked first, and can go back.
    await openCreate(page);
    await page.getByTestId("create-room-name-input").fill("Open Room");
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await page.getByTestId("create-room-anyone-can-join-checkbox").check();
    await page.getByTestId("create-room-submit-button").click();
    const confirm = page.getByTestId("create-room-anyone-can-join-confirm");
    await expect(confirm).toBeVisible();
    await expect(confirm).toContainText("spam");
    await page.getByTestId("create-room-anyone-can-join-back-button").click();
    await expect(confirm).toHaveCount(0);
    await expect(page.getByTestId("create-room-modal")).toBeVisible();
    await page.getByTestId("create-room-submit-button").click();
    await page.getByTestId("create-room-anyone-can-join-confirm-button").click();
    await expect(page.getByRole("heading", { name: "Open Room" })).toBeVisible({ timeout: 10_000 });

    const p = await admission(page);
    expect(p).toMatchObject({ listed: false, max_provisional: 8, max_provisional_bans: 16 });
    expect(p.max_provisional_messages).toBe(10); // 10% of the default 100-message window
    expect(p.pow.difficulty_bits).toBe(20);
    expect(await callRiverTest(page, "currentRoomMaxUserBans")).toBe(100);
  });

  // Two clicks in one task, before the page can re-render: the second must be
  // ignored by the handler itself (a disabled attribute is not there yet).
  const clickTwice = (locator: Locator) =>
    locator.evaluate((el) => {
      (el as HTMLElement).click();
      (el as HTMLElement).click();
    });

  test("the create confirm follows the footer's gates, and two clicks make one room", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await openCreate(page);
    const name = page.getByTestId("create-room-name-input");
    const nickname = page.getByTestId("create-room-nickname-input");
    await name.fill("Double Click Room");
    await nickname.fill("Owner");
    await page.getByTestId("create-room-anyone-can-join-checkbox").check();
    await page.getByTestId("create-room-submit-button").click();
    const confirm = page.getByTestId("create-room-anyone-can-join-confirm-button");
    await expect(confirm).toBeEnabled();
    // Each of the footer's gates disables the confirm too.
    await nickname.fill("N".repeat(51)); // over the nickname limit
    await expect(confirm).toBeDisabled();
    await nickname.fill("\u{1F600}"); // an emoji nickname
    await expect(confirm).toBeDisabled();
    await nickname.fill("Owner");
    await name.fill(""); // no room name
    await expect(confirm).toBeDisabled();
    await name.fill("Double Click Room");
    await expect(confirm).toBeEnabled();
    await clickTwice(confirm);
    await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
    await expect(page.getByTestId("room-list").getByRole("button", { name: "Double Click Room" })).toHaveCount(1);
  });

  test("two clicks on Create make one room", async ({ page }) => {
    await start(page);
    await openCreate(page);
    await page.getByTestId("create-room-name-input").fill("Twice Room");
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await clickTwice(page.getByTestId("create-room-submit-button"));
    await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
    await expect(page.getByTestId("room-list").getByRole("button", { name: "Twice Room" })).toHaveCount(1);
  });

  test("ticking it and then Private creates a room with no policy", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await openCreate(page);
    await page.getByTestId("create-room-name-input").fill("Ticked Then Private");
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await page.getByTestId("create-room-anyone-can-join-checkbox").check();
    await page.getByTestId("create-room-private-checkbox").check();
    await page.getByTestId("create-room-submit-button").click();
    await expect(page.getByTestId("create-room-anyone-can-join-confirm")).toHaveCount(0);
    await expect(page.getByRole("heading", { name: "Ticked Then Private" })).toBeVisible({ timeout: 10_000 });
    expect(await admission(page)).toBeNull();
  });

  test("edit modal: turn on and off, each after confirming", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await createRoom(page, "Edit Me", {});
    await openEdit(page);
    const box = page.getByTestId("edit-room-anyone-can-join-checkbox");
    const confirm = page.getByTestId("edit-room-anyone-can-join-confirm");
    await expect(box).toBeVisible();
    // The release build's owner of a public room sees the control with this label.
    await expect(page.getByTestId("edit-room-modal")).toContainText("Anyone can join (needs moderation)");
    await expect(box).not.toBeChecked();
    expect(await admission(page)).toBeNull(); // rendering wrote nothing

    // On: asked first; cancel changes nothing.
    await box.click();
    await expect(confirm).toContainText("spam");
    expect(await admission(page)).toBeNull();
    await page.getByTestId("edit-room-anyone-can-join-cancel-button").click();
    await expect(confirm).toHaveCount(0);
    await expect(box).not.toBeChecked();
    await settle(page);
    expect(await admission(page)).toBeNull();

    await box.click();
    await page.getByTestId("edit-room-anyone-can-join-confirm-button").click();
    await expect(box).toBeChecked();
    await expect.poll(async () => (await admission(page))?.max_provisional).toBe(8);
    expect(await callRiverTest(page, "currentRoomMaxUserBans")).toBe(100);
    // The Max User Bans field shows the raised value, not its old one.
    await expect(
      page.getByTestId("edit-room-modal").locator("div.mb-4", { hasText: "Max User Bans" }).locator("input"),
    ).toHaveValue("100");

    // Off: asked first; cancel keeps the policy.
    await box.click();
    await expect(confirm).toBeVisible();
    // What closing does, as the room does it (provisional.rs P0): the open members,
    // their messages and the provisional bans go; full members keep theirs.
    await expect(confirm).toContainText("removes the newcomers (people who joined without an invitation and have not been sponsored), their messages and the bans on newcomers");
    await expect(confirm).toContainText("Full members keep their rights");
    expect((await admission(page))?.max_provisional).toBe(8);
    await page.getByTestId("edit-room-anyone-can-join-cancel-button").click();
    await expect(confirm).toHaveCount(0);
    await expect(box).toBeChecked();
    await settle(page);
    expect((await admission(page))?.max_provisional).toBe(8);

    await box.click();
    await page.getByTestId("edit-room-anyone-can-join-confirm-button").click();
    await expect.poll(async () => await admission(page)).toBeNull();
    await expect(box).not.toBeChecked();
  });

  test("a field edit followed at once by the checkbox keeps both", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await createRoom(page, "Both Edits", {});
    await openEdit(page);
    const field = page
      .getByTestId("edit-room-modal")
      .locator("div.mb-4", { hasText: "Max Recent Messages" })
      .locator("input");
    await field.fill("120");
    // Clicking the box blurs the field (its change event) and then clicks.
    await page.getByTestId("edit-room-anyone-can-join-checkbox").click();
    await page.getByTestId("edit-room-anyone-can-join-confirm-button").click();
    await expect.poll(async () => (await admission(page))?.max_provisional).toBe(8);
    await expect.poll(async () => await callRiverTest(page, "roomConfigValue", "Both Edits", "max_recent_messages")).toBe(120);
  });

  test("edit modal: not shown for a private room", async ({ page }) => {
    await start(page);
    await createRoom(page, "Secret Edit", { priv: true });
    await openEdit(page);
    // Positive control: the details modal really rendered its contents.
    await expect(page.getByTestId("room-public-key-input")).toBeVisible();
    await expect(page.getByTestId("edit-room-anyone-can-join-checkbox")).toHaveCount(0);
  });

  test("edit modal: not shown for a room you are only a member of", async ({ page }) => {
    await start(page);
    await selectListedRoom(page, "Team Chat Room");
    await openEdit(page);
    // Positive control: the details modal really rendered its contents.
    await expect(page.getByTestId("room-public-key-input")).toBeVisible();
    await expect(page.getByTestId("edit-room-anyone-can-join-checkbox")).toHaveCount(0);
  });

  test("a gated-off build (no open-admission-ui) offers no way to open, but can close", async ({ page }) => {
    await start(page);
    test.skip(await openUi(page), "build with open-admission-ui");
    expect(EXPECT_OPEN_UI, "CI expects the release build, which has open-admission-ui").toBe(false);
    await openCreate(page);
    await expect(page.getByTestId("create-room-anyone-can-join-checkbox")).toHaveCount(0);
    await page.getByTestId("create-room-cancel-button").click();

    await createRoom(page, "Closed Here", {});
    await openEdit(page);
    await expect(page.getByTestId("edit-room-anyone-can-join-checkbox")).toHaveCount(0);
    await page.mouse.click(5, 5); // the backdrop closes the modal
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);

    // A room opened elsewhere (riverctl) shows the control ticked, and closing works.
    await createRoom(page, "Opened By Cli", {});
    expect(await callRiverTest(page, "openCurrentRoomAsOwner")).toBe(true);
    await openEdit(page);
    const box = page.getByTestId("edit-room-anyone-can-join-checkbox");
    await expect(box).toBeChecked();
    await box.click();
    await page.getByTestId("edit-room-anyone-can-join-confirm-button").click();
    await expect.poll(async () => await admission(page)).toBeNull();
  });

  test("create modal: List in Discover is hidden until Anyone can join, resets on off/Private, and persists", async ({ page }) => {
    await start(page);
    await needOpenUi(page);
    await openCreate(page);

    const anyone = page.getByTestId("create-room-anyone-can-join-checkbox");
    const discover = page.getByTestId("create-room-list-in-discover-checkbox");
    const note = page.getByTestId("create-room-list-in-discover-note");

    await expect(discover).toHaveCount(0);
    await anyone.check();
    await expect(discover).toBeVisible();
    await expect(discover).not.toBeChecked();
    await expect(note).toBeVisible();
    await expect(note).toContainText("River Lobby");
    await expect(note).toContainText("Atlas");
    expect(await note.textContent()).not.toContain("\u2014");

    // Unchecking Anyone can join hides and resets List in Discover.
    await discover.check();
    await expect(discover).toBeChecked();
    await anyone.uncheck();
    await expect(discover).toHaveCount(0);
    await anyone.check();
    await expect(discover).not.toBeChecked();

    // Ticking Private hides and resets both.
    await discover.check();
    await page.getByTestId("create-room-private-checkbox").check();
    await expect(discover).toHaveCount(0);
    await page.getByTestId("create-room-private-checkbox").uncheck();
    await expect(anyone).not.toBeChecked();
    await expect(discover).toHaveCount(0);

    // Create a room with both checked and verify persistence in contract config and edit modal.
    await page.getByTestId("create-room-name-input").fill("Listed Room");
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await anyone.check();
    await discover.check();
    await page.getByTestId("create-room-submit-button").click();
    await page.getByTestId("create-room-anyone-can-join-confirm-button").click();
    await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
    await expect(page.getByRole("heading", { name: "Listed Room" })).toBeVisible({ timeout: 10_000 });

    await expect.poll(async () => (await admission(page))?.listed).toBe(true);
    await openEdit(page);
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).toBeChecked();
  });

  test("edit modal: List in Discover toggles immediately, stays hidden when closed/private/member, and resets when Anyone can join turns off", async ({ page }) => {
    await start(page);
    await needOpenUi(page);

    // Private room and member-only room never show List in Discover.
    await createRoom(page, "Private No Discover", { priv: true });
    await openEdit(page);
    await expect(page.getByTestId("room-public-key-input")).toBeVisible();
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).toHaveCount(0);
    await page.mouse.click(5, 5);
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);

    await selectListedRoom(page, "Team Chat Room");
    await openEdit(page);
    await expect(page.getByTestId("room-public-key-input")).toBeVisible();
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).toHaveCount(0);
    await page.mouse.click(5, 5);
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);

    // Public closed room hides it; opening Anyone can join shows it unchecked; toggling applies immediately.
    await createRoom(page, "Toggle Discover", {});
    await openEdit(page);
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).toHaveCount(0);

    await page.getByTestId("edit-room-anyone-can-join-checkbox").click();
    await page.getByTestId("edit-room-anyone-can-join-confirm-button").click();
    await expect.poll(async () => (await admission(page))?.listed).toBe(false);

    const discover = page.getByTestId("edit-room-list-in-discover-checkbox");
    const note = page.getByTestId("edit-room-list-in-discover-note");
    await expect(discover).toBeVisible();
    await expect(discover).not.toBeChecked();
    await expect(note).toContainText("River Lobby");
    await expect(note).toContainText("Atlas");
    expect(await note.textContent()).not.toContain("\u2014");

    await discover.click();
    await expect.poll(async () => (await admission(page))?.listed).toBe(true);
    await expect(discover).toBeChecked();

    // Reopening the edit modal preserves the persisted state.
    await page.mouse.click(5, 5);
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await openEdit(page);
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).toBeChecked();

    // Toggling back off persists listed=false immediately.
    await page.getByTestId("edit-room-list-in-discover-checkbox").click();
    await expect.poll(async () => (await admission(page))?.listed).toBe(false);
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).not.toBeChecked();

    // Turn back on, then turn Anyone can join off: policy is removed (listed forced off), and re-enabling starts false.
    await page.getByTestId("edit-room-list-in-discover-checkbox").click();
    await expect.poll(async () => (await admission(page))?.listed).toBe(true);
    await page.getByTestId("edit-room-anyone-can-join-checkbox").click();
    await page.getByTestId("edit-room-anyone-can-join-confirm-button").click();
    await expect.poll(async () => await admission(page)).toBeNull();
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).toHaveCount(0);

    await page.getByTestId("edit-room-anyone-can-join-checkbox").click();
    await page.getByTestId("edit-room-anyone-can-join-confirm-button").click();
    await expect.poll(async () => (await admission(page))?.listed).toBe(false);
    await expect(page.getByTestId("edit-room-list-in-discover-checkbox")).not.toBeChecked();
  });
});
