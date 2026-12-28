import { expect, test } from "@playwright/test";
import { selectRoom, waitForApp } from "./example-room";

// freenet/river#1213. The example data seeds an impostor whose name folds onto
// another member's, so every example room has a colliding pair that carries
// member-ID tags.
test.describe("Member-ID tags on colliding names", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("a tag does not change the height of its author line", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    for (const room of ["Team Chat Room", "Your Private Room"]) {
      await selectRoom(page, room);
      await expect(page.getByTestId("message-author-id-tag").first()).toBeVisible();
      // Like with like: each tagged header is measured with its tag and again
      // with the tag taken out, so only the tag can make a difference. A
      // taller line moved every later message by a fraction of a pixel and
      // broke reply-jump alignment (#1213).
      const diffs = await page.getByTestId("message-group-header").evaluateAll((headers) =>
        headers
          .filter((h) => h.querySelector('[data-testid="message-author-id-tag"]'))
          .map((h) => {
            const tag = h.querySelector('[data-testid="message-author-id-tag"]')!;
            // The tag's own box in the header row (its wrapper when it has one).
            const box = tag.parentElement === h ? tag : tag.parentElement!;
            const withTag = h.getBoundingClientRect().height;
            const marker = document.createComment("tag");
            box.replaceWith(marker);
            const without = h.getBoundingClientRect().height;
            marker.replaceWith(box);
            return { withTag, without };
          }),
      );
      expect(diffs.length, `${room}: premise, a tagged author line`).toBeGreaterThan(0);
      for (const d of diffs) expect(d.withTag, room).toBe(d.without);
    }
  });

  test("the tag is muted text, with no warning mark", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Team Chat Room");
    const tag = page.getByTestId("member-list-id-tag").first();
    await expect(tag).toBeVisible();
    await expect(tag).toHaveText(/^ · [A-Z2-7]{4,}$/);
    await expect(tag).toHaveClass(/text-text-muted/);
  });

  test("another member's name is refused with the reason, and your own name is kept", async ({
    page,
  }) => {
    await page.goto("/");
    await waitForApp(page);
    await selectRoom(page, "Team Chat Room");
    const list = page.getByTestId("member-list");
    const other = list
      .locator('[data-testid^="member-item-"]', { hasNot: page.getByTestId("member-list-self") })
      .first();
    const otherName = ((await other.getByTestId("member-name").textContent()) ?? "").trim();
    expect(otherName.length).toBeGreaterThan(0);
    const self = list.locator('[data-testid^="member-item-"]', {
      has: page.getByTestId("member-list-self"),
    });
    const ownName = ((await self.getByTestId("member-name").textContent()) ?? "").trim();
    await self.locator("button").first().click();
    const input = page.locator("#member-info-nickname-input");
    await expect(input).toBeVisible();
    const error = page.getByTestId("nickname-taken-error");
    const reason =
      "Someone in this room already uses this name, or one that looks the same. Choose a different name.";
    // Case, spaces and punctuation do not make it another name.
    for (const taken of [otherName.toUpperCase(), otherName.split("").join(" "), `${otherName}.`]) {
      await input.fill(taken);
      await expect(error).toHaveText(reason);
      await expect(input).toHaveAttribute("aria-invalid", "true");
    }
    // Saving it changes nothing, and the reason stays when the field goes back.
    const taken = otherName.toUpperCase();
    await input.fill(taken);
    await input.press("Enter");
    await expect(input).toHaveValue(ownName);
    await expect(error).toHaveText(`\u201C${taken}\u201D was not saved. ${reason}`);
    await expect(self.getByTestId("member-name")).toHaveText(ownName);
    await input.fill(ownName);
    await expect(error).toHaveCount(0);
    // A free name still saves.
    await input.fill(`${ownName} 2`);
    await expect(error).toHaveCount(0);
    await input.press("Enter");
    await expect(self.getByTestId("member-name")).toHaveText(`${ownName} 2`);
  });
});
