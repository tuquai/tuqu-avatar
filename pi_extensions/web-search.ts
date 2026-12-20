import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { lookup as dnsLookup } from "node:dns";
import * as http from "node:http";
import * as https from "node:https";
import { isIP } from "node:net";
import * as zlib from "node:zlib";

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
  /** Publication date when the engine reports one (news results mostly). */
  published?: string;
}

/** Optional SearXNG filters the model may pass along with the query. */
export interface SearchOptions {
  /** SearXNG language code such as zh-CN, ja or en; "all" searches every language. */
  language?: string;
  /** "general" (default) or "news". */
  category?: string;
  /** Only results from the last day, week, month or year. */
  time_range?: string;
}

/** Language used when neither the model nor SEARXNG_LANGUAGE picks one. */
export const DEFAULT_LANGUAGE = "zh-CN";
const CATEGORIES = new Set(["general", "news"]);
const TIME_RANGES = new Set(["day", "week", "month", "year"]);

interface SearxngResponse {
  results?: Array<{
    title?: unknown;
    url?: unknown;
    content?: unknown;
    publishedDate?: unknown;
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
export function buildSearchUrl(
  rawUrl: string | undefined,
  query: string,
  options: SearchOptions = {},
  env: NodeJS.ProcessEnv = process.env,
): URL {
  const base = (rawUrl || "").trim() || DEFAULT_SEARXNG_URL;
  const url = new URL(base);
  if (!url.pathname || url.pathname === "/") {
    url.pathname = "/search";
  }
  if (!url.searchParams.has("format")) {
    url.searchParams.set("format", "json");
  }
  url.searchParams.set("q", query);
  const language = (options.language || "").trim() || (env.SEARXNG_LANGUAGE || "").trim() || DEFAULT_LANGUAGE;
  if (/^(all|auto|[a-z]{2,3}(-[A-Za-z]{2,4})?)$/.test(language)) {
    url.searchParams.set("language", language);
  }
  if (options.category && CATEGORIES.has(options.category)) {
    url.searchParams.set("categories", options.category);
  }
  if (options.time_range && TIME_RANGES.has(options.time_range)) {
    url.searchParams.set("time_range", options.time_range);
  }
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
    const published = String(rec.publishedDate ?? "").trim();
    return published && published !== "None" ? { title, url, content, published } : { title, url, content };
  });
}

export function formatResultsText(results: SearchResultItem[]): string {
  if (results.length === 0) return "No results.";
  return results
    .map((r, i) => `${i + 1}. ${r.title}\n${r.url}${r.published ? `\n发布时间：${r.published}` : ""}\n${r.content}`)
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
    search?: SearchOptions;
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
    url = buildSearchUrl(searxngUrl, query, options?.search, options?.env);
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
 * Characters of page text returned per `web_read` call. Small on purpose: every character goes
 * into the next model round, and a local model reads a few hundred tokens a second.
 */
export const READ_CHARS = 3000;
/** Raw (decompressed) bytes read from a page before giving up on the rest. */
export const MAX_PAGE_BYTES = 3 * 1024 * 1024;
const MAX_REDIRECTS = 4;

function v4Parts(ip: string): number[] | null {
  const parts = ip.split(".").map((p) => Number(p));
  return parts.length === 4 && parts.every((n) => Number.isInteger(n) && n >= 0 && n <= 255) ? parts : null;
}

function publicV4(ip: string): boolean {
  const p = v4Parts(ip);
  if (!p) return false;
  const [a, b] = p;
  return !(
    a === 0 || a === 10 || a === 127 || a >= 224 ||
    (a === 100 && b >= 64 && b < 128) || // carrier-grade NAT and Tailscale
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b < 32) ||
    (a === 192 && b === 168) ||
    (a === 192 && b === 0 && p[2] === 0) ||
    (a === 198 && (b === 18 || b === 19))
  );
}

/**
 * True for an address on the public internet. `web_read` connects only to these, so a viewer
 * cannot point the host at the LAN, this machine or a cloud metadata address.
 */
export function isPublicAddress(ip: string): boolean {
  const kind = isIP(ip);
  if (kind === 4) return publicV4(ip);
  if (kind !== 6) return false;
  const lower = ip.toLowerCase();
  const mapped = lower.match(/^(?:0*:)*:?ffff:(\d+\.\d+\.\d+\.\d+)$/) || lower.match(/^64:ff9b::(\d+\.\d+\.\d+\.\d+)$/);
  if (mapped) return publicV4(mapped[1]);
  if (lower === "::" || lower === "::1") return false;
  const head = parseInt(lower.split(":")[0] || "0", 16);
  if ((head & 0xfe00) === 0xfc00) return false; // unique local, Tailscale fd7a:
  if ((head & 0xffc0) === 0xfe80) return false; // link local
  if ((head & 0xff00) === 0xff00) return false; // multicast
  if (lower.startsWith("::ffff:") || lower.startsWith("0:0:0:0:0:ffff:")) return false; // hex-mapped v4
  return (head & 0xe000) === 0x2000; // global unicast 2000::/3 only
}

const ENTITIES: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'", nbsp: " ", "#39": "'" };

function decodeEntities(text: string): string {
  return text.replace(/&(#x[0-9a-f]+|#\d+|[a-z]+\d*|#39);/gi, (all, name: string) => {
    if (name[0] === "#") {
      const code = name[1] === "x" || name[1] === "X" ? parseInt(name.slice(2), 16) : parseInt(name.slice(1), 10);
      return Number.isFinite(code) && code > 0 && code < 0x110000 ? String.fromCodePoint(code) : all;
    }
    return ENTITIES[name.toLowerCase()] ?? all;
  });
}

/** Page title and readable text of an HTML document: no scripts, styles, tags or blank lines. */
export function htmlToText(html: string): { title: string; text: string } {
  const title = decodeEntities((html.match(/<title[^>]*>([\s\S]*?)<\/title>/i)?.[1] ?? "").replace(/\s+/g, " ").trim());
  const body = html
    .replace(/<!--[\s\S]*?-->/g, " ")
    .replace(/<(script|style|noscript|svg|template|iframe|head)\b[\s\S]*?<\/\1\s*>/gi, " ")
    .replace(/<(br|hr)\b[^>]*>/gi, "\n")
    .replace(/<\/?(p|div|section|article|header|footer|li|ul|ol|tr|table|h[1-6]|dt|dd|blockquote|pre|nav|aside|main|form)\b[^>]*>/gi, "\n")
    .replace(/<\/?(td|th)\b[^>]*>/gi, " ")
    .replace(/<[^>]+>/g, " ");
  const text = decodeEntities(body)
    .split("\n")
    .map((line) => line.replace(/[ \t\r\f\v 　]+/g, " ").trim())
    .filter((line) => line.length > 0)
    .join("\n");
  return { title, text };
}

function charsetOf(contentType: string, head: string): string {
  const fromHeader = contentType.match(/charset=["']?([\w-]+)/i)?.[1];
  const fromMeta = head.match(/<meta[^>]+charset=["']?([\w-]+)/i)?.[1];
  return (fromHeader || fromMeta || "utf-8").toLowerCase();
}

function decodeBody(bytes: Buffer, contentType: string): string {
  const label = charsetOf(contentType, bytes.subarray(0, 4096).toString("latin1"));
  try {
    return new TextDecoder(label).decode(bytes);
  } catch {
    return new TextDecoder("utf-8").decode(bytes);
  }
}

interface Fetched {
  status: number;
  location?: string;
  contentType: string;
  body: Buffer;
}

/**
 * One GET whose connection only goes to addresses `allowed` accepts: literal IPs are checked
 * here, host names at DNS lookup time, so a name cannot resolve to the LAN between check and use.
 */
function getOnce(url: URL, allowed: (ip: string) => boolean, signal: AbortSignal): Promise<Fetched> {
  return new Promise((resolve, reject) => {
    const host = url.hostname.replace(/^\[|\]$/g, "");
    if (isIP(host) && !allowed(host)) {
      reject(new Error(`refused: ${host} is not a public internet address`));
      return;
    }
    const lookup = (hostname: string, options: object, cb: (...args: unknown[]) => void) => {
      dnsLookup(hostname, { ...options, all: true }, (err, addresses) => {
        if (err) return cb(err);
        const list = (addresses as Array<{ address: string; family: number }>) ?? [];
        const bad = list.find((a) => !allowed(a.address));
        if (bad || list.length === 0) {
          return cb(new Error(`refused: ${hostname} resolves to ${bad?.address ?? "nothing"}, not a public internet address`));
        }
        if ((options as { all?: boolean }).all) return cb(null, list);
        cb(null, list[0].address, list[0].family);
      });
    };
    const client = url.protocol === "https:" ? https : http;
    const req = client.request(
      url,
      {
        method: "GET",
        lookup: lookup as never,
        signal,
        headers: {
          "user-agent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36",
          accept: "text/html,application/xhtml+xml,text/plain;q=0.9,application/json;q=0.8,*/*;q=0.5",
          "accept-language": "zh-CN,zh;q=0.9,ja;q=0.7,en;q=0.6",
          "accept-encoding": "gzip, deflate, br",
        },
      },
      (res) => {
        const status = res.statusCode ?? 0;
        const contentType = String(res.headers["content-type"] ?? "");
        if (status >= 300 && status < 400 && res.headers.location) {
          res.resume();
          resolve({ status, location: String(res.headers.location), contentType, body: Buffer.alloc(0) });
          return;
        }
        const encoding = String(res.headers["content-encoding"] ?? "").toLowerCase();
        const stream =
          encoding === "gzip" ? res.pipe(zlib.createGunzip())
          : encoding === "deflate" ? res.pipe(zlib.createInflate())
          : encoding === "br" ? res.pipe(zlib.createBrotliDecompress())
          : res;
        const chunks: Buffer[] = [];
        let size = 0;
        let done = false;
        const finish = () => {
          if (done) return;
          done = true;
          resolve({ status, contentType, body: Buffer.concat(chunks) });
        };
        stream.on("data", (chunk: Buffer) => {
          if (done) return;
          size += chunk.length;
          chunks.push(chunk);
          if (size >= MAX_PAGE_BYTES) {
            finish();
            req.destroy();
          }
        });
        stream.on("end", finish);
        stream.on("error", (err) => {
          if (done) return;
          done = true;
          reject(err);
        });
      },
    );
    req.on("error", reject);
    req.end();
  });
}

/**
 * Fetch `rawUrl` and return its readable text from character `offset`, at most `READ_CHARS`.
 * `allowed` decides which addresses may be connected to (default: public internet only).
 */
export async function executeWebRead(
  rawUrl: unknown,
  options?: { offset?: unknown; signal?: AbortSignal; timeoutMs?: number; allowed?: (ip: string) => boolean },
) {
  const fail = (text: string) => ({
    content: [{ type: "text" as const, text }],
    isError: true,
    details: { url: String(rawUrl ?? ""), length: 0 },
  });
  let url: URL;
  try {
    url = new URL(String(rawUrl ?? "").trim());
  } catch {
    return fail("web_read needs a full http(s) URL, for example one from web_search.");
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") return fail("web_read only opens http and https pages.");
  if (url.username || url.password) return fail("web_read does not open URLs with credentials.");
  const allowed = options?.allowed ?? isPublicAddress;
  const timeout = AbortSignal.timeout(options?.timeoutMs ?? 15000);
  const signal = options?.signal ? AbortSignal.any([options.signal, timeout]) : timeout;

  let page: Fetched;
  try {
    for (let hop = 0; ; hop++) {
      page = await getOnce(url, allowed, signal);
      if (!page.location) break;
      if (hop >= MAX_REDIRECTS) return fail(`Too many redirects from ${String(rawUrl)}.`);
      const next = new URL(page.location, url);
      if (next.protocol !== "http:" && next.protocol !== "https:") return fail(`Redirected to an unsupported URL: ${next.href}`);
      url = next;
    }
  } catch (err) {
    return fail(`Could not open ${url.href}: ${err instanceof Error ? err.message : String(err)}`);
  }
  if (page.status < 200 || page.status >= 300) return fail(`${url.href} answered HTTP ${page.status}.`);
  const type = page.contentType.toLowerCase();
  if (type && !/(text\/|html|json|xml)/.test(type)) return fail(`${url.href} is not a web page (${page.contentType}).`);

  const raw = decodeBody(page.body, page.contentType);
  const { title, text } = /html|xml/.test(type) || /^\s*</.test(raw) ? htmlToText(raw) : { title: "", text: raw.trim() };
  const start = Math.max(0, Math.min(Number(options?.offset) || 0, text.length));
  const part = text.slice(start, start + READ_CHARS);
  const end = start + part.length;
  const more = end < text.length ? `\n\n（还有 ${text.length - end} 字没显示：要看后面的，用 offset=${end} 再读一次）` : "";
  const header = `${title ? `${title}\n` : ""}${url.href}\n（第 ${start + 1}-${end} 字，共 ${text.length} 字）\n\n`;
  return {
    content: [{ type: "text" as const, text: part ? header + part + more : `${url.href} has no readable text.` }],
    details: { url: url.href, title, length: text.length, offset: start },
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
      "Search the web through SearXNG. Returns up to 6 results with title, url, a short snippet and, for news, the publish date. " +
      "Answer from the snippets when they already hold the answer. Only when they do not (weather, prices, scores, schedules), " +
      "open the single best result with web_read; one search and at most one page is usually enough, since the listener is waiting. " +
      "Use category \"news\" with time_range \"day\" or \"week\" for recent news. Results default to Chinese (zh-CN); " +
      "pass language \"all\", \"ja\" or \"en\" for local or foreign sources.",
    promptSnippet: "Search the web via SearXNG (title, url, snippet); open results with web_read for the details",
    parameters: {
      type: "object",
      properties: {
        query: { type: "string", description: "Search query" },
        language: { type: "string", description: "Result language: zh-CN (default), all, ja, en ..." },
        category: { type: "string", enum: ["general", "news"], description: "general (default) or news" },
        time_range: { type: "string", enum: ["day", "week", "month", "year"], description: "Only recent results" },
      },
      required: ["query"],
      additionalProperties: false,
    } as never,
    async execute(_toolCallId, params, signal) {
      const p = (params ?? {}) as { query?: unknown } & SearchOptions;
      return executeWebSearch(p.query, {
        signal,
        search: { language: p.language, category: p.category, time_range: p.time_range },
      });
    },
  });
  pi.registerTool({
    name: "web_read",
    label: "Read web page",
    description:
      `Open a public web page (usually a web_search result) and return its readable text, ${READ_CHARS} characters at a time. ` +
      "Use it only when the snippets do not contain the answer, and answer once the text you have holds it; read further " +
      "(offset) or another page only if it does not. LAN and local addresses are refused.",
    promptSnippet: "Read the text of a public web page found with web_search",
    parameters: {
      type: "object",
      properties: {
        url: { type: "string", description: "Full http(s) URL" },
        offset: { type: "number", description: "Character offset to start from (default 0)" },
      },
      required: ["url"],
      additionalProperties: false,
    } as never,
    async execute(_toolCallId, params, signal) {
      const p = (params ?? {}) as { url?: unknown; offset?: unknown };
      return executeWebRead(p.url, { offset: p.offset, signal });
    },
  });
}
