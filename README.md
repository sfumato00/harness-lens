# harness-lens (`hl`)

> **Why this exists (30-Day Production Study):** `harness-lens` powers the telemetry loop described in [**I Didn't Architect My AI Agent Harness, I Grew It: 9 Telemetry Fixes, -37,044 LOC, and 80ms Git Gates**](https://personal-portfolio-b69.pages.dev/writing/telemetry-driven-harness-pruning) ([中文版](https://personal-portfolio-b69.pages.dev/writing/telemetry-driven-harness-pruning?lang=zh)).
>
> Auditing this ingestion pipeline uncovered 9 silent distortions (67.9% sandbox error misclassification, 13.5-hour phantom FIFO durations, and 872 dropped sessions) before 30 days of clean production data justified retiring 6,132 zero-hit post-tool hook runs and pruning 37,044 net LOC.
>
> Explore the interactive closed-loop architecture schematic: [Autonomous Engineering Harness Monograph](https://personal-portfolio-b69.pages.dev/projects/autonomous-engineering-harness) | [Technical Systems Dossier](https://personal-portfolio-b69.pages.dev/resume)

`hl` is a local-first CLI that turns Claude Code and dsh (DeepSeek Harness) sessions into an OTel-shaped,
Trellis-aware dataset in DuckDB. It reports token use, cost and outcome per Trellis task, phase and agent.

It runs without any hosted service. Exporting to OTLP is optional, and runs completely offline.

## Privacy defaults (R7)

- **No prompt or tool content is stored.** The transcript parser keeps only ids, names, timestamps,
  usage, character lengths and a few structural markers:
  - task ids and status words;
  - `task.py` and `ph` task verbs;
  - phase step numbers;
  - the task id given as the first argument of `/trellis:continue` (only a dated id or a task path);
  - skill and slash-command names;
  - agent types.
- Text, tool inputs and tool outputs become character counts. The error text of a failed tool call is
  read in memory to choose one of 17 fixed category names (`src/cc/friction.rs`); only the name is stored.
  `tests/fixtures_test.rs::no_content_is_stored_by_default` scans every string column for sentinels that
  are planted in fixture content.
- **OTel identity is dropped.**
  - `user.*`, `organization.id`, `prompt`, `prompt_text`, `user_prompt`, the tool-content attributes and
    the OTel GenAI content attributes (`gen_ai.input.*`, `gen_ai.output.*`, `gen_ai.prompt*`,
    `gen_ai.completion*`, tool call arguments/results) are removed by the receiver before anything is
    written to disk, and again on ingest. This is a denylist, so the raw NDJSON keeps every other
    attribute, including free-text `error`. The store keeps only allow-listed fields.
  - The receiver binds 127.0.0.1 only.
- **Config files are read for names only.** The manifest takes only plugin names, versions and flags, hook
  commands (settings layers and enabled plugins), MCP server names and agent `model`/`effort` from config
  files. It never reads settings `env` or account data from `.claude.json`, and it never reads the
  environment of the process running `hl`.
  - A hook command that looks like it embeds a credential (a `*TOKEN*=`/`*KEY*=` assignment, an
    `Authorization:`/`Bearer` header, a token prefix such as `ghp_`/`sk-`, or URL userinfo) is recorded
    only as `<redacted:len:N:sha256:…>`.
- **OTel resource attributes are allow-listed.** Only `service.name`, `service.version` and `bench.*`
  (`bench.run_id`, `bench.variant`, `bench.setting_sources`, `bench.config_dir`, `bench.isolated`) are
  kept per session (`OTEL_RESOURCE_ATTRIBUTES` can carry identity or host names).
- **Collection is passive.** `hl` reads transcripts after the fact and receives OTLP that Claude Code
  already emits. It installs no hooks and writes nothing into a session's context.
- **dsh session logs hold full content**: messages, reasoning, tool arguments and results, system
  prompts, titles, compaction summaries and error messages. `hl ingest dsh` keeps only ids, names, enum
  values, usage and character lengths, the same as for Claude Code
  (`tests/dsh_test.rs::dsh_no_content_is_stored`).
- **The dsh manifest records secrets as present or absent only.**
  - API keys and tokens are recorded by kind: literal, env reference or `!!js` expression.
  - `!!js` expressions are counted, never copied.
  - Base URLs are recorded as present, with a loopback flag. The host is recorded only for a fixed list of public API hosts.
  - `.env` and `.credentials.yaml` are stat'ed, never opened.
  - `hl` never runs `dsh`. A `--dump-config` output can be passed in as a file.
  - `tests/dsh_test.rs::dsh_manifest_lists_provider_model_preset_plugins_without_secrets`
    plants a sentinel in every secret-bearing place.
- **Committed fixtures are scrubbed** by `scripts/scrub_fixture.py` (dsh: `scripts/scrub_dsh.py`), which uses an allowlist: every other
  string becomes `<len:N>`. See `tests/fixtures/README.md`.

## Build and check

```sh
cargo build --release            # first build compiles bundled DuckDB (slow)
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

## Usage

```sh
export HL_DB=~/.harness-lens/hl.duckdb       # or --db PATH (default ./hl.duckdb)

hl ingest trellis ~/repos/demo-repo/.trellis/tasks --repo demo-repo   # task.json + prd.md AC (archive/ included)
hl ingest cc ~/.claude/projects/-Users-dev-repos-demo-repo/<session>.jsonl   # + <session>/subagents/
hl ingest cc ~/.claude/projects/-Users-dev-repos-demo-repo/                  # every session in the dir
hl ingest cc --active-since 2026-11-24 DIR...    # sessions active on or after a UTC date, each taken whole
hl ingest cc --started-since 2026-12-24 DIR...   # sessions that started on or after it

hl ingest dsh ~/.dsh/sessions                    # dsh logs: sessions root, project dir, session dir or log file
hl ingest dsh --input-semantics inclusive ...    # the other reading of dsh inputTokens (default: disjoint)

hl collect serve --port 4318 --out ./hl-otel     # OTLP/HTTP-JSON receiver (logs + traces)
hl ingest otel ./hl-otel

hl manifest <session.jsonl|session-id> [--config-dir DIR] [--project-dir <repo>]   # config dir defaults to the transcript's <config>/projects/..
hl manifest diff declared.toml <session.jsonl|session-id>    # exit 1 if any mismatch
hl manifest <dsh session dir|log|session-id> [--dsh-home DIR] [--dump-config FILE]   # dsh manifest
#   declared.toml: `expect_model = "deepseek-flash"` (served-model check, Claude Code and dsh),
#   `[dsh] provider|model|reasoning_effort|permission_preset|sandbox_mode|approval_policy|agent_preset`

hl report task 10-03-home-interludes    # phase x agent x class tokens and $, plus outcome
hl report phase [--task <id>]
hl report compare <task-a> <task-b>
hl report coverage [--session <id>]     # attribution coverage + every unattributed request with reason
hl report join                          # OTel <-> transcript 1:1 check
#   events/spans without request_id (Claude Code on DeepSeek's endpoint) are counted as not joinable
hl report runs [--json]                 # one row per session (run): bench run_id/variant, task, $ per phase, advisor $
hl report usage [--json]                # per session: billed calls by provider/model/kind, classes incl. reasoning,
                                        # $ (peak; off-peak sensitivity) or the unpriced reason, dsh unmetered calls
hl report summary [--window 24h|7d|30d|all | --since DATE] [--json]
                                        # totals per harness, model, phase and task; coverage; failed tool calls by
                                        # category; compactions. No path, session id or text
hl report requests                      # JSON: every request and advisor iteration, ids hashed, with tokens and $
hl report html --task <id> | --session <id> [--lang en|zh] [--out page.html]
                                        # one self-contained page (see "Reading a page" below)

hl export otlp --out spans.json | --endpoint http://127.0.0.1:6006   # GenAI attribute names
```

**Reports and exports only read.** They open the store with DuckDB's read-only mode: a missing store is an
error and is not created, and a store written by an older `hl` asks for one ingest to upgrade it.

**`ph` (personal-harness).** `ph task create|start|land|archive` and `ph resume <task>` count as task
commands like those of `task.py` (`land` archives, `resume` starts; previews and a refused `land` count as
nothing), `ph context --mode phase --step X.Y` as a step, `ph-implement`, `ph-check`, `ph-review` and
`ph-research` as agent roles, and `<workflow-state status="…" task="…" source="trellis_session">` as the current task (other sources are
guesses about the checkout and are ignored).

**Task files.** The id of the task whose folder a file tool or Bash command works in is kept as a marker
(`task_files`), never the path. A request without an active task belongs to the task of the next lifecycle
command if files of that task were opened in the same turn or before (evidence `task_files+before_<verb>`).

**Long prompts.** `[long_context."<model>"]` in `prices.toml` names the row that prices a whole request
whose prompt (input + cache reads + cache writes) is over a limit.

Every ingest rebuilds the derived tables, so ingest order does not matter and re-ingesting the same input
leaves the store unchanged.

**Duplicate ids.** A resumed or forked session can copy history into another session file, so the same
`message.id`, `tool_use_id` or subagent id can appear in several files. Ingest keeps the first copy and
records every dropped one in `ingest_duplicates` (counted in the ingest summary and `hl report coverage`).
Within one session the main file wins, then subagent files in name order. Across sessions the copy that
is already stored wins; within one `hl ingest cc` run that is the first path in sorted order. Across
separate ingest runs "first" therefore depends on ingest order (a known limit for copied history only).
Copied markers stay with the session file they are in, but a `Task`/`Agent` dispatch belongs to the
session that owns its tool call, so a copy never moves a dispatch, its rework order or its last check to
the other session.

**Runs (`hl report runs`).** One row per session with requests. A run's totals include every request of
the session (unattributed ones too) and its advisor iterations. `bench.run_id` / `bench.variant` come from
the OTel resource attributes of the session (set them with `OTEL_RESOURCE_ATTRIBUTES`). `--json` prints a
stable document (sorted keys, $ rounded to 6 decimals, `prices_as_of`) with per-phase token classes and $,
`advisor_usd`, `usd_incl_advisor`, `implement_runs`, `check_runs` and `rework_rounds`. A $ field is `null`
when any of its requests has no price entry (`unpriced` > 0); the partial sum is in `usd_priced_part`
(per phase, `requests`, `advisor`) and `usd_incl_advisor_priced_part`, so an unpriced run never reads as
$0. `hl export otlp` marks such spans `hl.cost_unpriced = true` instead of `hl.cost_usd`. The run counts are
sums over all of the session's `session_outcomes` rows, so across runs they add up to `outcomes`; `task` /
`tasks` list only tasks with requests attributed in the session.

**Reading a page (`hl report html`).** One HTML file per task or session: inline CSS and SVG, no script,
no external reference, no file path and no timestamp of its own (the same store gives the same file). With
`--out` it writes the file and prints the bottom line; otherwise the page goes to stdout. Every sentence is a
fixed template from one en/zh string table (`src/html/strings.rs`); every number comes from the same code
as `hl report task` (task pages) or `hl report runs` (session pages), and `tests/html_test.rs` checks them
against those reports on the fixtures.
- **Page order** (shared with agent-harness-bench `ahb report`): Bottom line (completed? cost, where the
  money went, anything unusual, next steps, data status) → How to read → 1. Outcome → 2. Where the money and
  tokens go (stacked bars by phase × role, advisor separate; share of tokens beside share of $; split by
  token class) → 3. Details (the `report task` rows, unattributed requests by reason in plain words,
  coverage per session) → 4. Data health → 5. Glossary → 6. Method and sources. Badges and statuses carry
  text and a symbol as well as a colour.
- **Fixed rules.** Completed = archived and every prd AC ticked (archived with unticked AC is "AC
  unclear"; not archived is "not finished"). The check verdict is never implied: only how check runs
  ended. Flags: rework rounds > 0, attribution < 95%, advisor > 20% of $, unpriced requests, archived
  with unticked AC, no check run. Cost wording depends on the price entries: Anthropic → API-equivalent
  (a subscription doesn't pay it directly); entries with an off-peak rate (DeepSeek) → peak price with
  the all-off-peak figure beside it. Unpriced totals read "unpriced", never $0.
- **Reading aids.** Near-ties (the top two segments less than 2 points of the total apart) are called
  "roughly tied" instead of naming one winner. The token-class table gives the advisor part of each class
  and says so in a sentence when advisor calls make up 90% or more of a class. Token columns and classes
  that are zero everywhere on the page are hidden, with a note naming them. Commands are complete and
  copyable; a placeholder (`<session.jsonl>`) appears only where the value is unknown. Section 3 also
  lists the models used with the price row applied (US$/M per class, price date, off-peak rates), and a
  per-request timeline (time, phase, role, model, tokens, $, advisor $; first 2000 requests) in a
  `<details>` element. hl stores no task text, so the page gives the title's length only.
- **Data health** (status, value, threshold, what it means, what to do): data source (hl version and
  commit, price date; test-fixture sessions and an unknown commit are yellow), OTel ↔ transcript join
  (yellow below 100% or with records that have no request id; grey when OTel was not collected, or for
  dsh), token mismatches (red above 0), attribution coverage (yellow below 95%, top reasons), unpriced
  requests (red above 0), environment manifest (grey if not recorded, yellow with consistency flags),
  ingest warnings (warnings, duplicates, unreadable lines, dsh calls without usage, input-reading
  contradictions; yellow above 0).
- **Commit stamp.** `build.rs` records the commit as `$HL_GIT_COMMIT`, else the `.hl-commit` file next to
  Cargo.toml, else `git rev-parse` of this checkout, else `unknown`. `hl --version` prints it
  (`hl 0.1.0 (commit 449efb1)`), and `report runs --json` / `report usage --json` carry it as
  `"hl": {"version", "commit"}`; agent-harness-bench reads it from `hl --version`.
  - A build or `cargo install --path .` from a git checkout stamps the checkout's HEAD.
  - A build from a `git archive` export has no `.git`, so it is `unknown` unless `HL_GIT_COMMIT=<sha>` is
    set at build time or the commit is written into the export after extracting it (`git archive` copies
    only tracked files): `git archive HEAD | tar -x -C <dir> && git rev-parse --short=7 HEAD >
    <dir>/.hl-commit`.
  - The stamp is HEAD at build time; uncommitted changes are not marked.

## Data model (DuckDB)

| table | key | content |
|---|---|---|
| `sessions` | session_id | harness, CLI version, cwd, first/last timestamp, manifest hash |
| `agents` | agent_id | main thread (`agent_id = session_id`, role `orchestrator`) and subagents: `agent_type`, `tool_use_id`, parent, `resolved_model`, spawn depth |
| `cc_requests` | message.id | transcript requests, merged on `message.id` (see below); dsh billed calls (`provider`, `reasoning`, `kind`) |
| `otel_requests` | request_id | `api_request` events and `claude_code.llm_request` spans |
| `llm_requests` | request_key | derived: `cc_requests` FULL OUTER JOIN `otel_requests` on `request_id`; `source_mask` 1 = transcript, 2 = OTel |
| `server_iterations` | request_key, idx | server-side sub-inferences of a request (`usage.iterations` entries that are not `message`, e.g. `advisor_message`): kind, model, token classes. Not part of the request's usage nor of OTel |
| `tool_calls` | tool_use_id | name, status, input/result character counts, `subagent_type`, issuing `request_key` |
| `hooks` | session, agent, line | hook attachments: event, name, exit code, duration, output length |
| `markers` | session, agent, line, sub | structural evidence for attribution (`turn`, `state`, `task_cmd`, `step`, `skill`, `dispatch`, `notification`, `continue_task`); an unresolvable `task_cmd` argument is stored as `<unresolved>` |
| `manifests`, `session_env` | hash / session | environment manifest JSON; OTel environment per session: plugins, hooks, MCP (counts only), event and span counts, allow-listed resource attributes |
| `session_bench` | session_id | derived: `bench.run_id`, `bench.variant` from the session's OTel resource attributes |
| `ingest_duplicates` | session, kind, key | ids dropped at ingest because an earlier file had them, and where the kept copy is |
| `dsh_sessions` | session_id | dsh log file and generations, format version, agent preset, delegation depth, parent, input semantics and contradictions, unmetered calls (failed attempts, title, web search), bad lines |
| `ingest_warnings` | session_id, kind | non-fatal ingest findings with counts only (dsh `generation_not_contained`) |
| `dsh_usage_raw` | request_key | dsh `TokenUsage` exactly as logged (input, output, cacheRead, cacheWrite, reasoning, total), for recomputation under either reading |
| `trellis_tasks` | task_id | status, dates, archived, AC checked/total |
| `attributions` | request_key | task, phase, role, evidence, reason (when unattributed) |
| `phase_spans` | span_id | consecutive requests of one agent with the same task and phase |
| `session_outcomes` | session_id, task_id | per session (run): implement runs, check runs, rework rounds, last check status, wall time (start → archive in the session), requests, active time (first → last request) |
| `outcomes` | task_id | aggregate over sessions: check runs, last check run status, check verdict, implement runs, rework rounds (sums), archived, wall time, AC, `sessions` |

- **Token classes:** `input` (non-cache), `cache_read`, `cache_write_5m`, `cache_write_1h`,
  `cache_write_unknown` and `output`.
  - `total_input = input + cache_read + cache_write`.
  - `cache_write` is the sum of the three cache-write classes and always equals `cache_creation_input_tokens`
    and OTel `cache_creation_tokens`.
- **De-duplication.** Each content block of a reply is a separate transcript line that repeats
  `message.id` and `usage`. Those lines are one request. Earlier lines are streaming snapshots, so the
  **last** line's usage is final.
- **Synthetic messages.** `<synthetic>` messages are client placeholders and are skipped.
- **Cache-write TTL.** Cache writes are split by `usage.cache_creation.ephemeral_{5m,1h}_input_tokens`.
  - **With `usage.iterations`**, the top-level object covers only the first iteration. The split is then
    summed over the iterations of type `message`. The top-level token fields already equal the sum of those
    iterations.
  - If no split is present, all of `cache_creation_input_tokens` counts as 5m and the row is flagged
    `ttl_unknown`.
  - If a split does not add up to the total, the remainder goes to `cache_write_unknown`, the row is flagged,
    and the remainder is priced at the 5m rate (a lower bound).
- **Advisor (server-side) iterations.** `usage.iterations` entries of another type, such as
  `advisor_message`, are real spend that is **not** in the request's usage or in OTel `api_request`.
  - They are stored as `server_iterations` rows and priced with the iteration's model.
  - Reports show them as the separate role `advisor`, under the phase of their request. They are never
    folded into request totals, so the OTel join stays exact. `hl report task` prints `TOTAL requests`,
    `TOTAL advisor` and `usd incl. advisor`.
  - The manifest's `advisor` section records whether the advisor tool was available and how many server
    iterations of each kind happened.
- **Merging with OTel.** OTel fills `effort` (OTel preferred), `query_source`, `duration_ms` and
  `agent_cost_usd`. Token counts come from the transcript, because only the transcript has the TTL split.
  OTel token counts are kept in the `otel_*` columns for the equality check.
- **Cost by (provider, model).** dsh rows carry the provider id from the log
  (`assistant/message.source.provider`).
  - `prices.toml [providers]` maps it to a price namespace, for example
    `deepseek-official` → `deepseek`. Only `<namespace>/<model>` matches, so an unknown provider
    or model is **unpriced and flagged** (`report usage` gives the reason). It is never priced as
    Anthropic.
  - Claude Code rows have no provider. Lookup is the exact key, then `anthropic/<model>`, then the
    single `*/<model>` key with exactly that id (Claude Code pointed at DeepSeek through
    `ANTHROPIC_BASE_URL`). Ambiguous ids are unpriced.
  - Entries may carry their own `as_of`, `source` and an `off_peak` sensitivity rate.
    `deepseek/deepseek-flash` (the API id of DeepSeek-V3-Flash) comes from the official pricing
    page, verified live on 2026-10-06. The legacy ids `deepseek-v3-pro`, `deepseek-v3-flash` and
    `deepseek-v3-flash-vision-exp` stay unpriced: their only sessions predate the 2026-09-10 price
    change, and the table has no effective dates.
- **Cost** is always computed from `prices.toml` (dated, with source). OTel `cost_usd` is kept only as
  `agent_cost_usd`.

## dsh session logs

Format details are in [docs/dsh-format.md](docs/dsh-format.md).
- **Which file.** Each session dir yields its **highest log generation** (`session.vN.jsonl[.zstd]`)
  only, as dsh's runtime does. zstd is decoded in-process, and a torn final frame keeps its complete
  lines.
- **Lower generations are checked for containment.** Every durable record of a lower generation
  must appear in the highest one. A record is matched by type, timestamp and a hash of its structural
  fields: turn, step, ids and usage numbers, never content.
  - `seq` is not compared, because migrations insert synthetic events and renumber positions while
    keeping order and timestamps.
  - Packed rows and streaming-delta kinds are left out, because successors embed them.
  - When records are missing, the session gets an `ingest_warnings` row
    (`generation_not_contained`, counts only). The warning appears in the ingest summary and in
    `hl report coverage`.
  - Lower-generation billed calls the highest generation lacks are **added once**. Their identity
    is the message id, or else kind, turn, step and usage. They carry `source_generation`, so a
    billed call is never dropped silently.
  - On this machine, f64d7321's v0 is contained in its v3: no warning, identical totals.
- **Billed unit.** One provider attempt is one `llm_requests` row (`kind`), following dsh-token-meter:
  - `message`: settled `assistant/message` usage. It replaces the streaming usage of the same
    attempt, so the two are never added.
  - `attempt`: a failed or retried attempt that reported usage (v0 streaming chunks, or v1+
    `assistant/attempt`).
  - `compaction`: a `compaction/summary` call.
- **Unmetered calls.** Calls the log records without usage are counted in `dsh_sessions`, not
  invented: failed attempts without usage, title-generation requests and DeepSeek web-search
  requests. Totals are then a lower bound.
- **Token classes.**
  - `inputTokens` is uncached input. This is the `disjoint` default, from dsh-llm's `TokenUsage`
    contract, and the data agrees.
  - `cacheReadTokens` → `cache_read`; `cacheWriteTokens` → `cache_write_unknown`; `outputTokens` → `output`.
  - `reasoningTokens` → `reasoning`, a subset of output that is never added to totals.
  - `--input-semantics inclusive` recomputes the classes under the other reading and counts rows that
    contradict it.
  - Raw usage stays in `dsh_usage_raw`. `report usage` checks `totalTokens` against both readings.
- **Ids.** Session id = header `id`. Request key = `message.id`; attempt and compaction keys are
  `<session>#<line>`.
- **Child (delegated) sessions** join their parent session as agents. This mapping is provisional,
  from docs; see below.
- **Verification.**
  - `scripts/independent_sum_dsh.py` (stdlib only) equals `hl` on every session.
  - Both equal dsh's own `tokenUsage` fold, except for compaction calls, which dsh's fold leaves out.

## Attribution rules

Every request (and the tool calls it issued) gets a task, a phase and a role, or `unattributed` with a
reason. The rules below go strongest evidence first. `hl report coverage` shows which rule decided each
request.

**Subagents**
- `meta.json` `agentType` gives the role: `trellis-implement` → implement, `trellis-check` → check,
  `trellis-research` → research.
- The task comes from the first line of the parent's Agent `tool_use` prompt, `Active task: <path>`. The
  parent call is found by `tool_use.id == meta.toolUseId`. If that line is missing, the main-thread task at
  the dispatch point is used.
- Check agents get the phase `check`.
- Implement agents get `implement` before the task's first check dispatch **in the same session** and
  `rework` after it. Dispatch order, rework rounds and the "after the last check" rule are all computed
  per session (subagents belong to their parent session), so controlled reruns of one task in several
  sessions do not see each other's checks.
- Other agents inherit the phase of the request that dispatched them.

**Main thread.** A state machine runs over the markers.
- Hook-injected `<workflow-state>`/`<task-status>` lines give the task and status: `Task: <slug> (<status>)`
  or `Status: no_task`.
- `task.py create|start` set the task and status. `task.py finish|archive` end the task. `--help`/`-h`
  invocations are ignored.
- The phase is decided as follows:
  - `planning` while the status is `planning`.
  - `planning` for no-task activity before the task's `create`/`start` in the same session, only from
    the command's **planning anchor** onward. The window stops at any other task's lifecycle command or
    active-task block.
    - A `create` anchors its own turn (`before_create`) and the user turn immediately before it, the
      task-creation consent exchange (`before_create+consent_turn`; notification turns in between are
      skipped).
    - Planning evidence inside the window, `get_context.py --step 1.x` or the brainstorm skill, anchors
      the turn it occurs in; the earliest such turn in the same session wins
      (`before_create+planning_evidence`, `before_start+planning_evidence`). Every no-task request from
      the anchor up to the command is planning for that task, by design: the window already stops at
      any other task's event, and the evidence label says which anchor admitted a request.
    - A `start` alone anchors nothing, and a `start` whose own turn ran a 2.x/3.x step before it gets no
      anchor at all. Re-running `task.py start` on a task that is already `in_progress` (a rerun) is not
      planning. A state block that shows the task `in_progress` already gives `orchestration`.
    - Activity before the anchor is `unattributed` (`before_planning_evidence`,
      `before_start_no_planning_evidence`).
  - `finish` in any of these cases:
    - the turn is `/trellis:finish-work`;
    - a `trellis-update-spec` skill or `get_context.py --step 3.x` ran earlier in the turn, while the
      same task is current (a `task.py create|start` or a block naming another task clears it);
    - the request comes after the task's last check dispatch;
    - the request comes later in the turn after `task.py finish|archive`;
    - a `/trellis:finish-work` turn runs after `task.py finish`.
  - `finish` for no-task activity before `task.py finish|archive <task>`:
    - in the same user turn as the command (`before_archive`/`before_finish`);
    - from any earlier turn, if that turn has finish evidence (`--step 3.x`, `trellis-update-spec` or
      `/trellis:finish-work`) and no start or active-task block comes in between
      (`finish_turn+before_archive`). Creates of other tasks in between do not stop it.
    - Both apply only from the turn's **finish anchor** onward. The anchor is the turn start for a
      `/trellis:finish-work` turn, and for a `/trellis:continue` turn whose first workflow marker (step
      or dispatch) is a 3.x step. Otherwise it is the turn's first finish marker. Requests before the
      anchor are `unattributed` (`before_finish_evidence`). Example: a long turn of inline work that
      ends with `--step 3.4` and `task.py archive` gets `finish` only after the step.
    - A turn with **no** finish marker is anchored at its `task.py finish|archive` command itself:
      requests before it in the turn are `unattributed` (`before_archive_no_finish_evidence`,
      `before_finish_no_finish_evidence`), and requests after it are `finish` (`after_task_finish`).
    - Anchors use transcript line order: the request that emits a marker's `tool_use` comes before the
      marker, so the request that runs `--step 3.x` or `task.py archive` counts as before its anchor.
  - `orchestration` for a `/trellis:continue <task>` turn that resumes the task in Phase 2: the
    command args name the task (a dated id or `.trellis/tasks/…` path as the first argument; nothing
    else from the args is kept), and the turn's first workflow marker is a 2.x step or a
    `trellis-implement`/`trellis-check` dispatch with `Active task: <that task>`. The whole turn is
    orchestration from its start (`continue_2x`), and a `task.py start` of that task inside the turn
    opens no planning window. This mirrors the 3.x rule for finish. Finish evidence later in the same
    turn (a 3.x step before a finish/archive command) still makes the requests after it `finish`.
  - `orchestration` for other activity while the status is `in_progress`.
  - Otherwise `unattributed` (`no_active_task`).

Task references are resolved to dated directory ids (`10-03-home-interludes`) when exactly one known id
ends with the slug.

**Shell variables in task references.** `task.py start $T` names a task only through a literal assignment
earlier in the same Bash command (`T=.trellis/tasks/10-05-x && python3 .trellis/scripts/task.py start $T`,
also `${T}`, `export T=…`, quoted values). Command substitutions (`T=$(ls … | grep x)`), `for t in …` loop
variables, positional parameters (`"$2"` in a shell function), unassigned or twice-assigned variables are
unresolved; tool results are never read. The marker then holds `<unresolved>`, never the expression.
An unresolved `create|start|finish|archive` puts the main thread in an explicit unknown-task state:
- requests under it are `unattributed` (`unresolved_task_ref`), and so are requests the window rules would
  have admitted to it (its create/start window, or its turn's finish window);
- it ranks below hook state blocks (the next `<workflow-state>`/`<task-status>` block, naming a task or
  `no_task`, ends it) and above finish hints, `after_task_finish` and create/start windows;
- it clears the current task and any pending finish hint, and an unresolved `archive|finish` never falls
  back to the current task.
A resolved lifecycle command also ends it.

**dsh (Trellis `--dsh`).** dsh has no hooks and no Trellis agents. Trellis runs implement and check
**inline** in the main session through skills: step 2.1 loads `trellis-before-dev`, and step 2.2
loads `trellis-check` (Trellis 0.6.17). The main-thread state machine above runs unchanged on dsh
markers:
- turns come from `turn/start`;
- skills come from the `skill` tool and user skill invocations. A user-invoked
  `trellis-continue|finish-work|start` counts as the `/trellis:<x>` command it mirrors;
- `task.py` and `get_context.py --step` commands come from `bash` calls, including calls inside
  `run_code`.

There are no state blocks, so the status comes from the lifecycle commands. Then, for dsh sessions only:
- **Inline window.** A main-thread request that the state machine labels `orchestration` of a
  task becomes `implement` or `check` when an inline marker opened a window earlier **in the same
  user turn**:
  - `trellis-before-dev` or `--step 2.1` gives `implement`;
  - `trellis-check` or `--step 2.2` gives `check`;
  - the role is `implement` or `check`, and the evidence reads, for example,
    `inline:skill:trellis-check+state:in_progress`.
  - A turn boundary, any `task.py` lifecycle command, or a Phase 3 marker closes the window.
  - A later turn without its own marker stays `orchestration`, because no evidence says it is
    implement or check work.
- **Rework.** Inline implement after inline check of the same task in the same session is
  `rework`.
- **Run counts.** `session_outcomes` counts inline runs as consecutive main-thread segments of one
  inline phase: `implement_runs` (rework included), `check_runs` and `rework_rounds`. The
  `last_check_status` is `inline`.
- **Delegated children.** A child session (header `delegationDepth > 0`, `parentSession`) joins its
  parent session.
  - `origin.callId` links it to the dispatching tool call, a `subagent*` tool whose
    `subagent_type|agent|persona|type` and `Active task:` line are dispatch evidence.
  - The role comes from that type (`trellis-implement` → implement, and so on). After that, the
    subagent rules above apply.
  - A child whose parent is not ingested is its own session.
  - This mapping comes from the dsh docs plus synthetic tests. No real child session exists yet.
- **Task identity.** dsh has no hook state blocks, and its entry skills read the active task from
  `get_context.py` output, which `hl` never reads (tool results are not stored). The only task
  evidence in a dsh log is therefore a lifecycle command (`task.py create|start|finish|archive`) or a
  dispatch's `Active task:` line.
  - A session that resumes a task started in another session or in the shell has no task evidence.
    By design, it stays unattributed.
  - Requests inside an inline window with no known task get the reason `inline_without_task`, so
    that Trellis work with an unknown task is told apart from `no_active_task`.
- **Coverage.** `hl report coverage` reports coverage per session with reasons. On the 7 local dsh
  sessions it is:
  - f64d7321, the only one with Trellis activity: 208/211 attributed (planning 196, orchestration 12).
    The other 3 are unattributed: 2 `before_planning_evidence`, 1 `before_start_no_planning_evidence`.
  - The other six have no Trellis activity: `no_active_task`.
  - Synthetic flows (`tests/dsh_test.rs`): 13/13.

## Deviations from design.md (M1)

- **Extra columns and tables.**
  - `llm_requests` gains `request_id` (indexed; the OTel join key), `seq` (line position), `ttl_unknown`,
    `cache_write_unknown` and `otel_*` token columns.
  - The `server_iterations` table (advisor spend) is new.
  - The source tables `cc_requests` and `otel_requests` are new. `llm_requests` is derived from them, which
    makes ingest order-independent.
  - The `markers` table (structural evidence) and the `session_env` table (OTel environment) are new.
  - `attributions` gains `session_id`, `agent_id` and `reason`.
  - `session_outcomes`, `session_bench` and `ingest_duplicates` are new; `outcomes` gains `sessions`.
- **Outcomes are per session first.** design.md has one outcome per task. Reruns of a frozen task in
  several sessions made a task-wide dispatch order wrong, so phases and rework are computed per session,
  and `outcomes` is the explicit sum over the sessions it states.
- **`check_verdict` is always `unknown` in M1.** Check agents end with free text and no structural verdict
  marker. `hl` does not store text, so it cannot read a verdict.
  - The outcome records `check_runs` and `last_check_status` instead. `last_check_status` is the run status
    from the agent's `<task-notification>`, such as `completed`.
  - A pass/fail verdict needs a structural marker from Trellis, such as a fixed first line in the check
    agent's final message.
- **`wall_s` needs `task.py start` and `task.py archive` in the ingested transcripts.** Otherwise it is null,
  and the outcome states the reason.
- **No git history yet.** Trellis task windows from the git history of `task.json` (parent §4, last row) are
  not used in M1. The transcript evidence was enough for the fixtures.
- **Metrics are not stored.** `hl collect serve` accepts `/v1/metrics` but drops it, as planned.
  Compressed (`gzip`) and protobuf bodies are rejected with 415.

## Known limits (M1)

- **`finish` starts at the last check's dispatch time, not its completion.** Check agents run in the
  background, so main-thread work while the last check runs counts as `finish`. The completion time is
  available from the check's `<task-notification>` marker.
- **Several `task.py create` calls in one Bash command** attribute the requests that follow to the last
  task created.
- **Rework across sessions is not detected.** Dispatch order is per session, so an implement run in a
  new session after a check in an earlier session counts as `implement`, not `rework`.
- **Agents without a dispatcher task stay unattributed.** A non-implement/check agent (for example
  `trellis-research`) whose dispatching request has no task is `no_phase_evidence`, even when its prompt
  names a task.
- **Bench runs declare their configuration.** When the session's OTel resource attributes carry
  `bench.config_dir` and `bench.setting_sources` (with `bench.isolated`), the manifest uses exactly that
  config dir (`config_dir_basis: bench_declared`) and only those settings layers, so a run with
  `project,local` lists no user settings, plugins or plugin hooks. Without them the config dir comes from
  the transcript location, which cannot show an isolated run. User-level agent definitions
  (`<config>/agents`) are still listed.
- **The manifest reads config files now, not as of the session.** Plugin hooks and MCP servers are read
  from the enabled plugins' installed directories and reconciled with the session's OTel
  `hook_registered` / `mcp_server_connection` counts (`reconciliation` section, mismatches in
  `consistency`). A difference can be configuration drift since the session. OTel anonymizes third-party
  plugins (`plugin_id_hash`); a hash is named only when its hook events match exactly one enabled plugin.
  claude.ai connectors are not in config files; the transcript names only those that sent instructions,
  and `reconciliation.mcp.claudeai_unnamed` counts the connected ones that nothing names.
- **dsh limits.**
  - Title-generation and web-search calls carry no usage in the log. They are counted as unmetered,
    so dsh totals are lower bounds when they occur.
  - DeepSeek V3 ids (`deepseek-v3-pro`, `deepseek-v3-flash`, `deepseek-v3-flash-vision-exp`) and
    the local and proxy routes have no list price in `prices.toml` and are reported as unpriced.
  - The dsh manifest reads `$DSH_HOME` files now. The `session` section is as of the session.
  - Inline windows are per user turn, so inline work in a turn that loads no skill and runs no step
    is `orchestration`.
  - A dsh session that resumes a task started elsewhere is unattributed (`inline_without_task` /
    `no_active_task`). See "Task identity" above.
- **`task.py set-current` is not tracked.** Work after it, while the hook still reports `no_task`, is
  unattributed unless a later lifecycle command in the same turn covers it.
- **Smoke test (2026-10-05).** `hl ingest cc` on the whole `~/.claude/projects/-Users-dev-repos-demo-repo/`
  directory ran without error: 63 sessions, 6652 requests, 5.5 s in a debug build. After the finish-lookahead
  fix, 811 requests were unattributed:
  - 636 `no_active_task` (sessions or turns with no Trellis evidence);
  - 167 `no_phase_evidence` (research agents);
  - 8 `dispatch_without_task`.
