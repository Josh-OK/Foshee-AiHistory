/**
 * Claude Code stamps every JSONL record with a top-level `entrypoint` field
 * identifying the originating client: "cli" / "claude-vscode" / "claude-desktop".
 * The kimi provider derives equivalent values at scan time from the kimi-code
 * session state ("kimi-code-cli" terminal / "kimi-code-vscode" VS Code
 * extension), and the copilot provider uses "copilot-cli" / "copilot-vscode" /
 * "copilot-desktop".
 *
 * The Hermes provider uses the same field for the transport that started a
 * session (`sessions.source`): "api_server" / "discord" / "cron" / "subagent" /
 * "webhook" / "tool" / "oneshot" / "tui", plus "cli" which shares the Claude
 * category.
 *
 * The backend stores the raw value on `ClaudeSession.entrypoint` untouched;
 * all normalization (raw value -> filter category, label, badge style) lives
 * here so unknown future values degrade gracefully instead of crashing.
 */

import type { SessionEntrypointFilter } from "@/types/metadata.types";

/** Normalized session source categories (the non-"all" filter values). */
export type EntrypointCategory =
  | "cli"
  | "vscode"
  | "desktop"
  | "api_server"
  | "discord"
  | "cron"
  | "subagent"
  | "webhook"
  | "tool"
  | "oneshot"
  | "tui";

/**
 * Map a raw `entrypoint` value to a normalized category.
 * Returns `null` for missing or unrecognized values — callers render those
 * as "no badge" and only "All" surfaces them in the filter.
 */
export function normalizeEntrypoint(
  raw: string | null | undefined
): EntrypointCategory | null {
  switch (raw) {
    case "cli":
    case "copilot-cli":
    case "kimi-code-cli":
      return "cli";
    case "claude-vscode":
    case "copilot-vscode":
    case "kimi-code-vscode":
      return "vscode";
    case "claude-desktop":
    case "copilot-desktop":
      return "desktop";
    case "api_server":
      return "api_server";
    case "discord":
      return "discord";
    case "cron":
      return "cron";
    case "subagent":
      return "subagent";
    case "webhook":
      return "webhook";
    case "tool":
      return "tool";
    case "oneshot":
      return "oneshot";
    case "tui":
      return "tui";
    default:
      return null;
  }
}

/** Whether a session's raw entrypoint passes the given source filter. */
export function matchesEntrypointFilter(
  raw: string | null | undefined,
  filter: SessionEntrypointFilter
): boolean {
  if (filter === "all") {
    return true;
  }
  return normalizeEntrypoint(raw) === filter;
}

/** Presentation metadata for a normalized source category. */
export interface EntrypointBadgeMeta {
  /** i18n key for the short label (also used as the badge tooltip). */
  i18nKey: string;
  /** Tailwind classes for the badge pill. */
  badgeClass: string;
}

export const ENTRYPOINT_BADGE_META: Record<
  EntrypointCategory,
  EntrypointBadgeMeta
> = {
  cli: {
    i18nKey: "session.item.entrypoint.cli",
    badgeClass: "text-emerald-600 bg-emerald-500/10 dark:text-emerald-400",
  },
  vscode: {
    i18nKey: "session.item.entrypoint.vscode",
    badgeClass: "text-blue-600 bg-blue-500/10 dark:text-blue-400",
  },
  desktop: {
    i18nKey: "session.item.entrypoint.desktop",
    badgeClass: "text-purple-600 bg-purple-500/10 dark:text-purple-400",
  },
  api_server: {
    i18nKey: "session.item.entrypoint.api_server",
    badgeClass: "text-info bg-info/10",
  },
  discord: {
    i18nKey: "session.item.entrypoint.discord",
    badgeClass: "text-accent bg-accent/10",
  },
  cron: {
    i18nKey: "session.item.entrypoint.cron",
    badgeClass: "text-warning bg-warning/10",
  },
  subagent: {
    i18nKey: "session.item.entrypoint.subagent",
    badgeClass: "text-success bg-success/10",
  },
  webhook: {
    i18nKey: "session.item.entrypoint.webhook",
    badgeClass: "text-destructive bg-destructive/10",
  },
  tool: {
    i18nKey: "session.item.entrypoint.tool",
    badgeClass: "text-info bg-info/10",
  },
  oneshot: {
    i18nKey: "session.item.entrypoint.oneshot",
    badgeClass: "text-muted-foreground bg-muted/50",
  },
  tui: {
    i18nKey: "session.item.entrypoint.tui",
    badgeClass: "text-accent bg-accent/10",
  },
};

/** i18n key for each source-filter option (used by the segmented control). */
export const ENTRYPOINT_FILTER_LABEL_KEYS: Record<
  SessionEntrypointFilter,
  string
> = {
  all: "session.filter.source.all",
  cli: "session.filter.source.cli",
  vscode: "session.filter.source.vscode",
  desktop: "session.filter.source.desktop",
  api_server: "session.filter.source.api_server",
  discord: "session.filter.source.discord",
  cron: "session.filter.source.cron",
  subagent: "session.filter.source.subagent",
  webhook: "session.filter.source.webhook",
  tool: "session.filter.source.tool",
  oneshot: "session.filter.source.oneshot",
  tui: "session.filter.source.tui",
};

/** Selectable source-filter options, in display order. */
export const ENTRYPOINT_FILTER_OPTIONS: SessionEntrypointFilter[] = [
  "all",
  "cli",
  "vscode",
  "desktop",
  "api_server",
  "discord",
  "cron",
  "subagent",
  "webhook",
  "tool",
  "oneshot",
  "tui",
];
