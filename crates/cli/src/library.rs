//! The local library: only `analyze` asks an agent. Export writes to stdout.
use crate::{ReviewColor, agents, output, page, print_review, review};
use anyhow::{Context, Result, bail, ensure};
use chrono::NaiveDate;
use clap::{Subcommand, ValueEnum};
use serde::Serialize;
use std::io::{BufWriter, Write};
use std::sync::Mutex;
use tx_core::captions::Transcript;
use tx_core::report::AgentAnalysis;
use tx_core::{db, feeds, history, library, sync};

#[derive(Subcommand)]
pub enum Command {
    /// Follow YouTube channels or podcasts without starting a sync or analysis
    Follow {
        /// @handle, channel id, YouTube URL or podcast feed URL
        #[arg(required = true)]
        channels: Vec<String>,
    },
    /// Stop following channels or podcasts. Offline; keeps every saved video, transcript and analysis
    Unfollow {
        /// @handle, channel id (see `tx list --all`) or YouTube channel URL (/@handle or /channel/ID)
        #[arg(required = true)]
        channels: Vec<String>,
    },
    /// List followed channels, or all saved videos and their transcript variants
    List {
        #[arg(long)]
        videos: bool,
        /// Also list imported channels you do not follow
        #[arg(long, conflicts_with = "videos")]
        all: bool,
        /// Only videos uploaded on or after this day (YYYY-MM-DD, UTC); leaves out undated ones
        #[arg(long, requires = "videos", value_name = "DATE")]
        since: Option<NaiveDate>,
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
    /// Look up missing upload dates of saved YouTube videos, one at a time. Safe to stop and rerun
    Dates {
        /// Look up at most this many videos
        #[arg(long, default_value_t = 250, value_parser = clap::value_parser!(u16).range(1..))]
        limit: u16,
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
        /// Only videos uploaded on or after this day (YYYY-MM-DD, UTC); leaves out undated ones
        #[arg(long, value_name = "DATE")]
        since: Option<NaiveDate>,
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
    /// Print saved digests and channel reports, newest first
    Digests {
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: u16,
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

/// `tx analyze --json`: the video and what the agent wrote about it.
#[derive(Serialize)]
struct Reviewed<'a> {
    video_id: &'a str,
    analysis: &'a AgentAnalysis,
}

pub async fn analyze(
    t: &Transcript,
    text: &str,
    question: &str,
    selection: Option<&agents::Selection>,
    color: ReviewColor,
    json: bool,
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
    if json {
        return output::json(&Reviewed {
            video_id: &id,
            analysis: &analysis,
        });
    }
    print_review(t, &analysis, color)
}

/// A JSON array written element by element.
struct Array<'a, W: Write> {
    out: &'a mut W,
    first: bool,
}

impl<W: Write> Array<'_, W> {
    fn push(&mut self, item: &impl Serialize) -> Result<()> {
        if !std::mem::take(&mut self.first) {
            self.out.write_all(b",")?;
        }
        serde_json::to_writer(&mut *self.out, item)?;
        Ok(())
    }
}

/// A late read failure belongs inside the already open array. Signal it with exit code 1.
fn write_array<W: Write>(
    out: &mut W,
    body: impl FnOnce(&mut Array<'_, W>) -> Result<()>,
) -> Result<i32> {
    out.write_all(b"[")?;
    let mut array = Array { out, first: true };
    let failed = match body(&mut array) {
        Ok(()) => false,
        Err(e) => {
            array.push(&serde_json::json!({"error":format!("{e:#}")}))?;
            true
        }
    };
    out.write_all(b"]\n")?;
    out.flush()?;
    Ok(i32::from(failed))
}

#[derive(Serialize)]
struct FollowResult {
    reference: String,
    ok: bool,
    title: Option<String>,
    error: Option<String>,
}

#[derive(Serialize)]
struct UnfollowResult {
    reference: String,
    id: String,
    title: String,
    /// False when it was already not followed.
    changed: bool,
}

#[derive(Serialize)]
struct VideoEntry {
    video_id: String,
    channel: String,
    title: String,
    /// RFC 3339 upload time; empty when unknown.
    published: String,
    variants: Vec<String>,
}

/// The day of an RFC 3339 upload time, for terminal output.
fn day(published: &str) -> &str {
    published.get(..10).unwrap_or("no date")
}

/// The channel a reference names, among all the channels tx knows (followed or not). Offline.
/// `reference` is an `@handle` (case-insensitive, as YouTube treats them), a channel id exactly
/// as listed by `tx list --all`, or a YouTube channel URL (`/@handle…` or `/channel/ID…`).
/// Errors if nothing or several channels match.
pub(crate) fn resolve_channel<'a>(
    channels: &'a [db::Channel],
    reference: &str,
) -> Result<&'a db::Channel> {
    let reference = reference.trim();
    let wanted = parse_reference(reference)?;
    let mut matches = channels.iter().filter(|c| match &wanted {
        Wanted::Id(id) => c.id == *id,
        Wanted::Handle(h) => handle(c).is_some_and(|own| own.eq_ignore_ascii_case(h)),
    });
    let first = matches
        .next()
        .with_context(|| format!("no channel matches {reference}; see `tx list --all`"))?;
    let rest: Vec<&str> = matches.map(|c| c.id.as_str()).collect();
    ensure!(
        rest.is_empty(),
        "{reference} matches several channels ({}, {}); use a channel id",
        first.id,
        rest.join(", ")
    );
    Ok(first)
}

enum Wanted {
    Id(String),
    Handle(String),
}

/// The `@handle` a channel's subtitle starts with ("@handle · 4.3M subscribers").
fn handle(c: &db::Channel) -> Option<&str> {
    c.subtitle
        .as_deref()
        .and_then(|s| s.split(" · ").next())
        .filter(|h| h.starts_with('@') && h.len() > 1)
}

fn parse_reference(reference: &str) -> Result<Wanted> {
    const USAGE: &str =
        "expected @handle, channel id or YouTube channel URL (/@handle or /channel/ID)";
    ensure!(!reference.is_empty() && !reference.starts_with('-'), USAGE);
    if let Some(name) = reference.strip_prefix('@') {
        ensure!(
            !name.is_empty() && !name.contains(['/', '?', '#', ' ']),
            USAGE
        );
        return Ok(Wanted::Handle(reference.to_string()));
    }
    let schemeless = ["youtube.com/", "www.youtube.com/", "m.youtube.com/"]
        .iter()
        .any(|host| reference.starts_with(host));
    if !reference.contains("://") && !schemeless {
        return Ok(Wanted::Id(reference.to_string()));
    }
    let url = if schemeless {
        url::Url::parse(&format!("https://{reference}"))
    } else {
        url::Url::parse(reference)
    }
    .map_err(|e| anyhow::anyhow!("{reference} is not a valid URL: {e}"))?;
    let host = url.host_str().unwrap_or_default();
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && (host == "youtube.com" || host.ends_with(".youtube.com")),
        "{reference} is not a YouTube channel URL; use @handle or a channel id from `tx list --all`"
    );
    let mut segments = url.path_segments().into_iter().flatten();
    match (segments.next(), segments.next()) {
        (Some(first), _) if first.starts_with('@') => {
            let name = tx_core::details::percent_decode(first);
            ensure!(name.len() > 1, USAGE);
            Ok(Wanted::Handle(name))
        }
        (Some("channel"), Some(id)) if !id.is_empty() => Ok(Wanted::Id(id.to_string())),
        _ => bail!("{reference} does not name a channel; {USAGE}"),
    }
}

/// Every reference resolved to a distinct channel (in order of first mention), or an error naming
/// all that can't be: nothing is changed unless all are valid.
fn unfollow_plan<'a>(
    channels: &'a [db::Channel],
    references: &'a [String],
) -> Result<Vec<(&'a str, &'a db::Channel)>> {
    let mut plan: Vec<(&str, &db::Channel)> = Vec::new();
    let mut problems = Vec::new();
    for reference in references {
        match resolve_channel(channels, reference) {
            Ok(c) if plan.iter().all(|(_, seen)| seen.id != c.id) => {
                plan.push((reference.as_str(), c));
            }
            Ok(_) => {}
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    ensure!(
        problems.is_empty(),
        "nothing unfollowed: {}",
        problems.join("; ")
    );
    Ok(plan)
}

pub async fn run(command: Command, json: bool) -> Result<i32> {
    let conn = db::connect()?;
    match command {
        Command::Follow { channels } => {
            for channel in &channels {
                ensure!(
                    !channel.starts_with('-'),
                    "expected @handle, channel id or URL"
                );
            }
            let db = Mutex::new(conn);
            if !json {
                for channel in channels {
                    println!("Following {}", feeds::add_channel(&db, &channel).await?);
                }
                return Ok(0);
            }
            let mut results = Vec::new();
            for reference in channels {
                results.push(match feeds::add_channel(&db, &reference).await {
                    Ok(title) => FollowResult {
                        reference,
                        ok: true,
                        title: Some(title),
                        error: None,
                    },
                    Err(e) => {
                        eprintln!("tx: {reference}: {e:#}");
                        FollowResult {
                            reference,
                            ok: false,
                            title: None,
                            error: Some(format!("{e:#}")),
                        }
                    }
                });
            }
            output::json(&results)?;
            return Ok(i32::from(results.iter().any(|r| !r.ok)));
        }
        Command::Unfollow { channels } => {
            let tx = conn.unchecked_transaction()?;
            let all = db::channels(&tx)?;
            let mut results = Vec::new();
            for (reference, c) in unfollow_plan(&all, &channels)? {
                if c.enabled {
                    ensure!(
                        db::set_enabled(&tx, &c.id, false)?,
                        "{} is no longer in the library",
                        c.id
                    );
                }
                results.push(UnfollowResult {
                    reference: reference.to_string(),
                    id: c.id.clone(),
                    title: c.title.clone(),
                    changed: c.enabled,
                });
            }
            tx.commit()?;
            if json {
                output::json(&results)?;
            } else {
                for r in &results {
                    if r.changed {
                        println!("Unfollowed {}", r.title);
                    } else {
                        println!("Not following {}", r.title);
                    }
                }
            }
        }
        Command::List {
            videos: false, all, ..
        } => {
            let channels: Vec<_> = db::channels(&conn)?
                .into_iter()
                .filter(|c| all || c.enabled)
                .collect();
            if json {
                return output::json(&channels).map(|()| 0);
            }
            for c in channels {
                let subtitle = c.subtitle.as_deref().unwrap_or_default();
                if all {
                    let state = if c.enabled {
                        "following"
                    } else {
                        "not following"
                    };
                    println!("{}\t{}\t{}\t{}", c.id, c.title, subtitle, state);
                } else {
                    println!("{}\t{}\t{}", c.id, c.title, subtitle);
                }
            }
        }
        Command::List {
            videos: true,
            since,
            ..
        } => {
            let mut out = BufWriter::new(std::io::stdout().lock());
            let mut stmt = conn.prepare("SELECT v.id,c.title,v.title,group_concat(t.variant, ', ' ORDER BY t.variant),v.published
                FROM videos v JOIN channels c ON v.channel_id=c.id JOIN transcripts t ON t.video_id=v.id
                WHERE ?1 IS NULL OR date(v.published)>=?1
                GROUP BY v.id ORDER BY c.title COLLATE NOCASE,v.published DESC,v.id")?;
            let mut rows = stmt.query([since.map(|d| d.to_string())])?;
            if json {
                return write_array(&mut out, |array| {
                    while let Some(row) = rows.next()? {
                        array.push(&VideoEntry {
                            video_id: row.get(0)?,
                            channel: row.get(1)?,
                            title: row.get(2)?,
                            variants: row
                                .get_ref(3)?
                                .as_str()?
                                .split(", ")
                                .map(String::from)
                                .collect(),
                            published: row.get(4)?,
                        })?;
                    }
                    Ok(())
                });
            } else {
                while let Some(row) = rows.next()? {
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{}\t{}",
                        row.get_ref(0)?.as_str()?,
                        row.get_ref(1)?.as_str()?,
                        row.get_ref(2)?.as_str()?,
                        row.get_ref(3)?.as_str()?,
                        day(row.get_ref(4)?.as_str()?)
                    )?;
                }
                out.flush()?;
            }
        }
        Command::Sync { limit, channel } => {
            let summary =
                sync::collect(&Mutex::new(conn), usize::from(limit), channel.as_deref()).await?;
            if json {
                output::json(&summary)?;
            } else {
                println!(
                    "{} channels, {} new videos, {} captions downloaded, {} without captions, {} errors",
                    summary.channels,
                    summary.added,
                    summary.downloaded,
                    summary.missing,
                    summary.errors.len()
                );
            }
            for error in &summary.errors {
                eprintln!("tx: {error}");
            }
            return Ok(i32::from(!summary.errors.is_empty()));
        }
        Command::Dates { limit } => {
            let result = sync::fill_dates(&Mutex::new(conn), usize::from(limit)).await?;
            if json {
                output::json(&result)?;
            } else {
                println!(
                    "{} dates saved, {} videos still without one",
                    result.dated, result.remaining
                );
            }
            for error in &result.errors {
                eprintln!("tx: {error}");
            }
            return Ok(i32::from(!result.errors.is_empty()));
        }
        Command::Transcript { video_id, variant } => {
            if json {
                let stored =
                    library::stored(&conn, &video_id, variant.as_deref())?.with_context(|| {
                        format!("no matching transcript for {video_id}; try `tx list --videos`")
                    })?;
                return output::json(&stored).map(|()| 0);
            }
            let text = library::text(&conn, &video_id, variant.as_deref())?.with_context(|| {
                format!("no matching transcript for {video_id}; try `tx list --videos`")
            })?;
            page(&text)?;
        }
        Command::Search {
            query,
            since,
            limit,
        } => {
            let hits = library::search(&conn, &query, since, limit.into())?;
            if json {
                return output::json(&hits).map(|()| 0);
            }
            for hit in hits {
                println!(
                    "{} · {} · {} · {} ({})\n  {}\n",
                    hit.video_id,
                    day(&hit.published),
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
            let stored =
                library::stored(&conn, &video_id, variant.as_deref())?.with_context(|| {
                    format!("no matching transcript for {video_id}; try `tx list --videos`")
                })?;
            analyze(
                &stored.transcript,
                &stored.text,
                &question,
                agent.as_ref(),
                ReviewColor::Auto,
                json,
            )
            .await?;
        }
        Command::History { video_id } => {
            let analyses = history::analyses(&conn, &video_id)?;
            if json {
                return output::json(&analyses).map(|()| 0);
            }
            println!("{}", serde_json::to_string_pretty(&analyses)?);
        }
        Command::Digests { limit } => {
            let digests = history::digests(&conn, limit.into())?;
            if json {
                return output::json(&digests).map(|()| 0);
            }
            for (i, digest) in digests.iter().enumerate() {
                if i > 0 {
                    println!("\n---\n");
                }
                println!("{}", digest.markdown.trim_end());
            }
        }
        Command::Export {
            video_id,
            format,
            variant,
        } => {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT video_id FROM transcripts
                WHERE (?1 IS NULL OR video_id=?1) AND (?2 IS NULL OR variant=?2) ORDER BY video_id",
            )?;
            let mut rows = stmt.query([video_id.as_deref(), variant.as_deref()])?;
            let mut out = BufWriter::new(std::io::stdout().lock());
            if json {
                return write_array(&mut out, |array| {
                    while let Some(row) = rows.next()? {
                        let id = row.get_ref(0)?.as_str()?;
                        let stored = library::stored(&conn, id, variant.as_deref())?
                            .context("missing transcript")?;
                        array.push(&stored)?;
                    }
                    Ok(())
                });
            }
            let mut n = 0;
            while let Some(row) = rows.next()? {
                let id = row.get_ref(0)?.as_str()?;
                match format {
                    Format::Markdown => {
                        if n > 0 {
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
                n += 1;
            }
            ensure!(n > 0, "no matching transcripts to export");
            out.flush()?;
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: &str, handle: Option<&str>, enabled: bool) -> db::Channel {
        db::Channel {
            id: id.into(),
            title: format!("Title {id}"),
            enabled,
            checked_at: None,
            analyzed: 0,
            podcast: id.starts_with("pod-"),
            image: None,
            subtitle: handle.map(|h| format!("{h} · 1.2M subscribers")),
        }
    }

    fn known() -> Vec<db::Channel> {
        vec![
            channel("UCaaaaaaaaaaaaaaaaaaaaaa", Some("@Alpha"), true),
            channel("UCbbbbbbbbbbbbbbbbbbbbbb", Some("@beta"), false),
            channel("pod-123", None, true),
        ]
    }

    fn resolved(reference: &str) -> Result<String> {
        resolve_channel(&known(), reference).map(|c| c.id.clone())
    }

    fn refs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn handles_ignore_case_but_ids_do_not() {
        assert_eq!(resolved("@alpha").unwrap(), "UCaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(resolved(" @BETA ").unwrap(), "UCbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(resolved("pod-123").unwrap(), "pod-123");
        assert!(resolved("POD-123").is_err());
        assert!(resolved("ucaaaaaaaaaaaaaaaaaaaaaa").is_err());
    }

    #[test]
    fn youtube_urls_resolve_offline_and_others_are_rejected() {
        let a = "UCaaaaaaaaaaaaaaaaaaaaaa";
        for url in [
            "https://www.youtube.com/@Alpha",
            "https://youtube.com/@alpha/videos?view=0",
            "https://m.youtube.com/@Alpha/",
            "youtube.com/@Alpha",
            "https://www.youtube.com/channel/UCaaaaaaaaaaaaaaaaaaaaaa/videos",
        ] {
            assert_eq!(resolved(url).unwrap(), a, "{url}");
        }
        for url in [
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/c/Alpha",
            "https://www.youtube.com/channel/",
            "https://example.com/@Alpha",
            "https://example.com/feed.xml",
            "https://www.youtube.com/channel/ucaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(resolved(url).is_err(), "{url}");
        }
    }

    #[test]
    fn percent_encoded_handles_match() {
        let channels = [channel("UCu", Some("@Příliš"), true)];
        let found = resolve_channel(&channels, "https://www.youtube.com/@P%C5%99%C3%ADli%C5%A1");
        assert_eq!(found.unwrap().id, "UCu");
    }

    #[test]
    fn unknown_and_ambiguous_references_are_rejected() {
        assert!(resolved("@gamma").is_err());
        assert!(resolved("@").is_err());
        assert!(resolved("").is_err());
        assert!(resolved("-x").is_err());
        let twins = [
            channel("UC1", Some("@Same"), true),
            channel("UC2", Some("@same"), false),
        ];
        let e = resolve_channel(&twins, "@SAME").unwrap_err().to_string();
        assert!(e.contains("UC1") && e.contains("UC2"), "{e}");
        assert_eq!(resolve_channel(&twins, "UC2").unwrap().id, "UC2");
    }

    #[test]
    fn plan_is_all_or_nothing() {
        let all = known();
        let e = unfollow_plan(&all, &refs(&["@alpha", "@gamma", "nope"]))
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("nothing unfollowed"), "{e}");
        assert!(e.contains("@gamma") && e.contains("nope"), "{e}");
        assert!(!e.contains("@alpha"), "{e}");
    }

    #[test]
    fn plan_dedupes_channels_and_keeps_already_unfollowed_ones() {
        let all = known();
        let wanted = refs(&[
            "@alpha",
            "UCaaaaaaaaaaaaaaaaaaaaaa",
            "https://youtube.com/@ALPHA",
            "@beta",
        ]);
        let plan = unfollow_plan(&all, &wanted).unwrap();
        let ids: Vec<_> = plan.iter().map(|(_, c)| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["UCaaaaaaaaaaaaaaaaaaaaaa", "UCbbbbbbbbbbbbbbbbbbbbbb"]
        );
        assert_eq!(plan[0].0, "@alpha");
        assert!(plan[0].1.enabled && !plan[1].1.enabled);
    }

    #[test]
    fn arrays_stay_valid_json_when_a_later_element_fails() {
        let mut out = Vec::new();
        let result = write_array(&mut out, |array| {
            array.push(&serde_json::json!({"a": 1}))?;
            array.push(&"two")?;
            bail!("database is locked")
        });
        assert_eq!(result.unwrap(), 1);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([{"a": 1}, "two",{"error":"database is locked"}])
        );
        assert!(out.ends_with(b"]\n"));

        let mut empty = Vec::new();
        write_array(&mut empty, |_| Ok(())).unwrap();
        assert_eq!(empty, b"[]\n");
    }
}
