//! `tx`: a video's transcript in your terminal, or ask your agent about it.
#![recursion_limit = "256"]

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::process::{ExitCode, Stdio};
use tx_core::{agent, captions, db, paths, precise, report, ytdlp};

mod agents;
mod guide;
mod learn;
mod library;
mod live;
mod mcp;
mod onboard;
mod output;
mod pipeline;
mod review;
mod schedule;
mod screening;
mod terminal;
mod terminal_links;

#[derive(Parser)]
#[command(
    name = "tx",
    version,
    about = "Print a video's transcript (any yt-dlp-supported URL), or ask an agent about it.",
    args_conflicts_with_subcommands = true,
    group(clap::ArgGroup::new("analysis_mode").args(["ask", "review", "chat"]))
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Emit one JSON value on stdout; diagnostics stay on stderr
    #[arg(long, global = true)]
    json: bool,
    /// Video URLs (YouTube, X, Vimeo, TikTok, …); several at once work with -q
    urls: Vec<String>,
    /// Stream a free-form answer from the selected or detected agent
    #[arg(short, long, value_name = "QUESTION", conflicts_with = "chat")]
    ask: Option<String>,
    /// Colored video review; omit QUESTION for the default worth-watching assessment
    #[arg(short = 'q', long, num_args = 0..=1, default_missing_value = review::WORTH_WATCHING, value_name = "QUESTION", requires = "urls", conflicts_with_all = ["ask", "chat", "no_timestamps"])]
    review: Option<String>,
    /// Color for --review (auto respects NO_COLOR and redirected output)
    #[arg(short = 'C', long, value_enum, default_value_t = ReviewColor::Auto, requires = "review")]
    color: ReviewColor,
    /// Interactive session with the selected or detected agent on the transcript
    #[arg(short, long)]
    chat: bool,
    /// Agent and optional model: codex[:MODEL] or claude[:MODEL]; overrides TX_AGENT/TX_CHAT_AGENT
    #[arg(short = 'g', long, value_name = "AGENT[:MODEL]", requires = "urls")]
    agent: Option<agents::Selection>,
    /// Caption/audio language code, e.g. en, cs (default: video language, then en)
    #[arg(short, long)]
    lang: Option<String>,
    /// Skip platform captions; transcribe the audio locally
    #[arg(short, long)]
    whisper: bool,
    /// Whisper model: tiny, base, small, medium, large-v3-turbo
    #[arg(short, long, env = "TX_WHISPER_MODEL", default_value = "small")]
    model: String,
    /// Omit [mm:ss] paragraph markers
    #[arg(short = 'T', long)]
    no_timestamps: bool,
    /// Most accurate transcript: align YouTube captions, Parakeet (local) and optionally Whisper word by
    /// word, let your agent settle the disagreements (-g picks it); first run downloads ~700 MB of models
    #[arg(long, conflicts_with = "whisper")]
    precise: bool,
    /// Transcripts --precise combines (the first available is the pivot: parakeet, captions, whisper)
    #[arg(long, value_enum, value_delimiter = ',', default_values_t = [SourceArg::Captions, SourceArg::Parakeet], requires = "precise")]
    sources: Vec<SourceArg>,
    /// Label who speaks (diarization; --precise)
    #[arg(long, requires = "precise")]
    speakers: bool,
    /// Do not ask the agent to settle disagreements; keep the Parakeet wording (--precise)
    #[arg(long, requires = "precise")]
    no_adjudicate: bool,
    /// Use the auto-generated captions even when a manual track exists (--precise)
    #[arg(long, requires = "precise")]
    auto_captions: bool,
    /// File of names and terms, one per line, to help spelling (--precise; also read from the data folder's glossary.txt)
    #[arg(long, value_name = "FILE", requires = "precise")]
    glossary: Option<std::path::PathBuf>,
    /// Write the words with timings, agreement status and the agent's decisions here (--precise)
    #[arg(long, value_name = "FILE", requires = "precise")]
    json_file: Option<std::path::PathBuf>,
    /// Write each source's text, the combined text before and after the agent, and the JSON here (--precise)
    #[arg(long, value_name = "DIR", requires = "precise")]
    dump_dir: Option<std::path::PathBuf>,
    /// Ignore the cached transcript
    #[arg(short, long)]
    refresh: bool,
    /// How many links to review at once, with several and -q
    #[arg(short = 'j', long, default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..=8), requires = "review")]
    jobs: u16,
    /// Whether -m was given (--precise transcribes with whisper large-v3-turbo otherwise)
    #[arg(skip)]
    model_given: bool,
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum SourceArg {
    Captions,
    Parakeet,
    Whisper,
    /// Whisper only on the stretches the other sources disagree about
    WhisperDiffer,
}

/// `--precise` settings, read from the command line before `run` takes it apart.
struct PreciseCfg {
    options: precise::Options,
    adjudicate: bool,
    selection: Option<agents::Selection>,
    json: Option<std::path::PathBuf>,
    dump_dir: Option<std::path::PathBuf>,
}

impl PreciseCfg {
    fn from_cli(cli: &Cli) -> Option<Self> {
        if !cli.precise {
            return None;
        }
        let sources = [
            (SourceArg::Parakeet, precise::Source::Parakeet),
            (SourceArg::Captions, precise::Source::Captions),
            (SourceArg::Whisper, precise::Source::Whisper),
            (SourceArg::WhisperDiffer, precise::Source::WhisperDiffer),
        ]
        .into_iter()
        .filter(|(arg, _)| cli.sources.contains(arg))
        .map(|(_, source)| source)
        .collect();
        Some(Self {
            options: precise::Options {
                url: String::new(),
                lang: cli.lang.clone(),
                sources,
                speakers: cli.speakers,
                auto_captions: cli.auto_captions,
                glossary_file: cli.glossary.clone(),
                whisper_model: if cli.model_given {
                    cli.model.clone()
                } else {
                    "large-v3-turbo".into()
                },
                refresh: cli.refresh,
                agent: None,
            },
            adjudicate: !cli.no_adjudicate,
            selection: cli.agent.clone(),
            json: cli.json_file.clone(),
            dump_dir: cli.dump_dir.clone(),
        })
    }

    /// The agent that settles disagreements, if there is one.
    fn agent(&self) -> Option<precise::AgentCmd> {
        if !self.adjudicate {
            return None;
        }
        match agents::Selection::resolve(self.selection.as_ref(), false) {
            Ok(command) => {
                let program = command
                    .0
                    .file_stem()
                    .map_or_else(|| "agent".into(), |s| s.to_string_lossy().into_owned());
                let label = match command.1.iter().position(|a| a == "--model") {
                    Some(i) if i + 1 < command.1.len() => format!("{program}:{}", command.1[i + 1]),
                    _ => program,
                };
                Some(precise::AgentCmd { label, command })
            }
            Err(e) => {
                eprintln!(
                    "tx: no agent to settle disagreements ({e:#}); keeping the first source's wording"
                );
                None
            }
        }
    }

    async fn run(&self, url: &str) -> Result<precise::Report> {
        let progress: ytdlp::Progress = Box::new(|m| eprintln!("tx: {m}"));
        let mut options = self.options.clone();
        options.url = url.to_string();
        options.agent = self.agent();
        let started = std::time::Instant::now();
        let report = precise::run(&options, &progress).await?;
        let c = &report.output.counts;
        eprintln!(
            "tx: {} words: {} agree, {} majority, {} single, {} adjudicated, {} unresolved; {} decisions ({} accepted), {} agent calls; {:.0}s",
            report.output.words.len(),
            c.agree,
            c.majority,
            c.single,
            c.adjudicated,
            c.unresolved,
            c.decisions,
            c.accepted,
            c.agent_calls,
            started.elapsed().as_secs_f64()
        );
        if c.whisper_windows > 0 {
            eprintln!(
                "tx: whisper on the disagreements: {} windows, {:.0}s of audio, {:.0}s",
                c.whisper_windows, c.whisper_audio_s, c.whisper_s
            );
        }
        if let Some(dir) = &self.dump_dir {
            report.dump(dir)?;
        }
        if let Some(file) = &self.json {
            std::fs::write(file, report.json()?)?;
        }
        Ok(report)
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ReviewColor {
    Auto,
    Always,
    Never,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Library(library::Command),
    #[command(flatten)]
    Screening(screening::Command),
    /// Set tx up step by step: your AI apps, what you want to learn, what to follow, a daily brief
    Onboard,
    /// Start over as a new user: forget your profile and what you follow, turn off the daily brief
    Reset {
        /// Also delete every analysis, digest and cached transcript
        #[arg(long)]
        all: bool,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// MCP server over stdio, for Claude Code, Claude Desktop, Codex and other MCP clients
    Mcp {
        /// Data folder to use (default: the OS data folder, or $TX_DATA_DIR)
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// Screen new uploads of what you follow, several at a time (uses your Claude or ChatGPT subscription)
    Run {
        /// Which agent does the analysis (default: whichever is installed)
        #[arg(long, value_enum)]
        agent: Option<agents::Agent>,
        /// How many videos at once
        #[arg(short = 'j', long, default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..=8))]
        jobs: u16,
    },
    /// Is a YouTube channel worth following for you? Analyzes the videos that fit you best
    Channel {
        /// @handle, channel URL or channel id, e.g. @t3dotgg
        channel: String,
        /// How many videos to analyze
        #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u16).range(1..=30))]
        top: u16,
        /// Which agent picks, analyzes and reports (default: whichever is installed)
        #[arg(long, value_enum)]
        agent: Option<agents::Agent>,
        /// How many videos at once
        #[arg(short = 'j', long, default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..=8))]
        jobs: u16,
    },
    /// Learn who you are from your Claude Code, Codex and Oh My Pi sessions, so scores fit your work
    Learn {
        /// Which agent writes the profile (default: whichever is installed)
        #[arg(long, value_enum)]
        agent: Option<agents::Agent>,
        /// Days of sessions to read; Claude Code itself keeps only 30 unless you change its cleanupPeriodDays
        #[arg(long, default_value_t = tx_core::learn::DEFAULT_DAYS, value_parser = clap::value_parser!(u32).range(1..=365))]
        days: u32,
        /// Print exactly what would be sent to the agent, and stop
        #[arg(long)]
        dry_run: bool,
        /// Show what tx has learned
        #[arg(long, conflicts_with_all = ["dry_run", "off", "agent", "yes"])]
        show: bool,
        /// Forget what tx learned and stop refreshing it
        #[arg(long, conflicts_with_all = ["dry_run", "agent", "yes"])]
        off: bool,
        /// Don't ask before sending excerpts or saving the profile
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
    },
    /// Make tx available inside an agent's normal conversations
    Setup {
        #[arg(value_enum)]
        target: agents::Target,
    },
    /// Run `tx run` automatically (daily by default) with the OS scheduler
    Schedule {
        #[arg(long, value_enum)]
        agent: Option<agents::Agent>,
        /// Daily time, HH:MM (default 08:00)
        #[arg(long, conflicts_with = "every")]
        at: Option<String>,
        /// Every N hours instead, e.g. 3h
        #[arg(long)]
        every: Option<String>,
        /// Remove the schedule
        #[arg(long, conflicts_with_all = ["at", "every", "agent"])]
        off: bool,
        /// Show the current schedule
        #[arg(long, conflicts_with_all = ["at", "every", "agent", "off"])]
        status: bool,
    },
    /// Write a markdown digest of videos analyzed since the last one
    Digest {
        /// Save digests in this folder from now on (e.g. an iCloud, OneDrive or Drive folder)
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
}

/// Desktop notification for a digest with something worth the user's time.
pub fn notify_digest(d: &report::Digest) {
    if d.worth == 0 {
        return;
    }
    let body = match &d.path {
        Some(p) => format!(
            "{} of {} new videos are worth your time.\n{}",
            d.worth,
            d.total,
            p.display()
        ),
        None => format!("{} new videos are worth your time.", d.worth),
    };
    if let Err(e) = notify_rust::Notification::new()
        .appname("tx")
        .summary("tx digest")
        .body(&body)
        .show()
    {
        eprintln!("tx: notification failed: {e}");
    }
}

/// A colored review on stdout, as wide as the terminal.
fn print_review(
    t: &captions::Transcript,
    analysis: &report::AgentAnalysis,
    color: ReviewColor,
) -> Result<()> {
    let width = dialoguer::console::Term::stdout()
        .size_checked()
        .map_or(80, |(_, columns)| usize::from(columns));
    let color = match color {
        ReviewColor::Always => true,
        ReviewColor::Never => false,
        ReviewColor::Auto => {
            std::io::stdout().is_terminal()
                && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
                && std::env::var("TERM").as_deref() != Ok("dumb")
        }
    };
    let hyperlinks =
        std::io::stdout().is_terminal() && std::env::var("TERM").as_deref() != Ok("dumb");
    std::io::stdout()
        .write_all(terminal::render(t, analysis, width, color, hyperlinks).as_bytes())?;
    Ok(())
}

fn page(text: &str) -> Result<()> {
    let pager = std::env::var("PAGER").unwrap_or_else(|_| "less -FRX".into());
    let mut words = pager.split_whitespace();
    let spawned = std::io::stdout()
        .is_terminal()
        .then(|| {
            std::process::Command::new(words.next()?)
                .args(words)
                .stdin(Stdio::piped())
                .spawn()
                .ok()
        })
        .flatten();
    match spawned {
        Some(mut child) => {
            let _ = child.stdin.take().unwrap().write_all(text.as_bytes()); // broken pipe = user quit the pager
            child.wait()?;
        }
        None => std::io::stdout().write_all(text.as_bytes())?,
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<i32> {
    if cli.agent.is_some() && !cli.precise && cli.review.is_none() && cli.ask.is_none() && !cli.chat
    {
        anyhow::bail!("-g needs -q, -a, -c or --precise");
    }
    let json = cli.json;
    if json && cli.chat {
        anyhow::bail!(
            "interactive chat needs a terminal; use -a QUESTION --json for a single answer"
        );
    }
    let precise_cfg = PreciseCfg::from_cli(&cli);
    match cli.command {
        Some(Command::Library(command)) => return library::run(command, json).await,
        Some(Command::Screening(command)) => return screening::run(command, json).await,
        Some(Command::Reset { all, yes }) => {
            onboard::reset(all, yes, json)?;
            return Ok(0);
        }
        Some(Command::Onboard) => {
            if json {
                let state =
                    guide::onboarding(&std::sync::Mutex::new(db::connect()?), &json!({}), true)?;
                output::json(&state["structuredContent"])?;
            } else {
                onboard::run().await?;
            }
            return Ok(0);
        }
        Some(Command::Mcp { data_dir }) => {
            if let Some(dir) = data_dir {
                paths::set_data_dir(dir);
            }
            mcp::serve().await?;
            return Ok(0);
        }
        Some(Command::Run { agent, jobs }) => {
            // YouTube breaks old yt-dlp releases; refresh tx's copy at most once a day.
            {
                let conn = db::connect()?;
                let last = db::get_value(&conn, "ytdlp_checked_at")?;
                let stale = last
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
                    .is_none_or(|t| chrono::Utc::now().signed_duration_since(t).num_hours() >= 24);
                if stale {
                    match ytdlp::keep_current().await {
                        Ok(Some(v)) => eprintln!("tx: updated yt-dlp {v}"),
                        Ok(None) => {}
                        Err(e) => eprintln!("tx: yt-dlp update check failed: {e:#}"),
                    }
                    db::set_value(&conn, "ytdlp_checked_at", &db::now())?;
                }
            }
            let agent = match agent {
                Some(a) => a,
                None => agents::Agent::detect()?,
            };
            match learn::refresh(agent).await {
                Ok(Some(n)) => {
                    eprintln!("tx: refreshed your profile from {n} of your recent prompts")
                }
                Ok(None) => {}
                Err(e) => eprintln!("tx: couldn't refresh your profile from your sessions: {e:#}"),
            }
            return pipeline::screen(agent, usize::from(jobs), json).await;
        }
        Some(Command::Channel {
            channel,
            top,
            agent,
            jobs,
        }) => {
            let agent = match agent {
                Some(a) => a,
                None => agents::Agent::detect()?,
            };
            return pipeline::channel(&channel, usize::from(top), agent, usize::from(jobs), json)
                .await;
        }
        Some(Command::Learn {
            agent,
            days,
            dry_run,
            show,
            off,
            yes,
        }) => {
            if show {
                learn::show(json)?;
            } else if off {
                learn::off(json)?;
            } else {
                let options = learn::Options {
                    agent,
                    days,
                    dry_run,
                    yes,
                };
                learn::run(&onboard::theme(), options, json).await?;
            }
            return Ok(0);
        }
        Some(Command::Setup { target }) => {
            agents::setup(target, json)?;
            return Ok(0);
        }
        Some(Command::Schedule {
            agent,
            at,
            every,
            off,
            status,
        }) => {
            if status {
                let s = schedule::status()?;
                if json {
                    output::json(&json!({"scheduled":schedule::scheduled(),"status":s}))?;
                    return Ok(0);
                }
                println!(
                    "{}",
                    if s.is_empty() {
                        "tx run is not scheduled.".to_string()
                    } else {
                        s
                    }
                );
            } else if off {
                schedule::uninstall()?;
                if json {
                    output::json(&json!({"scheduled":false}))?;
                } else {
                    println!("tx run is no longer scheduled.");
                }
            } else {
                let agent = match agent {
                    Some(a) => a,
                    None => agents::Agent::detect()?,
                };
                let when = schedule::install(
                    agent,
                    schedule::When::parse(at.as_deref(), every.as_deref())?,
                )?;
                if json {
                    output::json(&json!({"scheduled":true,"agent":agent.program(),"when":when}))?;
                } else {
                    println!(
                        "tx run --agent {agent:?} scheduled {when}. Check with `tx schedule --status`."
                    );
                }
            }
            return Ok(0);
        }
        Some(Command::Digest { dir }) => {
            let conn = db::connect()?;
            if let Some(dir) = dir {
                std::fs::create_dir_all(&dir)?;
                db::set_value(
                    &conn,
                    "digest_dir",
                    &dir.canonicalize()?.display().to_string(),
                )?;
            }
            let d = report::write_digest(&conn)?;
            notify_digest(&d);
            if json {
                output::json(&d)?;
                return Ok(0);
            }
            match &d.path {
                Some(p) => println!("{}\n(saved to {})", d.markdown, p.display()),
                None => println!("{}", d.markdown),
            }
            println!(
                "Digests are saved in {}",
                report::digest_dir(&conn)?.display()
            );
            return Ok(0);
        }
        None => {}
    }
    let mut urls = cli.urls;
    if let Some(cfg) = &precise_cfg
        && urls.len() > 1
    {
        if cli.review.is_some() || cli.ask.is_some() || cli.chat {
            anyhow::bail!("--precise with several links only prints transcripts (no -q, -a or -c)");
        }
        if cfg.json.is_some() {
            anyhow::bail!("--json-file takes one link");
        }
        let mut failed = 0;
        // Word-level reports can be large. Release each one before fetching the next.
        let mut out = std::io::stdout();
        if json {
            out.write_all(b"[")?;
        }
        for (index, url) in urls.iter().enumerate() {
            if json && index > 0 {
                out.write_all(b",")?;
            }
            match cfg.run(url).await {
                Ok(report) if json => serde_json::to_writer(&mut out, &report.output)?,
                Ok(report) => print!("{}", report.render(!cli.no_timestamps)),
                Err(e) => {
                    failed += 1;
                    if json {
                        serde_json::to_writer(
                            &mut out,
                            &json!({"url":url,"error":format!("{e:#}")}),
                        )?;
                    } else {
                        eprintln!("tx: {url}: {e:#}");
                    }
                }
            }
        }
        if json {
            writeln!(out, "]")?;
            return Ok(i32::from(failed > 0));
        }
        return Ok(i32::from(failed == urls.len()));
    }
    if urls.len() > 1 {
        let Some(question) = cli.review else {
            anyhow::bail!("several links work with -q: tx <link> <link> -q");
        };
        let selected = agents::Selection::resolve(cli.agent.as_ref(), false)?;
        let (profile, worth) = {
            let conn = db::connect()?;
            (db::profile(&conn)?, db::get_settings(&conn)?.notify_min)
        };
        let program = selected
            .0
            .file_stem()
            .map_or_else(|| "agent".into(), |s| s.to_string_lossy().into_owned());
        let jobs: Vec<pipeline::Job> = urls
            .iter()
            .map(|u| pipeline::Job {
                url: u.clone(),
                source: url::Url::parse(u)
                    .ok()
                    .and_then(|p| {
                        p.host_str()
                            .map(|h| h.trim_start_matches("www.").to_string())
                    })
                    .unwrap_or_else(|| "link".into()),
                title: u.clone(),
                video: None,
            })
            .collect();
        let batch = pipeline::Batch {
            header: format!(
                "tx · {} links · {} at a time · {program}",
                urls.len(),
                urls.len().min(usize::from(cli.jobs))
            ),
            question,
            profile,
            selected,
            model: cli.model.clone(),
            fetch: pipeline::Fetch {
                lang: cli.lang.clone(),
                whisper: cli.whisper,
                refresh: cli.refresh,
            },
            jobs: usize::from(cli.jobs),
        };
        let results = pipeline::run_jobs(jobs, batch, i64::from(worth)).await;
        let mut failed = 0;
        let mut reviews = Vec::new();
        for (url, r) in urls.iter().zip(results) {
            match r {
                Ok(Some((t, a))) if json => {
                    reviews.push(json!({"url":url,"title":t.title,"analysis":a}))
                }
                Ok(Some((t, a))) => print_review(&t, &a, cli.color)?,
                Ok(None) => {}
                Err(e) => {
                    failed += 1;
                    if json {
                        reviews.push(json!({"url":url,"error":format!("{e:#}")}));
                    } else {
                        eprintln!("tx: {url}: {e:#}");
                    }
                }
            }
        }
        if json {
            output::json(&reviews)?;
            return Ok(i32::from(failed > 0));
        }
        return Ok(i32::from(failed == urls.len()));
    }
    let Some(url) = urls.pop() else {
        if json {
            screening::status(true)?;
            return Ok(0);
        }
        // A bare `tx` walks through setup until it's done, then shows where you stand.
        use std::io::IsTerminal;
        let needs_setup = guide::needs_setup(&std::sync::Mutex::new(db::connect()?))?;
        if needs_setup && !std::io::stdin().is_terminal() {
            anyhow::bail!("tx isn't set up yet; run `tx` in a terminal to set it up");
        }
        if needs_setup {
            onboard::run().await?;
        } else {
            onboard::home()?;
        }
        return Ok(0);
    };
    let (t, text) = if let Some(cfg) = &precise_cfg {
        let report = cfg.run(&url).await?;
        if json && cli.review.is_none() && cli.ask.is_none() {
            output::json(&report.output)?;
            return Ok(0);
        }
        (report.transcript(true), report.render(!cli.no_timestamps))
    } else {
        let progress: ytdlp::Progress = Box::new(|m| eprintln!("tx: {m}"));
        let t = ytdlp::load(
            &url,
            cli.lang.as_deref(),
            cli.whisper,
            &cli.model,
            cli.refresh,
            &progress,
        )
        .await?;
        if json && cli.review.is_none() && cli.ask.is_none() {
            output::json(&t)?;
            return Ok(0);
        }
        let text = captions::render(&t, !cli.no_timestamps);
        (t, text)
    };

    if let Some(question) = cli.review {
        eprintln!("tx: transcript ready, reviewing with your agent…");
        library::analyze(&t, &text, &question, cli.agent.as_ref(), cli.color, json).await?;
        return Ok(0);
    }

    if let Some(question) = cli.ask {
        let prompt = format!(
            "stdin is the transcript of the video \"{}\" ({}). Answer from the transcript; cite [mm:ss] timestamps where useful. Match the length the question asks for.\n\nQuestion: {question}",
            t.title, t.url
        );
        if std::io::stderr().is_terminal() {
            eprintln!("tx: transcript ready ({}), asking the agent…", t.source);
        }
        // Print the answer as it is written instead of all at once at the end.
        let mut out = std::io::stdout();
        let mut printed = false;
        let selected = agents::Selection::resolve(cli.agent.as_ref(), false)?;
        let answer = agent::ask_stream(&prompt, &text, selected, |piece| {
            if json {
                return;
            }
            printed = true;
            let _ = out.write_all(piece.as_bytes());
            let _ = out.flush();
        })
        .await?;
        if json {
            output::json(&json!({"url":t.url,"answer":answer}))?;
            return Ok(0);
        }
        if !printed {
            print!("{answer}");
        }
        println!();
        return Ok(0);
    }
    if cli.chat {
        let md = tempfile::Builder::new().suffix(".md").tempfile()?;
        std::fs::write(md.path(), &text)?;
        let (program, args) = agents::Selection::resolve(cli.agent.as_ref(), true)?;
        let prompt = format!(
            "Read the transcript of the video \"{}\" at {}. Reply with a 5-bullet summary, then answer my questions from it, citing [mm:ss] timestamps.",
            t.title,
            md.path().display()
        );
        let status = std::process::Command::new(program)
            .args(args)
            .arg(prompt)
            .env("PATH", paths::search_path())
            .status()?;
        return Ok(status.code().unwrap_or(1));
    }
    page(&text)?;
    Ok(0)
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    paths::restore_session_env();
    let command = Cli::command();
    let mut args: Vec<_> = std::env::args_os().collect();
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let options = &mut args[..end];
    // In precise mode, distinguish the original `--json FILE` export from the stdout flag.
    if options.iter().any(|a| a == "--precise") {
        for i in 1..options.len() {
            if options[i] == "--json"
                && options.get(i + 1).is_some_and(|arg| {
                    let s = arg.to_string_lossy();
                    !s.starts_with('-') && !s.contains("://")
                })
            {
                options[i] = "--json-file".into();
            } else if let Some(file) = options[i].to_str().and_then(|a| a.strip_prefix("--json=")) {
                options[i] = format!("--json-file={file}").into();
            }
        }
    }
    // clap stops looking for subcommands after any top-level option in URL mode.
    if options.get(1).is_some_and(|a| a == "--json")
        && options
            .get(2)
            .and_then(|a| a.to_str())
            .is_some_and(|s| command.find_subcommand(s).is_some())
    {
        options.swap(1, 2);
    }
    let json = options.iter().any(|a| a == "--json");
    let parsed = command.try_get_matches_from(args).and_then(|matches| {
        let mut cli = Cli::from_arg_matches(&matches)?;
        cli.model_given =
            matches.value_source("model") != Some(clap::parser::ValueSource::DefaultValue);
        Ok(cli)
    });
    let cli = match parsed {
        Ok(cli) => cli,
        Err(e) if json => {
            if e.use_stderr() {
                output::error(&e.to_string());
            } else {
                let _ = output::json(&json!({"text":e.to_string()}));
            }
            return ExitCode::from(e.exit_code() as u8);
        }
        Err(e) => e.exit(),
    };
    let result = tokio::runtime::Runtime::new()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(run(cli)));
    match result {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            if json {
                output::error(&format!("{e:#}"));
            } else {
                eprintln!("tx: {e:#}");
            }
            ExitCode::FAILURE
        }
    }
}
