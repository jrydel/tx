//! What tx remembers over time, in SQLite: every analysis a video got (which agent wrote it, and
//! when) and every digest and channel report. `videos` keeps the latest analysis for the feed;
//! the rows here are the history behind it.

use crate::db;
use crate::report::{self, AgentAnalysis};
use anyhow::Result;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS analyses (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    video_id   TEXT NOT NULL REFERENCES videos(id) ON DELETE CASCADE, -- a followed video, or a saved link
    created_at TEXT NOT NULL,
    model      TEXT NOT NULL,              -- who wrote it: claude, codex, mcp, legacy (before history)
    relevance  INTEGER,
    verdict    TEXT,
    analysis   TEXT NOT NULL,              -- markdown
    duration   REAL
);
CREATE INDEX IF NOT EXISTS analyses_video ON analyses(video_id, created_at DESC, id DESC);
CREATE TABLE IF NOT EXISTS digests (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    kind       TEXT NOT NULL,              -- digest | channel
    title      TEXT NOT NULL,
    channel    TEXT,                       -- channel reports: the channel's name
    created_at TEXT NOT NULL,
    markdown   TEXT NOT NULL,
    worth      INTEGER NOT NULL DEFAULT 0, -- digests: analyzed videos scoring the notify minimum or more
    total      INTEGER NOT NULL DEFAULT 0, -- digests: videos in it; channel reports: analyses in it
    path       TEXT                        -- the markdown export, when it was written to a file
);
CREATE INDEX IF NOT EXISTS digests_created ON digests(created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS digests_path ON digests(path);
";

/// `digests.kind` of the digest of what was analyzed since the previous one.
pub const DIGEST: &str = "digest";
/// `digests.kind` of a `tx channel` report.
pub const CHANNEL: &str = "channel";

/// Setting set once the analyses that predate this table were copied into it.
const BACKFILLED: &str = "analyses_backfilled";
/// Setting with the digest folders whose markdown files were imported.
const IMPORTED: &str = "digests_imported";
/// `analyses.model` of an analysis from before history was kept.
const LEGACY: &str = "legacy";

/// Creates the tables, and the first time copies each `videos.analysis` in as a history row.
/// Safe to run on every connect, from several processes at once.
pub fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    if db::get_value(conn, BACKFILLED)?.is_some() {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if db::get_value(&tx, BACKFILLED)?.is_none() {
        let now = db::now();
        tx.execute(
            "INSERT INTO analyses(video_id, created_at, model, relevance, verdict, analysis, duration) \
             SELECT id, COALESCE(analyzed_at, ?1), ?2, relevance, verdict, analysis, duration FROM videos v \
             WHERE COALESCE(analysis, '') != '' AND NOT EXISTS (SELECT 1 FROM analyses a WHERE a.video_id = v.id)",
            params![now, LEGACY],
        )?;
        db::set_value(&tx, BACKFILLED, &now)?;
    }
    tx.commit()?;
    Ok(())
}

/// One analysis to record.
pub struct Entry<'a> {
    pub relevance: i64,
    pub verdict: &'a str,
    /// Markdown, as `report::compose` writes it.
    pub analysis: &'a str,
    pub duration: Option<f64>,
    /// The agent or model that wrote it.
    pub model: &'a str,
}

/// The agent behind a command, as `analyses.model` records it: `claude`, or `codex:gpt-5` when
/// the command names a model (`--model`/`-m`).
pub fn model_label(program: &Path, args: &[String]) -> String {
    let name = program
        .file_stem()
        .map_or_else(|| "agent".into(), |s| s.to_string_lossy().into_owned());
    match args
        .iter()
        .position(|a| a == "--model" || a == "-m")
        .and_then(|i| args.get(i + 1).map(String::as_str))
        .or_else(|| args.iter().find_map(|a| a.strip_prefix("--model=")))
    {
        Some(model) if !model.is_empty() => format!("{name}:{model}"),
        _ => name,
    }
}

/// A new analysis of a video tx knows (followed, or a link whose transcript it stored): it
/// becomes the video's latest and joins the history, or neither happens. False if the video is
/// unknown.
pub fn record(conn: &Connection, id: &str, e: &Entry) -> Result<bool> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (relevance, at) = (e.relevance.clamp(0, 5), db::now());
    let known = tx.execute(
        "UPDATE videos SET status = 'done', relevance = ?1, verdict = ?2, analysis = ?3, \
         duration = COALESCE(?4, duration), error = NULL, analyzed_at = ?5 WHERE id = ?6",
        params![relevance, e.verdict, e.analysis, e.duration, at, id],
    )? == 1;
    if !known {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO analyses(video_id, created_at, model, relevance, verdict, analysis, duration) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id, at, e.model, relevance, e.verdict, e.analysis, e.duration
        ],
    )?;
    tx.commit()?;
    Ok(true)
}

/// An agent's analysis of a video: composed as markdown, then recorded as in `record`
/// (`model` is the agent that wrote it, see `model_label`). Errors, storing nothing, when the
/// analysis can't be written as markdown.
pub fn save(
    conn: &Connection,
    id: &str,
    a: &AgentAnalysis,
    duration: Option<f64>,
    model: &str,
) -> Result<bool> {
    let md = report::compose(a)?;
    record(
        conn,
        id,
        &Entry {
            relevance: a.relevance,
            verdict: a.verdict.trim(),
            analysis: &md,
            duration,
            model,
        },
    )
}

/// One analysis of a video, as it was written.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Analysis {
    pub id: i64,
    pub video_id: String,
    /// RFC 3339.
    pub created_at: String,
    /// The agent that wrote it: `claude`, `codex`, `mcp`, or `legacy` for one from before history.
    pub model: String,
    pub relevance: Option<i64>,
    pub verdict: Option<String>,
    pub analysis: String,
    pub duration: Option<f64>,
}

/// Every analysis of a video, newest first.
pub fn analyses(conn: &Connection, id: &str) -> Result<Vec<Analysis>> {
    Ok(conn
        .prepare(
            "SELECT id, video_id, created_at, model, relevance, verdict, analysis, duration \
             FROM analyses WHERE video_id = ?1 ORDER BY created_at DESC, id DESC",
        )?
        .query_map(params![id], |r| {
            Ok(Analysis {
                id: r.get(0)?,
                video_id: r.get(1)?,
                created_at: r.get(2)?,
                model: r.get(3)?,
                relevance: r.get(4)?,
                verdict: r.get(5)?,
                analysis: r.get(6)?,
                duration: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// A digest or channel report to store.
pub struct NewDigest<'a> {
    /// `DIGEST` or `CHANNEL`.
    pub kind: &'a str,
    pub title: &'a str,
    pub channel: Option<&'a str>,
    pub markdown: &'a str,
    pub worth: usize,
    pub total: usize,
    /// Its markdown export.
    pub path: Option<&'a Path>,
    /// RFC 3339; now when `None`.
    pub created_at: Option<&'a str>,
}

/// A digest or channel report as stored.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StoredDigest {
    pub id: i64,
    /// `digest` or `channel`.
    pub kind: String,
    pub title: String,
    pub channel: Option<String>,
    /// RFC 3339.
    pub created_at: String,
    pub markdown: String,
    pub worth: i64,
    pub total: i64,
    /// Where its markdown export is, if it was written to a file.
    pub path: Option<String>,
}

/// A path as `add_digest` and the import key it: the folder resolved, so two spellings of one
/// file match.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => dir
            .canonicalize()
            .map_or_else(|_| path.into(), |d| d.join(name)),
        _ => path.into(),
    }
}

/// Stores a digest or report, returning its id.
pub fn add_digest(conn: &Connection, d: &NewDigest) -> Result<i64> {
    conn.execute(
        "INSERT INTO digests(kind, title, channel, created_at, markdown, worth, total, path) \
         VALUES(?1, ?2, ?3, COALESCE(?4, ?5), ?6, ?7, ?8, ?9)",
        params![
            d.kind,
            d.title,
            d.channel,
            d.created_at,
            db::now(),
            d.markdown,
            d.worth as i64,
            d.total as i64,
            d.path.map(|p| canonical(p).to_string_lossy().into_owned()),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Stored digests and channel reports, newest first.
pub fn digests(conn: &Connection, limit: i64) -> Result<Vec<StoredDigest>> {
    Ok(conn
        .prepare(
            "SELECT id, kind, title, channel, created_at, markdown, worth, total, path \
             FROM digests ORDER BY created_at DESC, id DESC LIMIT ?1",
        )?
        .query_map(params![limit], |r| {
            Ok(StoredDigest {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                channel: r.get(3)?,
                created_at: r.get(4)?,
                markdown: r.get(5)?,
                worth: r.get(6)?,
                total: r.get(7)?,
                path: r.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

struct Found {
    kind: &'static str,
    title: String,
    channel: Option<String>,
    created_at: String,
    worth: usize,
    total: usize,
}

static COUNTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+) new video\(s\) analyzed, (\d+) worth").unwrap());

fn utc(local: NaiveDateTime) -> Option<String> {
    Local.from_local_datetime(&local).earliest().map(|d| {
        d.with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
    })
}

/// Whether a file's name is one tx gives its digests and channel reports.
fn export_name(name: &str) -> bool {
    name.ends_with(".md") && (name.starts_with("tx-") || name.starts_with("channel-"))
}

/// Whether the file `name` with this text is a digest or channel report tx wrote, and what it
/// says. Anything else in the folder is someone else's.
fn recognize(name: &str, text: &str, modified: Option<DateTime<Utc>>) -> Option<Found> {
    let stem = name.strip_suffix(".md")?;
    let first = text.lines().next().unwrap_or_default().trim();
    let title = first.trim_start_matches('#').trim().to_string();
    if let Some(when) = stem.strip_prefix("tx-")
        && first.starts_with("# tx digest")
    {
        let counts = COUNTS.captures(text);
        let n =
            |i: usize| -> usize { counts.as_ref().and_then(|c| c[i].parse().ok()).unwrap_or(0) };
        return Some(Found {
            kind: DIGEST,
            title,
            channel: None,
            created_at: utc(NaiveDateTime::parse_from_str(when, "%Y-%m-%d-%H%M").ok()?)?,
            worth: n(2),
            total: n(1),
        });
    }
    let rest = stem.strip_prefix("channel-")?;
    let (slug, date) = rest.split_at(
        rest.len()
            .checked_sub(10)
            .filter(|&i| rest.is_char_boundary(i))?,
    );
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    if !slug.ends_with('-') || !text.contains("\n## The analyses") {
        return None;
    }
    let local = modified
        .map(|m| m.with_timezone(&Local).naive_local())
        .filter(|m| m.date() == day)
        .unwrap_or_else(|| day.and_hms_opt(0, 0, 0).unwrap());
    let channel = title.strip_suffix(", for you").map_or_else(
        || slug.trim_end_matches('-').replace('-', " "),
        str::to_string,
    );
    Some(Found {
        kind: CHANNEL,
        title,
        channel: Some(channel),
        created_at: utc(local)?,
        worth: 0,
        total: text.matches("\n### ").count(),
    })
}

/// Stores the digests and channel reports tx wrote as markdown files in `dir`; files already
/// stored (by path) and files tx didn't write are left alone. Returns how many were added.
pub fn import_dir(conn: &Connection, dir: &Path) -> Result<usize> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Ok(0);
    };
    let mut files: Vec<_> = read.filter_map(|e| e.ok()).collect();
    files.sort_by_key(|e| e.file_name());
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut added = 0;
    for file in files {
        // Judge by name and type before reading anything: the folder is the user's, and holds
        // their own files, folders, links and pipes too.
        let (name, path) = (file.file_name(), file.path());
        let Some(name) = name.to_str().filter(|n| export_name(n)) else {
            continue;
        };
        if !file.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let modified = file
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .map(DateTime::<Utc>::from);
        let Some(f) = recognize(name, &text, modified) else {
            continue;
        };
        let key = canonical(&path).to_string_lossy().into_owned();
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM digests WHERE path = ?1)",
            params![key],
            |r| r.get(0),
        )? {
            continue;
        }
        add_digest(
            &tx,
            &NewDigest {
                kind: f.kind,
                title: &f.title,
                channel: f.channel.as_deref(),
                markdown: &text,
                worth: f.worth,
                total: f.total,
                path: Some(&path),
                created_at: Some(&f.created_at),
            },
        )?;
        added += 1;
    }
    tx.commit()?;
    Ok(added)
}

/// Imports the digest and channel-report files already written to tx's data folder and the
/// configured digest folder. Once per set of folders: it runs again when the digest folder
/// changes, and `import_dir` runs it for one folder at any time. Returns how many were added.
pub fn import_digests(conn: &Connection) -> Result<usize> {
    let mut dirs = vec![
        crate::paths::data_dir().join("digests"),
        report::digest_dir(conn)?,
    ];
    for d in &mut dirs {
        if let Ok(c) = d.canonicalize() {
            *d = c;
        }
    }
    dirs.dedup();
    let key = dirs
        .iter()
        .map(|d| d.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\n");
    if db::get_value(conn, IMPORTED)?.as_deref() == Some(key.as_str()) {
        return Ok(0);
    }
    let mut added = 0;
    for dir in &dirs {
        added += import_dir(conn, dir)?;
    }
    db::set_value(conn, IMPORTED, &key)?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Takeaway, Watch};

    fn video(conn: &Connection, id: &str, analysis: Option<&str>, at: Option<&str>) {
        db::upsert_channel(conn, "UC1", "One").unwrap();
        conn.execute(
            "INSERT INTO videos(id, channel_id, title, url, published, status, relevance, verdict, analysis, analyzed_at, duration) \
             VALUES(?1, 'UC1', ?1, 'u', '2026-01-01', ?2, 3, 'ok', ?3, ?4, 90)",
            params![id, if analysis.is_some() { "done" } else { "queued" }, analysis, at],
        )
        .unwrap();
    }

    fn answer(relevance: i64, advice: &str) -> AgentAnalysis {
        AgentAnalysis {
            relevance,
            verdict: " Useful ".into(),
            tldr: "He tests models.".into(),
            takeaways: vec![Takeaway {
                at: Some("04:25".into()),
                text: "Check real token cost".into(),
            }],
            watch: Watch {
                advice: advice.into(),
                from: None,
                to: None,
                reason: "the audits".into(),
            },
        }
    }

    #[test]
    fn analyses_from_before_history_are_copied_in_once() {
        let conn = db::memory_core();
        video(
            &conn,
            "a",
            Some("## TL;DR\nold"),
            Some("2026-02-03T04:05:06+00:00"),
        );
        video(&conn, "b", Some("## TL;DR\nundated"), None);
        video(&conn, "c", None, None);
        video(&conn, "d", Some(""), None);
        init(&conn).unwrap();

        let a = analyses(&conn, "a").unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(
            (
                a[0].model.as_str(),
                a[0].created_at.as_str(),
                a[0].analysis.as_str()
            ),
            ("legacy", "2026-02-03T04:05:06+00:00", "## TL;DR\nold")
        );
        assert_eq!((a[0].relevance, a[0].duration), (Some(3), Some(90.0)));
        assert_eq!(analyses(&conn, "b").unwrap().len(), 1);
        assert!(analyses(&conn, "c").unwrap().is_empty(), "never analyzed");
        assert!(analyses(&conn, "d").unwrap().is_empty(), "blank analysis");

        // A second start copies nothing, not even what an older tx has written since.
        conn.execute("UPDATE videos SET analysis = 'newer' WHERE id = 'a'", [])
            .unwrap();
        init(&conn).unwrap();
        assert_eq!(analyses(&conn, "a").unwrap().len(), 1);
    }

    #[test]
    fn a_reanalysis_becomes_the_latest_and_keeps_the_earlier_ones() {
        let conn = db::memory_core();
        crate::library::init(&conn).unwrap();
        video(
            &conn,
            "a",
            Some("## TL;DR\nold"),
            Some("2026-02-03T04:05:06+00:00"),
        );
        init(&conn).unwrap();
        assert!(save(&conn, "a", &answer(5, "watch"), Some(120.0), "claude").unwrap());
        assert!(save(&conn, "a", &answer(2, "skip"), None, "codex").unwrap());

        let all = analyses(&conn, "a").unwrap();
        let by: Vec<&str> = all.iter().map(|x| x.model.as_str()).collect();
        assert_eq!(by, ["codex", "claude", "legacy"], "newest first");
        assert_eq!(
            (all[1].relevance, all[1].verdict.as_deref()),
            (Some(5), Some("Useful"))
        );
        assert_eq!(all[1].duration, Some(120.0));

        let latest = db::video(&conn, "a").unwrap().unwrap();
        assert_eq!(latest.relevance, Some(2));
        assert_eq!(latest.analysis.as_deref(), Some(all[0].analysis.as_str()));
        assert_eq!(
            latest.duration,
            Some(120.0),
            "a missing length keeps the known one"
        );
        assert_eq!(latest.status, "done");

        assert!(!save(&conn, "nope", &answer(3, "watch"), None, "claude").unwrap());
        assert!(analyses(&conn, "nope").unwrap().is_empty());
    }

    #[test]
    fn an_analysis_that_cant_be_written_changes_nothing() {
        let conn = db::memory();
        video(&conn, "a", None, None);
        assert!(save(&conn, "a", &answer(3, "maybe"), None, "claude").is_err());
        assert!(analyses(&conn, "a").unwrap().is_empty());
        let v = db::video(&conn, "a").unwrap().unwrap();
        assert_eq!((v.status.as_str(), v.analysis), ("queued", None));
    }

    #[test]
    fn the_mcp_path_records_history_as_mcp() {
        let conn = db::memory();
        video(&conn, "a", None, None);
        assert!(db::save_analysis(&conn, "a", 4, "fits", "## TL;DR\nx", Some(60.0)).unwrap());
        assert!(!db::save_analysis(&conn, "nope", 4, "fits", "x", None).unwrap());
        let a = analyses(&conn, "a").unwrap();
        assert_eq!((a.len(), a[0].model.as_str()), (1, "mcp"));
        assert!(analyses(&conn, "nope").unwrap().is_empty());
    }

    #[test]
    fn the_agent_is_named_with_its_model_when_the_command_picks_one() {
        let p = Path::new("/usr/bin/claude");
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(model_label(p, &args(&["-p"])), "claude");
        assert_eq!(
            model_label(p, &args(&["-p", "--model", "opus"])),
            "claude:opus"
        );
        assert_eq!(
            model_label(Path::new("codex.exe"), &args(&["exec", "-m", "gpt-5"])),
            "codex:gpt-5"
        );
        assert_eq!(model_label(p, &args(&["--model=sonnet"])), "claude:sonnet");
        assert_eq!(model_label(p, &args(&["--model"])), "claude");
        assert_eq!(model_label(Path::new(""), &[]), "agent");
    }

    fn write_export(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).unwrap();
    }

    const DIGEST_MD: &str = "# tx digest · 2026-10-27 12:30\n\n3 new video(s) analyzed, 1 worth your time (score 3+).\n\n## 4/5 · A\n";
    const CHANNEL_MD: &str = "# T3 Chat, for you\n\n**Worth following?** yes\n\n---\n\n## The analyses\n### One (u)\n### Two (u)\n";

    #[test]
    fn digest_files_import_once_and_only_the_ones_tx_wrote() {
        let conn = db::memory();
        let dir = tempfile::tempdir().unwrap();
        write_export(dir.path(), "tx-2026-10-27-1230.md", DIGEST_MD);
        write_export(dir.path(), "channel-t3-chat-2026-10-28.md", CHANNEL_MD);
        write_export(dir.path(), "notes.md", "# my notes");
        write_export(dir.path(), "tx-2026-10-27-1230-copy.md", DIGEST_MD);
        write_export(dir.path(), "tx-2026-10-29-0900.md", "# something else");
        write_export(dir.path(), "channel-recipes-2026-10-28.md", "# Recipes\n");

        assert_eq!(import_dir(&conn, dir.path()).unwrap(), 2);
        assert_eq!(import_dir(&conn, dir.path()).unwrap(), 0, "idempotent");

        let got = digests(&conn, 10).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[0].kind.as_str(), got[0].channel.as_deref()),
            (CHANNEL, Some("T3 Chat"))
        );
        assert_eq!((got[0].worth, got[0].total), (0, 2));
        assert!(got[0].created_at.starts_with("2026-10-2"));
        assert_eq!(
            (got[1].kind.as_str(), got[1].title.as_str()),
            (DIGEST, "tx digest · 2026-10-27 12:30")
        );
        assert_eq!((got[1].worth, got[1].total), (1, 3));
        assert_eq!(got[1].markdown, DIGEST_MD);
        assert!(
            got[1]
                .path
                .as_deref()
                .is_some_and(|p| p.ends_with("tx-2026-10-27-1230.md"))
        );
        assert_eq!(digests(&conn, 1).unwrap().len(), 1);
    }

    #[test]
    fn import_reads_only_regular_files_named_like_exports() {
        let conn = db::memory();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("tx-2026-10-27-1230.md")).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        write_export(elsewhere.path(), "real.md", DIGEST_MD);
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            elsewhere.path().join("real.md"),
            dir.path().join("tx-2026-10-28-0900.md"),
        )
        .unwrap();
        write_export(dir.path(), "my-tx-2026-10-29-0900.md", DIGEST_MD);
        assert_eq!(import_dir(&conn, dir.path()).unwrap(), 0);
        assert!(digests(&conn, 10).unwrap().is_empty());
    }

    #[test]
    fn deleting_a_video_deletes_its_history() {
        let conn = db::memory();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        video(&conn, "a", None, None);
        assert!(save(&conn, "a", &answer(3, "watch"), None, "claude").unwrap());
        conn.execute("DELETE FROM videos WHERE id = 'a'", [])
            .unwrap();
        assert!(analyses(&conn, "a").unwrap().is_empty());
    }

    #[test]
    fn a_digest_written_by_tx_is_not_imported_again() {
        let conn = db::memory();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tx-2026-10-27-1230.md");
        std::fs::write(&path, DIGEST_MD).unwrap();
        add_digest(
            &conn,
            &NewDigest {
                kind: DIGEST,
                title: "tx digest",
                channel: None,
                markdown: DIGEST_MD,
                worth: 1,
                total: 3,
                path: Some(&path),
                created_at: None,
            },
        )
        .unwrap();
        assert_eq!(import_dir(&conn, dir.path()).unwrap(), 0);
        assert_eq!(digests(&conn, 10).unwrap().len(), 1);
    }
}
