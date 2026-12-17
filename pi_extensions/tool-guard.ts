import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export type GuardDecision =
  | { action: "allow" }
  | { action: "block"; rule: string; reason: string }
  | { action: "confirm"; rule: string; reason: string };

interface PatternRule {
  id: string;
  pattern: RegExp;
  reason: string;
}

const BLACKLIST_PATTERNS: readonly PatternRule[] = [
  {
    id: "sudo",
    pattern: /\bsudo\b/i,
    reason: "[tool-guard] Blocked blacklisted command (sudo): privilege escalation is forbidden",
  },
  {
    id: "mkfs",
    pattern: /\bmkfs(?:\.[a-z0-9_+-]+)?\b/i,
    reason: "[tool-guard] Blocked blacklisted command (mkfs): filesystem formatting is forbidden",
  },
  {
    id: "dd_if",
    pattern: /\bdd\b[^\n;|&]*\bif=/i,
    reason: "[tool-guard] Blocked blacklisted command (dd if=): raw block device/file copy is forbidden",
  },
  {
    id: "shutdown",
    pattern: /\bshutdown\b/i,
    reason: "[tool-guard] Blocked blacklisted command (shutdown): host shutdown is forbidden",
  },
  {
    id: "reboot",
    pattern: /\breboot\b/i,
    reason: "[tool-guard] Blocked blacklisted command (reboot): host reboot is forbidden",
  },
  {
    id: "poweroff_halt",
    pattern: /\b(?:poweroff|halt)\b/i,
    reason: "[tool-guard] Blocked blacklisted command (poweroff/halt): host power control is forbidden",
  },
  {
    id: "fork_bomb",
    pattern: /:\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:/,
    reason: "[tool-guard] Blocked blacklisted command (fork bomb)",
  },
];

const CONFIRM_PATTERNS: readonly PatternRule[] = [
  {
    id: "rm_recursive_or_force",
    pattern: /\brm\s+(?:-[a-zA-Z]*[rRf][a-zA-Z]*|--recursive|--force)\b/,
    reason: "Recursive or forced file deletion requires confirmation",
  },
  {
    id: "chmod_chown_recursive",
    pattern: /\b(?:chmod|chown)\s+(?:-[a-zA-Z]*R[a-zA-Z]*|--recursive)\b/,
    reason: "Recursive permission/ownership modification requires confirmation",
  },
  {
    id: "git_destructive",
    pattern: /\bgit\s+(?:reset\s+--hard|clean\s+-[a-zA-Z]*f|push\s+(?:[^\n;|&]*\s)?(?:--force|-f)\b)/,
    reason: "Destructive git operation requires confirmation",
  },
  {
    id: "kill_force",
    pattern: /\b(?:kill|pkill|killall)\s+-9\b/,
    reason: "Force-killing processes requires confirmation",
  },
];

function stripQuotes(token: string): string {
  if (
    (token.startsWith('"') && token.endsWith('"')) ||
    (token.startsWith("'") && token.endsWith("'"))
  ) {
    return token.slice(1, -1);
  }
  return token;
}

function isRootPathTarget(rawToken: string): boolean {
  const token = stripQuotes(rawToken).trim();
  if (!token) return false;
  // Matches "/", "///", "/*", "///.*", "/."
  return /^\/+(?:\*|\.)?$/.test(token);
}

/**
 * Detect recursive `rm` targeting `/` (or `/*`, `--no-preserve-root`) across
 * chained shell segments and subshells, without false-positiving on relative
 * paths like `rm -rf ./build`.
 */
export function isRmRootCommand(command: string): boolean {
  if (/--no-preserve-root\b/.test(command)) {
    return true;
  }

  // Fallback check for quoted subshells such as `sh -c "rm -rf /"`.
  if (/(?:^|[\s;|&"'(])rm\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*\s+|-[a-zA-Z]+\s+|--[a-z-]+\s+)*\/+(?:\*|\.)?(?=$|[\s;|&"')])/.test(command)) {
    // Ensure a recursive flag is actually present in the matched invocation.
    const segments = command.split(/(?:&&|\|\||[;|\n])/);
    for (const seg of segments) {
      if (/\brm\b/.test(seg) && /(?:^|\s)(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)\b/.test(seg)) {
        if (/(?:^|\s|["'])\/+(?:\*|\.)?(?=$|[\s;|&"')])/.test(seg)) {
          return true;
        }
      }
    }
  }

  const segments = command.split(/(?:&&|\|\||[;|\n])/);
  for (const segment of segments) {
    const tokens = segment.trim().split(/\s+/).filter(Boolean);
    if (tokens.length === 0) continue;

    let idx = 0;
    // Skip leading env assignments or `command`/`env` wrappers.
    while (idx < tokens.length) {
      const t = tokens[idx];
      if (t === "command" || t === "env" || /^[A-Za-z_][A-Za-z0-9_]*=/.test(t)) {
        idx += 1;
        continue;
      }
      break;
    }

    if (idx >= tokens.length) continue;
    const bin = stripQuotes(tokens[idx]);
    if (bin !== "rm" && bin !== "/bin/rm" && bin !== "/usr/bin/rm") {
      continue;
    }

    let recursive = false;
    let endOfFlags = false;
    const targets: string[] = [];

    for (let i = idx + 1; i < tokens.length; i += 1) {
      const tok = tokens[i];
      if (!endOfFlags && tok === "--") {
        endOfFlags = true;
        continue;
      }
      if (!endOfFlags && tok.startsWith("--")) {
        if (tok === "--recursive") recursive = true;
        continue;
      }
      if (!endOfFlags && tok.startsWith("-") && tok.length > 1) {
        if (/[rR]/.test(tok.slice(1))) recursive = true;
        continue;
      }
      targets.push(tok);
    }

    if (recursive && targets.some(isRootPathTarget)) {
      return true;
    }
  }

  return false;
}

/**
 * Pure policy classifier for bash commands.
 */
export function classifyBashCommand(command: string): GuardDecision {
  const trimmed = command.trim();
  if (!trimmed) {
    return { action: "allow" };
  }

  if (isRmRootCommand(trimmed)) {
    return {
      action: "block",
      rule: "rm_root",
      reason: "[tool-guard] Blocked blacklisted command (rm -rf /): deleting root filesystem is forbidden",
    };
  }

  for (const rule of BLACKLIST_PATTERNS) {
    if (rule.pattern.test(trimmed)) {
      return {
        action: "block",
        rule: rule.id,
        reason: rule.reason,
      };
    }
  }

  for (const rule of CONFIRM_PATTERNS) {
    if (rule.pattern.test(trimmed)) {
      return {
        action: "confirm",
        rule: rule.id,
        reason: rule.reason,
      };
    }
  }

  return { action: "allow" };
}

export interface ToolGuardContext {
  hasUI: boolean;
  ui: {
    confirm(title: string, message: string): Promise<boolean>;
  };
}

export interface ToolGuardEvent {
  toolName: string;
  input?: Record<string, unknown>;
}

export interface ToolGuardOptions {
  /**
   * Optional server-enforced allowlist of enabled tool names.
   * When `null`/`undefined`, allowlist filtering is skipped (standalone/legacy mode).
   */
  allowedTools?: ReadonlySet<string> | null;
}

/**
 * Parse `PI_ALLOWED_TOOLS` from the process environment.
 * Returns `null` when unset (backward-compatible standalone mode), or a `Set`
 * (possibly empty when `PI_ALLOWED_TOOLS=""`) enforcing server tool permissions.
 */
export function parseAllowedTools(
  raw: string | undefined = process.env.PI_ALLOWED_TOOLS,
): Set<string> | null {
  if (raw === undefined) {
    return null;
  }
  const set = new Set<string>();
  for (const part of raw.split(",")) {
    const name = part.trim();
    if (name) {
      set.add(name);
    }
  }
  return set;
}

/**
 * Evaluate a `tool_call` event against the server tool allowlist and bash guard policy.
 * Exported for unit testing without needing a full pi runtime.
 */
export async function evaluateToolCall(
  event: ToolGuardEvent,
  ctx: ToolGuardContext,
  options?: ToolGuardOptions,
): Promise<{ block: true; reason: string } | undefined> {
  const allowedTools =
    options && "allowedTools" in options ? (options.allowedTools ?? null) : parseAllowedTools();
  if (allowedTools !== null && !allowedTools.has(event.toolName)) {
    return {
      block: true,
      reason: `[tool-guard] Blocked disabled tool (${event.toolName}): disabled by server settings`,
    };
  }

  if (event.toolName !== "bash") {
    return undefined;
  }

  const command = typeof event.input?.command === "string" ? event.input.command : "";
  const decision = classifyBashCommand(command);

  if (decision.action === "allow") {
    return undefined;
  }

  if (decision.action === "block") {
    return {
      block: true,
      reason: decision.reason,
    };
  }

  if (!ctx.hasUI) {
    return {
      block: true,
      reason: `[tool-guard] Blocked (${decision.rule}): confirmation required but no UI is available`,
    };
  }

  const approved = await ctx.ui.confirm(
    "Confirm dangerous command",
    `Allow executing bash command?\n\n${command}`,
  );

  if (!approved) {
    return {
      block: true,
      reason: `[tool-guard] Blocked (${decision.rule}): user denied confirmation`,
    };
  }

  return undefined;
}

/**
 * `tool-guard` pi extension: blocks blacklisted shell commands unconditionally
 * and asks for confirmation via `ctx.ui.confirm` on risky commands.
 */
export default function (pi: ExtensionAPI) {
  pi.on("tool_call", async (event, ctx) => {
    return evaluateToolCall(event as ToolGuardEvent, ctx as ToolGuardContext);
  });
}
