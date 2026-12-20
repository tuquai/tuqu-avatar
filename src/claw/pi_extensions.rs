//! Path helpers for repository-bundled pi 1.7.0 TypeScript extensions.
//!
//! Mirrors `workers/rife_worker.py` in resolving runtime assets relative to
//! `CARGO_MANIFEST_DIR` so [`crate::claw::pi_client::PiRoleConfig`] and tests
//! can attach `-e pi_extensions/web-search.ts` and `-e pi_extensions/tool-guard.ts`.

use std::path::{Path, PathBuf};

/// Relative directory name containing bundled pi extensions.
pub const EXTENSIONS_DIR: &str = "pi_extensions";

/// Filename of the SearXNG `web_search` pi extension.
pub const WEB_SEARCH_EXTENSION: &str = "web-search.ts";

/// Filename of the bash `tool_call` approval/blacklist pi extension.
pub const TOOL_GUARD_EXTENSION: &str = "tool-guard.ts";

/// Default SearXNG JSON endpoint used by `web-search.ts` when `SEARXNG_URL` is unset.
pub const DEFAULT_SEARXNG_URL: &str = "http://127.0.0.1:18088/search?format=json";

/// Web tools registered by `web-search.ts`: search, then read the public pages it finds.
pub const WEB_TOOLS: [&str; 2] = ["web_search", "web_read"];

/// Active tool names exposed to the Pi owner model.
pub const OWNER_TOOLS: [&str; 4] = ["read", "bash", "web_search", "web_read"];

/// Return the repository's `pi_extensions/` directory.
pub fn extensions_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(EXTENSIONS_DIR)
}

/// Return the absolute path to `pi_extensions/web-search.ts`.
pub fn web_search_path() -> PathBuf {
    extensions_dir().join(WEB_SEARCH_EXTENSION)
}

/// Return the absolute path to `pi_extensions/tool-guard.ts`.
pub fn tool_guard_path() -> PathBuf {
    extensions_dir().join(TOOL_GUARD_EXTENSION)
}

/// Return both default pi extensions in standard load order (`web-search.ts`, `tool-guard.ts`).
pub fn default_extensions() -> Vec<PathBuf> {
    vec![web_search_path(), tool_guard_path()]
}

/// Return bundled pi extensions matching enabled host tool permissions.
pub fn extensions_for_tools(web_search: bool, bash: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if web_search {
        out.push(web_search_path());
    }
    if bash {
        out.push(tool_guard_path());
    }
    out
}

/// Return bundled pi extensions for host runtime: always attaches `tool-guard.ts`
/// so server-side tool allowlist enforcement and bash approval/blacklist rules are active,
/// and attaches `web-search.ts` only when `web_search` is enabled.
pub fn host_extensions(web_search: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if web_search {
        out.push(web_search_path());
    }
    out.push(tool_guard_path());
    out
}
