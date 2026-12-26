use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use hl::cc::{otel, transcript};
use hl::model::DshInputSemantics;
use hl::price::Prices;
use hl::store::Store;
use hl::{dsh, export, html, ingest, manifest, report, summary};
use std::path::{Path, PathBuf};

/// hl: local-first, Trellis-aware observability for Claude Code sessions.
/// No prompt or tool content is stored.
#[derive(Parser)]
#[command(name = "hl", version = hl::VERSION_LINE)]
struct Cli {
    /// DuckDB store (default: $HL_DB or ./hl.duckdb)
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    /// price table (default: built-in prices.toml)
    #[arg(long, global = true)]
    prices: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Ingest data into the store
    #[command(subcommand)]
    Ingest(IngestCmd),
    /// Run collectors
    #[command(subcommand)]
    Collect(CollectCmd),
    /// Record a session's environment manifest, or diff it against a declaration
    Manifest(Box<ManifestArgs>),
    /// Deterministic reports
    #[command(subcommand)]
    Report(ReportCmd),
    /// Export to OTLP
    #[command(subcommand)]
    Export(ExportCmd),
}

#[derive(Subcommand)]
enum IngestCmd {
    /// Claude Code transcripts: session .jsonl files or directories of them (subagents follow)
    Cc {
        paths: Vec<PathBuf>,
        /// only sessions with activity on or after this UTC date (YYYY-MM-DD); taken whole
        #[arg(long, value_parser = parse_date)]
        active_since: Option<String>,
        /// only sessions that started on or after this UTC date (YYYY-MM-DD)
        #[arg(long, value_parser = parse_date)]
        started_since: Option<String>,
    },
    /// Codex rollout logs: session .jsonl files or ~/.codex/sessions directory tree
    Codex {
        paths: Vec<PathBuf>,
        /// only sessions with activity on or after this UTC date (YYYY-MM-DD); taken whole
        #[arg(long, value_parser = parse_date)]
        active_since: Option<String>,
        /// only sessions that started on or after this UTC date (YYYY-MM-DD)
        #[arg(long, value_parser = parse_date)]
        started_since: Option<String>,
    },
    /// Antigravity (agy) local transcripts: transcript.jsonl files or brain root (strictly unmetered)
    Agy {
        paths: Vec<PathBuf>,
        /// only sessions with activity on or after this UTC date (YYYY-MM-DD); taken whole
        #[arg(long, value_parser = parse_date)]
        active_since: Option<String>,
        /// only sessions that started on or after this UTC date (YYYY-MM-DD)
        #[arg(long, value_parser = parse_date)]
        started_since: Option<String>,
    },
    /// Cursor agent logs: cursor-agent JSON/NDJSON or IDE GUI agent-transcripts directories
    Cursor {
        paths: Vec<PathBuf>,
        /// only sessions with activity on or after this UTC date (YYYY-MM-DD); taken whole
        #[arg(long, value_parser = parse_date)]
        active_since: Option<String>,
        /// only sessions that started on or after this UTC date (YYYY-MM-DD)
        #[arg(long, value_parser = parse_date)]
        started_since: Option<String>,
    },
    /// dsh session logs: session dirs (highest log generation), project dirs, a sessions
    /// root, or log files (`session[.vN].jsonl[.zstd]`)
    Dsh {
        paths: Vec<PathBuf>,
        /// reading of dsh `inputTokens`: `disjoint` (uncached only; dsh's TokenUsage
        /// contract) or `inclusive` (includes cache reads)
        #[arg(long, default_value = "disjoint")]
        input_semantics: String,
    },
    /// NDJSON written by `hl collect serve`
    Otel { dir: PathBuf },
    /// Trellis task dirs: <repo>/.trellis/tasks (archive/ included)
    Trellis {
        tasks_dir: PathBuf,
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Subcommand)]
enum CollectCmd {
    /// OTLP/HTTP-JSON receiver on 127.0.0.1 (logs, traces; metrics accepted and ignored)
    Serve {
        #[arg(long, default_value_t = 4318)]
        port: u16,
        #[arg(long, default_value = "hl-otel")]
        out: PathBuf,
    },
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
struct ManifestArgs {
    #[command(subcommand)]
    cmd: Option<ManifestCmd>,
    /// session .jsonl path, dsh session dir or log file, or a session id already in the store
    session: Option<String>,
    #[command(flatten)]
    src: ManifestSrc,
}

#[derive(Args, Clone)]
struct ManifestSrc {
    /// Claude config dir (default: derived from the transcript path
    /// `<config>/projects/<slug>/<session>.jsonl`, else $CLAUDE_CONFIG_DIR or ~/.claude)
    #[arg(long)]
    config_dir: Option<PathBuf>,
    /// project root (default: the session cwd)
    #[arg(long)]
    project_dir: Option<PathBuf>,
    /// dsh only: harness home (default: derived from the log path
    /// `<home>/sessions/--<cwd>--/<session>/<log>`)
    #[arg(long)]
    dsh_home: Option<PathBuf>,
    /// dsh only: a saved `dsh --dump-config` output (hl never runs dsh)
    #[arg(long)]
    dump_config: Option<PathBuf>,
}

#[derive(Subcommand)]
enum ManifestCmd {
    /// List every mismatch between a declared configuration and a session's manifest
    Diff {
        declared: PathBuf,
        session: String,
        #[command(flatten)]
        src: ManifestSrc,
    },
}

#[derive(Subcommand)]
enum ReportCmd {
    /// Tokens and $ by phase x agent x class, plus the outcome, for one Trellis task
    Task { id: String },
    /// Tokens and $ by phase x role (all tasks, or one)
    Phase {
        #[arg(long)]
        task: Option<String>,
    },
    /// Two tasks side by side
    Compare { a: String, b: String },
    /// Attribution coverage and every unattributed request with its reason
    Coverage {
        #[arg(long)]
        session: Option<String>,
    },
    /// Per session: first request's total input (session-start context), OTel presence
    Sessions,
    /// OTel <-> transcript join check
    Join,
    /// Per session: billed calls by provider, model and kind; token classes incl. reasoning;
    /// $ (peak, off-peak sensitivity) or the unpriced reason; dsh calls without usage
    Usage {
        #[arg(long)]
        json: bool,
    },
    /// One row per session (run): bench run_id/variant, tasks, tokens and $ per phase,
    /// advisor $, implement/check runs and rework rounds
    Runs {
        /// machine-readable JSON (for agent-harness-bench)
        #[arg(long)]
        json: bool,
    },
    /// Totals of a time window, without paths, session ids or text: requests, tokens, $,
    /// attribution, failed tool calls by category, compactions, per harness, model and task
    Summary {
        /// 24h, 7d, 30d or all, counted back from now by request time
        #[arg(long, default_value = "all", value_parser = ["24h", "7d", "30d", "all"], conflicts_with = "since")]
        window: String,
        /// requests on or after this UTC date (YYYY-MM-DD)
        #[arg(long, value_parser = parse_date)]
        since: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Every request and server-side iteration as JSON, with hashed ids: tokens, $ and
    /// attribution, for a check against another computation
    Requests,
    /// One self-contained HTML page (inline CSS/SVG, no script, no external reference) for a
    /// task or a session: bottom line, outcome, where the money and tokens go, details, data
    /// health. Numbers are those of `report task` / `report runs`.
    #[command(group(clap::ArgGroup::new("target").required(true).args(["task", "session"])))]
    Html {
        /// Trellis task id
        #[arg(long)]
        task: Option<String>,
        /// session id
        #[arg(long)]
        session: Option<String>,
        /// page language: en or zh
        #[arg(long, default_value = "en")]
        lang: String,
        /// write the page here and print its bottom line (default: the page to stdout)
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ExportCmd {
    /// llm_requests as OTLP/JSON spans (GenAI attribute names)
    Otlp {
        /// write the OTLP JSON document here
        #[arg(long)]
        out: Option<PathBuf>,
        /// POST to <endpoint>/v1/traces (http only)
        #[arg(long)]
        endpoint: Option<String>,
    },
}

/// A UTC calendar date, as typed. It is compared with ISO times as text, so its form matters.
fn parse_date(s: &str) -> Result<String, String> {
    let ok = s.len() == 10
        && s.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
        && hl::util::parse_ts_ms(&format!("{s}T00:00:00.000Z")).is_some();
    ok.then(|| s.to_string())
        .ok_or_else(|| "give a date as YYYY-MM-DD".into())
}

fn db_path(cli: &Cli) -> PathBuf {
    cli.db
        .clone()
        .or_else(|| std::env::var_os("HL_DB").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("hl.duckdb"))
}

fn session_manifest(
    store: &mut Store,
    session: &str,
    src: &ManifestSrc,
) -> Result<serde_json::Value> {
    let path = if Path::new(session).exists() {
        PathBuf::from(session)
    } else {
        let p: Option<String> = store
            .conn
            .query_row(
                "SELECT source_path FROM sessions WHERE session_id = ?",
                [session],
                |r| r.get(0),
            )
            .ok();
        PathBuf::from(p.with_context(|| format!("no session file or stored session: {session}"))?)
    };
    let is_dsh = path.is_dir()
        || path
            .file_name()
            .and_then(|x| x.to_str())
            .and_then(dsh::log::generation)
            .is_some();
    if is_dsh {
        let file = dsh::log::discover(std::slice::from_ref(&path))?
            .into_iter()
            .next()
            .with_context(|| format!("no dsh session log in {}", path.display()))?;
        let m = dsh::manifest::build(&dsh::manifest::Inputs {
            log: &file,
            dsh_home: src.dsh_home.clone(),
            dump_config: src.dump_config.clone(),
        })?;
        let hash = m["manifest_hash"].as_str().unwrap_or_default().to_string();
        let sid = m["session_id"].as_str().unwrap_or_default().to_string();
        store.put_manifest(&sid, &hash, &m.to_string())?;
        return Ok(m);
    }
    let parsed = transcript::parse_session(&path)?;
    let otel_env: Option<serde_json::Value> = store
        .conn
        .query_row(
            "SELECT json FROM session_env WHERE session_id = ?",
            [&parsed.session.session_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|j| serde_json::from_str(&j).ok());
    let (config_dir, config_dir_basis) =
        manifest::session_config_dir(src.config_dir.as_deref(), &path);
    let m = manifest::build(&manifest::Inputs {
        session: &parsed,
        config_dir,
        config_dir_basis,
        project_dir: src.project_dir.clone(),
        otel_env,
    })?;
    let hash = m["manifest_hash"].as_str().unwrap_or_default().to_string();
    store.put_manifest(&parsed.session.session_id, &hash, &m.to_string())?;
    Ok(m)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let prices = Prices::load(cli.prices.as_deref())?;
    match &cli.cmd {
        Cmd::Collect(CollectCmd::Serve { port, out }) => otel::serve(*port, out.clone()),
        Cmd::Ingest(c) => {
            let mut store = Store::open(&db_path(&cli))?;
            match c {
                IngestCmd::Cc {
                    paths,
                    active_since,
                    started_since,
                } => {
                    if paths.is_empty() {
                        bail!("give at least one session file or directory");
                    }
                    let since = ingest::Since {
                        active: active_since.clone(),
                        started: started_since.clone(),
                    };
                    let s = ingest::cc_since(&mut store, paths, &since)?;
                    println!(
                        "ingested {} sessions, {} requests ({} unreadable lines skipped, {} duplicate ids skipped)",
                        s.sessions, s.requests, s.bad_lines, s.duplicates
                    );
                    if s.skipped > 0 {
                        println!("left out {} sessions outside the given dates", s.skipped);
                    }
                }
                IngestCmd::Codex {
                    paths,
                    active_since,
                    started_since,
                } => {
                    if paths.is_empty() {
                        bail!("give at least one Codex session file or directory");
                    }
                    let since = ingest::Since {
                        active: active_since.clone(),
                        started: started_since.clone(),
                    };
                    let s = ingest::codex_since(&mut store, paths, &since)?;
                    println!(
                        "ingested {} codex sessions, {} requests ({} unreadable lines skipped, {} duplicate ids skipped)",
                        s.sessions, s.requests, s.bad_lines, s.duplicates
                    );
                    if s.skipped > 0 {
                        println!("left out {} sessions outside the given dates", s.skipped);
                    }
                }
                IngestCmd::Agy {
                    paths,
                    active_since,
                    started_since,
                } => {
                    if paths.is_empty() {
                        bail!("give at least one Antigravity transcript file or brain directory");
                    }
                    let since = ingest::Since {
                        active: active_since.clone(),
                        started: started_since.clone(),
                    };
                    let s = ingest::agy_since(&mut store, paths, &since)?;
                    println!(
                        "ingested {} antigravity sessions (unmetered; {} unreadable lines skipped, {} duplicate ids skipped)",
                        s.sessions, s.bad_lines, s.duplicates
                    );
                    if s.skipped > 0 {
                        println!("left out {} sessions outside the given dates", s.skipped);
                    }
                }
                IngestCmd::Cursor {
                    paths,
                    active_since,
                    started_since,
                } => {
                    if paths.is_empty() {
                        bail!("give at least one Cursor transcript file or directory");
                    }
                    let since = ingest::Since {
                        active: active_since.clone(),
                        started: started_since.clone(),
                    };
                    let s = ingest::cursor_since(&mut store, paths, &since)?;
                    println!(
                        "ingested {} cursor sessions, {} requests ({} unreadable lines skipped, {} duplicate ids skipped)",
                        s.sessions, s.requests, s.bad_lines, s.duplicates
                    );
                    if s.skipped > 0 {
                        println!("left out {} sessions outside the given dates", s.skipped);
                    }
                }
                IngestCmd::Dsh {
                    paths,
                    input_semantics,
                } => {
                    if paths.is_empty() {
                        bail!("give at least one session dir, sessions root or log file");
                    }
                    let sem = DshInputSemantics::parse(input_semantics)
                        .context("--input-semantics must be disjoint or inclusive")?;
                    let s = ingest::dsh(&mut store, paths, sem)?;
                    println!(
                        "ingested {} dsh sessions, {} billed calls ({} unreadable lines skipped, {} duplicate ids skipped, {} warnings)",
                        s.sessions, s.requests, s.bad_lines, s.duplicates, s.warnings
                    );
                }
                IngestCmd::Otel { dir } => {
                    let s = ingest::otel_dir(&mut store, dir)?;
                    println!(
                        "ingested {} OTel requests ({} unreadable lines skipped; without request_id, not joinable: {} api_request events, {} llm_request spans)",
                        s.requests, s.bad_lines, s.otel_no_request_id.0, s.otel_no_request_id.1
                    );
                }
                IngestCmd::Trellis { tasks_dir, repo } => {
                    let n = ingest::trellis_tasks(&mut store, tasks_dir, repo.as_deref())?;
                    println!("ingested {n} Trellis tasks");
                }
            }
            Ok(())
        }
        Cmd::Manifest(m) => {
            let mut store = Store::open(&db_path(&cli))?;
            match (&m.cmd, &m.session) {
                (
                    Some(ManifestCmd::Diff {
                        declared,
                        session,
                        src,
                    }),
                    _,
                ) => {
                    let man = session_manifest(&mut store, session, src)?;
                    let text = std::fs::read_to_string(declared)
                        .with_context(|| format!("read {}", declared.display()))?;
                    let mism = manifest::diff(&text, &man)?;
                    for x in &mism {
                        println!("{x}");
                    }
                    println!("{} mismatches", mism.len());
                    if !mism.is_empty() {
                        std::process::exit(1);
                    }
                    Ok(())
                }
                (None, Some(session)) => {
                    let man = session_manifest(&mut store, session, &m.src)?;
                    println!("{}", serde_json::to_string_pretty(&man)?);
                    Ok(())
                }
                (None, None) => bail!(
                    "usage: hl manifest <session> | hl manifest diff <declared.toml> <session>"
                ),
            }
        }
        Cmd::Report(r) => {
            let store = Store::open_read_only(&db_path(&cli))?;
            let out = match r {
                ReportCmd::Task { id } => report::task(&store, &prices, id)?,
                ReportCmd::Phase { task } => report::phase(&store, &prices, task.as_deref())?,
                ReportCmd::Compare { a, b } => report::compare(&store, &prices, a, b)?,
                ReportCmd::Coverage { session } => report::coverage(&store, session.as_deref())?,
                ReportCmd::Join => report::join(&store)?,
                ReportCmd::Usage { json } => report::usage(&store, &prices, *json)?,
                ReportCmd::Sessions => report::sessions(&store)?,
                ReportCmd::Runs { json } => report::runs(&store, &prices, *json)?,
                ReportCmd::Summary {
                    window,
                    since,
                    json,
                } => {
                    let w = match since {
                        Some(d) => summary::Window::since(d),
                        None => summary::Window::back_from_now(window),
                    };
                    summary::report(&store, &prices, &w, *json)?
                }
                ReportCmd::Requests => summary::requests(&store, &prices)?,
                ReportCmd::Html {
                    task,
                    session,
                    lang,
                    out,
                } => {
                    let lang = html::Lang::parse(lang).context("--lang must be en or zh")?;
                    let target = match (task, session) {
                        (Some(t), _) => html::Target::Task(t),
                        (None, Some(s)) => html::Target::Session(s),
                        (None, None) => bail!("give --task <id> or --session <id>"),
                    };
                    let page = html::page(&store, &prices, target, lang)?;
                    match out {
                        Some(path) => {
                            std::fs::write(path, &page.html)
                                .with_context(|| format!("write {}", path.display()))?;
                            let mut s = page.summary.join("\n");
                            s.push('\n');
                            s.push_str(&format!("HTML: {}\n", path.display()));
                            s
                        }
                        None => page.html,
                    }
                }
            };
            print!("{out}");
            Ok(())
        }
        Cmd::Export(ExportCmd::Otlp { out, endpoint }) => {
            let store = Store::open_read_only(&db_path(&cli))?;
            let doc = export::build(&store, &prices)?;
            if let Some(o) = out {
                std::fs::write(o, serde_json::to_string(&doc)?)?;
            }
            if let Some(e) = endpoint {
                println!("{}", export::post(e, &doc)?);
            }
            if out.is_none() && endpoint.is_none() {
                println!("{}", serde_json::to_string(&doc)?);
            }
            Ok(())
        }
    }
}
