import assert from "node:assert/strict";
import test from "node:test";
import { PNG } from "pngjs";
import { resolveUpstream, shareUrl } from "./network.mjs";
import { existsSync } from "node:fs";
import { chromium } from "playwright-core";
import {
  capturedVisualCounts,
  formatTable,
  hasOriginalCodeWidgets,
  hasVisiblePixels,
  inventory,
  resolvedCitations,
} from "./render.mjs";

test("only canonical public ChatGPT share links are accepted", () => {
  assert.equal(
    shareUrl("https://chatgpt.com/s/abc/?tracking=discard"),
    "https://chatgpt.com/s/abc",
  );
  for (const input of [
    "http://chatgpt.com/s/abc",
    "https://chatgpt.com@127.0.0.1/s/abc",
    "https://chatgpt.com.example.org/s/abc",
    "https://chatgpt.com/c/internal",
    "https://chatgpt.com:8443/s/abc",
    "file:///etc/passwd",
  ])
    assert.equal(shareUrl(input), null, input);
});

test("egress pins a public IP from approved HTTPS targets", async () => {
  const resolve = async () => [{ address: "93.184.216.34" }];
  assert.equal(
    await resolveUpstream("chatgpt.com:443", resolve),
    "93.184.216.34",
  );
  for (const target of [
    "127.0.0.1:443",
    "chatgpt.com:80",
    "evil.test:443",
    "169.254.169.254:443",
  ]) {
    assert.equal(
      await resolveUpstream(target, async () =>
        assert.fail("unexpected DNS lookup"),
      ),
      null,
    );
  }
  for (const address of [
    "127.0.0.1",
    "10.0.0.1",
    "169.254.169.254",
    "192.168.1.20",
    "::ffff:127.0.0.1",
  ]) {
    assert.equal(
      await resolveUpstream("chatgpt.com:443", async () => [
        { address: "93.184.216.34" },
        { address },
      ]),
      null,
      address,
    );
  }
});

test("a white screenshot is rejected and a visible figure passes", () => {
  const png = new PNG({ width: 20, height: 20 });
  png.data.fill(255);
  assert.equal(hasVisiblePixels(PNG.sync.write(png)), false);
  for (let i = 40; i < 120; i += 4) {
    png.data.fill(0, i, i + 3);
  }
  assert.equal(hasVisiblePixels(PNG.sync.write(png)), true);
});

test("nested cell paragraphs stay within a valid GFM row", () => {
  assert.equal(
    formatTable([
      ["<th><p>标题</p></th>", "<th><p>类型</p></th>"],
      [
        "<td><p><strong>四象限</strong></p><p>标签</p></td>",
        "<td>图表 | 文字</td>",
      ],
    ]),
    "| 标题 | 类型 |\n| --- | --- |\n| **四象限**<br>标签 | 图表 \\| 文字 |",
  );
});

test("citation descriptors recover HTTP links in response order", () => {
  const code =
    '__dil.jsx(Cite,{"ref":"a","__resolutionId":__dilConstants["1"]}), __dil.jsx(Cite,{"refs":__dilConstants["3"],"__resolutionId":__dilConstants["2"]})';
  const citation = (urls) => ({
    componentName: "Cite",
    status: "resolved",
    state: { items: urls.map((url) => ({ url })) },
  });
  assert.deepEqual(
    resolvedCitations(
      code,
      { 1: "second", 2: "first" },
      {
        first: citation([
          "https://example.org/architecture",
          "http://example.org/guide",
        ]),
        second: citation([
          "https://example.org/repo",
          "javascript:alert(1)",
          "https://user@example.org/private",
        ]),
      },
    ),
    [
      ["https://example.org/repo"],
      ["https://example.org/architecture", "http://example.org/guide"],
    ],
  );
});

test("code widgets require matching source blocks and languages", () => {
  const snapshot = {
    code: '__dil.jsx("__chatgptClientDefinedWidget",{"key":"cdw:0","invocationId":__dilConstants["1"]})',
    constants: { 1: "widget" },
    widgets: { widget: { refIndex: 0 } },
    references: [
      {
        data: {
          data: {
            widget_type: "code_block",
            language: "text",
            content: "viking://",
          },
        },
      },
    ],
  };
  const block = { type: "code", language: "text", source: "viking://\n" };
  assert.equal(hasOriginalCodeWidgets(snapshot, [block]), true);
  assert.equal(hasOriginalCodeWidgets(snapshot, []), false);
  assert.equal(
    hasOriginalCodeWidgets(snapshot, [{ ...block, language: "mermaid" }]),
    false,
  );
});

const chromiumPath =
  process.env.SESSION_RENDERER_CHROMIUM ?? chromium.executablePath();
test(
  "citation favicons preserve source links and ordinary images still require review",
  {
    skip:
      !existsSync(chromiumPath) &&
      "Install Chromium or set SESSION_RENDERER_CHROMIUM",
  },
  async () => {
    const browser = await chromium.launch({
      executablePath: chromiumPath,
      chromiumSandbox: true,
    });
    try {
      const page = await browser.newPage();
      await page.setContent(`<section>
      <p data-d-component="text">架构说明。<span data-d-component="popover-trigger" aria-haspopup="dialog" data-d-inline-text><span data-d-component="badge"><span data-d-component="favicon" role="presentation"><img alt=""></span>GitHub<span>+1</span></span></span></p>
      <p data-d-component="text">正文附图 <img alt="图表"></p>
      <div data-d-component="row"><h1 data-d-component="title">Mem0</h1><span data-d-component="badge">Apache-2.0</span></div>
      <div data-d-component="card"><div data-d-component="grid">Nested grid</div></div>
    </section>`);
      const section = page.locator("section");
      const blocks = await inventory(section, [
        ["https://example.org/repo", "https://example.org/docs"],
      ]);
      const [citation, image, heading] = blocks;
      assert.equal(citation.type, "markdown");
      assert.match(
        citation.html,
        /架构说明。.*href="https:\/\/example.org\/repo">GitHub\+1<\/a>/,
      );
      assert.match(citation.html, /href="https:\/\/example.org\/docs"/);
      assert.doesNotMatch(citation.html, /<img/);
      assert.equal(image.type, "unknown");
      assert.equal(heading.type, "image");
      assert.match(heading.alt, /Mem0\s+Apache-2\.0/);
      assert.deepEqual(await capturedVisualCounts(section, blocks), {
        svg: 0,
        grid: 1,
      });
      const [unmatched] = await inventory(section, [
        ["https://example.org/repo"],
        [],
      ]);
      assert.match(unmatched.html, /GitHub\+1/);
      assert.doesNotMatch(unmatched.html, /href=/);
    } finally {
      await browser.close();
    }
  },
);
