import { test, expect, Locator, Page } from "@playwright/test";
import { waitForApp, selectRoom } from "./example-room";
import {
  nonSelfMemberRows,
  openMemberInfoForFirstNonSelf,
  openShareInvitePicker,
  pickerHeading,
} from "./invite-picker";
import { callRiverTest } from "./river-test";

// Smoke test for the redesigned invite-via-DM picker (PR for #252 v2,
// structured-Invite variant).
//
// What changed:
//
//   * Old picker: list of candidate-room rows; clicking one pasted an
//     invite URL into DM_DRAFT and opened the DM thread modal.
//   * New picker: room dropdown (radio-style rows) + a personal-message
//     textarea + a single "Send invite" button. Sends a structured
//     `DirectMessageBody::Invite` DM directly; no URL paste, no
//     thread-modal hand-off.
//
// We can't easily exercise the end-to-end "send → recipient sees card →
// click Accept → modal opens" path under `no-sync` (the chat delegate
// isn't running, so the outbound-DM save fails and we don't fully verify
// the recipient render path). What we CAN verify here is the picker's
// new visible structure: the header text, the candidate row, the
// personal-message textarea, and the Send button being enabled only
// after a room is selected.

// Open the picker for `row`'s member and return the nickname in its title
// ("Invite <name> to another room").
async function openPickerAndReadTitle(page: Page, row: Locator): Promise<string> {
  await row.click();
  await openShareInvitePicker(page);

  const headingText = ((await pickerHeading(page).textContent()) || "").trim();
  const match = headingText.match(/^Invite (.+) to another room$/);
  expect(match, `picker header didn't match the expected format: "${headingText}"`).not.toBeNull();
  return match![1];
}

// Dismiss the picker, then the member-info modal behind it, leaving the
// member list interactable again.
async function closePickerAndMemberInfo(page: Page) {
  await page.getByRole("button", { name: /close picker/i }).click();
  await expect(pickerHeading(page)).toHaveCount(0);

  await page.getByTestId("member-info-close-button").click();
  await expect(
    page.getByRole("heading", { name: /^Member Info$/ }),
  ).toHaveCount(0);
}

// Read the destination-room names from the picker's candidate rows.
// Each candidate row is a button with aria-label
// "Select room <name> as the invite destination".
async function readCandidateRoomNames(page: Page): Promise<string[]> {
  const rows = page.locator('button[aria-label^="Select room"]');
  const count = await rows.count();
  const names: string[] = [];
  for (let i = 0; i < count; i++) {
    const aria = (await rows.nth(i).getAttribute("aria-label")) || "";
    const m = aria.match(/^Select room (.+) as the invite destination$/);
    if (m) names.push(m[1]);
  }
  return names;
}

// Select the first destination room and return its name.
async function pickFirstCandidate(page: Page): Promise<string> {
  const row = page.locator('button[aria-label^="Select room"]').first();
  const aria = (await row.getAttribute("aria-label")) || "";
  const name = aria.match(/^Select room (.+) as the invite destination$/)?.[1];
  expect(name, `unexpected candidate label "${aria}"`).toBeTruthy();
  await row.click();
  await expect(row).toHaveAttribute("aria-pressed", "true");
  return name!;
}

const sendButton = (page: Page) => page.getByRole("button", { name: /^send invite$/i });

test.describe("Invite-via-DM picker (structured-Invite variant)", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("opens a composer with room dropdown, personal-message field, and Send button", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForApp(page);

    await openMemberInfoForFirstNonSelf(page);
    await openShareInvitePicker(page);

    // Personal-message textarea is present.
    const textarea = page.locator("textarea").first();
    await expect(textarea).toBeVisible();

    // The Send button starts disabled until a room is picked.
    const send = sendButton(page);
    await expect(send).toBeVisible();
    await expect(send).toBeDisabled();

    // Selecting a candidate row enables the Send button. Candidate rows
    // carry aria-pressed; before selection none are pressed.
    const candidateRow = page
      .locator('button[aria-label^="Select room"]')
      .first();
    await expect(candidateRow).toHaveAttribute("aria-pressed", "false");

    await candidateRow.click();
    await expect(candidateRow).toHaveAttribute("aria-pressed", "true");
    await expect(send).toBeEnabled();

    // Typing in the personal-message textarea is reflected.
    await textarea.fill("Want to join us?");
    await expect(textarea).toHaveValue("Want to join us?");
  });

  test("close button dismisses the picker", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);

    await openMemberInfoForFirstNonSelf(page);
    await openShareInvitePicker(page);

    const closeButton = page.getByRole("button", { name: /close picker/i });
    await expect(closeButton).toBeVisible();
    await closeButton.click();

    // After close the picker header is gone.
    await expect(pickerHeading(page)).toHaveCount(0);
  });

  // Regression test for Ivvor's 2026-05-20 report: inviting several
  // members one after another via "Share invite" showed the *previous*
  // invitee's name in the "Invite <X> to another room" title. Root
  // cause: the picker's `peer_label` was a `use_memo` that only
  // subscribed to ROOMS, so reopening it for a different peer returned
  // the stale cached name. This test opens the picker for two different
  // members in succession and asserts the title tracks the current one.
  test("title tracks the current member when the picker is reopened (regression: Ivvor 2026-05-20)", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForApp(page);

    await selectRoom(page, "Team Chat Room");

    // Two different non-self member rows — each row is a distinct member.
    const nonSelf = nonSelfMemberRows(page);
    await expect(
      nonSelf.nth(1),
      "Team Chat Room lists at least two members other than the local user",
    ).toBeVisible({ timeout: 5_000 });
    // The name span alone: the row also holds the avatar's initials.
    const textA = ((await nonSelf.nth(0).getByTestId("member-name").textContent()) || "").trim();
    const textB = ((await nonSelf.nth(1).getByTestId("member-name").textContent()) || "").trim();

    // First invite: open the picker for member A.
    const titleA = await openPickerAndReadTitle(page, nonSelf.nth(0));
    await closePickerAndMemberInfo(page);

    // Second invite: reopen the picker for member B. Before the fix the
    // title still read member A's name here.
    const titleB = await openPickerAndReadTitle(page, nonSelf.nth(1));

    // The picker title is the member's nickname, followed by their member-ID
    // tag when another member's name looks the same (#1213); a member row's
    // name span holds the bare nickname, so each title starts with its own
    // member's row text. These assertions pin each title to the member it
    // was opened for: with the bug, titleB held member A's name and
    // `titleB.startsWith(textB)` was false. (A title can't start with a
    // *different* member's nickname unless one nickname is a PREFIX of
    // another. Since #494 the fixture deliberately contains two confusable
    // names, but `confusable_variant` substitutes a character rather than
    // appending, so they are the same length and neither is a prefix of the
    // other; this still implicitly proves titleA != titleB.)
    expect(titleA.length).toBeGreaterThan(0);
    expect(textA.length, "premise: member A's row has a name").toBeGreaterThan(0);
    expect(textB.length, "premise: member B's row has a name").toBeGreaterThan(0);
    expect(titleA.startsWith(textA)).toBeTruthy();
    expect(titleB.startsWith(textB)).toBeTruthy();
  });

  // Regression test for the second half of the same fix: `candidates`
  // was also a `use_memo` capturing `current_room` as a plain value, so
  // reopening the picker from a *different* current room kept showing
  // the previous room's candidate list. This switches the current room
  // between two opens and asserts the candidate list follows.
  test("candidate room list tracks the current room when the picker is reopened", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForApp(page);

    // First open: picker launched from "Team Chat Room".
    await selectRoom(page, "Team Chat Room");
    await expect(
      nonSelfMemberRows(page).first(),
      "Team Chat Room lists a member other than the local user",
    ).toBeVisible({ timeout: 5_000 });
    await openPickerAndReadTitle(page, nonSelfMemberRows(page).first());
    const candidatesFromTeamChat = await readCandidateRoomNames(page);
    await closePickerAndMemberInfo(page);

    // Switch the current room. Member keys are per-room, so the first
    // member row's data-testid changes when the room switches — wait for
    // that before reading the new room's member list (avoids racing the
    // re-render and reading the old room's rows).
    const memberItems = page
      .getByTestId("member-list")
      .locator('[data-testid^="member-item-"]');
    await expect(memberItems.first()).toBeVisible({ timeout: 5_000 });
    const firstMemberTestId = await memberItems.first().getAttribute("data-testid");
    expect(firstMemberTestId).toBeTruthy();
    await selectRoom(page, "Your Private Room");
    await expect(memberItems.first()).not.toHaveAttribute(
      "data-testid",
      firstMemberTestId ?? "",
    );

    await expect(
      nonSelfMemberRows(page).first(),
      "Your Private Room lists a member other than the local user",
    ).toBeVisible({ timeout: 5_000 });
    await openPickerAndReadTitle(page, nonSelfMemberRows(page).first());
    const candidatesFromPrivateRoom = await readCandidateRoomNames(page);

    // The candidate list excludes the *current* room and includes every
    // other room. So "Team Chat Room" must appear only in the second
    // list, and "Your Private Room" only in the first. With the stale
    // memo, the second list still equalled the first.
    expect(candidatesFromTeamChat).toContain("Your Private Room");
    expect(candidatesFromTeamChat).not.toContain("Team Chat Room");
    expect(candidatesFromPrivateRoom).toContain("Team Chat Room");
    expect(candidatesFromPrivateRoom).not.toContain("Your Private Room");
    // Belt-and-suspenders, independent of the specific room names: the
    // two candidate lists must differ once the current room changed.
    expect(candidatesFromPrivateRoom).not.toEqual(candidatesFromTeamChat);
  });

  // A sent invitation is reported in the app toast; the picker and the
  // member-info modal close. The picker's own success banner never rendered,
  // because the same deferred write that set it closed the picker.
  test("a sent invitation is reported in the app toast", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    await openMemberInfoForFirstNonSelf(page);
    await openShareInvitePicker(page);

    const roomName = await pickFirstCandidate(page);
    await sendButton(page).click();

    await expect(page.getByTestId("toast-message")).toHaveText(`Invitation to "${roomName}" sent`, {
      timeout: 15_000,
    });
    await expect(pickerHeading(page)).toHaveCount(0);
    await expect(page.getByTestId("member-info-modal")).toHaveCount(0);
  });

  test("rapid Send invite activations deliver one invitation", { tag: "@chromium-only" }, async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    await openMemberInfoForFirstNonSelf(page);
    await page.getByTestId("member-info-dm-button").click();
    const cards = page.getByTestId("dm-sent-invite-card");
    await expect(cards).toHaveCount(0);
    await page.getByTestId("dm-thread-share-invite-button").click();
    const roomName = await pickFirstCandidate(page);
    await callRiverTest(page, "holdInviteSends");

    const send = sendButton(page);
    await expect(send).toBeEnabled();
    // Both activations reach the live button before its deferred disabled
    // render. Playwright's ordinary second click would wait for re-enablement.
    await send.evaluate((button: HTMLButtonElement) => {
      button.click();
      button.click();
    });
    await expect(send).toBeDisabled();
    const footer = send.locator("..");
    await expect(footer).toHaveText("Send invite");
    await expect(footer.locator(".animate-spin")).toHaveCount(0);

    await callRiverTest(page, "releaseInviteSends");
    await expect(page.getByTestId("toast-message")).toHaveText(`Invitation to "${roomName}" sent`, {
      timeout: 15_000,
    });
    await expect(pickerHeading(page)).toHaveCount(0);
    await expect(cards).toHaveCount(1);
  });

  test("a failed invite enables retry in the open picker", { tag: "@chromium-only" }, async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    // The example identity only observes this room and cannot send a DM in it.
    await selectRoom(page, "Public Discussion Room");
    await nonSelfMemberRows(page).first().click();
    await openShareInvitePicker(page);
    await pickFirstCandidate(page);
    const send = sendButton(page);
    await send.click();
    const error = page.getByText(/not currently in this room's member list/);
    await expect(error).toBeVisible();
    await expect(send).toBeEnabled();

    await callRiverTest(page, "holdInviteSends");
    await send.click();
    await expect(send).toBeDisabled();
    await expect(error).toHaveCount(0);
    await callRiverTest(page, "releaseInviteSends");
    await expect(error).toBeVisible();
    await expect(send).toBeEnabled();
  });

  // A send still running when the picker's watchdog gives up used to complete
  // in silence. It is reported, and it closes nothing the user has opened
  // since: here the picker, reopened from the member-info modal.
  test("a send that completes after the watchdog closed the picker is still reported", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForApp(page);
    await callRiverTest(page, "setInvitePickerWatchdogMs", 2_000);
    await callRiverTest(page, "holdInviteSends");
    await openMemberInfoForFirstNonSelf(page);
    await openShareInvitePicker(page);

    const roomName = await pickFirstCandidate(page);
    await sendButton(page).click();
    await expect(sendButton(page)).toBeDisabled();

    // The watchdog closes the picker, saying nothing.
    await expect(pickerHeading(page)).toHaveCount(0, { timeout: 5_000 });
    await expect(page.getByTestId("toast")).toHaveCount(0);

    await openShareInvitePicker(page);
    await callRiverTest(page, "releaseInviteSends");

    await expect(page.getByTestId("toast-message")).toHaveText(`Invitation to "${roomName}" sent`, {
      timeout: 15_000,
    });
    await expect(pickerHeading(page), "a late completion must not close a newer picker").toBeVisible();
    await expect(page.getByTestId("member-info-modal")).toBeVisible();
  });

  // Regression test for the per-open state reset (the `use_effect`): a
  // room selected in one picker session must NOT remain selected when
  // the picker is reopened for a different member. Before the reset, a
  // stale `selected_room` left the Send button armed for a destination
  // the user never picked this session (Codex P2 on PR #291).
  test("a room selected in one session does not stay selected on reopen", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForApp(page);

    await selectRoom(page, "Team Chat Room");
    const nonSelf = nonSelfMemberRows(page);
    await expect(
      nonSelf.nth(1),
      "Team Chat Room lists at least two members other than the local user",
    ).toBeVisible({ timeout: 5_000 });

    // First session: open the picker, pick a candidate room.
    await openPickerAndReadTitle(page, nonSelf.nth(0));
    const firstCandidate = page
      .locator('button[aria-label^="Select room"]')
      .first();
    await firstCandidate.click();
    await expect(firstCandidate).toHaveAttribute("aria-pressed", "true");
    await expect(sendButton(page)).toBeEnabled();
    await closePickerAndMemberInfo(page);

    // Second session: reopen for a different member. No candidate row
    // should be pre-selected and Send must start disabled.
    await openPickerAndReadTitle(page, nonSelf.nth(1));
    await expect(
      page.locator('button[aria-label^="Select room"][aria-pressed="true"]'),
    ).toHaveCount(0);
    await expect(sendButton(page)).toBeDisabled();
  });
});
