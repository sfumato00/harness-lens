# Test fixtures

All fixtures come from real Claude Code sessions on this machine. They were scrubbed before commit.
Nothing in this directory contains prompt text, tool input, tool output or account identity.

deterministic.

## Chosen sessions and Trellis tasks

| fixture session | Trellis task | role of the fixture | task state in the source repo | AC (manual) | dispatches (UTC, in order) | rework (manual) |
|---|---|---|---|---|---|---|
| `cc/b8efc4f7-…` (CLI 2.1.289) | `10-03-home-interludes` | completed task | archived (`archive/2026-10`, `completed`). `task.py start` and `task.py archive` are both in this session | 7/7 | implement 04:28:14, check 04:53:06 | 0 |
| `cc/d90fefda-…` (CLI 2.1.288) | `10-02-plp-browse-bar` | completed task | archived (`archive/2026-10`, `completed`). `start` and `finish` are in this session; the archive happened in a later session | 7/7 | implement 09:00:56, check 09:31:52 | 0 |
| `cc/a8d3f9da-…` (CLI 2.1.280) | `09-22-remove-destructive-paths` | completed task | archived (`archive/2026-09`, `completed`). `create`, `start` and `archive` are all in this session | **0/9** | implement 03:26:52, check 03:40:59 | 0 |
| (same session) | `09-17-media-gallery-v2` | a second completed task finished in the same session | archived (`archive/2026-09`, `completed`). The session resumes it with no active task, runs `--step 3.3/3.4`, then `task.py archive`. No dispatches | 0/0 | none | 0 |
| `cc/6de98566-…` (CLI 2.1.289) | `10-04-architecture-diagrams` | **incomplete task** (exercises outcomes for non-archived tasks) | **not archived**: `status: in_progress`. The session ran `task.py finish` and step 3.5 but never `task.py archive`. PR #136 merged | **0/9** | research 16:54:31, implement 17:18:53, implement 17:39:49, check 18:10:01 | 0 |
| `otel/7ccb764d-…` (CLI 2.1.290) | none (S0 probe, `claude -p`) | OTel join and manifest | n/a | n/a | none | n/a |
| `live/cc/ca03f605-…` (CLI 2.1.290) | `10-05-calc-ops` | live run with telemetry: OTel join, advisor iterations, query_source/effort | scratch repo `livetrellis`, `in_progress` (the run stops after check) | 0/2 | implement, then check | 0 |

The ≥ 3 completed (archived) tasks the acceptance criterion requires are home-interludes,
plp-browse-bar and remove-destructive-paths. media-gallery-v2 is a fourth archived task, finished in the
same session as remove-destructive-paths.

How the manual counts were made:

- **AC** is the number of `- [x]`/`- [ ]` lines under the Acceptance Criteria heading of the task's
  `prd.md`, read in the source repo on 2026-10-05. The heading `## 7. 验收标准` also counts.
  - `remove-destructive-paths` has 9 checkboxes, all unchecked, although the task is archived. The ticks
    went into its `implement.md`. `hl` reports the prd as it is: 0/9.
  - `media-gallery-v2` lists its AC as bold bullets (`- **AC1** …`), not checkboxes, so the count is 0/0.
  - `architecture-diagrams` has 9 unchecked AC. Its prd was never ticked.
  - No prd has checkboxes outside its AC section.
- **Dispatches** are the parent transcript's `Agent` tool_use calls, read by hand from the timeline, with
  their `subagent_type`.
- **Rework rounds** are the `trellis-implement` dispatches made after the task's first `trellis-check`
  dispatch. That is 0 everywhere, because every implement dispatch came before the only check. Rework is
  covered with a synthetic session in `implement_after_check_is_rework`.
- **Check runs** are 1 per task.
  - The four demo-repo check agents each have a `<task-notification>` with status `completed`.
  - The live run's check agent has none, so its run status is `unknown`.
- **Check verdict** is `unknown` everywhere. Check agents end with free text, which is not stored.
- **Wall time** is `task.py start` → `task.py archive` when both are in the ingested transcripts:
  - home-interludes 4878 s;
  - remove-destructive-paths 3710 s (03:26:07.665 → 04:27:58.448).

**OTel fixtures**
- `otel/v1_logs.ndjson` and `otel/v1_traces.ndjson` are the S0 capture (1 request). Every identity value
  was replaced by `<pii>` and the prompt by `<REDACTED>`.
- `live/otel/*.ndjson` is the live run's capture: 27 `api_request` events, 27 `llm_request` spans, plus tool,
  hook, plugin and MCP events. It was scrubbed by `scripts/scrub_otel.py` (see below).

`trellis/tasks/` and `live/trellis/tasks/` hold the scrubbed `task.json` and `prd.md` files, in the same
`archive/<YYYY-MM>/` layout as the source.

`manifest/` holds a hand-written config dir and project used by the manifest test.
`manifest/config/.claude.json` contains sentinel account data that must never reach the manifest.

## Scrubbing transcripts (`scripts/scrub_fixture.py`)

```sh
python3 scripts/scrub_fixture.py session <projects>/<slug>/<sid>.jsonl tests/fixtures/cc [--plant-sentinel TOKEN]
python3 scripts/scrub_fixture.py task ~/repos/demo-repo/.trellis/tasks/<id> tests/fixtures/trellis/tasks
```

The scrubber is an allowlist. Every string value becomes `<len:N>`, where N is its original length in
characters, unless it is listed below. Numbers, booleans, nulls, object keys and list lengths are kept, so
the parser runs on the real shapes.

The following strings are kept verbatim:

- **Line keys:** `type`, `uuid`, `parentUuid`, `sessionId`, `session_id`, `agentId`, `timestamp`,
  `requestId`, `version`, `effort`, `perTurnEffort`, `subtype`, `cwd`, `gitBranch`, `entrypoint`,
  `userType`, `promptId`, `permissionMode`, `mode`, `messageId`, `leafUuid`, `sourceToolAssistantUUID`,
  `sourceToolUseID`, `toolUseID`, `renderedRole`, `advisorModel` and `level`.
- **`message`:** `id`, `model`, `role`, `type`, `stop_reason`, and all of `usage`. `usage` holds numbers
  plus enums such as `service_tier`, `speed`, and `iterations[].type`/`model`.
- **Content blocks:** `type`, `id`, `name` and `tool_use_id`. Text, thinking, signatures and tool_result
  content are scrubbed.
- **Tool inputs:** only `subagent_type`, `skill` and `model` are kept, plus these reduced forms:
  - Bash `command`: only the invocations `python3 ./.trellis/scripts/task.py <create|start|finish|archive>
    <task ref>` and `python3 ./.trellis/scripts/get_context.py --mode phase --step X.Y` are kept, followed
    by `<len:N>` of the whole original command.
    - For `create`, only `--slug <slug>` is kept.
    - A `task.py` mention inside a string literal (verb not followed by whitespace) is not kept.
    - `--help`/`-h` invocations are not kept.
  - Agent/Task `prompt`: `Active task: <path>` if that is its first line, then `<len:N>` of the rest.
- **`toolUseResult`:** `agentId`, `resolvedModel`, `status` and `agentType`.
- **User text:** `<command-name>/x</command-name>` slash-command names. For `<task-notification>`, only
  `<task-id>`, `<tool-use-id>` and `<status>` are kept. A first line `Active task: <path>` is kept.
- **Attachments:**
  - `type`, `hookName`, `hookEvent`, `toolUseID`, `commandMode` and `model` are kept.
  - Name lists are kept: `names` (skill listing), `addedTypes`/`builtInTypes`/`removedTypes` and
    `addedNames`/`removedNames`.
  - In `content`/`stdout`, only the status line of each `<workflow-state>`/`<task-status>` block is kept.
  - A queued `prompt` keeps the task-notification tags.
- **Line types hl does not read** are reduced to `type`, `sessionId`, `timestamp` and `uuid`:
  `file-history-*`, `frame-link`, `artifact-*`, `pr-link`, `ai-title`, `last-prompt`, `atis-latch`,
  `queue-operation` and `cost-state`.
- **`meta.json`:** `agentType`, `toolUseId`, `requestShape`, `spawnDepth`. `description` is scrubbed.
- **`task.json`:** `id`, `name`, `status`, `priority`, `createdAt`, `completedAt`, `branch`,
  `base_branch`, `parent`, `commit` and the null fields. Everything else is scrubbed.
- **`prd.md`:** reduced to `# <len:N>`, `## Acceptance Criteria` and its checkbox lines as
  `- [x] <len:N>`.

`tool-results/` directories are never copied.

**Sentinel.** `HL_SENTINEL_7f3a9c` is appended to five placeholders in `cc/b8efc4f7-…jsonl`:
- the first user prompt;
- the first assistant text block;
- the first Bash command that is not a Trellis command;
- the first `toolUseResult` string;
- the skill-listing attachment.

The privacy test checks that it is planted and that no stored string contains it. The test also checks that
no stored string contains `<len:`, `<pii>`-replacement sentinels, prompt-replacement sentinels or OTel
identity keys. It covers both OTel captures.

## Scrubbing OTel (`scripts/scrub_otel.py`)

```sh
python3 scripts/scrub_otel.py <raw.ndjson> <out.ndjson> --session <sid>
```

- Records and spans of other sessions are dropped.
- Attribute values are handled as follows:
  - `user.*` and `organization.id` become `<pii>`;
  - `prompt`, `prompt_text`, `user_prompt` and `response` become `<REDACTED>`;
  - string values of the structural allowlist in the script are kept (ids, event, span, model and effort
    fields, tool, hook, plugin and MCP names and classes);
  - every other string becomes `<len:N>`, for example tool-execution `error` text;
  - numbers and booleans are kept.

## Expected token totals (`scripts/independent_sum.py`)

`expected_totals.json` is written by `scripts/independent_sum.py`, a stdlib-only Python script that is
independent of `hl`.
- It de-duplicates on `message.id`, keeping the **last** line's usage.
- It skips `<synthetic>`.
- It fails if a `message.id` appears in two files.
- **Cache writes**:
  - The total is `cache_creation_input_tokens`.
  - The TTL split is summed over the `usage.iterations` of type `message` when iterations exist. The
    top-level `cache_creation` object describes only the first iteration.
  - Otherwise the TTL split comes from the top-level object.
  - No split at all counts as 5m. A split that does not add up puts the remainder in
    `cache_write_unknown`.
- **Server-side iterations** of any other type, such as `advisor_message`, are summed separately under
  `advisor`. They are not part of the request's usage or of OTel.

The file holds totals per session and per agent, the advisor totals, and every request's 6 classes.
`token_totals_match_independent_sum` compares all of them with the store. The script gives identical
output on the original, unscrubbed transcripts.

| session | requests | input | cache_read | cache_write_5m | cache_write_1h | cache_write_unknown | output | advisor iterations (in / out) |
|---|---|---|---|---|---|---|---|---|
| 6de98566 | 322 | 650 | 47,531,154 | 900,993 | 179,401 | 0 | 71,583 | 2 (203,782 / 12,528) |
| b8efc4f7 | 202 | 406 | 32,898,017 | 184,521 | 296,406 | 0 | 94,367 | 1 (114,653 / 5,169) |
| d90fefda | 297 | 596 | 50,053,461 | 411,193 | 288,323 | 0 | 77,312 | 0 |
| a8d3f9da | 217 | 442 | 28,431,645 | 263,765 | 198,500 | 0 | 131,885 | 4 (431,952 / 26,665) |
| 7ccb764d (S0) | 1 | 2 | 8,248 | 0 | 22,665 | 0 | 4 | 0 |
| ca03f605 (live) | 27 | 58 | 693,412 | 36,663 | 36,802 | 0 | 12,010 | 2 (69,029 / 4,393) |

Change history:
- The first version of these totals used the top-level TTL object.
- That undercounted cache writes on the 9 multi-iteration requests: 6de98566 by 2,853, b8efc4f7 by 1,395,
  a8d3f9da by 6,296 and the live run by 869.
- Both the script and `hl` had the same bug, so it was found against OTel on the live run, not by this check.

Per Trellis task, as attributed by `hl` (`hl report task <id>`, prices 2026-10-05):

| task | requests | input | cache_read | cache_w_5m | cache_w_1h | output | $ requests | $ advisor | $ total |
|---|---|---|---|---|---|---|---|---|---|
| 10-04-architecture-diagrams | 316 | 638 | 46,332,237 | 900,993 | 169,801 | 62,269 | 16.3778 | 1.0657 | 17.4434 |
| 10-03-home-interludes | 202 | 406 | 32,898,017 | 184,521 | 296,406 | 94,367 | 11.7624 | 0.5620 | 12.3244 |
| 10-02-plp-browse-bar | 297 | 596 | 50,053,461 | 411,193 | 288,323 | 77,312 | 15.9219 | 0 | 15.9219 |
| 09-22-remove-destructive-paths | 155 | 316 | 20,321,112 | 262,193 | 74,816 | 99,991 | 7.9748 | 1.7118 | 9.6866 |
| 09-17-media-gallery-v2 | 44 | 90 | 5,094,192 | 1,572 | 99,085 | 17,248 | 2.1647 | 0.5493 | 2.7140 |
| 10-05-calc-ops (live) | 27 | 58 | 693,412 | 36,663 | 36,802 | 12,010 | 0.8568 | 0.3640 | 1.2208 |

Requests that go to other tasks created in the same sessions count as attributed, just not to the fixture
task:
- 6de98566: 6 requests (`architecture-review` 3, `review-modules` 3, both `planning`);
- a8d3f9da: 18 requests (`real-products-migration` 8, `store-backup` 10, both `planning`).

## Attribution coverage (measured)

Coverage is the share of a session's requests (main thread and subagents) that have both a task and a
phase. Requests attributed to another task count as attributed.

| session | requests | attributed | coverage | unattributed |
|---|---|---|---|---|
| 6de98566 | 322 | 322 | 100.00% | none |
| b8efc4f7 | 202 | 202 | 100.00% | none |
| d90fefda | 297 | 285 | 95.96% | 12, reason `before_start_no_planning_evidence` |
| a8d3f9da | 217 | 215 | 99.08% | 2, reason `before_archive_no_finish_evidence` |
| ca03f605 (live) | 27 | 27 | 100.00% | none (implement 9, check 8, orchestration 7, finish 3) |
| 7ccb764d (S0) | 1 | 0 | 0% | 1, reason `no_active_task` (no Trellis activity, as expected) |

Evidence behind each attribution, from `hl report coverage`:

- **Subagents** (`agent_type+active_task`): check 85 / 32 / 58 / 22 and implement 97 / 34 / 108 / 84, for
  the four demo-repo sessions in table order. In 6de98566, research 53 inherits `planning` from its
  dispatcher.
- **Main thread, 6de98566:**
  - status `planning` 28, `before_create` 4;
  - `in_progress` orchestration 23;
  - finish 26: after last check 20, step 3.5 5, after `task.py finish` 1.
- **Main thread, b8efc4f7:**
  - `before_start+planning_evidence` 5;
  - orchestration 86;
  - finish 45: after last check 17, `trellis-update-spec` 17, `/trellis:finish-work` 7, after
    `task.py archive` 4.
- **Main thread, d90fefda:**
  - `before_start+planning_evidence` 4 (the step-1.4 turn and the start's turn); 12 requests of the
    earlier `/trellis:continue` turn have no planning evidence and are unattributed;
  - orchestration 57;
  - finish 58: after last check 45, `trellis-update-spec` 5, step 3.4/3.5 3, after `task.py finish` 1,
    `/trellis:finish-work` after finish 4.
- **Main thread, a8d3f9da:**
  - media-gallery-v2 finish 42: `finish_turn+before_archive` 40, after archive 2. The archive turn (a
    plain prompt) has no finish marker, so its 2 requests before `task.py archive`
    (`msg_011CfKcDcXmxAAkUwZR53quJ`, `msg_011CfKcE23dZZaC2dshLqaDS`) are unattributed;
  - remove-destructive-paths: `before_create` 12, `planning` 11, `before_start+planning_evidence` 1,
    orchestration 6,
    finish 19 (after last check 15, `/trellis:finish-work` 2, after archive 2);
  - follow-up tasks: `planning` 18.

**What the a8d3f9da fixture revealed (fixed in `hl`):**
- Before the fix, 38 of its requests (17.5%) were `unattributed`. These were the first two turns, which
  resume media-gallery-v2 with the hook reporting `no_task`, review it, run `get_context --step 3.3/3.4`,
  create a follow-up task, and archive media-gallery-v2 in the next turn.
- **Fix 1.** `task.py create --help` and `task.py archive --help` were parsed as lifecycle commands, and the
  create reset the lookahead. `--help`/`-h` invocations are now ignored in both `hl` and the scrubber.
- **Fix 2.** `before_archive` and `before_finish` were added as the finish-side mirror of `before_start`
  (design: finish runs "up to archive"). No-task activity that comes before `task.py archive|finish <task>`
  **in the same user turn** is finish for that task.
- **Fix 3.** In a turn with finish evidence (`--step 3.x`, `trellis-update-spec` or
  `/trellis:finish-work`), the lookahead goes to the next `archive|finish <task>` across turns, skipping
  creates of other tasks (`finish_turn+before_archive`).
- The plain lookahead is limited to the same turn because of a check across all 63 sessions. In cb6aa560,
  an earlier turn did the task's main work after `task.py set-current`, a verb `hl` does not track, and the
  cross-turn version would have labelled that work `finish`.

Known limits:
- `before_create`/`before_start` assigns no-task activity in a session to the next task created or started
  there, unless another task's finish, archive or active-task block comes first.
- `task.py set-current` is not tracked.

## dsh fixtures (`dsh/`)

Three of the 7 dsh sessions in `~/.dsh/sessions` (8 log files), scrubbed by `scripts/scrub_dsh.py`
header `cwd` is scrubbed.

| fixture session | format | provider / model | why |
|---|---|---|---|
| `session-10f7f0bb-…` | v0, plain JSONL | `deepseek-official` `deepseek-v3-flash-vision-exp` → `deepseek-v3-pro` | DeepSeek usage with cache reads and reasoning; sentinel planted |
| `session-21826715-…` | v0, zstd | `omlx-local` / `local-mlx-node` `Qwen3.8-27B-Uncensored-MLX` | 10 failed attempts with (zero) usage, 18 failed attempts without usage, 21 retries |
| `session-f64d7321-…` | v0 (4 events) + **v3**, zstd | `local-proxy-rotator` `gemini-2.5-flash(-high)` | highest-generation selection, `assistant/attempt`, real Trellis-on-dsh activity; sentinel planted |

`dsh/expected_totals.json` is written by `scripts/independent_sum_dsh.py`, a stdlib-only script
independent of `hl` that decodes with the `zstd` CLI. It holds per-session totals, per-kind counts,
unmetered calls and every billed call's classes. Like `hl`, it adds lower-generation billed calls that are missing
from the highest generation. There are none in the fixtures, where `added_from_lower_generations`
is 0.
- It gives identical per-request output on the original, unscrubbed logs.
- On all 7 local sessions it equals `hl`, and both equal dsh's own `tokenUsage` fold, except for
  the compaction call that dsh's fold leaves out (docs/dsh-format.md).

Steps are `step/end` records. They equal dsh's own `sessionStats.steps` on all 7 local sessions.

| session | steps | billed calls (kinds) | input | cache_read | output | reasoning | unmetered (failed / title / web) |
|---|---|---|---|---|---|---|---|
| 10f7f0bb | 16 | 16 (message 16) | 111,971 | 642,816 | 36,809 | 29,924 | 0 / 1 / 0 |
| 21826715 | 28 | 31 (message 21, attempt 10) | 74,530 | 792,576 | 10,069 | 0 | 18 / 1 / 0 |
| f64d7321 | 206 | 211 (message 203, attempt 8) | 16,819,797 | 0 | 20,308 | 0 | 0 / 1 / 0 |

**dsh scrubbing (`scripts/scrub_dsh.py`)**
- It is an allowlist. Numbers, booleans, nulls, object keys and list lengths are kept.
- Strings are kept only under ids and enum keys (`type`, `id`, `role`, `kind`, `form`,
  `provider`, `model`, `name`, `code`, `callId`, `preset`, `mode`, `policy`, …).
  Everything else becomes `<len:N>`.
- Tool `arguments` keep only:
  - Trellis `task.py` / `get_context.py --step` invocations (as in `scrub_fixture.py`, followed by
    `; <len:N>`);
  - a skill `name`;
  - subagent type fields;
  - a first line `Active task: <path>`.
- **Sentinel.** `HL_SENTINEL_7f3a9c` is appended to the first placeholder of each content class:
  user text, reasoning and assistant text, tool arguments, tool result text and meta path, system
  prompt, tool description, session title, error messages, title-request messages and todo content.
  - 10 classes are planted in 10f7f0bb and 11 in f64d7321 v3.
  - `tests/dsh_test.rs::dsh_no_content_is_stored` checks that the sentinel never reaches the store.

## Live dsh + DeepSeek fixtures (`dsh/live/`)

These come from the live DS/DSH run on 2026-10-06 (docs/verification.md, "DS/DSH live steps"):
dsh 0.1.5-rc.1, `deepseek-official` `deepseek-flash`, run under the R4 sandbox. They were
scrubbed by `scripts/scrub_dsh.py`. The sources were deleted after scrubbing, because they held
if the run dir still exists.

| fixture | what |
|---|---|
| `sessions/--fixture--/session-b107e027-…/session.v3.jsonl` | live Trellis `--dsh` task `10-05-calc-ops`: `task.py start` inside the session, then trellis-continue Phase 2 (implement, check), 11 billed calls; sentinel planted in 8 content classes |
| `sessions/--fixture--/session-a1709c18-…/session.v3.jsonl.zstd` | 3 billed calls with cache hits and reasoning on every call |
| `trellis/tasks/10-05-calc-ops/` | the task's `task.json` and `prd.md` (scrubbed) |
| `provider_usage.json` | numbers only: the `usage` object DeepSeek returned for each call of the two sessions, in request order, from `scripts/deepseek_usage_proxy.py`. Title calls are listed separately, because dsh logs them without usage |

Tests:
- `live_dsh_usage_equals_provider_reported_usage`: every logged call equals the provider's usage
  (the disjoint cache semantics, with reasoning included in output).
- `live_trellis_dsh_session_coverage_is_measured`: coverage 10/11, phases implement 5, check 3,
  orchestration 2, and 1 `before_start_no_planning_evidence`. Outcomes 1/1/0/`inline`. No
  sentinel in the store.
