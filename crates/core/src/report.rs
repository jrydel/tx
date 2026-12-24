//! Analyses written by the user's own agent (MCP flow), and the markdown digest of results.

use crate::captions::fmt_time;
use crate::db::{self, Video};
use crate::history::{self, NewDigest};
use anyhow::{Result, bail};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Deserialize, Serialize)]
pub struct Takeaway {
    /// Where it's said, "mm:ss" or "h:mm:ss".
    pub at: Option<String>,
    pub text: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Watch {
    /// skip | skim | watch
    pub advice: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub reason: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AgentAnalysis {
    pub relevance: i64,
    pub verdict: String,
    pub tldr: String,
    pub takeaways: Vec<Takeaway>,
    pub watch: Watch,
}

/// "[12:34]" from "12:34", "[12:34]" or "1:02:03"; None if it isn't a timestamp.
fn stamp(t: &str) -> Option<String> {
    let t = t
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim();
    let parts: Vec<&str> = t.split(':').collect();
    let ok = (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    ok.then(|| format!("[{t}]"))
}

/// Markdown in the shape the app renders: TL;DR, takeaways ending in [mm:ss], worth watching.
pub fn compose(a: &AgentAnalysis) -> Result<String> {
    if !(0..=5).contains(&a.relevance) {
        bail!("relevance must be 0-5");
    }
    let advice = match a.watch.advice.trim().to_lowercase().as_str() {
        "skip" => "skip".to_string(),
        "watch" | "watch fully" => "watch fully".to_string(),
        "skim" => match (
            a.watch.from.as_deref().and_then(stamp),
            a.watch.to.as_deref().and_then(stamp),
        ) {
            (Some(f), Some(t)) => format!("skim {f}–{t}"),
            _ => "skim".to_string(),
        },
        other => bail!("watch.advice must be skip, skim or watch, not {other:?}"),
    };
    let mut md = format!("## TL;DR\n{}\n## Takeaways for you\n", a.tldr.trim());
    for t in &a.takeaways {
        match t.at.as_deref().and_then(stamp) {
            Some(s) => md.push_str(&format!("- {} {s}\n", t.text.trim())),
            None => md.push_str(&format!("- {}\n", t.text.trim())),
        }
    }
    md.push_str(&format!(
        "## Worth watching?\n{advice} — {}\n",
        a.watch.reason.trim()
    ));
    Ok(md)
}

/// Text of one `## Heading` section of an analysis.
pub fn section<'a>(analysis: &'a str, heading: &str) -> &'a str {
    let Some(start) = analysis.lines().position(|l| {
        l.trim_start_matches('#')
            .trim()
            .eq_ignore_ascii_case(heading)
    }) else {
        return "";
    };
    let offset: usize = analysis.lines().take(start + 1).map(|l| l.len() + 1).sum();
    let rest = analysis.get(offset.min(analysis.len())..).unwrap_or("");
    let end = rest.find("\n#").map(|i| i + 1).unwrap_or(rest.len());
    rest[..end].trim()
}

/// Seconds from "mm:ss", "h:mm:ss" or "[mm:ss]".
pub fn seconds(t: &str) -> Option<u64> {
    let t = stamp(t)?;
    t.trim_matches(|c| c == '[' || c == ']')
        .split(':')
        .try_fold(0u64, |acc, p| Some(acc * 60 + p.parse::<u64>().ok()?))
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Point {
    pub text: String,
    /// "mm:ss" where it's said.
    pub at: Option<String>,
}

/// An analysis written by `compose`, split back into its parts for display.
#[derive(Debug, Serialize, PartialEq)]
pub struct Parts {
    pub tldr: String,
    pub takeaways: Vec<Point>,
    /// skip | skim | watch
    pub advice: String,
    /// "mm:ss" where the part worth skimming starts.
    pub skim_from: Option<String>,
    pub skim_to: Option<String>,
    pub reason: String,
}

pub fn parts(analysis: &str) -> Parts {
    let takeaways = section(analysis, "Takeaways for you")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .map(|l| match l.rsplit_once(" [") {
            Some((text, s)) if s.ends_with(']') && stamp(s).is_some() => Point {
                text: text.trim().to_string(),
                at: Some(s.trim_end_matches(']').to_string()),
            },
            _ => Point {
                text: l.trim().to_string(),
                at: None,
            },
        })
        .collect();
    let watch = section(analysis, "Worth watching?");
    let (label, reason) = watch.split_once(" — ").unwrap_or((watch, ""));
    let advice = label.split_whitespace().next().unwrap_or("").to_lowercase();
    let mut range = label
        .split(['[', ']'])
        .filter(|s| stamp(s).is_some())
        .map(str::to_string);
    Parts {
        tldr: section(analysis, "TL;DR").to_string(),
        takeaways,
        skim_from: range.next(),
        skim_to: range.next(),
        advice,
        reason: reason.trim().to_string(),
    }
}

pub fn digest_dir(conn: &Connection) -> Result<PathBuf> {
    Ok(match db::get_value(conn, "digest_dir")? {
        Some(d) if !d.trim().is_empty() => PathBuf::from(d.trim()),
        _ => crate::paths::data_dir().join("digests"),
    })
}

fn entry(v: &Video, full: bool) -> String {
    let score = v
        .relevance
        .map(|r| format!("{r}/5"))
        .unwrap_or_else(|| "?/5".into());
    let length = v
        .duration
        .map(|d| format!(" ({})", fmt_time(d)))
        .unwrap_or_default();
    if !full {
        return format!(
            "- {score} [{}]({}) — {}{length}: {}\n",
            v.title,
            v.url,
            v.channel,
            v.verdict.as_deref().unwrap_or("")
        );
    }
    let a = v.analysis.as_deref().unwrap_or("");
    let mut s = format!(
        "## {score} · {}\n{}{length} · {}\n\n",
        v.title, v.channel, v.url
    );
    if let Some(verdict) = v.verdict.as_deref().filter(|x| !x.is_empty()) {
        s.push_str(&format!("**{verdict}**\n\n"));
    }
    for (heading, label) in [
        ("TL;DR", ""),
        ("Takeaways for you", ""),
        ("Worth watching?", "Worth watching: "),
    ] {
        let body = section(a, heading);
        if !body.is_empty() {
            s.push_str(&format!("{label}{body}\n\n"));
        }
    }
    s
}

#[derive(Serialize)]
pub struct Digest {
    pub path: Option<PathBuf>,
    pub markdown: String,
    pub worth: usize,
    pub total: usize,
}

/// Everything analyzed since the previous digest: stored in the history and written as one
/// markdown file, or neither when the file can't be written.
pub fn write_digest(conn: &Connection) -> Result<Digest> {
    let since = db::get_value(conn, "digest_at")?;
    let min = db::get_settings(conn)?.notify_min as i64;
    let videos = db::analyzed(conn, since.as_deref(), 0, 200)?;
    let (worth, rest): (Vec<&Video>, Vec<&Video>) =
        videos.iter().partition(|v| v.relevance.unwrap_or(0) >= min);
    let date = chrono::Local::now();
    let mut md = format!("# tx digest · {}\n\n", date.format("%Y-%m-%d %H:%M"));
    if videos.is_empty() {
        md.push_str("No new videos analyzed since the last digest.\n");
        return Ok(Digest {
            path: None,
            markdown: md,
            worth: 0,
            total: 0,
        });
    }
    md.push_str(&format!(
        "{} new video(s) analyzed, {} worth your time (score {min}+).\n\n",
        videos.len(),
        worth.len()
    ));
    if let Some(l) = db::learned(conn)? {
        md.push_str(&format!(
            "Scored for your profile, including what tx learned from your coding-agent sessions (updated {}).\n\n",
            l.at.get(..10).unwrap_or(&l.at)
        ));
    }
    for v in &worth {
        md.push_str(&entry(v, true));
    }
    if !rest.is_empty() {
        md.push_str("## Also analyzed\n");
        for v in &rest {
            md.push_str(&entry(v, false));
        }
    }
    let dir = digest_dir(conn)?;
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("tx-{}.md", date.format("%Y-%m-%d-%H%M")));
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    history::add_digest(
        &tx,
        &NewDigest {
            kind: history::DIGEST,
            title: md
                .lines()
                .next()
                .unwrap_or_default()
                .trim_start_matches("# "),
            channel: None,
            markdown: &md,
            worth: worth.len(),
            total: videos.len(),
            path: Some(&path),
            created_at: None,
        },
    )?;
    db::set_value(&tx, "digest_at", &db::now())?;
    std::fs::write(&path, &md)?;
    tx.commit()?;
    Ok(Digest {
        path: Some(path),
        markdown: md,
        worth: worth.len(),
        total: videos.len(),
    })
}

/// A `tx channel` report with the analyses behind it: stored in the history and written to the
/// digest folder as `channel-<name>-<date>.md`, or neither when the file can't be written.
pub fn write_channel_report(
    conn: &Connection,
    name: &str,
    report: &str,
    analyses: &str,
) -> Result<PathBuf> {
    let dir = digest_dir(conn)?;
    std::fs::create_dir_all(&dir)?;
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let path = dir.join(format!(
        "channel-{slug}-{}.md",
        chrono::Local::now().format("%Y-%m-%d")
    ));
    let md = format!("{}\n\n---\n\n## The analyses{analyses}", report.trim());
    let title = md
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches('#')
        .trim();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    history::add_digest(
        &tx,
        &NewDigest {
            kind: history::CHANNEL,
            title: if title.is_empty() { name } else { title },
            channel: Some(name),
            markdown: &md,
            worth: 0,
            total: analyses.matches("\n### ").count(),
            path: Some(&path),
            created_at: None,
        },
    )?;
    std::fs::write(&path, &md)?;
    tx.commit()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_digest_dir(conn: &Connection) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        db::set_value(conn, "digest_dir", dir.path().to_str().unwrap()).unwrap();
        dir
    }

    fn analyzed(conn: &Connection, id: &str, relevance: i64, at: &str) {
        db::upsert_channel(conn, "UC1", "One").unwrap();
        conn.execute(
            "INSERT INTO videos(id, channel_id, title, url, published, status, relevance, verdict, analysis, analyzed_at) \
             VALUES(?1, 'UC1', ?1, 'u', '2026-01-01', 'done', ?2, 'fits', '## TL;DR\nx', ?3)",
            rusqlite::params![id, relevance, at],
        )
        .unwrap();
    }

    #[test]
    fn each_digest_and_channel_report_is_kept_in_history_and_exported() {
        let conn = db::memory();
        let dir = with_digest_dir(&conn);
        analyzed(&conn, "a", 4, "2026-02-01T00:00:00+00:00");
        analyzed(&conn, "b", 1, "2026-02-01T00:00:01+00:00");

        let first = write_digest(&conn).unwrap();
        let path = first.path.clone().unwrap();
        assert_eq!((first.worth, first.total), (1, 2));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first.markdown);

        // Nothing new: no digest, no file, no history entry.
        let none = write_digest(&conn).unwrap();
        assert!(none.path.is_none());
        assert_eq!(history::digests(&conn, 10).unwrap().len(), 1);

        conn.execute(
            "UPDATE settings SET value = '2026-01-01T00:00:00+00:00' WHERE key = 'digest_at'",
            [],
        )
        .unwrap();
        analyzed(&conn, "c", 5, "2026-03-01T00:00:00+00:00");
        let second = write_digest(&conn).unwrap();
        assert_eq!(second.total, 3, "everything since the reset point");

        let report = write_channel_report(
            &conn,
            "T3 Chat!",
            "# T3 Chat!, for you\n**Worth following?** yes",
            "\n### One (u)\n### Two (u)\n",
        )
        .unwrap();
        assert!(
            report
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("channel-t3-chat-")
        );
        assert_eq!(report.parent().unwrap(), dir.path());

        let all = history::digests(&conn, 10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].kind, history::CHANNEL, "newest first");
        assert_eq!(
            (
                all[0].channel.as_deref(),
                all[0].title.as_str(),
                all[0].total
            ),
            (Some("T3 Chat!"), "T3 Chat!, for you", 2)
        );
        assert_eq!(std::fs::read_to_string(&report).unwrap(), all[0].markdown);
        assert!(all[0].markdown.contains("\n## The analyses\n### One (u)"));
        assert_eq!(all[1].total, 3);
        assert_eq!(all[2].total, 2);
        assert!(all[2].title.starts_with("tx digest · "));
        assert_eq!(all[2].markdown, first.markdown);

        // What was just written is already in the history, so importing the folder adds nothing.
        assert_eq!(history::import_dir(&conn, dir.path()).unwrap(), 0);
    }

    #[test]
    fn a_digest_that_cant_be_exported_is_not_stored() {
        let conn = db::memory();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("occupied");
        std::fs::write(&file, "").unwrap();
        db::set_value(&conn, "digest_dir", file.to_str().unwrap()).unwrap();
        analyzed(&conn, "a", 4, "2026-02-01T00:00:00+00:00");
        assert!(write_digest(&conn).is_err());
        assert!(history::digests(&conn, 10).unwrap().is_empty());
        assert!(
            db::get_value(&conn, "digest_at").unwrap().is_none(),
            "retried next time"
        );
    }

    fn analysis(advice: &str) -> AgentAnalysis {
        AgentAnalysis {
            relevance: 4,
            verdict: "Concrete eval tips".into(),
            tldr: "He tests models.".into(),
            takeaways: vec![
                Takeaway {
                    at: Some("04:25".into()),
                    text: "Check real token cost".into(),
                },
                Takeaway {
                    at: Some("[1:02:03]".into()),
                    text: "Late point".into(),
                },
                Takeaway {
                    at: Some("soon".into()),
                    text: "No time".into(),
                },
            ],
            watch: Watch {
                advice: advice.into(),
                from: Some("22:03".into()),
                to: Some("33:19".into()),
                reason: "the audits".into(),
            },
        }
    }

    #[test]
    fn composes_markdown_the_app_parses() {
        let md = compose(&analysis("skim")).unwrap();
        assert!(md.starts_with("## TL;DR\nHe tests models.\n## Takeaways for you\n"));
        assert!(
            md.contains("- Check real token cost [04:25]\n- Late point [1:02:03]\n- No time\n")
        );
        assert!(md.ends_with("## Worth watching?\nskim [22:03]–[33:19] — the audits\n"));
        assert_eq!(section(&md, "TL;DR"), "He tests models.");
        assert_eq!(
            section(&md, "Worth watching?"),
            "skim [22:03]–[33:19] — the audits"
        );
    }

    #[test]
    fn parts_round_trip_what_compose_wrote() {
        let p = parts(&compose(&analysis("skim")).unwrap());
        assert_eq!(p.tldr, "He tests models.");
        assert_eq!(
            p.takeaways,
            vec![
                Point {
                    text: "Check real token cost".into(),
                    at: Some("04:25".into())
                },
                Point {
                    text: "Late point".into(),
                    at: Some("1:02:03".into())
                },
                Point {
                    text: "No time".into(),
                    at: None
                },
            ]
        );
        assert_eq!(
            (
                p.advice.as_str(),
                p.skim_from.as_deref(),
                p.skim_to.as_deref(),
                p.reason.as_str()
            ),
            ("skim", Some("22:03"), Some("33:19"), "the audits")
        );
        let w = parts(&compose(&analysis("watch")).unwrap());
        assert_eq!((w.advice.as_str(), w.skim_from), ("watch", None));
        assert_eq!(seconds("1:02:03"), Some(3723));
        assert_eq!(seconds("[04:25]"), Some(265));
        assert_eq!(seconds("soon"), None);
    }

    #[test]
    fn rejects_unknown_advice_and_bad_scores() {
        assert!(compose(&analysis("maybe")).is_err());
        let mut a = analysis("watch");
        a.relevance = 7;
        assert!(compose(&a).is_err());
    }
}
