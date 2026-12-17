# Architecture and entry points

[Project instructions](../../CLAUDE.md) · [Claude JSONL](claude-jsonl.md) · [WebUI guide](../server-guide.md)

Start at the failing boundary. A provider reads local history, Rust normalizes
the records, and the frontend requests projects, sessions and message pages
over desktop IPC or HTTP. The React viewer renders a window of the transcript.

## Run the app

Use the pnpm version in [package.json](../../package.json). Install `just` with
`brew install just` or `cargo install just`. The [recipes](../../justfile)
include build preparation, such as the Rust targets for a universal macOS app.

| Task | Recipe | Direct command |
| --- | --- | --- |
| Install JS dependencies | `just setup` also sets up development tools | `pnpm install` |
| Start the desktop app with hot reload | `just dev` | `pnpm exec tauri dev` |
| Start only the Vite dev server | `just vite-dev` | `pnpm dev` |
| Typecheck and build the frontend | `just frontend-build` also syncs versions | `pnpm build` |
| Build the desktop app | `just tauri-build` | `pnpm exec tauri build` on Linux and Windows, add `--target universal-apple-darwin` on macOS |
| Run the WebUI against the built frontend | `just serve-dev` binds to `0.0.0.0` | For local access only, build the frontend and run `cargo run --features webui-server -- --serve --host 127.0.0.1 --dist ../dist` in `src-tauri/` |

Vite alone provides no desktop IPC. Use the desktop app or WebUI for end-to-end checks.

## Find the history reader

The [provider registry](../../src-tauri/src/providers/mod.rs) lists supported
providers. These are common defaults. Respect configured roots and keep
provider URIs intact when passing them between layers.

| Reader | History location |
| --- | --- |
| [Claude Code](../../src-tauri/src/providers/claude.rs) | `~/.claude/projects/<project>/*.jsonl` |
| [Codex](../../src-tauri/src/providers/codex.rs) | `sessions/` and `archived_sessions/` under `CODEX_HOME` or `~/.codex`, with `rollout-*.jsonl` and `.jsonl.zst` files |
| [OpenCode](../../src-tauri/src/providers/opencode.rs) | `~/.local/share/opencode/` with `opencode.db` or legacy `storage/` |
| [GitHub Copilot CLI and Desktop](../../src-tauri/src/providers/copilot_cli.rs) | `~/.copilot/session-state/<id>/events.jsonl`, routed by `client_name` in `workspace.yaml` |
| [VS Code Copilot Chat](../../src-tauri/src/providers/copilot.rs) | `<UserData>/workspaceStorage/<hash>/chatSessions/` and `<UserData>/globalStorage/emptyWindowChatSessions/` |

## Trace a request

1. [Project discovery](../../src-tauri/src/commands/project.rs) includes `get_claude_folder_path` and `scan_projects`. [Session loading](../../src-tauri/src/commands/session/load.rs) handles `load_project_sessions` and `load_session_messages`. Follow `search_messages` into [session search](../../src-tauri/src/commands/session/search.rs).
2. [Multi-provider commands](../../src-tauri/src/commands/multi_provider.rs) dispatch `scan_all_projects`, `load_provider_sessions_page` and `load_provider_messages_paginated`. Check page boundaries when a message is missing or duplicated.
3. [The API adapter](../../src/services/api.ts) uses Tauri's `invoke` on desktop and HTTP POST to `/api/{command}` in the WebUI. For shared commands, check [Tauri registration](../../src-tauri/src/lib.rs), the [Axum router](../../src-tauri/src/server/mod.rs) and [HTTP handlers](../../src-tauri/src/server/handlers.rs) together. Rust commands typically return `Result<T, String>`.
4. [The Zustand store](../../src/store/useAppStore.ts) connects [the project tree](../../src/components/ProjectTree/index.tsx) to [the viewer](../../src/components/MessageViewer/MessageViewer.tsx). [Message virtualization](../../src/components/MessageViewer/hooks/useMessageVirtualization.ts) uses TanStack Virtual. Preserve parent links, ordering, memoization and variable row measurement when changing the flattened list.
5. Inspect [message renderers](../../src/components/messageRenderer/) for message-level presentation and [content renderers](../../src/components/contentRenderer/) for individual blocks. Tailwind v4 theme tokens live in [src/index.css](../../src/index.css) under `:root`, `.dark` and `@theme inline`.

## CLI entry points

[Startup dispatch](../../src-tauri/src/lib.rs) checks export before launching the
GUI. Use [extract_flag_value](../../src-tauri/src/cli_args.rs) for both
`--flag=value` and `--flag value`.

- `--session` accepts an absolute path or a UUID or prefix of 8–36 hexadecimal characters and dashes. [Session hints](../../src-tauri/src/cli.rs) prioritize it over `--session-folder`, then `--session-title`. The main window gets the hint through `get_startup_session_hint`. [Preload logic](../../src/lib/preloadSession.ts) respects navigation while a scan runs.
- `--serve` requires the `webui-server` feature. See `run_server` for `--host`, `--port`, `--dist`, `--read-only` and authentication options. Use loopback for local testing.
- `--export` accepts an absolute JSONL path or an unambiguous session ID or prefix under `~/.claude/projects`. Select HTML (default) or JSON with `--format`. Use `--output` to write a file instead of stdout. Keep [Rust export](../../src-tauri/src/export.rs), [content extraction](../../src/services/export/contentExtractor.ts) and [HTML export](../../src/services/export/htmlExporter.ts) in sync. Check the [export contract](../contracts/headless-export-parity.md).
