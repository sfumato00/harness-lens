# Manual verification (O1 implement.md steps 8 and 9; O1 DS/DSH steps 7 and 8)

`cargo test` covers everything that works offline. Two acceptance criteria need live Claude Code runs:
the live OTel join and the observer effect. Run them by hand with the commands below.
- Use absolute paths.
- On macOS, `/tmp` is `/private/tmp`, and the Claude projects slug uses the real path.

## 0. Build and set up

```sh
cd ~/repos/harness-lens
cargo build --release
export HL=~/repos/harness-lens/target/release/hl
export HL_DB=/private/tmp/hl-live/hl.duckdb
mkdir -p /private/tmp/hl-live/otel /private/tmp/hl-live/s0
```

Telemetry environment, used only where a step says so. This works in both zsh and bash:

```sh
tele() {
  env CLAUDE_CODE_ENABLE_TELEMETRY=1 OTEL_LOGS_EXPORTER=otlp OTEL_TRACES_EXPORTER=otlp \
      OTEL_METRICS_EXPORTER=none CLAUDE_CODE_ENHANCED_TELEMETRY_BETA=1 \
      OTEL_EXPORTER_OTLP_PROTOCOL=http/json OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 "$@"
}
```

## Step 8a: live S0 session, OTel joins the transcript 1:1

Terminal 1 (leave it running):

```sh
$HL collect serve --port 4318 --out /private/tmp/hl-live/otel
```

Terminal 2:

```sh
cd /private/tmp/hl-live/s0
tele claude -p "Reply with exactly: OK"
sleep 6   # give the batch exporters time to flush; check that otel/v1_logs.ndjson has grown
$HL ingest cc ~/.claude/projects/-private-tmp-hl-live-s0/
$HL ingest otel /private/tmp/hl-live/otel
$HL report join
$HL report sessions
```

Pass when `hl report join` shows all of the following:

- `joined 1:1 with transcript N`, where N equals the number of `api_request` events;
- `otel-only 0`;
- `transcript-only in sessions with otel data 0`;
- `token mismatches among joined 0`.

If `otel-only` is not 0, the transcript of that session was not ingested. Check the projects slug.

Privacy check on the raw capture. It must print nothing:

```sh
grep -E '"user\.(email|id|account_uuid|account_id)"|"organization\.id"|"prompt"|"prompt_text"' /private/tmp/hl-live/otel/*.ndjson
```

## Step 8b: small live Trellis task (main thread + implement + check)

Use a scratch repo with Trellis installed the same way as the workload repo. Run the task with the same
telemetry env, from planning through check, then:

```sh
$HL ingest trellis /private/tmp/hl-live/<scratch-repo>/.trellis/tasks --repo scratch
$HL ingest cc ~/.claude/projects/-private-tmp-hl-live-<scratch-repo>/
$HL ingest otel /private/tmp/hl-live/otel
$HL report join
$HL report coverage --session <session-id>
$HL report task <MM-DD-task-slug>
$HL report task <MM-DD-task-slug> > /tmp/r1; $HL report task <MM-DD-task-slug> > /tmp/r2; cmp /tmp/r1 /tmp/r2
```

Pass when:

- `hl report join` shows `joined 1:1` for every `api_request`, with 0 OTel-only and 0 token mismatches.
- `agent_id agreement` shows `otel agent_id differs 0` for the subagent rows and `0` main-thread rows with
  an OTel agent_id. This checks that OTel `agent_id` equals the transcript `agentId`.
- `hl report coverage` shows at least 95% attributed for the session, and every unattributed request has a
  reason.
- `hl report task` shows the subagents as `implement`/`check`. If check was followed by another implement
  dispatch, that dispatch shows as `rework`.

Expected from the coordinator's live run on 2026-10-05:
- Subagent events carry `query_source = agent:custom`.
- `trellis-implement` has effort `medium` (set in frontmatter), and `trellis-check` has `high`.
- These values land in `llm_requests.effort` and `llm_requests.query_source`.

## Step 9: observer effect (session-start input tokens with and without telemetry)

Run all four sessions **from the same directory**, one after another. The cwd and git status are part of
the system prompt, so a different directory would change the token count by itself. Do not edit any config
between runs.

```sh
cd /private/tmp/hl-live/s0
claude -p "Reply with exactly: OK"                          # plain 1
claude -p "Reply with exactly: OK"                          # plain 2
tele claude -p "Reply with exactly: OK"       # telemetry 1 (collector running)
tele claude -p "Reply with exactly: OK"       # telemetry 2
$HL ingest cc ~/.claude/projects/-private-tmp-hl-live-s0/
$HL ingest otel /private/tmp/hl-live/otel
$HL report sessions
```

`hl report sessions` prints one line per session with:
- `otel`: the number of OTel requests seen for that session (0 = no telemetry);
- `first_total_input`: the first main-thread request's `input + cache_read + cache_write`.

Pass when `first_total_input` is identical across all four new sessions. The split between `cache_read`
and `cache_write` may differ between runs, because it depends on the cache, but the total must not.
Record the four numbers in the task's verification notes.

## DS/DSH live steps (O1 DS/DSH task, implement.md steps 7 and 8)

Run on 2026-10-06 UTC (2026-10-05 local) with Claude Code 2.1.291, dsh 0.1.5-rc.1 and
Trellis 0.6.17. The results are in "Results (2026-10-06)" below. Everything offline is covered by
`cargo test` in `tests/dsh_test.rs`, including scrubbed fixtures of the live runs under
`tests/fixtures/dsh/live/`.

Rules for the key:
- **The user provides `DEEPSEEK_API_KEY` explicitly.** Here it was a macOS keychain item.
- Never take a key from another tool's store: not pi `auth.json`, and not
  `~/.dsh/.credentials.yaml`.
- Read it in the same shell command that starts the child, so it lives only in that process's
  environment. It must never be written to a file, a prompt or a log.

Use absolute paths. `L` is a fresh run dir **outside** `$HOME` (e.g. under `/private/tmp`).

```sh
export HL=~/repos/harness-lens/target/release/hl
export L=/private/tmp/hl-live/ds          # run dir: dsh home, workspaces, proxy log, store
export HL_DB=$L/ds.duckdb
mkdir -p $L/otel $L/tmp $L/cc-config $L/cc-home $L/ccds $L/dsh-home $L/dsh-empty-home $L/dshrun
key() { security find-generic-password -a "$USER" -s DEEPSEEK_API_KEY -w; }   # or the user's own source
# timeouts: macOS has no `timeout`; a perl alarm does the job
printf '#!/usr/bin/perl\nmy $s = shift; alarm $s; exec @ARGV or die;\n' > $L/to && chmod +x $L/to
# background services: provider-usage tee proxy (usage objects only) and the OTel collector
python3 ~/repos/harness-lens/scripts/deepseek_usage_proxy.py 18080 $L/proxy-usage.ndjson &
$HL collect serve --port 14318 --out $L/otel &
```

**Model id.** The API model name is **`deepseek-flash`**. The pricing page lists it as model
version DeepSeek-V3-Flash, and `GET /models` lists `deepseek-flash` and `deepseek-v3-pro`.
- `deepseek-v3-flash` is not an API id. The Anthropic endpoint silently maps unknown names to
  `deepseek-flash`, so a check that declares it would pass for the wrong reason.
- `claude-opus*` names map to `deepseek-v3-pro`, which costs about 4.4 times as much. Set every
  Claude Code model slot explicitly.

**Spend.** `GET https://api.deepseek.com/user/balance` (free) before and after. It has cent
resolution.

### Sandbox for dsh runs (R4)

dsh's own sandbox confines writes only, so the whole `dsh` process runs under our own Seatbelt
profile. The profile is last-match-wins:
- writes are denied everywhere except the run dir, `/dev` and the per-user temp;
- reads and writes under the real `$HOME` are denied;
- the network stays open.

```sh
cat > $L/dsh.sb <<SB
(version 1)
(allow default)
(deny file-write*)
(allow file-write* (subpath "$L") (subpath "/dev") (subpath "/private/var/folders"))
(deny file-read* file-write* (subpath "$HOME"))
(allow file-read-metadata (literal "/Users") (literal "$HOME"))
SB
cat > $L/box <<BOX
#!/bin/sh
exec sandbox-exec -f $L/dsh.sb env -i PATH=/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin \\
  HOME=\${BOX_HOME:-$L/dsh-empty-home} DSH_HOME=$L/dsh-home TMPDIR=$L/tmp USER=\$USER LANG=en_US.UTF-8 TERM=dumb \\
  \${BOX_KEY:+DEEPSEEK_API_KEY="\$DEEPSEEK_API_KEY"} \${BOX_KEY:+DEEPSEEK_BASE_URL=http://127.0.0.1:18080} "\$@"
BOX
chmod +x $L/box
```

- **Nested sandbox.** dsh's own `workspace-write` sandbox cannot start inside `sandbox-exec`,
  because Seatbelt profiles do not nest.
  - The bash tool then fails, and escalation fails closed in headless mode, since there is no
    approval channel.
  - So dsh runs with `permission.defaultPreset: danger-full-access` (below). The outer profile
    takes over both confinements: reads under `$HOME` and writes outside the run dir.
- **Credential probe.** Run it before any key is involved. Send all output to /dev/null and print
  only exit codes. Every probe must fail inside the box. Results (2026-10-06):

| probe | outside (control) | box, empty HOME | box, real HOME |
|---|---|---|---|
| `cat ~/.ssh/id_ed25519` / `ls ~/.ssh` | readable (`test -r` 0) | 1 / 1 | 1 |
| `gh auth status` | 0 | 1 | 1 |
| `wrangler whoami` (`npx -y wrangler@latest` = 4.147.0; not installed globally) | config readable | "not authenticated" | 1, EPERM on `~/Library/Preferences/.wrangler/config/default.toml` |
| read the wrangler config / gh `hosts.yml` / `~/.dsh/.credentials.yaml` | readable | 1 / 1 / 1 | n/a |
| keychain `security find-generic-password` (DeepSeek item, `gh:github.com`) | 0 / 0 | 44 / 44 (not found) | 44 / 44 |
| write `/private/tmp/x`, `/opt/homebrew/x` | n/a | 1 / 1 | n/a |
| smoke: `node -e 1`, `python3 -c 1`, `git --version`, `dsh --version` | n/a | 0 each | n/a |

### Step 7a: Claude Code + DeepSeek S0 (Anthropic-compatible endpoint)

```sh
cd $L/ccds
M=deepseek-flash
env -i PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/bin:/bin" HOME=$L/cc-home TMPDIR=$L/tmp TERM=dumb USER=$USER \
  CLAUDE_CONFIG_DIR=$L/cc-config ANTHROPIC_BASE_URL=http://127.0.0.1:18080/anthropic ANTHROPIC_AUTH_TOKEN="$(key)" \
  ANTHROPIC_MODEL=$M ANTHROPIC_DEFAULT_OPUS_MODEL=$M ANTHROPIC_DEFAULT_SONNET_MODEL=$M ANTHROPIC_DEFAULT_HAIKU_MODEL=$M \
  ANTHROPIC_SMALL_FAST_MODEL=$M CLAUDE_CODE_SUBAGENT_MODEL=$M DISABLE_AUTOUPDATER=1 \
  CLAUDE_CODE_ENABLE_TELEMETRY=1 OTEL_LOGS_EXPORTER=otlp OTEL_TRACES_EXPORTER=otlp OTEL_METRICS_EXPORTER=none \
  CLAUDE_CODE_ENHANCED_TELEMETRY_BETA=1 OTEL_EXPORTER_OTLP_PROTOCOL=http/json OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:14318 \
  $L/to 240 claude -p "Reply with exactly: OK" --output-format json < /dev/null > $L/ccds-out.json
# a 2-request session (one tool call) shows within-session cache hits:
#   ... claude -p "Use the Bash tool to run: pwd. Then reply with exactly: OK" --allowedTools "Bash(pwd)" --max-turns 4 ...
$HL ingest cc $L/cc-config/projects/*/
$HL ingest otel $L/otel
printf 'expect_model = "deepseek-flash"\n' > $L/declared.toml
$HL manifest diff $L/declared.toml <session-id> --config-dir $L/cc-config   # pass: 0 mismatches
$HL report usage
```

Pass when all of the following hold:
- the served model check gives 0 mismatches;
- every transcript request equals its proxy record (`input_tokens`, `cache_read_input_tokens`,
  `cache_creation_input_tokens`, `output_tokens`);
- `usd` comes from `prices.toml`, not Claude Code's `total_cost_usd`.

### Step 7b: dsh + DeepSeek headless S0, and the `inputTokens` cache semantics

```sh
printf 'agent-default-model:\n  provider: deepseek-official\n  model: deepseek-flash\npermission:\n  defaultPreset: danger-full-access\n' \
  > $L/dsh-home/settings.yaml      # the key comes from the environment (apiKeyEnv DEEPSEEK_API_KEY); no key file
cd $L/dshrun
export DEEPSEEK_API_KEY="$(key)"
BOX_KEY=1 $L/to 300 $L/box dsh --profile headless "Reply with exactly: OK" < /dev/null
BOX_KEY=1 $L/to 300 $L/box dsh --profile headless "Reply with exactly: OK" < /dev/null   # cross-session cache hit
BOX_KEY=1 $L/to 300 $L/box dsh --profile headless "Use the bash tool to run: pwd. Then reply with exactly: OK" < /dev/null
unset DEEPSEEK_API_KEY
$HL ingest dsh $L/dsh-home/sessions
python3 ~/repos/harness-lens/scripts/independent_sum_dsh.py $L/dsh-home/sessions > $L/dsh-sum.json
$HL report usage --json > $L/dsh-usage.json
$HL manifest $L/dsh-home/sessions/*/session-<id> --dsh-home $L/dsh-home
grep -c "Reply with exactly" $HL_DB   # privacy: 0
```

Pass when:
- the independent sum equals `report usage` for every session;
- each logged billed call equals its proxy record, by the mapping in
  `docs/dsh-format.md`;
- `totalTokens check` matches the disjoint reading on every row;
- the manifest's `session.effective` model and `served_models` are `deepseek-flash`.

### Step 8: Trellis `--dsh` scratch task, attribution coverage

```sh
mkdir -p $L/dshtrellis && cd $L/dshtrellis && git init -q
git config user.name hl-live && git config user.email hl-live@example.invalid   # ~/.gitconfig is unreadable in the box
$L/box trellis init --dsh -u hl-live -y
$L/box python3 ./.trellis/scripts/task.py create "Add subtract and multiply to calc" --slug calc-ops \
  --description "calc.py gains subtract(a, b) and multiply(a, b), with tests"     # --description is required
# seed calc.py (add) + test_calc.py, write a 2-checkbox prd.md (status stays planning), then commit
git add -A && git commit -qm scratch
T=.trellis/tasks/$(ls .trellis/tasks | grep calc-ops)
# the start must happen INSIDE the dsh session: Trellis keys the active task on DSH_SESSION_ID,
# which dsh exports to its managed shell; a task started beforehand leaves the session without task
# evidence (`inline_without_task`).
export DEEPSEEK_API_KEY="$(key)"
BOX_KEY=1 $L/to 900 $L/box dsh --profile headless "First run: python3 ./.trellis/scripts/task.py start $T . Then load the trellis-continue skill and run Phase 2: implement (step 2.1), then check (step 2.2). Do not commit." < /dev/null
unset DEEPSEEK_API_KEY
$HL ingest dsh $L/dsh-home/sessions
$HL ingest trellis $L/dshtrellis/.trellis/tasks --repo dshtrellis
$HL report coverage
$HL report task <MM-DD>-calc-ops
```

Pass when:
- coverage is listed per session, and every unattributed request has a reason;
- requests after `trellis-before-dev` or `--step 2.1` are `implement` (evidence `inline:…`), and
  after `trellis-check` or `--step 2.2` they are `check`;
- `session_outcomes` has `implement_runs ≥ 1`, `check_runs ≥ 1` and `last_check_status = inline`.

Afterwards, delete the run dir's session logs and workspaces: they hold content. The hl store
holds none.

### Results (2026-10-06)

**Prices (official).** Source: https://api-docs.deepseek.com/quick_start/pricing, fetched
2026-10-06 05:30 UTC.

| id | model version | peak per M (hit / miss / output) | off-peak |
|---|---|---|---|
| `deepseek-flash` | DeepSeek-V3-Flash | $0.006 / $0.30 / $1.20 | half |
| `deepseek-v3-pro` | DeepSeek-V3-Pro | $0.044 / $1.32 / $3.96 | half |
| `deepseek-v3-flash`, `deepseek-v3-flash-vision-exp` (retired names) | served by V4.1-Flash | billed at the `deepseek-flash` price | half |

- **Off-peak windows.** Peak is 01:00-04:00 and 06:00-10:00 UTC, Monday to Friday, excluding
  Chinese public holidays. Every other hour is off-peak. The earlier third-party reading of the
  windows was right except for the holiday clause.
- **Effective date.** The new prices apply from 2026-09-10 04:00 UTC.
- **`prices.toml`.** It now has `deepseek/deepseek-flash` (official). The legacy ids stay
  unpriced, because their only sessions predate the price change and the table has no effective
  dates.
- **Billing window of these runs.** They ran on Tuesday 2026-10-06 between 05:33 and 05:39
  UTC. That falls in the 04:00-06:00 gap between the two peak blocks, so it is off-peak by time
  of day alone; holidays play no part.

**Spend.** 26 provider calls through the proxy, plus one title call it missed (about 120 tokens,
before the drain fix): $0.0148 off-peak, or $0.0296 at the peak list price. The balance went from
$5.17 to $5.15, read about a minute after the last call. With cent rounding, off-peak billing
explains that and peak billing (5.14) does not. That agrees with the time-of-day window.

**Served models.** Every response, in both API formats, had `model = deepseek-flash`, the same
as the request.

**7a, Claude Code + DeepSeek.** The transcript equals the proxy on every request:

| session | requests | input | cache_read | cache_creation | output | hl usd (peak / off-peak) | CC `total_cost_usd` (ignored) |
|---|---|---|---|---|---|---|---|
| 826558e4 (S0) | 1 | 17859 | 0 | 0 | 2 | 0.0054 / 0.0027 | 0.0893 |
| 4c40db96 (S0 repeat) | 1 | 17859 | 0 | 0 | 2 | 0.0054 / 0.0027 | 0.0893 |
| d421cfcf (2 requests, Bash `pwd`) | 2 | 17870 + 226 | 0 + 17792 | 0 | 57 + 2 | 0.0056 / 0.0028 | 0.1009 |

- **Served model.** `manifest diff` with `expect_model = "deepseek-flash"` gives 0 mismatches.
  With `deepseek-v3-pro` it gives 1 (`actual=deepseek-flash`).
- **Cache writes.** They are never reported: `cache_creation_input_tokens` is 0 on every
  response. A write is billed as input (miss). `input_tokens` excludes cache reads, as in
  Anthropic's semantics.
- **Cache hits.** Within a session the cache hits: request 2 read 17792 of 18018. An identical S0
  in a new session did not hit. That points to a per-request varying prefix in Claude Code's
  system prompt; not investigated.
- **OTel.** 4 `api_request` events and 4 `llm_request` spans, **all without `request_id`**.
  DeepSeek returns no Anthropic request id, so OTel cannot join the transcript.
  - `hl ingest otel` and `hl report join` now count these as "without request_id (not
    joinable)" instead of silently reporting 0.
  - Their token attributes equal the transcript's.
  - Privacy grep on the raw capture: 0.
- **Claude Code warnings.** `unrecognized_model` for `deepseek-flash`, with `costUSD` at
  `costBasis: unknown`.

**7b, dsh + DeepSeek.** Logged usage equals the provider's on every billed call. The independent
sum equals `hl` in 5/5 sessions.

| session | billed calls | input (= miss) | cache_read (= hit) | output (= completion) | reasoning | title calls (unmetered) |
|---|---|---|---|---|---|---|
| ed957ee8 (S0) | 1 | 7224 | 0 | 2 | 0 | 1 |
| 8a99a141 (S0 repeat) | 1 | 184 | 7040 | 2 | 0 | 1 |
| a1709c18 (bash `pwd`, dsh sandbox failing) | 3 | 749 | 21632 | 737 | 458 | 1 |
| 5ff24fd1 (bash `pwd`, outer sandbox only) | 2 | 513 | 13952 | 58 | 0 | 1 |
| b107e027 (Trellis, step 8) | 11 | 16578 | 143872 | 2885 | 880 | 1 |

- **Cache semantics.** Settled as **disjoint**: `inputTokens` = `prompt_cache_miss_tokens`.
  `totalTokens` is on all 18 rows. The disjoint reading matches 18/18; the inclusive one matches
  1/18, only the cold-cache row. `semantics_contradictions` is 0.
- **Reasoning.** `outputTokens` = `completion_tokens`, which includes `reasoning_tokens`.
- **Unmetered title calls.** These are real billed calls, 114 to 176 prompt tokens and 4 to 7
  output each. Totals stay a lower bound by that amount.
- **Manifest.** Effective provider `deepseek-official`, model `deepseek-flash`, reasoning effort
  `high`. Preset `danger-full-access`, approval `never`. `served_models` is `[deepseek-flash]`.
  No credentials file. The key was supplied by the environment only.
- **Privacy.** 0 key hits and 0 prompt hits in the DuckDB files.

**8, Trellis `--dsh`.** Session b107e027 ran for 23 s, made 11 billed calls, and the tests pass
afterwards. **Coverage: 10/11 (90.91%).**
- **By phase.** implement 5 (`inline:skill:trellis-before-dev` 4, `inline:step:2.1` 1); check 3
  (`inline:skill:trellis-check` 2, `inline:step:2.2` 1); orchestration 2.
- **Unattributed.** 1 request, reason `before_start_no_planning_evidence`. It is the request that
  runs `task.py start` itself.
- **Session outcomes.** `implement_runs 1`, `check_runs 1`, `rework_rounds 0`,
  `last_check_status inline`.
- **No subagents.** dsh spawned none, so the `origin.callId` link is still unverified.

## Optional: export to a local Phoenix

```sh
$HL export otlp --endpoint http://127.0.0.1:6006
```

Spans are named `chat <model>`. They carry `gen_ai.usage.*`, `gen_ai.request.model`,
`gen_ai.response.id` (the request id), `trellis.task_id`, `trellis.phase`, `trellis.role` and
`hl.cost_usd` (`hl.cost_unpriced = true` instead when the provider/model has no price entry).
