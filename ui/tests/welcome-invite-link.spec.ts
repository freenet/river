import { test, expect, Page } from "@playwright/test";
import { waitForApp } from "./example-room";

// Regression test for issue #159: the Welcome screen (shown when no room
// is selected) must offer a concrete next step for new users — a link to
// the Freenet quickstart invite form so they can get into the "Freenet
// Official" room. The issue specifically called out that, especially on
// mobile, a brand-new user has no idea what to do after "Create a new
// room, or get invited to an existing one."

const INVITE_HREF = "https://freenet.org/quickstart#invite-form";
// The quickstart button opens River on localhost:7509, which a visitor to the
// website without Freenet does not have. The /try/ button opens it on the
// website, at the hostname in `host`: the browser keeps one identity per
// hostname, so the visitor must return to the one they came from.
const WEBSITE_INVITE_HREF = "https://freenet.org/try/?host=";

/// Serve the build under test at `origin`, so the app sees that hostname.
async function serveAt(page: Page, origin: string, baseURL: string) {
  await page.route(`${origin}/**`, async (route) => {
    const { pathname, search } = new URL(route.request().url());
    const url = new URL(pathname + search, baseURL).toString();
    await route.fulfill({ response: await route.fetch({ url }) });
  });
}

async function expectInviteLink(page: Page, address = "/", href = INVITE_HREF) {
  await page.goto(address);
  await waitForApp(page);

  // Confirm we're on the Welcome screen (the fixture seeds rooms and selects
  // none, so the load state resolves to `List`). Since freenet/river#509 the
  // no-room screen has four states; the link survives all of them via
  // `NoRoomFooter`, and `rooms-loading-state.spec.ts` covers the other three.
  await expect(page.getByText("Welcome to River")).toBeVisible({
    timeout: 5_000,
  });

  const link = page.getByRole("link", {
    name: 'Click here to get an invitation to room "Freenet Official"',
  });
  await expect(link).toBeVisible({ timeout: 5_000 });
  await expect(link).toHaveAttribute("href", href);
  // External link must open in a new tab and be safe against tabnabbing.
  await expect(link).toHaveAttribute("target", "_blank");
  await expect(link).toHaveAttribute("rel", /noopener/);
}

test.describe("Welcome screen invite link (issue #159)", { tag: "@chromium-only" }, () => {
  test("desktop: invite link is shown on the Welcome screen", async ({
    page,
  }) => {
    await expectInviteLink(page);
  });

  for (const host of ["web.freenet.org", "try.freenet.org"]) {
    test(`${host}: the link opens the invite page that needs no install`, async ({
      page,
      baseURL,
    }) => {
      const origin = `https://${host}`;
      await serveAt(page, origin, baseURL!);
      await expectInviteLink(page, `${origin}/`, WEBSITE_INVITE_HREF + host);
    });
  }

  test.describe("mobile viewport", () => {
    test.use({ viewport: { width: 375, height: 812 } });

    test("mobile: invite link is shown on the Welcome screen", async ({
      page,
    }) => {
      await expectInviteLink(page);
    });
  });
});
