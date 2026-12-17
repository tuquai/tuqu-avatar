import test from "node:test";
import assert from "node:assert/strict";

import {
  DEFAULT_SEARXNG_URL,
  MAX_RESULTS,
  buildSearchUrl,
  executeWebSearch,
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
