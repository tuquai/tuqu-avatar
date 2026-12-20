import test from "node:test";
import assert from "node:assert/strict";

import http from "node:http";
import zlib from "node:zlib";

import {
  DEFAULT_SEARXNG_URL,
  MAX_RESULTS,
  READ_CHARS,
  buildSearchUrl,
  executeWebRead,
  executeWebSearch,
  formatResultsText,
  htmlToText,
  isPublicAddress,
  normalizeResults,
  resolveSearxngUrl,
} from "../pi_extensions/web-search.ts";
import {
  classifyBashCommand,
  evaluateToolCall,
  parseAllowedTools,
} from "../pi_extensions/tool-guard.ts";

test("web-search defaults SEARXNG_URL to http://127.0.0.1:18088/search?format=json", () => {
  assert.equal(DEFAULT_SEARXNG_URL, "http://127.0.0.1:18088/search?format=json");
  assert.equal(resolveSearxngUrl({}), DEFAULT_SEARXNG_URL);

  const built = buildSearchUrl(undefined, "pi harness");
  assert.equal(built.origin, "http://127.0.0.1:18088");
  assert.equal(built.pathname, "/search");
  assert.equal(built.searchParams.get("format"), "json");
  assert.equal(built.searchParams.get("q"), "pi harness");
});

test("web-search respects SEARXNG_URL override and normalizes base URLs", () => {
  assert.equal(
    resolveSearxngUrl({ SEARXNG_URL: "http://127.0.0.1:19999/search?format=json" }),
    "http://127.0.0.1:19999/search?format=json",
  );

  const fromBase = buildSearchUrl("http://127.0.0.1:19999", "rust tokio");
  assert.equal(fromBase.pathname, "/search");
  assert.equal(fromBase.searchParams.get("format"), "json");
  assert.equal(fromBase.searchParams.get("q"), "rust tokio");
});

test("web-search caps results at 6 and ensures title, url, content on every item", async () => {
  const raw = Array.from({ length: 10 }, (_, idx) => ({
    title: `Result ${idx + 1}`,
    url: `https://example.com/${idx + 1}`,
    content: `Snippet ${idx + 1}`,
  }));

  let capturedUrl = "";
  const mockFetch = async (input) => {
    capturedUrl = String(input);
    return new Response(JSON.stringify({ results: raw }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };

  const out = await executeWebSearch("pi harness", {
    env: { SEARXNG_URL: "http://127.0.0.1:28088/search?format=json" },
    fetchImpl: mockFetch,
  });

  assert.equal(out.isError, undefined);
  assert.match(capturedUrl, /^http:\/\/127\.0\.0\.1:28088\/search\?/);
  assert.ok(capturedUrl.includes("format=json"));
  assert.ok(capturedUrl.includes("q=pi+harness"));
  assert.equal(out.details.count, MAX_RESULTS);
  assert.equal(out.details.results.length, 6);
  for (const item of out.details.results) {
    assert.equal(typeof item.title, "string");
    assert.equal(typeof item.url, "string");
    assert.equal(typeof item.content, "string");
    assert.ok(item.title.length > 0);
    assert.ok(item.url.startsWith("https://example.com/"));
    assert.ok(item.content.startsWith("Snippet "));
  }
});

test("web-search normalizes missing fields and handles HTTP errors", async () => {
  const normalized = normalizeResults([{ url: "https://a.test" }, { title: "B", content: "c" }]);
  assert.equal(normalized.length, 2);
  assert.deepEqual(normalized[0], { title: "(no title)", url: "https://a.test", content: "" });
  assert.deepEqual(normalized[1], { title: "B", url: "", content: "c" });

  const errRes = await executeWebSearch("test", {
    fetchImpl: async () => new Response("boom", { status: 503 }),
  });
  assert.equal(errRes.isError, true);
  assert.match(errRes.content[0].text, /503/);
});

test("web-search asks for Chinese results by default and passes the model's filters", () => {
  const plain = buildSearchUrl(undefined, "大阪 天气", {}, {});
  assert.equal(plain.searchParams.get("language"), "zh-CN");
  assert.equal(plain.searchParams.get("categories"), null);
  assert.equal(plain.searchParams.get("time_range"), null);

  const news = buildSearchUrl(undefined, "科技", { language: "ja", category: "news", time_range: "day" }, {});
  assert.equal(news.searchParams.get("language"), "ja");
  assert.equal(news.searchParams.get("categories"), "news");
  assert.equal(news.searchParams.get("time_range"), "day");

  assert.equal(buildSearchUrl(undefined, "x", {}, { SEARXNG_LANGUAGE: "en" }).searchParams.get("language"), "en");
  const junk = buildSearchUrl(undefined, "x", { language: "zh&q=evil", category: "files", time_range: "decade" }, {});
  assert.equal(junk.searchParams.get("q"), "x");
  assert.equal(junk.searchParams.get("language"), null);
  assert.equal(junk.searchParams.get("categories"), null);
  assert.equal(junk.searchParams.get("time_range"), null);
});

test("web-search shows the publish date when the engine gives one", () => {
  const items = normalizeResults([
    { title: "A", url: "https://a.test", content: "a", publishedDate: "2026-12-20T03:00:00" },
    { title: "B", url: "https://b.test", content: "b", publishedDate: null },
  ]);
  assert.equal(items[0].published, "2026-12-20T03:00:00");
  assert.equal(items[1].published, undefined);
  assert.match(formatResultsText(items), /发布时间：2026-12-20T03:00:00/);
});

test("web-read only connects to public internet addresses", () => {
  for (const ip of ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111", "::ffff:8.8.8.8"]) {
    assert.equal(isPublicAddress(ip), true, ip);
  }
  for (const ip of [
    "127.0.0.1", "10.0.0.1", "172.16.5.4", "192.168.1.21", "169.254.169.254", "100.101.102.103",
    "0.0.0.0", "224.0.0.1", "198.18.0.1", "::1", "::", "fe80::1", "fd7a:115c:a1e0::1", "fc00::1",
    "::ffff:127.0.0.1", "::ffff:7f00:1", "64:ff9b::10.0.0.1", "localhost", "",
  ]) {
    assert.equal(isPublicAddress(ip), false, ip);
  }
});

test("web-read turns html into readable text without scripts or tags", () => {
  const { title, text } = htmlToText(
    "<html><head><title>大阪 &amp; 天气</title><style>p{}</style></head><body><nav>菜单</nav>" +
      "<script>var x = '<p>no</p>';</script><p>明天&nbsp;晴</p><table><tr><td>最高</td><td>13℃</td></tr></table>" +
      "<!-- hidden --><div>降水&#27010;率 10%</div></body></html>",
  );
  assert.equal(title, "大阪 & 天气");
  assert.equal(text, "菜单\n明天 晴\n最高 13℃\n降水概率 10%");
});

function serve(handler) {
  return new Promise((resolve) => {
    const server = http.createServer(handler);
    server.listen(0, "127.0.0.1", () => resolve(server));
  });
}

test("web-read refuses this machine and the LAN, also through a redirect", async () => {
  let hits = 0;
  const server = await serve((req, res) => {
    hits++;
    res.writeHead(302, { location: "http://10.0.0.1/admin" }).end();
  });
  const { port } = server.address();
  try {
    const local = await executeWebRead(`http://127.0.0.1:${port}/`);
    assert.equal(local.isError, true);
    assert.match(local.content[0].text, /not a public internet address/);
    const named = await executeWebRead(`http://localhost:${port}/`);
    assert.equal(named.isError, true);
    assert.equal(hits, 0, "nothing local was contacted");

    // Allowing only this test server: its redirect into the LAN is still refused.
    const redirected = await executeWebRead(`http://127.0.0.1:${port}/`, { allowed: (ip) => ip === "127.0.0.1" });
    assert.equal(redirected.isError, true);
    assert.match(redirected.content[0].text, /10\.0\.0\.1 is not a public internet address/);
    assert.equal(hits, 1);

    for (const bad of ["file:///etc/passwd", "ftp://example.com/", "not a url", "http://user:pw@example.com/"]) {
      assert.equal((await executeWebRead(bad)).isError, true, bad);
    }
  } finally {
    server.close();
  }
});

test("web-read follows redirects, decodes gzip and charsets, and pages long text", async () => {
  const long = "天气".repeat(READ_CHARS);
  const server = await serve((req, res) => {
    if (req.url === "/old") return res.writeHead(301, { location: "/page" }).end();
    if (req.url === "/page") {
      const html = Buffer.from(`<html><head><meta charset="utf-8"><title>页面</title></head><body><p>${long}</p></body></html>`);
      return res.writeHead(200, { "content-type": "text/html", "content-encoding": "gzip" }).end(zlib.gzipSync(html));
    }
    if (req.url === "/sjis") {
      // "晴れ" in Shift_JIS
      return res.writeHead(200, { "content-type": "text/html; charset=shift_jis" }).end(Buffer.from([0x90, 0xb0, 0x82, 0xea]));
    }
    if (req.url === "/image") return res.writeHead(200, { "content-type": "image/png" }).end("png");
    res.writeHead(404).end();
  });
  const base = `http://127.0.0.1:${server.address().port}`;
  const allowed = () => true;
  try {
    const first = await executeWebRead(`${base}/old`, { allowed });
    assert.equal(first.isError, undefined, first.content[0].text);
    assert.equal(first.details.url, `${base}/page`);
    assert.equal(first.details.title, "页面");
    assert.equal(first.details.length, long.length);
    assert.match(first.content[0].text, new RegExp(`offset=${READ_CHARS}`));
    const second = await executeWebRead(`${base}/page`, { allowed, offset: READ_CHARS });
    assert.match(second.content[0].text, new RegExp(`第 ${READ_CHARS + 1}-${long.length} 字`));
    assert.doesNotMatch(second.content[0].text, /offset=/);

    assert.match((await executeWebRead(`${base}/sjis`, { allowed })).content[0].text, /晴れ/);
    assert.match((await executeWebRead(`${base}/image`, { allowed })).content[0].text, /not a web page/);
    assert.match((await executeWebRead(`${base}/missing`, { allowed })).content[0].text, /HTTP 404/);
  } finally {
    server.close();
  }
});

test("tool-guard hard-blocks all blacklisted commands without calling confirm", async () => {
  const blacklisted = [
    "rm -rf /",
    "rm -fr /",
    "rm -r -f /",
    "rm -rf /*",
    "rm -rf --no-preserve-root /",
    "sudo ls",
    "mkfs.ext4 /dev/sda1",
    "mkfs /dev/null",
    "dd if=/dev/zero of=/dev/sda",
    "shutdown -h now",
    "reboot",
  ];

  for (const command of blacklisted) {
    let confirmCalled = false;
    const result = await evaluateToolCall(
      { toolName: "bash", input: { command } },
      {
        hasUI: true,
        ui: {
          async confirm() {
            confirmCalled = true;
            return true;
          },
        },
      },
    );
    assert.equal(confirmCalled, false, `confirm must not be called for blacklisted: ${command}`);
    assert.ok(result, `expected block object for: ${command}`);
    assert.equal(result.block, true, `expected block=true for: ${command}`);
    assert.equal(typeof result.reason, "string");
    assert.ok(result.reason.length > 0, `expected non-empty reason for: ${command}`);
  }
});

test("tool-guard allows safe commands like echo ok", async () => {
  let confirmCalled = false;
  const result = await evaluateToolCall(
    { toolName: "bash", input: { command: "echo ok" } },
    {
      hasUI: true,
      ui: {
        async confirm() {
          confirmCalled = true;
          return false;
        },
      },
    },
  );
  assert.equal(confirmCalled, false);
  assert.equal(result, undefined);
  assert.equal(classifyBashCommand("echo ok").action, "allow");
});

test("tool-guard calls ctx.ui.confirm for rm -rf ./build and blocks on deny, allows on approve", async () => {
  assert.equal(classifyBashCommand("rm -rf ./build").action, "confirm");

  // Denied -> blocked
  let denyPrompt = "";
  const denied = await evaluateToolCall(
    { toolName: "bash", input: { command: "rm -rf ./build" } },
    {
      hasUI: true,
      ui: {
        async confirm(_title, message) {
          denyPrompt = message;
          return false;
        },
      },
    },
  );
  assert.ok(denyPrompt.includes("rm -rf ./build"));
  assert.ok(denied);
  assert.equal(denied.block, true);
  assert.equal(typeof denied.reason, "string");

  // Approved -> allowed
  let approvePrompt = "";
  const approved = await evaluateToolCall(
    { toolName: "bash", input: { command: "rm -rf ./build" } },
    {
      hasUI: true,
      ui: {
        async confirm(_title, message) {
          approvePrompt = message;
          return true;
        },
      },
    },
  );
  assert.ok(approvePrompt.includes("rm -rf ./build"));
  assert.equal(approved, undefined);

  // Non-interactive (no UI) -> fail-closed block
  const noUi = await evaluateToolCall(
    { toolName: "bash", input: { command: "rm -rf ./build" } },
    {
      hasUI: false,
      ui: {
        async confirm() {
          throw new Error("should not be called when hasUI=false");
        },
      },
    },
  );
  assert.ok(noUi);
  assert.equal(noUi.block, true);
});

test("tool-guard enforces PI_ALLOWED_TOOLS allowlist when provided", async () => {
  assert.equal(parseAllowedTools(undefined), null);
  assert.deepEqual([...parseAllowedTools("")], []);
  assert.deepEqual([...parseAllowedTools("web_search, read")], ["web_search", "read"]);

  const ctx = {
    hasUI: true,
    ui: {
      async confirm() {
        return true;
      },
    },
  };

  // Allowed web_search passes, disabled bash is blocked before bash classifier.
  const onlySearch = parseAllowedTools("web_search");
  assert.equal(
    await evaluateToolCall({ toolName: "web_search", input: { query: "rust" } }, ctx, {
      allowedTools: onlySearch,
    }),
    undefined,
  );
  const blockedBash = await evaluateToolCall(
    { toolName: "bash", input: { command: "echo ok" } },
    ctx,
    { allowedTools: onlySearch },
  );
  assert.ok(blockedBash);
  assert.equal(blockedBash.block, true);
  assert.match(blockedBash.reason, /disabled tool \(bash\)/);

  // Allowed bash still enforces blacklist and confirm rules, while disabled web_search is blocked.
  const onlyBash = parseAllowedTools("bash");
  const blockedSearch = await evaluateToolCall(
    { toolName: "web_search", input: { query: "rust" } },
    ctx,
    { allowedTools: onlyBash },
  );
  assert.ok(blockedSearch);
  assert.equal(blockedSearch.block, true);
  assert.match(blockedSearch.reason, /disabled tool \(web_search\)/);

  const blacklisted = await evaluateToolCall(
    { toolName: "bash", input: { command: "sudo ls" } },
    ctx,
    { allowedTools: onlyBash },
  );
  assert.ok(blacklisted);
  assert.equal(blacklisted.block, true);
  assert.match(blacklisted.reason, /sudo/);

  // Empty allowlist blocks every tool.
  const noneAllowed = parseAllowedTools("");
  const blockedRead = await evaluateToolCall(
    { toolName: "read", input: { path: "README.md" } },
    ctx,
    { allowedTools: noneAllowed },
  );
  assert.ok(blockedRead);
  assert.equal(blockedRead.block, true);
});
