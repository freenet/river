import { expect, test } from "@playwright/test";
import { selectRoom, waitForApp } from "./example-room";

// freenet/river#1213. The example data seeds an impostor whose name folds onto
// another member's, so every example room has a colliding pair that carries
// member-ID tags.
test.describe("Member-ID tags on colliding names", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("a tagged author line is exactly as tall as an untagged one", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    for (const room of ["Team Chat Room", "Your Private Room"]) {
      await selectRoom(page, room);
      await expect(page.getByTestId("message-author-id-tag").first()).toBeVisible();
      // Each author line is the parent of its name button. A tag in a
      // different face must not grow the line: the extra half pixel moved
      // every message below it and broke reply-jump alignment (#1213).
      const heights = await page
        .getByTestId("message-author-name")
        .evaluateAll((names) =>
          names.map((n) => ({
            tagged: !!n.parentElement?.querySelector('[data-testid="message-author-id-tag"]'),
            height: n.parentElement!.getBoundingClientRect().height,
          })),
        );
      const tagged = heights.filter((h) => h.tagged).map((h) => h.height);
      const plain = heights.filter((h) => !h.tagged).map((h) => h.height);
      expect(tagged.length, `${room}: premise, a tagged author line`).toBeGreaterThan(0);
      expect(plain.length, `${room}: premise, an untagged author line`).toBeGreaterThan(0);
      expect(new Set([...tagged, ...plain]), room).toEqual(new Set([plain[0]]));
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
});
