import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

/**
 * Default SearXNG JSON search endpoint used when `SEARXNG_URL` is unset.
 */
export const DEFAULT_SEARXNG_URL = "http://127.0.0.1:18088/search?format=json";

/**
 * Maximum number of search results returned per `web_search` tool call.
 */
export const MAX_RESULTS = 6;

export interface SearchResultItem {
  title: string;
  url: string;
  content: string;
}

interface SearxngResponse {
  results?: Array<{
    title?: unknown;
    url?: unknown;
    content?: unknown;
  }>;
}

/**
 * Resolve the configured SearXNG URL from environment variables.
 * Prefers `SEARXNG_URL`, falls back to legacy `LT_OPENCLAW_SEARXNG`, then default.
 */
export function resolveSearxngUrl(env: NodeJS.ProcessEnv = process.env): string {
  const fromPrimary = (env.SEARXNG_URL || "").trim();
  if (fromPrimary) return fromPrimary;
  const fromLegacy = (env.LT_OPENCLAW_SEARXNG || "").trim();
  if (fromLegacy) return fromLegacy;
  return DEFAULT_SEARXNG_URL;
}

/**
 * Build the final SearXNG search URL for `query`, preserving any configured
 * path/query parameters while ensuring `/search` and `format=json` are set.
 */
export function buildSearchUrl(rawUrl: string | undefined, query: string): URL {
  const base = (rawUrl || "").trim() || DEFAULT_SEARXNG_URL;
  const url = new URL(base);
  if (!url.pathname || url.pathname === "/") {
    url.pathname = "/search";
  }
  if (!url.searchParams.has("format")) {
    url.searchParams.set("format", "json");
  }
  url.searchParams.set("q", query);
  return url;
}

/**
 * Normalize raw SearXNG results into at most `MAX_RESULTS` items, each
 * guaranteed to contain `title`, `url`, and `content` string fields.
 */
export function normalizeResults(rawResults: unknown, limit: number = MAX_RESULTS): SearchResultItem[] {
  if (!Array.isArray(rawResults)) return [];
  const cap = Math.max(0, Math.min(limit, MAX_RESULTS));
  return rawResults.slice(0, cap).map((item) => {
    const rec = (item && typeof item === "object" ? item : {}) as Record<string, unknown>;
    const title = String(rec.title ?? "").trim() || "(no title)";
    const url = String(rec.url ?? "").trim();
    const content = String(rec.content ?? "").trim();
    return { title, url, content };
  });
}

export function formatResultsText(results: SearchResultItem[]): string {
  if (results.length === 0) return "No results.";
  return results
    .map((r, i) => `${i + 1}. ${r.title}\n${r.url}\n${r.content}`)
    .join("\n\n");
}

/**
 * Execute one SearXNG query. Exported separately so unit tests can inject a
 * custom `fetchImpl` or `env` without spawning pi.
 */
export async function executeWebSearch(
  queryInput: unknown,
  options?: {
    env?: NodeJS.ProcessEnv;
    signal?: AbortSignal;
    fetchImpl?: typeof fetch;
    timeoutMs?: number;
  },
) {
  const query = String(queryInput ?? "").trim();
  if (!query) {
    return {
      content: [{ type: "text" as const, text: "Search query must not be empty." }],
      isError: true,
      details: { query: "", count: 0, total: 0, results: [] as SearchResultItem[] },
    };
  }

  const searxngUrl = resolveSearxngUrl(options?.env);
  let url: URL;
  try {
    url = buildSearchUrl(searxngUrl, query);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return {
      content: [{ type: "text" as const, text: `Invalid SEARXNG_URL (${searxngUrl}): ${message}` }],
      isError: true,
      details: { query, count: 0, total: 0, results: [] as SearchResultItem[] },
    };
  }

  const timeoutMs = options?.timeoutMs ?? 15000;
  const timeoutSignal = AbortSignal.timeout(timeoutMs);
  const combinedSignal = options?.signal
    ? AbortSignal.any([options.signal, timeoutSignal])
    : timeoutSignal;

  const fetchFn = options?.fetchImpl ?? fetch;

  let res: Response;
  try {
    res = await fetchFn(url, { signal: combinedSignal });
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return {
      content: [{ type: "text" as const, text: `SearXNG request failed: ${message}` }],
      isError: true,
      details: { query, count: 0, total: 0, results: [] as SearchResultItem[] },
    };
  }

  if (!res.ok) {
    return {
      content: [{ type: "text" as const, text: `SearXNG HTTP ${res.status}` }],
      isError: true,
      details: { query, status: res.status, count: 0, total: 0, results: [] as SearchResultItem[] },
    };
  }

  let data: SearxngResponse;
  try {
    data = (await res.json()) as SearxngResponse;
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return {
      content: [{ type: "text" as const, text: `SearXNG invalid JSON response: ${message}` }],
      isError: true,
      details: { query, count: 0, total: 0, results: [] as SearchResultItem[] },
    };
  }

  const total = Array.isArray(data.results) ? data.results.length : 0;
  const results = normalizeResults(data.results, MAX_RESULTS);
  return {
    content: [{ type: "text" as const, text: formatResultsText(results) }],
    details: {
      query,
      count: results.length,
      total,
      results,
    },
  };
}

/**
 * `web_search` pi extension backed by SearXNG (`SEARXNG_URL`, default
 * `http://127.0.0.1:18088/search?format=json`).
 */
export default function (pi: ExtensionAPI) {
  pi.registerTool({
    name: "web_search",
    label: "Web search",
    description:
      "Search the web through SearXNG. Use for current facts, documentation, or web references. Returns up to 6 results with title, url, and content.",
    promptSnippet: "Search the web via SearXNG and return up to 6 results (title, url, content)",
    parameters: {
      type: "object",
      properties: {
        query: { type: "string", description: "Search query" },
      },
      required: ["query"],
      additionalProperties: false,
    } as never,
    async execute(_toolCallId, params, signal) {
      const query = (params as { query?: unknown } | undefined)?.query;
      return executeWebSearch(query, { signal });
    },
  });
}
