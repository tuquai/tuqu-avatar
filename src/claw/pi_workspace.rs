//! The pi role directory of an agent: the same four OpenClaw role files laid out the way pi
//! reads them (§3.2 of the pi vs OpenClaw harness report).
//!
//! An agent keeps up to four source files under `<workspaces>/<agent>/` (`SOUL.md`, `IDENTITY.md`,
//! `AGENTS.md`, `USER.md`; see [`crate::claw::workspace`]). The pi copy under `<pi_root>/<agent>/`
//! adds what pi needs while leaving the source directory untouched:
//!
//! - `SOUL.md`, `IDENTITY.md`, `USER.md`: copied byte for byte (cut at [`workspace::MAX_CHARS`])
//! - `SYSTEM.md`: `SOUL` + `\n\n` + `IDENTITY`, for `pi --system-prompt` to replace pi's default
//!   coding-assistant prompt
//! - `AGENTS.md`: `AGENTS` + `\n\n` + `USER`, loaded by pi as a context file
//! - `pi-home/`: `pi --agent-dir` (`models.json` / `auth.json` / `settings.json` / `mcp.json`)
//! - `sessions/`: `pi --session-dir` (pi's JSONL session tree)
//!
//! Two newlines join each pair after trimming both sides, so generated files never depend on
//! whether the source ends with a trailing newline. Nothing is hand-written twice: edit the four
//! source files and rebuild.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::claw::workspace;

/// What the role is (becomes `SYSTEM.md`, replacing pi's default coding-assistant prompt).
pub const SYSTEM_FILES: [&str; 2] = ["SOUL.md", "IDENTITY.md"];

/// How the role behaves and who it talks to (becomes pi's `AGENTS.md`).
pub const AGENTS_FILES: [&str; 2] = ["AGENTS.md", "USER.md"];

/// Source files copied verbatim (subject to `MAX_CHARS`).
pub const COPIES: [&str; 3] = ["SOUL.md", "IDENTITY.md", "USER.md"];

/// Per-role runtime directories required by pi (`--agent-dir` and `--session-dir`).
pub const DIRS: [&str; 2] = ["pi-home", "sessions"];

/// OpenClaw's `bootstrapMaxChars`: reused directly from [`workspace::MAX_CHARS`].
pub const MAX_CHARS: usize = workspace::MAX_CHARS;

fn join_pair(files: &BTreeMap<&str, &str>, names: &[&str]) -> String {
    let parts: Vec<&str> = names
        .iter()
        .filter_map(|name| files.get(name).map(|text| text.trim()))
        .filter(|part| !part.is_empty())
        .collect();
    parts.join("\n\n")
}

/// Build `<pi_root>/<agent>/` from `<workspaces>/<agent>/` and return the role directory path.
///
/// The source files are only read, never modified. Missing source files are not invented, and
/// calling `build` repeatedly with unchanged sources rewrites nothing (same SHA256 and mtime).
pub fn build(workspaces: &Path, agent: &str, pi_root: &Path) -> io::Result<PathBuf> {
    workspace::validate_agent_name(agent)?;
    let sources = workspace::read(workspaces, agent)?;

    build_from_files(agent, pi_root, &sources)
}

pub(super) fn build_from_files(
    agent: &str,
    pi_root: &Path,
    sources: &BTreeMap<String, String>,
) -> io::Result<PathBuf> {
    workspace::validate_agent_name(agent)?;
    let target = pi_root.join(agent);
    workspace::ensure_dir_700(&target)?;

    let cut: BTreeMap<&str, &str> = sources
        .iter()
        .map(|(name, text)| (name.as_str(), workspace::truncate_chars(text, MAX_CHARS)))
        .collect();

    let mut files: BTreeMap<&str, String> = BTreeMap::new();
    for name in COPIES {
        if let Some(&text) = cut.get(name) {
            files.insert(name, text.to_string());
        } else if target.join(name).is_file() {
            files.insert(name, String::new());
        }
    }

    let system = join_pair(&cut, &SYSTEM_FILES);
    if !system.is_empty() || target.join("SYSTEM.md").is_file() {
        files.insert(
            "SYSTEM.md",
            workspace::truncate_chars(&system, MAX_CHARS).to_string(),
        );
    }

    let agents = join_pair(&cut, &AGENTS_FILES);
    if !agents.is_empty() || target.join("AGENTS.md").is_file() {
        files.insert(
            "AGENTS.md",
            workspace::truncate_chars(&agents, MAX_CHARS).to_string(),
        );
    }

    for (name, text) in &files {
        workspace::write_if_changed(&target.join(name), text)?;
    }

    for dir in DIRS {
        workspace::ensure_dir_700(&target.join(dir))?;
    }

    Ok(target)
}
