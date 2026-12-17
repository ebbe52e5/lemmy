// Converts the zhifou.io Lemmy fork's supported ChatGPT rich snapshots in DOM order.
import { chromium } from "playwright-core";
import Turndown from "turndown";
import { gfm } from "turndown-plugin-gfm";
import { PNG } from "pngjs";
import { createRequire } from "node:module";
import { allowedHosts, shareUrl } from "./network.mjs";

const require = createRequire(import.meta.url);
const mermaidScript = require.resolve("mermaid/dist/mermaid.min.js");
const richRoot =
  "[data-assistant-markdown-root] section:has(> [data-d-component])";
const citationTrigger =
  '[data-d-component="popover-trigger"][aria-haspopup="dialog"][data-d-inline-text]:has([data-d-component="badge"] [data-d-component="favicon"][role="presentation"])';
const citationFavicon =
  '[data-d-component="badge"] [data-d-component="favicon"][role="presentation"] > img';
const MAX_IMAGES = 16;
const MAX_PNG = 1_000_000;
const MAX_IMAGE_TOTAL = 6_000_000;
const MAX_FIGURE_AREA = 2_000_000;
const markdown = new Turndown({
  headingStyle: "atx",
  codeBlockStyle: "fenced",
  bulletListMarker: "-",
});
markdown.use(gfm);
markdown.addRule("postHeadings", {
  filter: ["h1", "h2", "h3"],
  replacement(content, node) {
    return `\n\n${"#".repeat(Number(node.nodeName[1]) + 3)} ${content.trim()}\n\n`;
  },
});

export class NeedsReview extends Error {}

function codeFence(source, language) {
  const longest = Math.max(
    2,
    ...Array.from(source.matchAll(/`+/g), (match) => match[0].length),
  );
  const fence = "`".repeat(longest + 1);
  return `${fence}${language}\n${source.trimEnd()}\n${fence}`;
}

export function resolvedCitations(code, constants, results) {
  // Read generated citation descriptors as data and match their order in the rendered response.
  const calls = code.matchAll(
    /__dil\.jsx\(Cite,\{[^{}]*?"__resolutionId":__dilConstants\["(\d+)"\]\}/g,
  );
  return Array.from(calls, ([, index]) => {
    const citation = results?.[constants?.[index]];
    if (citation?.componentName !== "Cite" || citation.status !== "resolved")
      return [];
    const items = citation.state?.items;
    if (!Array.isArray(items)) return [];
    return items
      .map((item) => item?.url)
      .filter((url) => {
        if (typeof url !== "string" || !URL.canParse(url)) return false;
        const parsed = new URL(url);
        return (
          (parsed.protocol === "https:" || parsed.protocol === "http:") &&
          !parsed.username &&
          !parsed.password
        );
      });
  });
}

export async function inventory(section, citationGroups = []) {
  return section.evaluate(
    (root, { citationTrigger, citationFavicon, citationGroups }) => {
      const triggers = [...root.querySelectorAll(citationTrigger)];
      const links = new Map(
        triggers.length === citationGroups.length
          ? triggers.map((trigger, index) => [trigger, citationGroups[index]])
          : [],
      );
      function semanticHTML(element) {
        const clone = element.cloneNode(true);
        const originals = [element, ...element.querySelectorAll("*")];
        const copied = [clone, ...clone.querySelectorAll("*")];
        for (let i = 0; i < originals.length; i++) {
          const source = originals[i];
          const target = copied[i];
          const tag = source.tagName;
          if (source.matches(citationTrigger)) {
            const label = source.innerText.trim().replace(/\s+(?=\+\d+$)/, "");
            const urls = links.get(source) ?? [];
            const citation = document.createElement("span");
            citation.append(" ");
            if (urls.length === 0) citation.append(label);
            for (const [index, url] of urls.entries()) {
              const link = document.createElement("a");
              link.href = url;
              link.textContent = index === 0 ? label : String(index + 1);
              if (index > 0) citation.append(" · ");
              citation.append(link);
            }
            target.replaceWith(citation);
            continue;
          }
          if (source.getAttribute("data-d-component") === "divider") {
            target.replaceWith(document.createElement("hr"));
            continue;
          }
          if (
            [
              "SCRIPT",
              "STYLE",
              "NOSCRIPT",
              "IFRAME",
              "IMG",
              "SVG",
              "svg",
            ].includes(tag) ||
            source.getAttribute("aria-hidden") === "true"
          ) {
            target.remove();
            continue;
          }
          if (tag === "A" && !/^https?:$/.test(source.protocol))
            target.removeAttribute("href");
          if (tag === "BUTTON") {
            const text = document.createElement("span");
            text.textContent = source.innerText.trim();
            target.replaceWith(text);
          }
          if (
            tag === "SPAN" &&
            source.parentElement &&
            Number(getComputedStyle(source).fontWeight) >= 600 &&
            Number(getComputedStyle(source.parentElement).fontWeight) < 600
          ) {
            const strong = document.createElement("strong");
            strong.append(...target.childNodes);
            target.replaceWith(strong);
          }
        }
        return clone.outerHTML;
      }

      function svgLabel(image) {
        const url = image.getAttribute("src") || "";
        if (!url.startsWith("data:image/svg+xml;charset=utf-8,")) return "";
        const svg = new DOMParser().parseFromString(
          decodeURIComponent(url.split(",").slice(1).join(",")),
          "image/svg+xml",
        );
        return [...svg.querySelectorAll("text")]
          .map((node) => node.textContent.trim())
          .join(" · ");
      }

      return [...root.children].map((element, index) => {
        const block = element.getAttribute("data-d-component");
        const prior = element.previousElementSibling?.textContent.trim() ?? "";
        const { width, height } = element.getBoundingClientRect();
        if (width < 1 || height < 1) return { type: "unknown", index };
        if (
          block === "card" &&
          element.querySelector(':scope > img[data-d-component="svg"]')
        ) {
          const image = element.querySelector(
            ':scope > img[data-d-component="svg"]',
          );
          const caption = element.querySelector(
            ':scope > [data-d-component="caption"]',
          );
          const alt = [caption?.textContent.trim() || prior, svgLabel(image)]
            .filter(Boolean)
            .join("：");
          return {
            type: "image",
            index,
            component: "svg",
            alt,
            zoom: true,
            caption: caption ? semanticHTML(caption) : null,
          };
        }
        if (["card", "grid", "box"].includes(block)) {
          return {
            type: "image",
            index,
            component: block,
            alt: element.innerText.trim() || prior,
          };
        }
        const pre = element.matches("pre")
          ? element
          : element.querySelector(":scope > pre");
        if (pre) {
          const code = pre.querySelector("code") ?? pre;
          const label =
            pre.previousElementSibling?.innerText.trim().split(/\s+/)[0] ?? "";
          const lang =
            code
              .getAttribute("class")
              ?.match(/(?:^|\s)language-([\w-]+)/)?.[1] ?? label;
          const source = code.textContent;
          return {
            type: lang === "mermaid" ? "mermaid" : "code",
            index,
            component: lang === "mermaid" ? "mermaid" : undefined,
            source,
            language: /^[a-z0-9_-]{1,24}$/i.test(lang) ? lang : "",
            alt: prior || "Mermaid diagram",
          };
        }
        if (block === "table") {
          const table = element.querySelector("table");
          if (table && table.rows.length > 1) {
            const rows = [...table.rows];
            const width = rows[0].cells.length;
            if (
              width &&
              [...rows[0].cells].every((cell) => cell.tagName === "TH") &&
              rows.every(
                (row) =>
                  row.cells.length === width &&
                  [...row.cells].every(
                    (cell) => cell.colSpan === 1 && cell.rowSpan === 1,
                  ),
              )
            ) {
              return {
                type: "table",
                index,
                rows: rows.map((row) => [...row.cells].map(semanticHTML)),
              };
            }
          }
          return {
            type: "image",
            index,
            component: "table",
            alt: element.innerText.trim(),
          };
        }
        if (
          block === "math" ||
          element.querySelector(
            '.katex-display, [data-d-component="math"], math',
          )
        ) {
          return {
            type: "image",
            index,
            component: "math",
            alt: element.innerText.trim(),
          };
        }
        if (
          element.querySelector(
            "img, svg, canvas, iframe, video, audio, object, embed",
          )
        ) {
          // Decorative images in known containers have no standalone content.
          const hasContent = [
            ...element.querySelectorAll(
              "img, svg, canvas, iframe, video, audio, object, embed",
            ),
          ].some(
            (node) =>
              !node.closest('[data-d-component="icon"]') &&
              !(node.matches(citationFavicon) && node.closest(citationTrigger)),
          );
          if (hasContent) return { type: "unknown", index };
        }
        if (
          block === "row" &&
          element.firstElementChild?.matches('[data-d-component="title"]') &&
          element.querySelector(':scope > [data-d-component="badge"]') &&
          [...element.children].every((child) =>
            child.matches(
              '[data-d-component="title"], [data-d-component="badge"]',
            ),
          )
        ) {
          return {
            type: "image",
            index,
            component: "row",
            alt: element.innerText.trim(),
          };
        }
        if (
          [
            "text",
            "title",
            "list",
            "blockquote",
            "divider",
            "caption",
            "col",
          ].includes(block) &&
          !element.matches("h4, h5, h6")
        ) {
          return { type: "markdown", index, html: semanticHTML(element) };
        }
        return { type: "unknown", index };
      });
    },
    { citationTrigger, citationFavicon, citationGroups },
  );
}

export async function capturedVisualCounts(section, blocks) {
  const images = blocks.filter(({ type }) => type === "image");
  return section.evaluate((root, images) => {
    const counts = { svg: 0, grid: 0 };
    for (const { index, zoom } of images) {
      const block = root.children[index];
      const captured = zoom
        ? block.querySelector(':scope > img[data-d-component="svg"]')
        : block;
      if (!captured) continue;
      for (const [kind, selector] of [
        ["svg", 'img[data-d-component="svg"]'],
        ["grid", '[data-d-component="grid"]'],
      ]) {
        const elements = [...captured.querySelectorAll(selector)];
        if (captured.matches(selector)) elements.unshift(captured);
        counts[kind] += elements.filter((element) => {
          const bounds = element.getBoundingClientRect();
          return (
            bounds.width > 0 &&
            bounds.height > 0 &&
            (!(element instanceof HTMLImageElement) || element.naturalWidth > 0)
          );
        }).length;
      }
    }
    return counts;
  }, images);
}

export function hasOriginalCodeWidgets(snapshot, blocks) {
  const widgets = [
    ...snapshot.code.matchAll(
      /__dil\.jsx\("__chatgptClientDefinedWidget",\{"key":"cdw:\d+","invocationId":__dilConstants\["(\d+)"\]\}/g,
    ),
  ];
  const expected =
    snapshot.code.split('__dil.jsx("__chatgptClientDefinedWidget"').length - 1;
  if (widgets.length !== expected) return false;
  const code = blocks.filter(
    ({ type }) => type === "code" || type === "mermaid",
  );
  for (const [, index] of widgets) {
    const widget = snapshot.widgets?.[snapshot.constants?.[index]];
    const original = snapshot.references?.[widget?.refIndex]?.data?.data;
    if (
      original?.widget_type !== "code_block" ||
      typeof original.content !== "string"
    )
      return false;
    const matching = code.findIndex(
      (block) =>
        block.language === original.language &&
        block.source.trimEnd() === original.content.trimEnd(),
    );
    if (matching === -1) return false;
    code.splice(matching, 1);
  }
  return true;
}

async function screenshotMermaid(context, source) {
  if (
    source.length > 12_000 ||
    !/^\s*(?:flowchart|graph)\b/.test(source) ||
    source.includes("%%{")
  ) {
    throw new NeedsReview(
      "This Mermaid diagram uses an unsupported format or configuration.",
    );
  }
  const page = await context.newPage();
  try {
    await page.route("**/*", (route) => route.abort());
    await page.setContent(
      '<main id="diagram" style="display:inline-block;padding:12px;background:#fff;color:#111"></main>',
    );
    await page.addScriptTag({ path: mermaidScript });
    await page.evaluate(async (text) => {
      window.mermaid.initialize({
        startOnLoad: false,
        securityLevel: "stricter",
        theme: "neutral",
        maxTextSize: 12_000,
        maxEdges: 100,
        themeVariables: {
          fontFamily: "Noto Sans CJK SC, PingFang SC, sans-serif",
        },
        flowchart: { htmlLabels: false },
      });
      const { svg } = await window.mermaid.render("session-flowchart", text);
      document.getElementById("diagram").innerHTML = svg;
    }, source);
    const figure = page.locator("#diagram");
    await figure.locator("svg").waitFor({ state: "visible" });
    return await capture(figure);
  } finally {
    await page.close();
  }
}

async function capture(element) {
  const bounds = await element.boundingBox();
  if (!bounds || bounds.width * bounds.height > MAX_FIGURE_AREA) {
    throw new NeedsReview("A figure exceeds the maximum render dimensions.");
  }
  return element.screenshot({ animations: "disabled" });
}

async function screenshotFigure(element) {
  // ChatGPT defers painting offscreen content. Make a styled copy at the top of the viewport.
  const figure = await element.evaluateHandle(async (source) => {
    const { width } = source.getBoundingClientRect();
    const style = getComputedStyle(source);
    const overlay = document.createElement("div");
    Object.assign(overlay.style, {
      position: "fixed",
      zIndex: "2147483647",
      inset: "0 auto auto 0",
      width: `${Math.ceil(width)}px`,
      background: "#fff",
      boxSizing: "content-box",
      padding: "4px",
      overflow: "hidden",
      display: "flow-root",
      fontFamily: style.fontFamily,
      fontSize: style.fontSize,
      color: style.color,
      direction: style.direction,
      lineHeight: style.lineHeight,
    });
    const clone = source.cloneNode(true);
    clone.style.setProperty("width", "100%", "important");
    if (clone instanceof HTMLImageElement)
      clone.style.setProperty("display", "block", "important");
    for (const node of [clone, ...clone.querySelectorAll("*")]) {
      node.style.setProperty("content-visibility", "visible", "important");
    }
    overlay.append(clone);
    document.body.append(overlay);
    try {
      const images = [...overlay.querySelectorAll("img")];
      await Promise.all(images.map((image) => image.decode()));
      await new Promise((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(resolve)),
      );
      return overlay;
    } catch (error) {
      overlay.remove();
      throw error;
    }
  });
  try {
    return await capture(figure.asElement());
  } finally {
    await figure.evaluate((overlay) => overlay.remove());
    await figure.dispose();
  }
}

export function hasVisiblePixels(png) {
  const { data, width, height } = PNG.sync.read(png);
  const [r, g, b, alpha] = data;
  let changed = 0;
  const minimum = Math.ceil(width * height * 0.003);
  for (let index = 0; index < data.length; index += 4) {
    if (
      Math.max(
        Math.abs(data[index] - r),
        Math.abs(data[index + 1] - g),
        Math.abs(data[index + 2] - b),
        Math.abs(data[index + 3] - alpha),
      ) > 24 &&
      ++changed >= minimum
    )
      return true;
  }
  return false;
}

export function formatTable([heading, ...rows]) {
  const row = (cells) => `| ${cells.join(" | ")} |`;
  const cells = (input) =>
    input.map((html) =>
      markdown
        .turndown(html)
        .trim()
        .replaceAll("|", "\\|")
        .replace(/\n+/g, "<br>"),
    );
  return [
    row(cells(heading)),
    row(heading.map(() => "---")),
    ...rows.map((values) => row(cells(values))),
  ].join("\n");
}

export async function renderSession(input, proxy, timeoutMs = 65_000) {
  const url = shareUrl(input);
  if (!url)
    throw new NeedsReview("Enter a supported public ChatGPT share URL.");
  const browser = await chromium.launch({
    chromiumSandbox: true,
    headless: true,
    proxy: { server: proxy },
    ...(process.env.SESSION_RENDERER_CHROMIUM
      ? { executablePath: process.env.SESSION_RENDERER_CHROMIUM }
      : {}),
  });
  let timer;
  try {
    return await Promise.race([
      renderPage(browser, url),
      new Promise((_resolve, reject) => {
        timer = setTimeout(
          () => reject(new Error("Rendering timed out.")),
          timeoutMs,
        );
      }),
    ]);
  } finally {
    clearTimeout(timer);
    await browser.close();
  }
}

async function renderPage(browser, url) {
  const context = await browser.newContext({
    viewport: { width: 1280, height: 960 },
    deviceScaleFactor: 2,
    colorScheme: "light",
    acceptDownloads: false,
    serviceWorkers: "block",
  });
  context.setDefaultTimeout(12_000);
  await context.route("**/*", (route) => {
    const resource = new URL(route.request().url());
    if (resource.protocol === "https:" && allowedHosts.has(resource.hostname))
      return route.continue();
    return route.abort();
  });
  const page = await context.newPage();
  const response = await page.goto(url, {
    waitUntil: "domcontentloaded",
    timeout: 25_000,
  });
  if (!response?.ok() || shareUrl(page.url()) !== url)
    throw new NeedsReview("The public share page could not be opened.");
  const snapshot = await page.evaluate(() => {
    const json = document.getElementById("__WEB_MOBILE_DATA__")?.textContent;
    if (!json) return null;
    const { conversation } = JSON.parse(json);
    const messages = conversation?.messages ?? [];
    const message = messages[0];
    const dil = message?.source?.dil;
    return {
      title: conversation?.title,
      messages: messages.length,
      role: message?.role,
      id: message?.id,
      code: dil?.code,
      constants: dil?.constants,
      componentResults: dil?.appData?.opGenui?.componentResults,
      widgets: dil?.clientDefinedWidgets,
      references: message?.source?.references,
    };
  });
  if (
    !snapshot ||
    snapshot.messages !== 1 ||
    snapshot.role !== "assistant" ||
    !snapshot.code ||
    !snapshot.id
  ) {
    throw new NeedsReview(
      "This rich share format is not supported. A single assistant response is required.",
    );
  }
  const section = page.locator(richRoot);
  await section.first().waitFor({ state: "visible" });
  if ((await section.count()) !== 1)
    throw new NeedsReview(
      "The shared response boundaries could not be verified.",
    );
  await page.evaluate(() => document.fonts.ready);
  const blocks = await inventory(
    section,
    resolvedCitations(
      snapshot.code,
      snapshot.constants,
      snapshot.componentResults,
    ),
  );
  const unknown = blocks.filter((block) => block.type === "unknown");
  if (unknown.length)
    throw new NeedsReview(
      `Unsupported rich content at block ${unknown[0].index + 1}.`,
    );
  const visualCounts = await capturedVisualCounts(section, blocks);
  for (const component of ["svg", "grid"]) {
    const expected = snapshot.code.split(`__dil.jsx("${component}"`).length - 1;
    if (visualCounts[component] < expected)
      throw new NeedsReview("One or more original diagrams did not render.");
  }
  if (!hasOriginalCodeWidgets(snapshot, blocks))
    throw new NeedsReview("One or more original code blocks did not render.");

  const parts = [];
  let totalBytes = 0;
  let imageCount = 0;
  for (const block of blocks) {
    if (block.type === "markdown") {
      const text = markdown.turndown(block.html).trim();
      if (text) parts.push({ kind: "markdown", text });
      continue;
    }
    if (block.type === "code") {
      parts.push({
        kind: "markdown",
        text: codeFence(block.source, block.language),
      });
      continue;
    }
    if (block.type === "table") {
      parts.push({ kind: "markdown", text: formatTable(block.rows) });
      continue;
    }
    if (++imageCount > MAX_IMAGES)
      throw new NeedsReview("The share contains too many figures.");
    const element = section.locator(":scope > *").nth(block.index);
    let png;
    if (block.type === "mermaid") {
      png = await screenshotMermaid(context, block.source);
    } else if (block.zoom) {
      const figure = element.locator(':scope > img[data-d-component="svg"]');
      png = await screenshotFigure(figure);
    } else {
      png = await screenshotFigure(element);
    }
    totalBytes += png.length;
    if (png.length > MAX_PNG || totalBytes > MAX_IMAGE_TOTAL)
      throw new NeedsReview(
        "The rendered figures exceed the import size limit.",
      );
    if (!hasVisiblePixels(png))
      throw new NeedsReview(`Figure at block ${block.index + 1} is blank.`);
    parts.push({
      kind: "image",
      component: block.component,
      alt: block.alt.replace(/\s+/g, " ").slice(0, 500),
      png: png.toString("base64"),
    });
    if (block.caption)
      parts.push({ kind: "markdown", text: markdown.turndown(block.caption) });
  }
  if (!imageCount || !parts.some((block) => block.kind === "markdown")) {
    throw new NeedsReview(
      "The rendered snapshot did not contain the expected conversation and figures.",
    );
  }
  return {
    title: snapshot.title || "ChatGPT 会话",
    message_id: snapshot.id,
    parts,
  };
}
