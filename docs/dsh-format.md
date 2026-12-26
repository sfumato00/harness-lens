# dsh session log format (as read by `hl ingest dsh`)

Studied on 2026-10-05 against dsh 0.1.5-rc.1, its package READMEs and type declarations under
`/opt/homebrew/lib/node_modules/@deepseek-ai/dsh/node_modules/@deepseek-ai/*`, and the session
logs in `~/.dsh/sessions`. The logs were read-only, and the analysis looked only at keys, types, counts
and numbers. This page describes structure. It contains no session content.

## Files

```text
$DSH_HOME/sessions/                    # $DSH_HOME defaults to ~/.dsh
  --<normalized cwd>--/                # project dir
    session-<uuid>/                    # one dir per session
      session.jsonl.zstd               # generation 0 (v0), zstd frames
      session.vN.jsonl[.zstd]          # generation N (successor after a format migration)
      session.lock                     # present while a process holds the session
```

- **Generations.** A session dir can hold several canonical generations.
  - dsh's runtime reads the numerically highest one (dsh-session-persistence-jsonl). A lower
    generation is the migration source, and the successor already contains its events.
  - `hl` reads only the highest generation. Reading both would double-count.
  - Real case: `session-f64d7321` has a 4-event v0 file and a 1087-event v3 file. Its v0 is contained
    in v3: every v0 record appears there with the same type, timestamp and structural fields.
  - `hl` checks containment (seq excluded, because migrations renumber). A lower generation that
    is not contained raises `generation_not_contained`, and its missing billed calls are added
    once, flagged `source_generation` (README, "dsh session logs").
- **Compression.**
  - zstd uses checksummed frames, one or more per append batch.
  - dsh's own recovery rule: a torn final frame contributes the records it decoded completely.
    `hl` does the same, keeps the decoded complete lines, and counts the torn tail as a bad line.
  - `compression: none` writes plain JSONL (`session.jsonl`). `hl` reads it too.
- **Line 1 is the header:**
  - `type: "session"`, `id` (`session-<uuid>`), `version` (format generation), `createdAt`,
    `cwd`, `agentPreset`, `delegationDepth`;
  - v3 adds `isSeeded`;
  - child sessions add `parentSession` and `origin` (per the v2→v3 README; none on this machine).
- **Event lines:** `{type, seq, time, data}`, plus `surfaceOp` / `sourceEventSeqs` on surface events.
  - v0 and v1 also store **packed rows** `{type, seq0, time0, data}` for streaming deltas, with
    `data.dt[]` time offsets.
  - `hl` orders events by raw line index, not by `seq`, because packed rows carry `seq0`.
  - `time` / `time0` are epoch milliseconds. `hl` stores them as RFC 3339 UTC.

## Record kinds seen (8 files, 7 sessions)

| kind | count | what `hl` reads |
|---|---|---|
| `reasoning-chunks`, `text-chunks`, `tool-call-chunks` (packed, v0) | 15359 / 871 / 2501 | nothing (content) |
| `assistant/chunk` (packed, v0) | 7501 | `chunk.type`, `chunk.usage` (streaming usage of an attempt), `chunk.reason.kind` on `finish` |
| `assistant/message` | 448 | `message.id`, `message.source.{provider,model}`, `usage`, tool-call block ids; v3 embeds the attempt stream in `data.stream[]` |
| `assistant/attempt` (v1+) | 8 | last usage chunk of `data.stream[]` (failed, retried or cancelled attempt) |
| `step/start`, `step/end` | 460 each | `turn`, `step`. `step/end` closes an open attempt scope |
| `turn/start`, `turn/end` | 24 each | turn boundaries (Trellis turn markers) |
| `tool/call` | 517 | `callId`, `name`, length of `arguments`; Trellis markers from bash commands, skill loads and subagent calls |
| `tool/result` | 517 | `content[].toolCallId`, `isError`, length of the result text |
| `tool/code-dispatch` (`-start`) | 37 | tool calls made inside `run_code` (PTC): `subCallId`, `rootCallId`, `name`, lengths; markers from bash `arguments.command` |
| `user/message` | 60 | `source.kind` (`user`, `skill-invocation` + `source.name`, `agent-instructions`, `plugin`, `skill-catalog`) |
| `agent/inbox/spliced` | 72 | nothing. The prompt is queued here, then appended as `user/message` after the turn's first `step/start` |
| `request/header` | 12 | `header.config.{provider,model,reasoningEffort,maxTokens}`, `reason`, tool names |
| `request/context` | 12 | `provider`, `model`, `contextWindow` |
| `model/selection`, `agent-preset/selected`, `permission/preset`, `sandbox/mode`, `approval/policy` | 2 / 2 / 10 / 10 / 8 | manifest facts as of the session |
| `llm/retry`, `llm/retry-started` | 26 each | `retry-started` closes an attempt scope (each retry is another billed attempt) |
| `compaction/start`, `compaction/summary`, `compaction/end` | 1 each | `compaction/summary.usage`, `provider`, `model`: a billed compaction call |
| `session/title-llm-request` | 6 | counted as an **unmetered** call (no usage recorded) |
| `web/deepseek-search-llm-request` | 2 | counted as an **unmetered** call |
| `session/title`, `todo/write`, `command/run`, `command/done`, `system/message`, `session/end-seed` | 9 / 5 / 3 / 3 / 2 / 4 | nothing |

## Usage fields and accounting

`usage` follows dsh-llm's `TokenUsage`: `inputTokens`, `outputTokens`, `cacheReadTokens?`,
`cacheWriteTokens?`, `reasoningTokens?` and `totalTokens?`. Keys seen per adapter:

| adapter / provider (session) | keys present |
|---|---|
| dsh-llm-deepseek, `deepseek-official` (10f7f0bb, fc8d9fcf, 3a8396f1) | input, output, cacheRead, reasoning |
| dsh-llm-pi-ai, `omlx-local`/`local-mlx-node` (local MLX Qwen; 21826715, ca6a9e34) | input, output, cacheRead (no reasoning) |
| dsh-llm-pi-ai `openai-responses`, `local-proxy-rotator` (gemini via a local proxy; f64d7321 v3) | input, output, total |

**`inputTokens` excludes cache reads (disjoint counts).** This is the default in `hl`.
- The `TokenUsage` declaration says: "Counts are DISJOINT: `inputTokens` is uncached input only;
  cached input is reported separately as `cacheReadTokens`/`cacheWriteTokens` (billed input = sum
  of the three)."
- The DeepSeek adapter computes `inputTokens = prompt_tokens - cached_tokens` and
  `totalTokens = prompt_tokens + completion_tokens`.
- The data agrees. Every row with nonzero cache reads has `cacheReadTokens > inputTokens`: 238
  rows, plus the compaction call. That is impossible if input included cache reads.
- Both readings stay representable.
  - Raw fields are stored verbatim in `dsh_usage_raw`.
  - `hl ingest dsh --input-semantics inclusive` recomputes the classes under the other reading and
    counts contradicting rows in `dsh_sessions.semantics_contradictions`. On this machine there are
    239; 0 under disjoint.
- **Verified live (2026-10-06, dsh 0.1.5-rc.1, `deepseek-official`, `deepseek-flash`).** A
  usage-only tee proxy sat in front of `api.deepseek.com` and recorded each response's `usage`
  object, and nothing else. Every billed call in the logs equals the provider's numbers for that
  request: 18 calls in 5 sessions, 17 of them with cache hits. The mapping is
  `inputTokens = prompt_cache_miss_tokens`, `cacheReadTokens = prompt_cache_hit_tokens`,
  `outputTokens = completion_tokens`,
  `reasoningTokens = completion_tokens_details.reasoning_tokens` and
  `totalTokens = total_tokens = prompt_tokens + completion_tokens`. All 18 rows carry
  `totalTokens`. The disjoint reading matches 18/18. The inclusive one matches 1/18, the single
  cold-cache row, where both readings coincide. Pinned by
  `live_dsh_usage_equals_provider_reported_usage` (fixtures `dsh/live/`).

**`reasoningTokens` is a subset of `outputTokens`.**
- DeepSeek: `completion_tokens_details.reasoning_tokens`. pi-ai folds reasoning into output.
- `reasoning <= output` holds on every row.
- `hl` stores it in its own `reasoning` column. It is never added to totals or priced separately.
- Confirmed live: `outputTokens` equals the provider's `completion_tokens`, which already
  includes `reasoning_tokens`. Pricing output therefore covers reasoning, and nothing is
  undercounted.

**Title calls are billed but unmetered.** The live proxy saw one title-generation call per session
(prompt about 110 to 180 tokens, output 4 to 7) with real provider usage. dsh logs only
`session/title-llm-request`, with no usage, so `hl` counts it under `unmetered` and the session
totals are a lower bound by that amount.

**Cache writes.** No row reports `cacheWriteTokens`, live runs included. DeepSeek bills a cache
write as a miss, which lands in `inputTokens`. If a write ever appears, it goes to
`cache_write_unknown`, since dsh reports no TTL.

**Served model.** dsh logs the route's model (`message.source.model`), not the response's `model`
field. Live, the two were equal on every call (`deepseek-flash`). dsh does not log the provider's
response id: `message.id` is dsh's own UUID.

**Billed unit = one provider attempt.** The rule is from dsh-token-meter: "A final assistant-message
sample replaces streaming usage from the same attempt; `llm/retry-started` ends that replacement
scope, so a retry in the same step contributes another billed attempt."

| case | `hl` row (`llm_requests.kind`) | key |
|---|---|---|
| settled attempt: `assistant/message.usage`. It equals its last streaming usage chunk: 245/245 v0 steps, 203/203 v3 embedded streams. Never add both | `message` | `message.id` |
| v0 failed attempt: usage chunk(s), then `finish` with an `error` reason, then `llm/retry-started` or `step/end` with no message | `attempt` (last usage chunk) | `<session>#<line>` |
| v1+ `assistant/attempt` with a usage chunk | `attempt` | `<session>#<line>` |
| failed attempt with no usage at all | none; `dsh_sessions.unmetered_failed_attempts` | |
| `compaction/summary.usage` | `compaction` | `<session>#<line>` |
| `session/title-llm-request`, `web/deepseek-search-llm-request` | none; `unmetered_title_calls`, `unmetered_web_search_calls` | |

Totals are therefore a **lower bound** when unmetered calls exist: one title call per session and two
web searches in 3a8396f1. The failed attempts here all report 0 tokens.

**Cross-check against dsh's own fold.** dsh keeps its `tokenUsage` projection in
`$DSH_HOME/storages/session_projcache/sessions/<id>.json`. Only keys and numbers were read.
- `hl` equals it on 6/7 sessions.
- On fc8d9fcf, `hl` is higher by exactly the compaction call: input 495, cache read 478,976,
  output 3,590. dsh's fold leaves `compaction/summary` out, but the call is billed.

## Provider, model, reasoning

- The served model is on every settled message: `assistant/message.source.{provider,model}`.
- Configured: `request/header.header.config.{provider, model, reasoningEffort, maxTokens}`, written on
  `initial`, `change` and `series`. Failed attempts inherit the current header route.
- `request/context.{provider, model, contextWindow}`; `model/selection` on a mid-session switch.
- Provider ids are user-defined route names from `settings.yaml`. Examples: `deepseek-official`
  (dsh-llm-deepseek), and `omlx-local` / `local-mlx-node` / `local-proxy-rotator` (dsh-llm-pi-ai
  `providers`). Pricing maps them through `prices.toml [providers]`.
- Models served on this machine:
  - deepseek-official: `deepseek-v3-pro`, `deepseek-v3-flash`, `deepseek-v3-flash-vision-exp`;
  - omlx-*: `Qwen3.8-27B-Uncensored-MLX`;
  - local-proxy-rotator: `gemini-2.5-flash`, `gemini-2.5-flash-high`.

## Subagent spawns (docs only; none on this machine)

- dsh-tool-subagent registers a model-facing tool, `subagent` by default; the name is configurable.
- A child gets its own session: the header has `delegationDepth = parent + 1`, and `parentSession` /
  `origin` per the v2→v3 README.
- `hl` handles them as follows:
  - a `tool/call` whose name contains `subagent` is a `dispatch` marker: type from
    `subagent_type|agent|persona|type`, task from a first line `Active task: <path>`;
  - a child log whose `parentSession` is among the ingested sessions joins its parent session as an
    agent (`agent_id` = child session id);
  - `origin.callId` links it to the dispatching call.
- **This mapping is provisional.** It is built from docs and synthetic fixtures. The live Trellis
  `--dsh` run on 2026-10-06 spawned no subagents (Trellis runs implement and check inline), so
  `origin.callId` is still unverified.

## Trellis markers (Trellis 0.6.17 `--dsh`)

dsh has no hooks and no Trellis agents, so implement and check run **inline** through skills
(Trellis `templates/dsh/DSH.md`, workflow.md "DeepSeek Harness").
- Turns come from `turn/start`.
  - The kind comes from the user messages appended before the turn's first billed call.
  - A `skill-invocation` of `trellis-start|continue|finish-work` maps to `/trellis:<x>`, because
    the entry skills mirror the slash commands.
- Skills come from the `skill` tool (`arguments.name`) and from user `skill-invocation`s.
- Steps and lifecycle come from bash `get_context.py --mode phase --step X.Y` and
  `task.py create|start|finish|archive`, in `tool/call` and `tool/code-dispatch`.
- `<workflow-state>` blocks never appear. The status comes from the lifecycle commands.
- Inline phase rules are in the README ("Attribution rules", dsh).
