# Claude Code session JSONL

[Architecture](architecture.md) · [Rust models](../../src-tauri/src/models/message.rs) · [TypeScript message types](../../src/types/core/message.ts)

Claude Code normally saves a session in
`~/.claude/projects/<project>/<session-id>.jsonl`. Each line is a JSON object.
Read the conversation payload from **`message.content`** on disk. The
[session loader](../../src-tauri/src/commands/session/load.rs) parses
`RawLogEntry` and exposes **`content`** on the normalized `ClaudeMessage`.
A summary or metadata record can have no `message` at all.

## A complete exchange

This synthetic JSONL example uses short IDs to show the two relationships.
`parentUuid` links records in the conversation tree. The result's
`tool_use_id` links to the tool call's `id` inside the assistant message.

```jsonl
{"type":"user","uuid":"u1","sessionId":"demo","timestamp":"2026-01-10T12:00:00Z","cwd":"/demo","message":{"role":"user","content":"Which command runs the tests?"}}
{"type":"assistant","uuid":"a1","parentUuid":"u1","sessionId":"demo","timestamp":"2026-01-10T12:00:01Z","message":{"role":"assistant","id":"msg_1","model":"claude-opus-4-20250514","content":[{"type":"tool_use","id":"call_1","name":"Read","input":{"file_path":"/demo/README.md"}}],"stop_reason":"tool_use"}}
{"type":"user","uuid":"u2","parentUuid":"a1","sessionId":"demo","timestamp":"2026-01-10T12:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"Run just test-run.","is_error":false}]},"toolUseResult":{"type":"text","file":{"filePath":"/demo/README.md","content":"Run just test-run.","numLines":1,"startLine":1,"totalLines":1}}}
{"type":"assistant","uuid":"a2","parentUuid":"u2","sessionId":"demo","timestamp":"2026-01-10T12:00:03Z","message":{"role":"assistant","id":"msg_2","content":[{"type":"text","text":"Use just test-run for a single run."}],"stop_reason":"end_turn","usage":{"input_tokens":123,"output_tokens":12,"cache_creation_input_tokens":20,"cache_read_input_tokens":0,"service_tier":"standard"}},"durationMs":750}
{"type":"summary","summary":"Running tests","leafUuid":"a2"}
```

## Record fields

| Location | What to preserve |
| --- | --- |
| Record identity | `uuid`, `parentUuid`, `sessionId` and ISO 8601 `timestamp` when present. `isSidechain` identifies a side conversation. |
| Source metadata | `cwd`, `version`, `userType`, `entrypoint` and `requestId` depend on the client and record kind. |
| Message | `role` and `content`. Content may be a string or an ordered array of typed blocks. Command text can include `<command-message>` and `<command-name>`. |
| Assistant message | Optional `id`, `model`, `stop_reason` and `usage`. Usage can include input, output, reasoning, cache creation, cache reads and service tier. |
| Record metrics | `costUSD` and `durationMs` are optional top-level fields. An absent usage counter and a recorded zero convey different information. See [token recording](token-usage-recording.md). |
| Other records | Branch on `type` before reading the payload. Summaries use `summary` and `leafUuid`. Snapshot, progress, queue and system records have their own fields. |

## Tool calls and results

A user row may carry a tool result. Retain the block's original `content`,
`is_error` and `tool_use_id`. Some records also have top-level `toolUse` or
`toolUseResult`. The same exchange above looks different at each stage.

| Command | Where to find the result of `call_1` |
| --- | --- |
| `load_session_messages` | User row `u2` retains its top-level `toolUseResult`. |
| `load_provider_messages` | Assistant row `a1` contains both the tool call and the result block. The block's `toolUseResultSource.messageUuid` points back to `u2`. |
| `load_provider_messages_paginated` | Merging happens inside the requested page. A page containing only `u2` retains the result as a separate row with its block metadata. |

The [provider commands](../../src-tauri/src/commands/multi_provider.rs)
can attach record metadata to the single result in this example. Never guess
among multiple results. See the [metadata contract](../contracts/tool-result-metadata.md)
for ambiguous matches and the difference between missing, null and empty values.

These examples are fragments of different records. The first shows a failing
result block and command output. The other two illustrate optional edit data.

```json
{
  "message": {
    "role": "user",
    "content": [
      {"type": "tool_result", "tool_use_id": "call_2", "is_error": true, "content": "File missing"}
    ]
  },
  "toolUseResult": {"stdout": "", "stderr": "File missing", "interrupted": false, "isImage": false}
}
```

```json
{"toolUseResult": {"oldTodos": [], "newTodos": [{"content": "Run tests", "status": "pending"}]}}
```

```json
{
  "toolUseResult": {
    "filePath": "/demo/README.md",
    "edits": [{"old_string": "test", "new_string": "test-run", "replace_all": false}],
    "originalFileContents": "test"
  }
}
```

## Rendering and export

[Content entries](../../src/components/contentRenderer/contentEntries.ts)
preserve order and source keys. Follow each block to the
[renderer](../../src/components/contentRenderer/ContentEntryRenderer.tsx)
and check [content types](../../src/types/core/content.ts) and
[tool types](../../src/types/core/tool.ts) when adding support.

- Text can carry citations. Media includes `image`, `document` and `search_result` blocks.
- `thinking` may have a signature. Keep `redacted_thinking` opaque. Older logs can contain thinking tags in text.
- Local tools use `tool_use` and `tool_result`. MCP has `mcp_tool_use` and `mcp_tool_result`.
- [Server tools](../contracts/anthropic-server-tools.md) include `server_tool_use`, `web_search_tool_result`, `web_fetch_tool_result`, `code_execution_tool_result`, `bash_code_execution_tool_result`, `text_editor_code_execution_tool_result` and `tool_search_tool_result`.

For a new block, compare [transcript grouping](../contracts/transcript-items.md)
with [headless and frontend export](../contracts/headless-export-parity.md).
The CLI's JSON export preserves raw records. HTML exports format the visible
content. Use synthetic sessions when writing examples or sharing test results.
