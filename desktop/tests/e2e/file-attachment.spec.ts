import { expect, test } from "@playwright/test";
import type { Locator, Page } from "@playwright/test";

import { waitForAnimations } from "../helpers/animations";
import { installMockBridge } from "../helpers/bridge";
import { openGeneral, pressRowAction } from "../helpers/channelHeadReady";
import { expectCornerRadiusPx, expectSmoothCorners } from "../helpers/css";

async function openMoreActionsMenu(page: Page, messageId: string) {
  const row = page.locator(`[data-message-id="${messageId}"]`);
  await pressRowAction(row.getByTestId(`more-actions-${messageId}`));
  await expect(page.locator('[role="menuitem"]').first()).toBeVisible({
    timeout: 5_000,
  });
}

// Leave the bottom of the timeline with real wheel input. A programmatic
// scrollTop keeps the timeline's bottom intent armed, so the next content
// resize (the upload card mounting) pins it back down and unmounts the pill.
async function scrollTimelineUp(page: Page, timeline: Locator) {
  await timeline.hover();
  await page.mouse.wheel(0, -2_000);
}

// Exercises the generic file-attachment UI contract end-to-end through the
// mock Tauri bridge: paperclip upload → composer chip → send → FileCard in the
// timeline. This guards the frontend wiring (the riskiest, previously
// untested path). It does NOT prove the real relay store/serve round-trip —
// that lives in the Rust media + relay tests.

test.beforeEach(async ({ page }) => {
  await installMockBridge(page, {
    deferredComposerUploads: true,
    uploadDescriptors: [
      {
        url: `https://mock.relay/media/${"a".repeat(64)}.pdf`,
        sha256: "a".repeat(64),
        size: 12345,
        type: "application/pdf",
        uploaded: Math.floor(Date.now() / 1000),
        filename: "quarterly-report.pdf",
      },
    ],
  });
});

async function chooseQuarterlyReport(page: Page) {
  const [chooser] = await Promise.all([
    page.waitForEvent("filechooser"),
    page.getByRole("button", { name: "Attach file" }).click(),
  ]);
  await chooser.setFiles({
    buffer: Buffer.from("quarterly report"),
    mimeType: "application/pdf",
    name: "quarterly-report.pdf",
  });
}

for (const fixture of [
  {
    name: "notes [draft].md",
    mime: "application/octet-stream",
    ext: "bin",
    hash: "c",
  },
  { name: "bundle.zip", mime: "application/zip", ext: "zip", hash: "d" },
]) {
  test(`${fixture.name} retains its name in the card and download request`, async ({
    page,
  }) => {
    const url = `https://mock.relay/media/${fixture.hash.repeat(64)}.${fixture.ext}`;
    await page.goto("/");
    await page.evaluate(
      (descriptor) => {
        const config = (
          window as Window & {
            __BUZZ_E2E__?: { mock?: { uploadDescriptors?: unknown[] } };
          }
        ).__BUZZ_E2E__;
        if (!config?.mock) throw new Error("mock bridge is missing");
        config.mock.uploadDescriptors = [descriptor];
      },
      {
        url,
        sha256: fixture.hash.repeat(64),
        size: 123,
        type: fixture.mime,
        uploaded: 0,
        filename: fixture.name,
      },
    );
    await page.getByTestId("channel-general").click();
    const [chooser] = await Promise.all([
      page.waitForEvent("filechooser"),
      page.getByRole("button", { name: "Attach file" }).click(),
    ]);
    await chooser.setFiles({
      buffer: Buffer.from("attachment"),
      mimeType: fixture.mime,
      name: fixture.name,
    });
    await expect(page.getByTestId("message-composer")).toContainText(
      fixture.name,
    );
    await page.getByTestId("send-message").click();
    const card = page.getByTestId("file-card");
    await expect(card).toHaveCount(1);
    await expect(card).toContainText(fixture.name);
    await expect(card).toContainText("123 B");
    if (fixture.name.endsWith(".md")) {
      await card
        .getByRole("button", { name: `Download ${fixture.name}` })
        .click();
    } else {
      await card.click();
    }
    await expect
      .poll(() =>
        page.evaluate(() =>
          (
            window as Window & {
              __BUZZ_E2E_COMMAND_PAYLOADS__?: Array<{
                command: string;
                payload: unknown;
              }>;
            }
          ).__BUZZ_E2E_COMMAND_PAYLOADS__?.filter(
            (entry) => entry.command === "download_file",
          ),
        ),
      )
      .toEqual([
        { command: "download_file", payload: { url, filename: fixture.name } },
      ]);
  });
}

async function emitDocument(
  page: Page,
  filename: string,
  hash: string,
  size = 512,
) {
  const url = `https://mock.relay/media/${hash.repeat(64)}.bin`;
  const id = await page.evaluate(
    ({ filename, url, size }) => {
      const message = window.__BUZZ_E2E_EMIT_MOCK_MESSAGE__?.({
        channelName: "general",
        content: `[${filename}](${url})`,
        extraTags: [
          [
            "imeta",
            `url ${url}`,
            "m application/octet-stream",
            `filename ${filename}`,
            `size ${size}`,
          ],
        ],
      });
      if (!message) throw new Error("Mock attachment was not emitted");
      return message.id;
    },
    { filename, url, size },
  );
  return page.locator(`[data-message-id="${id}"]`).getByTestId("file-card");
}

// More pages than the viewport and its overscan can hold. Keep the fixture
// ASCII so offsets in the cross-reference table are byte offsets.
function reportPdf(oversizedScan = false) {
  const pages = Array.from(
    { length: oversizedScan ? 2 : 12 },
    (_, i) => 4 + 2 * i,
  );
  const scanId = 4 + 2 * pages.length;
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    `<< /Type /Pages /Kids [${pages.map((id) => `${id} 0 R`).join(" ")}] /Count ${pages.length} >>`,
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
  ];
  for (const index of pages.keys()) {
    const title = index === 0 ? "Quarterly report" : `Results ${index}`;
    const width = index === pages.length - 1 ? 792 : 480;
    const color = index === 0 ? "0.12 0.26 0.59" : "0.05 0.46 0.36";
    const stream = oversizedScan
      ? "/Scan Do"
      : [
          `${color} rg 0 480 ${width} 160 re f`,
          `1 1 1 rg BT /F1 32 Tf 32 532 Td (${title}) Tj ET`,
          "0.15 0.18 0.26 rg BT /F1 16 Tf 32 420 Td (Project overview) Tj ET",
          `BT /F1 14 Tf 32 28 Td (Sheet ${index + 1}) Tj ET`,
          ...[220, 310, 260, 380].map(
            (width, index) =>
              `${color} rg 32 ${360 - index * 44} ${width} 22 re f`,
          ),
        ].join("\n");
    objects.push(
      `<< /Type /Page /Parent 2 0 R /MediaBox [0 0 ${width} 640] /Resources << /Font << /F1 3 0 R >> ${oversizedScan ? `/XObject << /Scan ${scanId} 0 R >>` : ""} >> /Contents ${objects.length + 2} 0 R >>`,
      `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`,
    );
  }
  if (oversizedScan) {
    objects.push(
      "<< /Type /XObject /Subtype /Image /Width 6000 /Height 6000 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 1 >>\nstream\n0\nendstream",
    );
  }
  let pdf = "%PDF-1.4\n";
  let xref = `xref\n0 ${objects.length + 1}\n0000000000 65535 f \n`;
  for (const [i, object] of objects.entries()) {
    xref += `${String(pdf.length).padStart(10, "0")} 00000 n \n`;
    pdf += `${i + 1} 0 obj\n${object}\nendobj\n`;
  }
  return Buffer.from(
    `${pdf}${xref}trailer\n<< /Size ${objects.length + 1} /Root 1 0 R >>\nstartxref\n${pdf.length}\n%%EOF\n`,
  );
}

test("PDF attachment preview renders pages, scrolls and downloads only on request", async ({
  page,
}) => {
  await page.route("https://mock.relay/media/*.bin", (route) =>
    route.fulfill({
      body: reportPdf(),
      contentType: "application/octet-stream",
      headers: { "access-control-allow-origin": "*" },
    }),
  );
  await page.goto("/");
  await openGeneral(page);
  const card = await emitDocument(page, "Report.PDF", "e", reportPdf().length);
  const timeline = page.getByTestId("message-timeline");
  const bounds = await timeline.boundingBox();
  const trigger = card.getByRole("button", { name: "Preview Report.PDF" });
  await trigger.press("Enter");
  const preview = page.getByRole("region", { name: "PDF preview: Report.PDF" });
  const body = preview.getByRole("document");
  await expect(body.getByText("Quarterly report")).toBeVisible();
  await expect
    .poll(() =>
      body
        .locator("canvas")
        .first()
        .evaluate((canvas: HTMLCanvasElement) => {
          const pixel = canvas
            .getContext("2d")
            ?.getImageData(10, 10, 1, 1).data;
          return pixel && pixel[2] > pixel[0] && pixel[3] === 255;
        }),
    )
    .toBe(true);
  expect(await timeline.boundingBox()).toEqual(bounds);
  await page.screenshot({ path: "test-results/pdf-preview.png" });
  const pageWidth = () =>
    body
      .locator("canvas")
      .first()
      .evaluate((el) => el.width);
  const initial = await pageWidth();
  await preview
    .getByRole("button", { name: "Resize PDF preview" })
    .press("ArrowRight");
  await expect.poll(pageWidth).toBeLessThan(initial);
  await expect(body.getByText("Quarterly report")).toBeVisible();
  expect(await body.locator("canvas").count()).toBeLessThan(12);
  await body.press("End");
  await expect(body.getByText("Sheet 12", { exact: true })).toBeInViewport();
  const last = body.getByRole("figure", { name: "Page 12 of 12" });
  const size = await last.locator("canvas").boundingBox();
  expect(size?.height).toBeCloseTo((size?.width ?? 0) * (640 / 792), 1);
  await expect
    .poll(() =>
      body.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop),
    )
    .toBeLessThan(2);
  await body.press("Home");
  await expect(body.getByText("Quarterly report")).toBeInViewport();
  const downloads = () =>
    page.evaluate(() =>
      window.__BUZZ_E2E_COMMAND_PAYLOADS__?.filter(
        (entry) => entry.command === "download_file",
      ),
    );
  expect(await downloads()).toEqual([]);
  await preview.getByRole("button", { name: "Download Report.PDF" }).click();
  await expect.poll(downloads).toEqual([
    {
      command: "download_file",
      payload: {
        url: `https://mock.relay/media/${"e".repeat(64)}.bin`,
        filename: "Report.PDF",
      },
    },
  ]);
  await page.keyboard.press("Escape");
  await expect(preview).toHaveCount(0);
  await expect(trigger).toBeFocused();
});

test("PDF preview reports a page that cannot be rendered instead of showing a blank scan", async ({
  page,
}) => {
  await page.route("https://mock.relay/media/*.bin", (route) =>
    route.fulfill({
      body: reportPdf(true),
      headers: { "access-control-allow-origin": "*" },
    }),
  );
  await page.goto("/");
  await openGeneral(page);
  const card = await emitDocument(page, "scan.pdf", "d");
  await card.getByRole("button", { name: "Preview scan.pdf" }).click();
  const preview = page.getByRole("region", { name: "PDF preview: scan.pdf" });
  await expect(
    preview.getByRole("figure", { name: "Page 1 of 2" }),
  ).toContainText("This page is blank or could not be displayed.");
  await expect(
    preview.getByRole("button", { name: "Download scan.pdf" }),
  ).toBeVisible();
});

test("PDF preview recovers from invalid data, bounds downloads and cancels on close", async ({
  page,
}) => {
  let attempts = 0;
  await page.route("https://mock.relay/media/*.bin", (route) =>
    route.fulfill({
      body: ++attempts === 1 ? "invalid PDF" : reportPdf(),
      headers: { "access-control-allow-origin": "*" },
    }),
  );
  await page.goto("/");
  await openGeneral(page);
  const card = await emitDocument(page, "draft.pdf", "c");
  await card.getByRole("button", { name: "Preview draft.pdf" }).click();
  const preview = page.getByRole("region", { name: /^PDF preview:/ });
  await expect(preview.getByRole("alert")).toBeVisible();
  await preview.getByRole("button", { name: "Retry" }).click();
  await expect(preview.getByText("Quarterly report")).toBeVisible();
  const limit = 50 * 1024 * 1024;
  expect(
    await page.evaluate(
      () =>
        window.__BUZZ_E2E_COMMAND_PAYLOADS__?.find(
          (entry) => entry.command === "fetch_media_bytes",
        )?.payload,
    ),
  ).toMatchObject({ maxBytes: limit });
  await page.keyboard.press("Escape");
  const large = await emitDocument(page, "large.pdf", "a", limit + 1);
  await large.getByRole("button", { name: "Preview large.pdf" }).click();
  await expect(preview.getByRole("alert")).toContainText("50 MiB");
  expect(attempts).toBe(2);
  await page.keyboard.press("Escape");
  await page.evaluate(() => {
    window.__BUZZ_E2E_HOLD_MEDIA_FETCHES__ = true;
  });
  await card.getByRole("button", { name: "Preview draft.pdf" }).click();
  const active = () =>
    page.evaluate(() => window.__BUZZ_E2E_MEDIA_FETCH_STATE__?.active);
  await expect.poll(active).toBe(1);
  await preview.getByRole("button", { name: "Close PDF preview" }).click();
  await expect.poll(active).toBe(0);
  expect(await page.evaluate(() => window.__BUZZ_E2E_COMMANDS__)).not.toContain(
    "download_file",
  );
});

test("Markdown attachment preview formats, scrolls and closes without moving the timeline", async ({
  page,
}) => {
  const markdown = `\uFEFF# Attachment document\n\nA soft\nline break.\n\n| Item | State |\n| --- | --- |\n| Preview | Ready |\n\n- [x] Reviewed\n\n\`\`\`text\ncode sample\n\`\`\`\n\n<script>window.__previewScriptRan = true</script>\n\n[Unsafe](javascript:alert(1))\n\n${"Document paragraph.\n\n".repeat(120)}`;
  await page.route("https://mock.relay/media/*.bin", (route) =>
    route.fulfill({
      body: markdown,
      contentType: "application/octet-stream",
      headers: { "access-control-allow-origin": "*" },
    }),
  );
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await page.waitForFunction(() =>
    window.__BUZZ_E2E_HAS_MOCK_LIVE_SUBSCRIPTION__?.({
      channelName: "general",
    }),
  );
  const card = await emitDocument(page, "Document.MD", "e");
  const timeline = page.getByTestId("message-timeline");
  const before = await timeline.boundingBox();
  await card.click();
  const preview = page.getByRole("region", {
    name: "Markdown preview: Document.MD",
  });
  await expect(preview).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(() => {
        const fetch = window.__BUZZ_E2E_COMMAND_PAYLOADS__?.find(
          (entry) => entry.command === "fetch_media_bytes",
        );
        return (fetch?.payload as { maxBytes?: number })?.maxBytes;
      }),
    )
    .toBe(2 * 1024 * 1024);
  await expect(
    preview.getByRole("heading", { name: "Attachment document" }),
  ).toBeVisible();
  await expect(preview.getByRole("cell", { name: "Ready" })).toBeVisible();
  await expect(preview.locator("pre")).toContainText("code sample");
  await expect(preview.getByRole("checkbox")).toBeChecked();
  await expect(preview.locator("script")).toHaveCount(0);
  await expect(preview.locator('a[href^="javascript:"]')).toHaveCount(0);
  expect(
    await preview.getByText("A soft line break.").locator("br").count(),
  ).toBe(0);
  expect(await timeline.boundingBox()).toEqual(before);
  const body = preview.getByTestId("markdown-preview-body");
  await page.keyboard.press("Tab");
  await expect(body).toBeFocused();
  await body.press("End");
  await expect
    .poll(() => body.evaluate((element) => element.scrollTop))
    .toBeGreaterThan(0);
  expect(
    await body.evaluate((element) => {
      element.scrollTop = element.scrollHeight;
      return element.scrollTop;
    }),
  ).toBeGreaterThan(0);
  await preview.getByRole("button", { name: "Download Document.MD" }).click();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          window.__BUZZ_E2E_COMMAND_PAYLOADS__?.filter(
            (entry) => entry.command === "download_file",
          ).length,
      ),
    )
    .toBe(1);
  await waitForAnimations(page);
  await body.evaluate((element) => {
    element.scrollTop = 0;
  });
  await page.screenshot({ path: "test-results/markdown-preview.png" });
  await page.keyboard.press("Escape");
  await expect(preview).toHaveCount(0);
  await expect(
    card.getByRole("button", { name: "Preview Document.MD" }),
  ).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(preview).toBeVisible();
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  await expect(preview).toHaveCount(0);
});

test("Markdown preview width can be dragged, reset and retained across documents", async ({
  page,
}) => {
  await page.route("https://mock.relay/media/*.bin", (route) =>
    route.fulfill({
      body: `# Resizable document\n\n${"A paragraph.\n\n".repeat(100)}`,
    }),
  );
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await page.waitForFunction(() =>
    window.__BUZZ_E2E_HAS_MOCK_LIVE_SUBSCRIPTION__?.({
      channelName: "general",
      kind: 9,
      exactChannel: true,
    }),
  );
  const card = await emitDocument(page, "resizable.md", "e");
  await card.click();
  const preview = page.getByTestId("markdown-preview");
  await expect(
    preview.getByRole("heading", { name: "Resizable document" }),
  ).toBeVisible();
  const bounds = async () => {
    const box = await preview.boundingBox();
    if (!box) throw new Error("Preview bounds are missing");
    return box;
  };
  const initial = await bounds();
  const handle = preview.getByRole("button", {
    name: "Resize Markdown preview",
    exact: true,
  });
  await expect(handle).toBeVisible();
  await handle.hover();
  await page.mouse.down();
  await page.mouse.move(initial.x + 150, initial.y + 150, { steps: 8 });
  await page.mouse.up();
  await expect
    .poll(async () => (await bounds()).width)
    .toBeLessThan(initial.width - 100);
  const resized = (await bounds()).width;
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  await card.click();
  await expect.poll(async () => (await bounds()).width).toBeCloseTo(resized, 0);
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  const next = await emitDocument(page, "next.md", "f");
  await next.click();
  await expect.poll(async () => (await bounds()).width).toBeCloseTo(resized, 0);
  await handle.dblclick();
  await expect
    .poll(async () => (await bounds()).width)
    .toBeCloseTo(initial.width, 0);
  await handle.focus();
  await page.keyboard.press("Home");
  await expect.poll(async () => (await bounds()).width).toBeCloseTo(320, 0);
  await page.keyboard.press("End");
  const parent = await preview.locator("..").boundingBox();
  if (!parent) throw new Error("Preview container bounds are missing");
  await expect
    .poll(async () => (await bounds()).width)
    .toBeCloseTo(parent.width, 0);
  await page.keyboard.press("ArrowRight");
  await expect
    .poll(async () => (await bounds()).width)
    .toBeCloseTo(parent.width - 32, 0);
  await page.setViewportSize({ width: 600, height: 800 });
  await expect(handle).toBeHidden();
  await expect
    .poll(async () => (await bounds()).width)
    .toBeLessThanOrEqual(600);
  await expect(
    preview.getByRole("button", { name: "Close Markdown preview" }),
  ).toBeVisible();
});

test("Markdown preview handles retry, replacement, cancellation and oversized documents", async ({
  page,
}) => {
  let attempts = 0;
  await page.route("https://mock.relay/media/*.bin", async (route) => {
    const url = route.request().url();
    if (url.includes("0".repeat(64))) {
      return route.fulfill({
        body: "x".repeat(2 * 1024 * 1024 + 1),
        headers: { "access-control-allow-origin": "*" },
      });
    }
    if (url.includes("f".repeat(64))) {
      return route.fulfill({
        body: `${"> ".repeat(3000)}Nested text`,
        headers: { "access-control-allow-origin": "*" },
      });
    }
    if (url.includes("a".repeat(64))) {
      attempts += 1;
      return route.fulfill({
        status: attempts === 1 ? 503 : 200,
        body: "# Recovered document",
        headers: { "access-control-allow-origin": "*" },
      });
    }
    return route.fulfill({
      body: Buffer.from([0xff, 0xfe]),
      headers: { "access-control-allow-origin": "*" },
    });
  });
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await page.waitForFunction(() =>
    window.__BUZZ_E2E_HAS_MOCK_LIVE_SUBSCRIPTION__?.({
      channelName: "general",
    }),
  );
  const retryCard = await emitDocument(page, "retry.markdown", "a");
  await retryCard.click();
  const preview = page.getByTestId("markdown-preview");
  await expect(preview.getByRole("alert")).toBeVisible();
  await preview.getByRole("button", { name: "Retry", exact: true }).click();
  await expect(
    preview.getByRole("heading", { name: "Recovered document" }),
  ).toBeVisible();
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  const largeCard = await emitDocument(
    page,
    "large.md",
    "b",
    2 * 1024 * 1024 + 1,
  );
  await largeCard.click();
  await expect(preview.getByRole("alert")).toContainText("2 MiB");
  await expect(
    preview.getByRole("button", { name: "Download large.md" }),
  ).toBeVisible();
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  const invalidCard = await emitDocument(page, "invalid.md", "c");
  await invalidCard.click();
  await expect(preview.getByRole("alert")).toContainText("UTF-8");
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  const nestedCard = await emitDocument(page, "nested.md", "f", 6011);
  await nestedCard.click();
  await expect(preview.getByRole("alert")).toContainText(
    "Could not render this document",
  );
  await expect(preview.locator("blockquote")).toHaveCount(0);
  await expect(page.getByTestId("message-timeline")).toBeVisible();
  await preview.getByRole("button", { name: "Download nested.md" }).click();
  await expect
    .poll(() =>
      page.evaluate(() => {
        const downloads = window.__BUZZ_E2E_COMMAND_PAYLOADS__?.filter(
          (entry) => entry.command === "download_file",
        );
        return (downloads?.at(-1)?.payload as { filename?: string })?.filename;
      }),
    )
    .toBe("nested.md");
  await page.keyboard.press("Escape");
  await expect(preview).toHaveCount(0);
  await expect(
    nestedCard.getByRole("button", { name: "Preview nested.md" }),
  ).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(preview.getByRole("alert")).toBeVisible();
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  await expect(preview).toHaveCount(0);
  await nestedCard.click();
  await expect(preview.getByRole("alert")).toBeVisible();
  await retryCard
    .getByRole("button", { name: "Preview retry.markdown" })
    .click();
  await expect(
    preview.getByRole("heading", { name: "Recovered document" }),
  ).toBeVisible();
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  const understatedCard = await emitDocument(page, "understated.md", "0");
  await understatedCard.click();
  await expect(preview.getByRole("alert")).toContainText("2 MiB");
  await preview.getByRole("button", { name: "Close Markdown preview" }).click();
  const slowCard = await emitDocument(page, "slow.md", "d");
  await page.evaluate(() => {
    window.__BUZZ_E2E_HOLD_MEDIA_FETCHES__ = true;
  });
  await slowCard.click();
  await expect(preview.getByRole("status")).toContainText("Loading");
  await page.evaluate(() => {
    window.__BUZZ_E2E_HOLD_MEDIA_FETCHES__ = false;
  });
  // The preview is non-modal: the earlier card remains usable on the left.
  await retryCard
    .getByRole("button", { name: "Preview retry.markdown" })
    .click();
  await expect(
    preview.getByRole("heading", { name: "Recovered document" }),
  ).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(() => window.__BUZZ_E2E_MEDIA_FETCH_STATE__?.active),
    )
    .toBe(0);
  await page.getByTestId("channel-random").click();
  await expect(preview).toHaveCount(0);
});

test("Markdown preview owns Escape above a focused thread and cancels on thread navigation", async ({
  page,
}) => {
  await page.route("https://mock.relay/media/*.bin", (route) =>
    route.fulfill({
      body: "# Thread document",
      headers: { "access-control-allow-origin": "*" },
    }),
  );
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await page.waitForFunction(() =>
    window.__BUZZ_E2E_HAS_MOCK_LIVE_SUBSCRIPTION__?.({
      channelName: "general",
    }),
  );
  const card = await emitDocument(page, "thread.md", "f");
  const root = await card.evaluate((element) =>
    element.closest("[data-message-id]")?.getAttribute("data-message-id"),
  );
  if (!root) throw new Error("Attachment row is missing");
  await page.locator(`[data-message-id="${root}"]`).hover();
  await page.getByTestId(`reply-message-${root}`).click();
  await expect(page.getByTestId("message-thread-panel")).toBeVisible();
  await page
    .getByRole("button", { name: "Expand thread", exact: true })
    .click();
  const drawer = page.getByTestId("focus-thread-drawer");
  await expect(drawer).toBeVisible();
  const trigger = drawer.getByRole("button", {
    name: "Preview thread.md",
    exact: true,
  });
  await trigger.click();
  const preview = page.getByTestId("markdown-preview");
  await expect(
    preview.getByRole("heading", { name: "Thread document" }),
  ).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(preview).toHaveCount(0);
  await expect(drawer).toBeVisible();
  await expect(trigger).toBeFocused();
  await page.evaluate(() => {
    window.__BUZZ_E2E_HOLD_MEDIA_FETCHES__ = true;
  });
  await trigger.press("Space");
  await expect(preview.getByRole("status")).toContainText("Loading");
  await page.goBack();
  await expect(preview).toHaveCount(0);
  await expect
    .poll(() =>
      page.evaluate(() => window.__BUZZ_E2E_MEDIA_FETCH_STATE__?.active),
    )
    .toBe(0);
});

async function chooseLargeVideo(page: Page) {
  const [chooser] = await Promise.all([
    page.waitForEvent("filechooser"),
    page.getByRole("button", { name: "Attach file" }).click(),
  ]);
  await chooser.setFiles({
    buffer: Buffer.alloc(16 * 1024 * 1024, 1),
    mimeType: "video/mp4",
    name: "large-video.mp4",
  });
}

async function choosePhoto(page: Page) {
  const [chooser] = await Promise.all([
    page.waitForEvent("filechooser"),
    page.getByRole("button", { name: "Attach file" }).click(),
  ]);
  await chooser.setFiles({
    buffer: Buffer.from("photo"),
    mimeType: "image/png",
    name: "photo.png",
  });
}

const PHOTO_FILE = {
  buffer: Buffer.from("photo"),
  mimeType: "image/png",
  name: "photo.png",
};

async function uploadCommandCount(page: Page) {
  return page.evaluate(
    () =>
      (
        (window as Window & { __BUZZ_E2E_COMMANDS__?: string[] })
          .__BUZZ_E2E_COMMANDS__ ?? []
      ).filter((command) => command === "upload_media_bytes_raw").length,
  );
}

test("picker survives cancel, same-file retry, and multiple selection", async ({
  page,
}) => {
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  const attach = page.getByRole("button", { name: "Attach file" });

  // Model cancel/no selection, then immediately reopen. The composer must
  // reuse its one mounted input rather than creating competing detached ones.
  const [canceledChooser] = await Promise.all([
    page.waitForEvent("filechooser"),
    attach.click(),
  ]);
  await canceledChooser.setFiles([]);

  await choosePhoto(page);
  await expect.poll(() => uploadCommandCount(page)).toBe(1);

  // Reset-before-open is load-bearing: without it browsers suppress `change`
  // when the same path remains selected.
  await choosePhoto(page);
  await expect.poll(() => uploadCommandCount(page)).toBe(2);

  const [multipleChooser] = await Promise.all([
    page.waitForEvent("filechooser"),
    attach.click(),
  ]);
  await multipleChooser.setFiles([
    PHOTO_FILE,
    { ...PHOTO_FILE, buffer: Buffer.from("second photo"), name: "other.png" },
  ]);
  await expect.poll(() => uploadCommandCount(page)).toBe(4);
});

test("photos upload before Send without a queued spoiler control", async ({
  page,
}) => {
  await page.goto("/");
  await page.evaluate(() => {
    const e2e = (
      window as Window & {
        __BUZZ_E2E__?: { mock?: { uploadDelayMs?: number } };
      }
    ).__BUZZ_E2E__;
    if (e2e?.mock) e2e.mock.uploadDelayMs = 1_000;
  });
  await page.getByTestId("channel-general").click();
  await choosePhoto(page);

  await expect(page.getByTestId("upload-progress")).toBeVisible();
  await expect(page.getByTestId("composer-queued-video-spoiler")).toHaveCount(
    0,
  );
  // Photos upload immediately, so they are in neither `pendingImeta` nor the
  // queued list until the upload lands: Send stays blocked so the message
  // cannot publish without the attachment.
  await expect(page.getByTestId("send-message")).toBeDisabled();
  await expect(page.getByTestId("upload-progress")).toHaveCount(0, {
    timeout: 5_000,
  });
  await expect(page.getByTestId("composer-upload-progress")).toHaveCount(0);
  await expect(page.getByTestId("send-message")).toBeEnabled();

  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (window as Window & { __BUZZ_E2E_COMMANDS__?: string[] })
            .__BUZZ_E2E_COMMANDS__ ?? [],
      ),
    )
    .toContain("upload_media_bytes_raw");
});

test("opening edit during an immediate photo upload preserves the draft", async ({
  page,
}) => {
  await page.goto("/");
  // Open the menu only after history and its head refresh settle, so the row
  // is not replaced under the keyboard focus.
  await openGeneral(page);
  await expect(page.getByTestId("chat-title")).toHaveText("general");
  // Hold the upload at the IPC boundary until the edit assertion completes.
  // A fixed delay races menu interaction and CI scheduling, so it can test
  // an already-completed upload instead of the in-flight draft guard.
  await page.evaluate(() => {
    const w = window as Window & {
      __RELEASE_PHOTO_UPLOAD__?: () => void;
      __TAURI_INTERNALS__: {
        invoke: (
          command: string,
          payload: unknown,
          options: unknown,
        ) => Promise<unknown>;
      };
    };
    const original = w.__TAURI_INTERNALS__.invoke.bind(w.__TAURI_INTERNALS__);
    const gate = new Promise<void>((resolve) => {
      w.__RELEASE_PHOTO_UPLOAD__ = resolve;
    });
    w.__TAURI_INTERNALS__.invoke = async (command, payload, options) => {
      if (command === "upload_media_bytes_raw") await gate;
      return original(command, payload, options);
    };
  });
  await choosePhoto(page);
  await expect(page.getByTestId("upload-progress")).toBeVisible();

  await openMoreActionsMenu(page, "mock-general-welcome");
  await page.getByTestId("edit-message-mock-general-welcome").click();
  // Edit is dispatched by onCloseAutoFocus after Radix unmounts the menu,
  // not by the click itself. Keep the upload held through that handoff.
  await expect(page.getByRole("menu")).toHaveCount(0);

  // Edit entry is rejected while the compacted draft cannot represent the
  // reserved upload slot. The upload remains current and lands in the draft.
  await expect(page.getByTestId("edit-target")).toHaveCount(0);
  await expect(page.getByTestId("upload-progress")).toBeVisible();
  await page.evaluate(() => {
    (
      window as Window & { __RELEASE_PHOTO_UPLOAD__: () => void }
    ).__RELEASE_PHOTO_UPLOAD__();
  });
  await expect(page.getByTestId("upload-progress")).toHaveCount(0, {
    timeout: 5_000,
  });
  await expect(page.getByTestId("message-composer")).toContainText(
    "quarterly-report.pdf",
  );

  // Once settled, the same edit action enters edit mode normally.
  await openMoreActionsMenu(page, "mock-general-welcome");
  await page.getByTestId("edit-message-mock-general-welcome").click();
  await expect(page.getByTestId("edit-target")).toBeVisible();
});

test("upload a file and see a FileCard in the timeline", async ({ page }) => {
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await expect(page.getByTestId("chat-title")).toHaveText("general");

  // Non-video files keep the established immediate-upload behavior.
  await chooseQuarterlyReport(page);

  // The composer shows a chip with the original filename.
  await expect(page.getByTestId("message-composer")).toContainText(
    "quarterly-report.pdf",
  );

  // Send the (attachment-only) message.
  await page.getByTestId("send-message").click();
  await expect(page.getByText("Sending")).toHaveCount(0);

  // The download button uses the native tunnel and save dialog.
  const card = page.getByTestId("file-card").last();
  await expect(card).toBeVisible();
  await expectCornerRadiusPx(card, 16);
  await expectSmoothCorners(card);
  await expect(card).toContainText("quarterly-report.pdf");

  await card
    .getByRole("button", { name: "Download quarterly-report.pdf" })
    .click();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (window as Window & { __BUZZ_E2E_COMMANDS__?: string[] })
            .__BUZZ_E2E_COMMANDS__ ?? [],
      ),
    )
    .toContain("download_file");
});

test("sends immediately and keeps upload progress across channels", async ({
  page,
}) => {
  await page.goto("/");
  await page.evaluate(() => {
    const e2e = (
      window as Window & {
        __BUZZ_E2E__?: { mock?: { uploadDelayMs?: number } };
      }
    ).__BUZZ_E2E__;
    if (e2e?.mock) e2e.mock.uploadDelayMs = 1_000;
  });
  await page.getByTestId("channel-general").click();
  await chooseLargeVideo(page);

  await expect(page.getByTestId("composer-upload-progress")).toHaveCount(0);
  await expect(page.getByTestId("composer-video-spoiler")).toHaveCount(0);
  const queuedSpoiler = page.getByTestId("composer-queued-video-spoiler");
  // Revealed on hover rather than removed from the DOM: the control stays
  // focusable so keyboard users can reach it, but is transparent and
  // click-through until the thumbnail is hovered or focused.
  await expect(queuedSpoiler).toHaveCSS("opacity", "0");
  await expect(queuedSpoiler).toHaveCSS("pointer-events", "none");
  await page.getByTestId("composer-queued-media-attachment").hover();
  await expect(queuedSpoiler).toBeVisible();
  await expect(queuedSpoiler).toHaveCSS("opacity", "1");
  await page.getByTestId("send-message").click();

  await expect(page.getByTestId("message-composer")).not.toContainText(
    "large-video.mp4",
  );
  await expect(page.getByTestId("composer-upload-progress")).toBeVisible();

  await page.getByTestId("channel-random").click();
  await expect(page.getByTestId("chat-title")).toHaveText("random");
  await expect(page.getByTestId("composer-upload-progress")).toBeVisible();
  await expect(page.getByTestId("composer-upload-progress")).toHaveCount(0, {
    timeout: 5_000,
  });

  await page.getByTestId("channel-general").click();
  await expect(page.getByTestId("file-card").last()).toContainText(
    "quarterly-report.pdf",
  );
});

test("shows upload feedback before transferring a large file", async ({
  page,
}) => {
  await page.goto("/");
  await page.evaluate(() => {
    const e2e = (
      window as Window & {
        __BUZZ_E2E__?: { mock?: { uploadDelayMs?: number } };
      }
    ).__BUZZ_E2E__;
    if (e2e?.mock) e2e.mock.uploadDelayMs = 5_000;
  });
  await page.getByTestId("channel-general").click();
  await chooseLargeVideo(page);

  const progress = page.getByTestId("composer-upload-progress");
  await Promise.all([
    page.getByTestId("send-message").click(),
    expect(progress).toBeVisible({ timeout: 800 }),
  ]);
  await expect(progress).toHaveAttribute("aria-label", "Preparing");
  await expect(page.getByTestId("composer-upload-spinner")).toBeVisible();
  await expect(page.getByTestId("composer-upload-percentage")).toHaveCount(0);
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (
            window as Window & {
              __BUZZ_E2E_COMMAND_PAYLOADS__?: Array<{
                command: string;
                payload: { rawByteLength?: number } | null;
              }>;
            }
          ).__BUZZ_E2E_COMMAND_PAYLOADS__ ?? [],
      ),
    )
    .toContainEqual({
      command: "upload_media_bytes_raw",
      payload: { rawByteLength: 16 * 1024 * 1024 },
    });

  const uploadId = "background-media-upload-0-0";
  await page.evaluate(async (id) => {
    await window.__BUZZ_E2E_EMIT_MEDIA_UPLOAD_PHASE__?.({
      id,
      phase: "processing-video",
    });
  }, uploadId);
  await expect(progress).toHaveAttribute("aria-label", "Processing");
  await waitForAnimations(page);
  const processingPhaseBox = await page
    .getByTestId("composer-upload-phase")
    .boundingBox();
  const processingStatusBox = await page
    .getByTestId("composer-upload-status")
    .boundingBox();
  expect(processingPhaseBox).not.toBeNull();
  expect(processingStatusBox).not.toBeNull();
  expect(
    (processingStatusBox?.x ?? 0) -
      ((processingPhaseBox?.x ?? 0) + (processingPhaseBox?.width ?? 0)),
  ).toBeGreaterThanOrEqual(3);
  await expect(page.getByTestId("composer-upload-spinner")).toBeVisible();
  await expect(page.getByTestId("composer-upload-percentage")).toHaveCount(0);

  await page.evaluate(async (id) => {
    await window.__BUZZ_E2E_EMIT_MEDIA_UPLOAD_PHASE__?.({
      id,
      phase: "uploading",
    });
    await window.__BUZZ_E2E_EMIT_MEDIA_UPLOAD_PROGRESS__?.({
      id,
      sent: 42,
      total: 100,
    });
  }, uploadId);
  await expect(progress).toHaveAttribute("aria-label", "Uploading 42%");
  await waitForAnimations(page);
  await expect(page.getByTestId("composer-upload-spinner")).toHaveCount(0);
  await expect(page.getByTestId("composer-upload-percentage")).toHaveText(
    "42%",
  );

  await page.getByTestId("composer-upload-cancel").click();
});

test("canceling a background upload prevents the message from publishing", async ({
  page,
}) => {
  await page.goto("/");
  await page.evaluate(() => {
    const e2e = (
      window as Window & {
        __BUZZ_E2E__?: { mock?: { uploadDelayMs?: number } };
      }
    ).__BUZZ_E2E__;
    if (e2e?.mock) e2e.mock.uploadDelayMs = 1_000;
  });
  await page.getByTestId("channel-general").click();
  await chooseLargeVideo(page);
  await page.getByTestId("send-message").click();

  await page.getByTestId("composer-upload-cancel").click();
  await expect(page.getByTestId("composer-upload-progress")).toHaveCount(0);
  await page.waitForTimeout(1_100);
  await expect(page.getByTestId("file-card")).toHaveCount(0);
});

test("upload progress floats above the dock and lifts Jump to latest", async ({
  page,
}) => {
  await page.goto("/");
  await page.evaluate(() => {
    const e2e = (
      window as Window & {
        __BUZZ_E2E__?: { mock?: { uploadDelayMs?: number } };
      }
    ).__BUZZ_E2E__;
    if (e2e?.mock) e2e.mock.uploadDelayMs = 2_000;
  });
  await page.getByTestId("channel-deep-history").click();

  const timeline = page.getByTestId("message-timeline");
  await expect(timeline.locator("[data-message-id]").first()).toBeVisible();
  await scrollTimelineUp(page, timeline);
  const jumpToLatest = page.getByTestId("message-scroll-to-latest");
  await expect(jumpToLatest).toBeVisible();
  const restingBox = await jumpToLatest.boundingBox();

  await chooseLargeVideo(page);
  await page.getByTestId("send-message").click();
  const uploadMotion = page.getByTestId("composer-upload-progress-motion");
  await expect(uploadMotion).toBeVisible();
  await scrollTimelineUp(page, timeline);
  await expect(jumpToLatest).toBeVisible();
  // The upload card slides in and the pill lifts above it, both animated.
  // Poll the settled layout instead of reading it after a fixed 250 ms.
  expect(restingBox).not.toBeNull();
  await expect
    .poll(async () => {
      const [uploadBox, dockBackdropBox, liftedBox] = await Promise.all([
        uploadMotion.boundingBox(),
        page.getByTestId("composer-dock-backdrop").boundingBox(),
        jumpToLatest.boundingBox(),
      ]);
      if (!uploadBox || !dockBackdropBox || !liftedBox || !restingBox) {
        return "a box is missing";
      }
      return {
        uploadAboveDockBackdrop:
          dockBackdropBox.y + 1 >= uploadBox.y + uploadBox.height,
        pillAboveUpload: liftedBox.y + liftedBox.height <= uploadBox.y,
        pillLifted: liftedBox.y < restingBox.y - 10,
      };
    })
    .toEqual({
      uploadAboveDockBackdrop: true,
      pillAboveUpload: true,
      pillLifted: true,
    });

  await page.getByTestId("composer-upload-cancel").click();
});

test("dropping a file on the channel column attaches it to the composer", async ({
  page,
}) => {
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await expect(page.getByTestId("chat-title")).toHaveText("general");

  const dataTransfer = await page.evaluateHandle(() => {
    const transfer = new DataTransfer();
    transfer.items.add(
      new File(["quarterly report"], "quarterly-report.pdf", {
        type: "application/pdf",
      }),
    );
    return transfer;
  });

  const dropZone = page.getByTestId("channel-drop-zone");
  await dropZone.dispatchEvent("dragenter", { dataTransfer });
  const overlay = dropZone.getByTestId("drop-zone-overlay");
  const label = dropZone.getByTestId("drop-zone-label");
  await expect(overlay).toBeVisible();
  await expect(label).toContainText("Drop files to upload");

  const [dropZoneBox, overlayBox, overlayStyles, stacking] = await Promise.all([
    dropZone.boundingBox(),
    overlay.boundingBox(),
    page.evaluate(() => {
      const overlayElement = document.querySelector<HTMLElement>(
        '[data-testid="drop-zone-overlay"]',
      );
      const contentSurface = document.querySelector<HTMLElement>(
        "[data-buzz-content-surface]",
      );
      if (!(overlayElement && contentSurface)) return null;
      const overlayStyle = getComputedStyle(overlayElement);
      return {
        backdropFilter: overlayStyle.backdropFilter,
        containerRadius: getComputedStyle(contentSurface).borderRadius,
        overlayRadius: overlayStyle.borderRadius,
      };
    }),
    page.evaluate(() => {
      const overlayElement = document.querySelector<HTMLElement>(
        '[data-testid="drop-zone-overlay"]',
      );
      const composerOverlayElement = document.querySelector<HTMLElement>(
        '[data-testid="channel-composer-overlay"]',
      );
      if (!(overlayElement && composerOverlayElement)) return null;
      return {
        composer: Number.parseInt(
          getComputedStyle(composerOverlayElement).zIndex,
          10,
        ),
        dropZone: Number.parseInt(getComputedStyle(overlayElement).zIndex, 10),
      };
    }),
  ]);

  expect(overlayBox).toEqual(dropZoneBox);
  expect(overlayStyles).not.toBeNull();
  expect(overlayStyles?.overlayRadius).toBe(overlayStyles?.containerRadius);
  expect(overlayStyles?.backdropFilter).toContain("blur");
  expect(stacking).not.toBeNull();
  expect(stacking?.dropZone).toBeGreaterThan(stacking?.composer ?? 0);

  await dropZone.dispatchEvent("drop", { dataTransfer });
  await expect(page.getByTestId("message-composer")).toContainText(
    "quarterly-report.pdf",
  );
});

for (const theme of ["buzz", "buzz-dark", "github-light", "github-dark"]) {
  test(`drop prompt has accessible text contrast in ${theme}`, async ({
    page,
  }) => {
    await page.goto("/");
    await page.evaluate((selectedTheme) => {
      window.localStorage.setItem("buzz-theme", selectedTheme);
    }, theme);
    await page.reload();
    await page.getByTestId("channel-general").click();

    const dataTransfer = await page.evaluateHandle(() => {
      const transfer = new DataTransfer();
      transfer.items.add(
        new File(["contrast check"], "contrast-check.txt", {
          type: "text/plain",
        }),
      );
      return transfer;
    });
    const dropZone = page.getByTestId("channel-drop-zone");
    await dropZone.dispatchEvent("dragenter", { dataTransfer });

    const contrastRatio = await dropZone
      .getByTestId("drop-zone-label")
      .evaluate((element) => {
        const parseRgb = (value: string) =>
          (value.match(/[\d.]+/g) ?? []).slice(0, 3).map(Number);
        const luminance = (color: number[]) =>
          color
            .map((channel) => {
              const value = channel / 255;
              return value <= 0.04045
                ? value / 12.92
                : ((value + 0.055) / 1.055) ** 2.4;
            })
            .reduce(
              (sum, channel, index) =>
                sum + channel * [0.2126, 0.7152, 0.0722][index],
              0,
            );
        const style = getComputedStyle(element);
        const foreground = luminance(parseRgb(style.color));
        const background = luminance(parseRgb(style.backgroundColor));
        return (
          (Math.max(foreground, background) + 0.05) /
          (Math.min(foreground, background) + 0.05)
        );
      });

    expect(contrastRatio).toBeGreaterThanOrEqual(4.5);
  });
}

test("forum posts emit a FileCard for generic attachments, not a broken image", async ({
  page,
}) => {
  // Regression guard for the ForumComposer bug: it used to hand-build content
  // as `![image](url)` for every non-video attachment (and omit the `filename`
  // imeta tag), so a PDF posted in a forum rendered as a broken inline image
  // and lost its label. The fix routes forum/notes posts through the same
  // `buildOutgoingMessage` builder as chat. This test would fail (no FileCard)
  // if ForumComposer ever drifts back to hand-building media markdown.
  await page.goto("/");

  // "watercooler" is a seeded forum the mock identity is a member of.
  await page.getByTestId("channel-watercooler").click();

  // Open the new-post composer ("Start a new post...").
  await page.getByRole("button", { name: "Start a new post..." }).click();

  // Paperclip → mocked pick_and_upload_media returns the PDF descriptor.
  await page.getByRole("button", { name: "Attach file" }).click();

  // Submit the (attachment-only) forum post.
  await page.getByTestId("send-message").click();

  // The shared FileCard keeps a separate native download action.
  const card = page.getByTestId("file-card");
  await expect(card).toBeVisible();
  await expect(card).toContainText("quarterly-report.pdf");

  await card
    .getByRole("button", { name: "Download quarterly-report.pdf" })
    .click();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (window as Window & { __BUZZ_E2E_COMMANDS__?: string[] })
            .__BUZZ_E2E_COMMANDS__ ?? [],
      ),
    )
    .toContain("download_file");
});

test("a queued attachment can be removed without a mouse", async ({ page }) => {
  // Regression: the queued remove badge is revealed on hover, but hiding it
  // with `display: none` made it unfocusable, leaving keyboard-only users no
  // way to drop a queued video before sending.
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await chooseLargeVideo(page);

  const queued = page.getByTestId("composer-queued-media-attachment");
  await expect(queued).toBeVisible();

  const remove = queued.getByRole("button", { name: "Remove attachment" });
  // Focusable while transparent — this is what `display: none` prevented.
  await remove.focus();
  await expect(remove).toBeFocused();
  // Focus reveals it, so the user can see what they are about to activate.
  await expect(remove).toHaveCSS("opacity", "1");

  await page.keyboard.press("Enter");
  await expect(queued).toHaveCount(0);
  await expect(page.getByTestId("message-composer")).not.toContainText(
    "large-video.mp4",
  );
});

test("an uploaded attachment's remove button is named and keyboard-operable", async ({
  page,
}) => {
  // Companion to the queued case: these badges are now in the tab order, so
  // every icon-only remove button needs an accessible name a screen reader can
  // read. Images and non-media files render through different branches, so
  // both are checked here.
  await installMockBridge(page, {
    deferredComposerUploads: true,
    uploadDescriptors: [
      {
        url: `https://mock.relay/media/${"b".repeat(64)}.png`,
        sha256: "b".repeat(64),
        size: 2048,
        type: "image/png",
        uploaded: Math.floor(Date.now() / 1000),
        dim: "320x200",
        filename: "photo.png",
      },
    ],
  });
  await page.goto("/");
  await page.getByTestId("channel-general").click();

  const composer = page.getByTestId("message-composer");
  const remove = composer.getByRole("button", { name: "Remove attachment" });

  // Image attachment (MediaAttachmentItem).
  await choosePhoto(page);
  await expect(composer.getByTestId("composer-media-attachment")).toBeVisible();
  await expect(remove).toHaveCount(1);
  await remove.focus();
  await expect(remove).toBeFocused();
  await expect(remove).toHaveCSS("opacity", "1");
  await page.keyboard.press("Enter");
  await expect(composer.getByTestId("composer-media-attachment")).toHaveCount(
    0,
  );
});

test("a non-media attachment's remove button is named and keyboard-operable", async ({
  page,
}) => {
  // The file-card branch renders its own remove badge, so it needs the same
  // accessible name as the image and queued ones.
  await page.goto("/");
  await page.getByTestId("channel-general").click();
  await chooseQuarterlyReport(page);

  const composer = page.getByTestId("message-composer");
  await expect(composer).toContainText("quarterly-report.pdf");

  const remove = composer.getByRole("button", { name: "Remove attachment" });
  await expect(remove).toHaveCount(1);
  await remove.focus();
  await expect(remove).toBeFocused();
  await expect(remove).toHaveCSS("opacity", "1");
  await page.keyboard.press("Enter");
  await expect(composer).not.toContainText("quarterly-report.pdf");
});

// Shared by the two FileCard width-cap tests below. FileCard is an inline-flex
// (shrink-to-fit) box whose min-content width is set by its `truncate`
// (nowrap) filename, so a long name is what drives the card to its cap.
const LONG_ATTACHMENT_FILENAME =
  "Running onboarding-flow first run with a temporary identity and wiped communities.txt";
// 24rem at the default 16px root — the 24rem half of FileCard's
// `max-w-[min(24rem,100%)]` cap.
const FILE_CARD_CAP_PX = 384;

async function seedLongNamedAttachment(page: Page) {
  const sha256 = "b".repeat(64);
  const url = `https://mock.relay/media/${sha256}.txt`;

  await page.goto("/");
  await page.waitForFunction(
    () =>
      typeof (window as Window & { __BUZZ_E2E_INVOKE_MOCK_COMMAND__?: unknown })
        .__BUZZ_E2E_INVOKE_MOCK_COMMAND__ === "function",
    null,
    { timeout: 5_000 },
  );
  await page.evaluate(
    async ({ content, mediaTags }) => {
      const invoke = (
        window as Window & {
          __BUZZ_E2E_INVOKE_MOCK_COMMAND__: (
            command: string,
            payload: Record<string, unknown>,
          ) => Promise<unknown>;
        }
      ).__BUZZ_E2E_INVOKE_MOCK_COMMAND__;
      await invoke("send_channel_message", {
        channelId: "9a1657ac-f7aa-5db0-b632-d8bbeb6dfb50",
        content,
        mediaTags,
      });
    },
    {
      content: `[${LONG_ATTACHMENT_FILENAME}](${url})`,
      mediaTags: [
        [
          "imeta",
          `url ${url}`,
          "m text/plain",
          `x ${sha256}`,
          "size 13312",
          `filename ${LONG_ATTACHMENT_FILENAME}`,
        ],
      ],
    },
  );

  await page.getByTestId("channel-general").click();
  const timelineRow = page
    .getByTestId("message-timeline")
    .getByTestId("message-row")
    .filter({ has: page.getByTestId("file-card") })
    .last();
  await expect(timelineRow).toBeVisible();
  return timelineRow;
}

async function expectFilenameEllipsised(card: Locator) {
  await expect
    .poll(() =>
      card
        .getByText(LONG_ATTACHMENT_FILENAME)
        .evaluate((el) => el.scrollWidth > el.clientWidth),
    )
    .toBe(true);
}

test("a long filename stays inside the narrow thread pane row", async ({
  page,
}) => {
  // Regression: with only the 24rem cap the card grew past a ~300px
  // thread-pane row and clipped the download icon. The cap is
  // min(24rem, 100%) so the card shrinks and the filename ellipsises instead.
  const timelineRow = await seedLongNamedAttachment(page);
  await timelineRow.hover();
  await timelineRow.getByRole("button", { name: "Reply" }).click();

  // The thread head renders the same message in the default 380px pane.
  const threadRow = page
    .getByTestId("message-thread-panel")
    .getByTestId("message-thread-head")
    .getByTestId("message-row");
  const card = threadRow.getByTestId("file-card");
  await expect(card).toBeVisible();
  await expect(card).toContainText("13 KB");

  const [rowBox, cardBox, iconBox] = await Promise.all([
    threadRow.boundingBox(),
    card.boundingBox(),
    card.locator("svg").last().boundingBox(),
  ]);
  if (!rowBox || !cardBox || !iconBox) {
    throw new Error("Expected the thread row, card, and icon to lay out.");
  }
  // The pane is narrower than the card's 24rem cap, so the filename must be
  // ellipsised — otherwise this test would not be exercising the overflow.
  expect(rowBox.width).toBeLessThan(FILE_CARD_CAP_PX);
  await expectFilenameEllipsised(card);
  expect(cardBox.x + cardBox.width).toBeLessThanOrEqual(
    rowBox.x + rowBox.width + 0.5,
  );
  expect(iconBox.x + iconBox.width).toBeLessThanOrEqual(
    rowBox.x + rowBox.width + 0.5,
  );
});

test("a long filename keeps the 24rem cap in a wide timeline row", async ({
  page,
}) => {
  // Regression: `max-w-full` alone (without the 24rem cap) let a long
  // filename stretch the card across the whole main-timeline row. The cap
  // must still bind where the row is wider than 24rem.
  const timelineRow = await seedLongNamedAttachment(page);
  const card = timelineRow.getByTestId("file-card");
  await expect(card).toBeVisible();
  await expect(card).toContainText("13 KB");

  const [rowBox, cardBox] = await Promise.all([
    timelineRow.boundingBox(),
    card.boundingBox(),
  ]);
  if (!rowBox || !cardBox) {
    throw new Error("Expected the timeline row and card to lay out.");
  }
  // The row must be comfortably wider than the cap, otherwise `100%` would
  // bind first and this test would not be exercising the 24rem limit.
  expect(rowBox.width).toBeGreaterThan(FILE_CARD_CAP_PX + 100);
  expect(cardBox.width).toBeLessThanOrEqual(FILE_CARD_CAP_PX + 0.5);
  await expectFilenameEllipsised(card);
});
