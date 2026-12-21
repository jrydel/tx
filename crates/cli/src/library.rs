//! The local library: only `analyze` asks an agent. Export writes to stdout.
use crate::{ReviewColor, agents, page, print_review, review};
use anyhow::{Context, Result, ensure};
use clap::{Subcommand, ValueEnum};
use std::io::Write;
use std::sync::Mutex;
use tx_core::{captions::Transcript, db, feeds, history, library, sync};

#[derive(Subcommand)]
pub enum Command {
    /// Follow YouTube channels or podcasts without starting a sync or analysis
    Follow {
        /// @handle, channel id, YouTube URL or podcast feed URL
        #[arg(required = true)]
        channels: Vec<String>,
    },
    /// List followed channels, or all saved videos and their transcript variants
    List {
        #[arg(long)]
        videos: bool,
    },
    /// Collect missing YouTube captions. Never downloads audio or calls an AI agent
    Sync {
        /// Newest uploads to check per channel
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: u16,
        /// Only this followed channel (@handle or channel id)
        #[arg(long)]
        channel: Option<String>,
    },
    /// Read a stored transcript offline (prefers captions)
    Transcript {
        #[arg(allow_hyphen_values = true)]
        video_id: String,
        /// Exact variant from `tx list --videos`, e.g. precise
        #[arg(long)]
        variant: Option<String>,
    },
    /// Find a literal phrase in stored transcripts, including alternate versions
    Search {
        query: String,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: u16,
    },
    /// Ask your agent to review a stored transcript and save the result
    Analyze {
        #[arg(allow_hyphen_values = true)]
        video_id: String,
        #[arg(short = 'g', long, value_name = "AGENT[:MODEL]")]
        agent: Option<agents::Selection>,
        #[arg(long)]
        variant: Option<String>,
        #[arg(long, default_value = review::WORTH_WATCHING)]
        question: String,
    },
    /// Print saved analyses for a video, newest first
    History {
        #[arg(allow_hyphen_values = true)]
        video_id: String,
    },
    /// Export saved transcripts to stdout (one per video, captions first)
    Export {
        #[arg(allow_hyphen_values = true)]
        video_id: Option<String>,
        #[arg(long, value_enum, default_value = "markdown")]
        format: Format,
        /// Only export this variant, e.g. captions, precise or timedout
        #[arg(long)]
        variant: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Format {
    Markdown,
    Jsonl,
}

pub async fn analyze(
    t: &Transcript,
    text: &str,
    question: &str,
    selection: Option<&agents::Selection>,
    color: ReviewColor,
) -> Result<()> {
    let selected = agents::Selection::resolve(selection, false)?;
    let model = history::model_label(&selected.0, &selected.1);
    let conn = db::connect()?;
    let id = library::video_id(&conn, &t.url)?.context("video no longer in the library")?;
    let profile = db::profile(&conn)?;
    let analysis = review::analyze(t, text, question, &profile, selected).await?;
    ensure!(
        history::save(&conn, &id, &analysis, t.duration, &model)?,
        "video no longer in the library"
    );
    print_review(t, &analysis, color)
}

pub async fn run(command: Command) -> Result<i32> {
    let conn = db::connect()?;
    match command {
        Command::Follow { channels } => {
            let db = Mutex::new(conn);
            for channel in channels {
                ensure!(
                    !channel.starts_with('-'),
                    "expected @handle, channel id or URL"
                );
                println!("Following {}", feeds::add_channel(&db, &channel).await?);
            }
        }
        Command::List { videos: false } => {
            for c in db::channels(&conn)?.into_iter().filter(|c| c.enabled) {
                println!(
                    "{}\t{}\t{}",
                    c.id,
                    c.title,
                    c.subtitle.as_deref().unwrap_or_default()
                );
            }
        }
        Command::List { videos: true } => {
            let mut out = std::io::stdout().lock();
            let mut stmt = conn.prepare("SELECT v.id,c.title,v.title,group_concat(t.variant, ', ' ORDER BY t.variant)
                FROM videos v JOIN channels c ON v.channel_id=c.id JOIN transcripts t ON t.video_id=v.id
                GROUP BY v.id ORDER BY c.title COLLATE NOCASE,v.published DESC,v.id")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}",
                    row.get_ref(0)?.as_str()?,
                    row.get_ref(1)?.as_str()?,
                    row.get_ref(2)?.as_str()?,
                    row.get_ref(3)?.as_str()?
                )?;
            }
        }
        Command::Sync { limit, channel } => {
            let summary =
                sync::collect(&Mutex::new(conn), usize::from(limit), channel.as_deref()).await?;
            println!(
                "{} channels, {} new videos, {} captions downloaded, {} without captions, {} errors",
                summary.channels,
                summary.added,
                summary.downloaded,
                summary.missing,
                summary.errors.len()
            );
            for error in &summary.errors {
                eprintln!("tx: {error}");
            }
            return Ok(i32::from(!summary.errors.is_empty()));
        }
        Command::Transcript { video_id, variant } => {
            let text = library::text(&conn, &video_id, variant.as_deref())?.with_context(|| {
                format!("no matching transcript for {video_id}; try `tx list --videos`")
            })?;
            page(&text)?;
        }
        Command::Search { query, limit } => {
            for hit in library::search(&conn, &query, limit.into())? {
                println!(
                    "{} · {} · {} ({})\n  {}\n",
                    hit.video_id,
                    hit.channel,
                    hit.title,
                    hit.variant,
                    hit.snippet.replace('\n', " ")
                );
            }
        }
        Command::Analyze {
            video_id,
            variant,
            agent,
            question,
        } => {
            let t = library::get(&conn, &video_id, variant.as_deref())?.with_context(|| {
                format!("no matching transcript for {video_id}; try `tx list --videos`")
            })?;
            let text = library::text(&conn, &video_id, variant.as_deref())?
                .context("transcript no longer available")?;
            analyze(&t, &text, &question, agent.as_ref(), ReviewColor::Auto).await?;
        }
        Command::History { video_id } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&history::analyses(&conn, &video_id)?)?
            );
        }
        Command::Export {
            video_id,
            format,
            variant,
        } => {
            let mut out = std::io::stdout().lock();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT video_id FROM transcripts
                WHERE (?1 IS NULL OR video_id=?1) AND (?2 IS NULL OR variant=?2) ORDER BY video_id",
            )?;
            let mut rows = stmt.query([video_id.as_deref(), variant.as_deref()])?;
            let mut found = false;
            while let Some(row) = rows.next()? {
                let id = row.get_ref(0)?.as_str()?;
                match format {
                    Format::Markdown => {
                        if found {
                            writeln!(out, "\n---\n")?;
                        }
                        let text = library::text(&conn, id, variant.as_deref())?
                            .context("missing transcript")?;
                        out.write_all(text.as_bytes())?;
                    }
                    Format::Jsonl => {
                        let t = library::get(&conn, id, variant.as_deref())?
                            .context("missing transcript")?;
                        serde_json::to_writer(
                            &mut out,
                            &serde_json::json!({"video_id":id,"transcript":t}),
                        )?;
                        writeln!(out)?;
                    }
                }
                found = true;
            }
            ensure!(found, "no matching transcripts to export");
        }
    }
    Ok(0)
}
