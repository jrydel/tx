//! `tx sync`: keep a local copy of what the followed YouTube channels published. Reads each channel's
//! newest uploads and stores their captions in the transcript library, so everything after it (search,
//! digests, `tx run`) works from the database. Never calls a model, never transcribes audio and never
//! queues a backlog: videos from before following are recorded as `skipped`, and only an upload dated
//! after the channel was followed is queued for the next explicit `tx run`.

use crate::db::Db;
use crate::feeds::{self, FEED_WINDOW, initial_status};
use crate::{library, ytdlp};
use anyhow::{Result, bail};
use futures_util::{StreamExt, stream};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::HashSet;

/// Channels read at once; each reading is one yt-dlp listing and one feed request.
const CHANNELS_AT_ONCE: usize = 4;
/// Caption downloads at once; each is a yt-dlp run against YouTube.
const CAPTIONS_AT_ONCE: usize = 4;
/// Date lookups that may fail in a row before `fill_dates` stops: YouTube is blocking or offline.
const MAX_FAILED_LOOKUPS: usize = 5;
/// Failures listed in the summary before the rest are only counted.
const MAX_ERRORS: usize = 20;

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    /// Followed channels whose newest uploads could be read.
    pub channels: usize,
    /// Videos new to tx.
    pub added: usize,
    /// Captions saved to the library this run.
    pub downloaded: usize,
    /// Videos without captions on YouTube; tried again on the next sync.
    pub missing: usize,
    /// Channels that couldn't be read, captions that failed to download or save: what to look at.
    pub errors: Vec<String>,
}

struct Followed {
    id: String,
    title: String,
    since: Option<String>,
    checked_at: Option<String>,
    subtitle: Option<String>,
}

/// Whether a stored upload is already known, still to be stored, or can't be placed yet.
#[derive(Debug, PartialEq)]
enum Standing {
    Known,
    /// Not stored yet, with the status it starts in.
    New(&'static str),
    /// New but its date is unavailable, so whether it predates following is unknown; stored on a
    /// later sync, when the date can be read.
    Undated,
}

struct Found {
    id: String,
    title: String,
    /// RFC 3339 upload time; empty when not known (older uploads outside the feed's window).
    published: String,
    standing: Standing,
    views: Option<i64>,
    duration: Option<f64>,
}

/// Read the newest `limit` uploads of every followed YouTube channel (or just `channel`, an id or an
/// `@handle`), record new videos and save the captions the library lacks.
pub async fn collect(db: &Db, limit: usize, channel: Option<&str>) -> Result<Summary> {
    let limit = limit.max(1);
    let work: Vec<(Followed, HashSet<String>)> = {
        let conn = db.lock().unwrap();
        let mut list = followed(&conn)?;
        if let Some(wanted) = channel {
            list.retain(|c| is_channel(c, wanted));
            if list.is_empty() {
                bail!(
                    "no followed YouTube channel matches {wanted}; check list_channels for ids and handles"
                );
            }
        }
        list.into_iter()
            .map(|c| known_videos(&conn, &c.id).map(|known| (c, known)))
            .collect::<Result<_>>()?
    };

    let mut summary = Summary::default();
    let mut errors: Vec<String> = Vec::new();
    let mut found_all: Vec<Found> = Vec::new();
    let mut discovered = stream::iter(work)
        .map(|(c, known)| async move {
            let found = discover(&c, &known, limit).await;
            (c, found)
        })
        .buffer_unordered(CHANNELS_AT_ONCE);
    while let Some((c, found)) = discovered.next().await {
        let found = match found {
            Ok(f) => f,
            Err(e) => {
                errors.push(format!("{}: {e:#}", c.title));
                continue;
            }
        };
        summary.channels += 1;
        let undated = found
            .iter()
            .filter(|f| f.standing == Standing::Undated)
            .count();
        if undated > 0 {
            errors.push(format!(
                "{}: {undated} new upload(s) without a date; retried on the next sync",
                c.title
            ));
        }
        let saved = save(&db.lock().unwrap(), &c.id, &found);
        match saved {
            Ok(added) => summary.added += added,
            Err(e) => {
                errors.push(format!("{}: {e:#}", c.title));
                continue;
            }
        }
        found_all.extend(
            found
                .into_iter()
                .filter(|f| f.standing != Standing::Undated),
        );
    }

    let wanted = needing_captions(&db.lock().unwrap(), &found_all, &mut errors);
    let mut fetched = stream::iter(wanted)
        .map(|id| async move {
            let got = ytdlp::captions_only(&watch_url(&id)).await;
            (id, got)
        })
        .buffer_unordered(CAPTIONS_AT_ONCE);
    while let Some((id, got)) = fetched.next().await {
        let got = match got {
            Ok((info, captions)) => {
                // The feed lists only the newest uploads; this is the date of the older ones.
                if let Some(published) = ytdlp::upload_time(&info)
                    && let Err(e) = set_missing_date(&db.lock().unwrap(), &id, &published)
                {
                    errors.push(format!("{id}: saving the upload date: {e:#}"));
                }
                captions
            }
            Err(e) => Err(e),
        };
        match got {
            Ok(Some(t)) if !t.segs.is_empty() => {
                let conn = db.lock().unwrap();
                match library::store(&conn, &id, "captions", &t, None, None) {
                    Ok(()) => {
                        summary.downloaded += 1;
                        if let Err(e) = conn.execute(
                            "UPDATE videos SET duration = COALESCE(duration, ?1) WHERE id = ?2",
                            params![t.duration, id],
                        ) {
                            errors.push(format!("{id}: {e:#}"));
                        }
                    }
                    Err(e) => errors.push(format!("{id}: saving captions: {e:#}")),
                }
            }
            Ok(_) => summary.missing += 1,
            Err(e) => errors.push(format!("{id}: {e:#}")),
        }
    }

    if errors.len() > MAX_ERRORS {
        let more = errors.len() - MAX_ERRORS;
        errors.truncate(MAX_ERRORS);
        errors.push(format!("…and {more} more"));
    }
    summary.errors = errors;
    Ok(summary)
}

#[derive(Debug, Default, Serialize)]
pub struct Dates {
    /// Videos whose upload date was found and saved.
    pub dated: usize,
    /// Videos with a transcript that still have no date.
    pub remaining: usize,
    pub errors: Vec<String>,
}

/// Look up the upload dates that stored YouTube transcripts lack, at most `limit`, one at a time so
/// YouTube doesn't block it. Each date is saved at once, so an interrupted run continues where it
/// stopped. Statuses stay as they are: a dated old video is still not queued for analysis.
pub async fn fill_dates(db: &Db, limit: usize) -> Result<Dates> {
    let ids = undated(&db.lock().unwrap())?;
    let mut result = Dates {
        remaining: ids.len(),
        ..Dates::default()
    };
    let mut failed_in_a_row = 0;
    for id in ids.iter().take(limit) {
        match feeds::published_at(id).await {
            Ok(published) => {
                set_missing_date(&db.lock().unwrap(), id, &published)?;
                result.dated += 1;
                result.remaining -= 1;
                failed_in_a_row = 0;
            }
            Err(e) => {
                result.errors.push(format!("{id}: {e:#}"));
                failed_in_a_row += 1;
                if failed_in_a_row == MAX_FAILED_LOOKUPS {
                    result.errors.push(format!(
                        "stopped after {MAX_FAILED_LOOKUPS} failures in a row; run it again later"
                    ));
                    break;
                }
            }
        }
    }
    Ok(result)
}

/// YouTube videos with a stored transcript but no upload date.
fn undated(conn: &Connection) -> Result<Vec<String>> {
    Ok(conn
        .prepare(
            "SELECT id FROM videos v WHERE published = '' AND url LIKE 'https://www.youtube.com/%' \
             AND EXISTS (SELECT 1 FROM transcripts t WHERE t.video_id = v.id) ORDER BY id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn set_missing_date(conn: &Connection, id: &str, published: &str) -> Result<()> {
    conn.execute(
        "UPDATE videos SET published = ?1 WHERE id = ?2 AND published = ''",
        params![published, id],
    )?;
    Ok(())
}

fn watch_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

/// Followed YouTube channels (podcasts have their own feeds and transcripts).
fn followed(conn: &Connection) -> Result<Vec<Followed>> {
    Ok(conn
        .prepare(
            "SELECT id, title, enabled_at, COALESCE(checked_at,synced_at), subtitle FROM channels \
             WHERE enabled = 1 AND feed_url IS NULL AND id LIKE 'UC%' ORDER BY title COLLATE NOCASE",
        )?
        .query_map([], |r| {
            Ok(Followed {
                id: r.get(0)?,
                title: r.get(1)?,
                since: r.get(2)?,
                checked_at: r.get(3)?,
                subtitle: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// `wanted` is the channel's id or its @handle, which the subtitle starts with ("@handle · 4.3M subscribers").
fn is_channel(c: &Followed, wanted: &str) -> bool {
    let wanted = wanted.trim();
    c.id == wanted
        || c.subtitle
            .as_deref()
            .and_then(|s| s.split(" · ").next())
            .is_some_and(|handle| handle.starts_with('@') && handle.eq_ignore_ascii_case(wanted))
}

fn known_videos(conn: &Connection, channel_id: &str) -> Result<HashSet<String>> {
    Ok(conn
        .prepare("SELECT id FROM videos WHERE channel_id = ?1")?
        .query_map([channel_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// How an unseen upload is dated and told apart from the back catalogue.
#[derive(Debug, PartialEq)]
enum Plan {
    /// The feed gave its upload time: queued if after following, skipped if before.
    Dated(&'static str),
    /// Among the newest uploads but missing from the feed (late or down): ask YouTube for its date.
    Lookup,
    /// Older than anything the feed lists: from before following, date unknown.
    Backlog,
}

/// `rank` counts from the newest upload; `may_be_new` is whether an earlier check or a working feed
/// shows that the newest uploads were seen before, so an unseen one is probably new.
fn plan(published: Option<&str>, rank: usize, since: Option<&str>, may_be_new: bool) -> Plan {
    match published {
        Some(p) => Plan::Dated(initial_status(p, since)),
        None if rank < FEED_WINDOW && may_be_new => Plan::Lookup,
        None => Plan::Backlog,
    }
}

async fn discover(c: &Followed, known: &HashSet<String>, limit: usize) -> Result<Vec<Found>> {
    let (tab, dates) = tokio::join!(feeds::tab(&c.id, limit), feeds::feed_dates(&c.id));
    let may_be_new = c.checked_at.is_some() || dates.is_some();
    let mut out = Vec::new();
    let uploads = tab?
        .into_iter()
        .filter(|v| !v.unfinished && !v.link.contains("/shorts/"));
    for (rank, v) in uploads.enumerate() {
        let date = dates.as_ref().and_then(|d| d.get(&v.id)).cloned();
        let (published, standing) = if known.contains(&v.id) {
            (date.unwrap_or_default(), Standing::Known)
        } else {
            match plan(date.as_deref(), rank, c.since.as_deref(), may_be_new) {
                Plan::Dated(status) => (date.unwrap_or_default(), Standing::New(status)),
                Plan::Backlog => (String::new(), Standing::New("skipped")),
                Plan::Lookup => match feeds::published_at(&v.id).await {
                    Ok(p) => {
                        let status = initial_status(&p, c.since.as_deref());
                        (p, Standing::New(status))
                    }
                    Err(_) => (String::new(), Standing::Undated),
                },
            }
        };
        out.push(Found {
            id: v.id,
            title: v.title,
            published,
            standing,
            views: v.views,
            duration: v.duration,
        });
    }
    Ok(out)
}

/// Record new videos, and refresh views, length and a missing upload time of known ones. Statuses,
/// analyses and everything else of an existing video stay as they are. Returns how many are new.
fn save(conn: &Connection, channel_id: &str, found: &[Found]) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let mut added = 0;
    for f in found {
        let Standing::New(status) = f.standing else {
            if f.standing == Standing::Known {
                tx.execute(
                    "UPDATE videos SET views = COALESCE(?1, views), duration = COALESCE(?2, duration), \
                     published = CASE WHEN published = '' THEN ?3 ELSE published END WHERE id = ?4",
                    params![f.views, f.duration, f.published, f.id],
                )?;
            }
            continue;
        };
        added += tx.execute(
            "INSERT OR IGNORE INTO videos(id, channel_id, title, url, published, status, views, duration) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                f.id,
                channel_id,
                f.title,
                watch_url(&f.id),
                f.published,
                status,
                f.views,
                f.duration
            ],
        )?;
    }
    // A limited scan might not include the full RSS window. Don't advance poll's cursor.
    tx.execute(
        "UPDATE channels SET synced_at=?1 WHERE id=?2",
        params![crate::db::now(), channel_id],
    )?;
    tx.commit()?;
    Ok(added)
}

/// Ids of the stored videos whose captions aren't in the library yet.
fn needing_captions(conn: &Connection, found: &[Found], errors: &mut Vec<String>) -> Vec<String> {
    let mut wanted = Vec::new();
    for f in found {
        match library::has(conn, &f.id, "captions") {
            Ok(true) => {}
            Ok(false) => wanted.push(f.id.clone()),
            Err(e) => errors.push(format!("{}: {e:#}", f.id)),
        }
    }
    wanted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::captions::{Seg, Transcript};
    use crate::db;

    const SINCE: Option<&str> = Some("2026-10-19T00:00:00+00:00");

    fn found(id: &str, published: &str, standing: Standing) -> Found {
        Found {
            id: id.into(),
            title: format!("Title {id}"),
            published: published.into(),
            standing,
            views: Some(10),
            duration: Some(600.0),
        }
    }

    fn follow(conn: &Connection, id: &str, subtitle: Option<&str>) {
        db::upsert_channel(conn, id, id).unwrap();
        db::set_enabled(conn, id, true).unwrap();
        db::save_details(conn, id, None, subtitle).unwrap();
    }

    fn status(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row("SELECT status FROM videos WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .ok()
    }

    #[test]
    fn dates_decide_what_is_new_and_the_back_catalogue_stays_skipped() {
        let feed_says = |p| plan(Some(p), 0, SINCE, true);
        assert_eq!(
            feed_says("2026-10-20T08:00:00+00:00"),
            Plan::Dated("queued")
        );
        assert_eq!(
            feed_says("2026-10-18T23:00:00+00:00"),
            Plan::Dated("skipped")
        );
        // Not in the feed but among the newest: its date is looked up, so it can still be queued.
        assert_eq!(plan(None, 3, SINCE, true), Plan::Lookup);
        // Deep in the tab, or nothing shows the channel was seen before: back catalogue, no fake date.
        assert_eq!(plan(None, FEED_WINDOW, SINCE, true), Plan::Backlog);
        assert_eq!(plan(None, 0, SINCE, false), Plan::Backlog);
    }

    #[test]
    fn saving_twice_adds_nothing_and_keeps_statuses_and_analyses() {
        let conn = db::memory();
        follow(&conn, "UC1", None);
        let batch = |views| {
            vec![
                Found {
                    views: Some(views),
                    ..found(
                        "fresh",
                        "2026-10-20T08:00:00+00:00",
                        Standing::New("queued"),
                    )
                },
                found("old", "2026-10-01T08:00:00+00:00", Standing::New("skipped")),
                found("deep", "", Standing::New("skipped")),
                found("later", "", Standing::Undated),
            ]
        };
        assert_eq!(save(&conn, "UC1", &batch(10)).unwrap(), 3);
        assert!(db::channels(&conn).unwrap()[0].checked_at.is_some());
        assert!(
            conn.prepare("SELECT 1 FROM channels WHERE id='UC1' AND checked_at IS NULL")
                .unwrap()
                .exists([])
                .unwrap()
        );
        assert_eq!(status(&conn, "later"), None, "not stored until dated");

        db::save_analysis(&conn, "old", 4, "good", "## x", None).unwrap();
        let again: Vec<Found> = batch(99)
            .into_iter()
            .map(|f| Found {
                standing: if f.standing == Standing::Undated {
                    Standing::Undated
                } else {
                    Standing::Known
                },
                ..f
            })
            .collect();
        assert_eq!(save(&conn, "UC1", &again).unwrap(), 0);
        assert_eq!(
            status(&conn, "old").as_deref(),
            Some("done"),
            "analysis kept"
        );
        assert_eq!(status(&conn, "fresh").as_deref(), Some("queued"));
        let views: i64 = conn
            .query_row("SELECT views FROM videos WHERE id = 'fresh'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(views, 99, "views refreshed");
    }

    #[test]
    fn a_new_upload_found_first_by_sync_is_screened_by_run_but_the_backlog_is_not() {
        let conn = db::memory();
        follow(&conn, "UC1", None);
        save(
            &conn,
            "UC1",
            &[
                found(
                    "fresh",
                    "2026-10-20T08:00:00+00:00",
                    Standing::New("queued"),
                ),
                found("old", "2026-10-01T08:00:00+00:00", Standing::New("skipped")),
                found("deep", "", Standing::New("skipped")),
            ],
        )
        .unwrap();
        let pending: Vec<String> = db::pending(&conn)
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(pending, ["fresh"]);
        // An undated backlog row sorts last and never reaches the week view with a fake date.
        let published: String = conn
            .query_row("SELECT published FROM videos WHERE id = 'deep'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(published, "");
        assert!(
            db::week(&conn, 7, false, 10)
                .unwrap()
                .iter()
                .all(|v| v.id != "deep")
        );
    }

    #[test]
    fn a_late_feed_fills_a_missing_date_without_touching_the_status() {
        let conn = db::memory();
        follow(&conn, "UC1", None);
        save(&conn, "UC1", &[found("v", "", Standing::New("skipped"))]).unwrap();
        save(
            &conn,
            "UC1",
            &[found("v", "2026-10-25T00:00:00+00:00", Standing::Known)],
        )
        .unwrap();
        let (published, status): (String, String) = conn
            .query_row(
                "SELECT published, status FROM videos WHERE id = 'v'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(published, "2026-10-25T00:00:00+00:00");
        assert_eq!(status, "skipped");
        // A later empty date never erases a known one.
        save(&conn, "UC1", &[found("v", "", Standing::Known)]).unwrap();
        let published: String = conn
            .query_row("SELECT published FROM videos WHERE id = 'v'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(published, "2026-10-25T00:00:00+00:00");
    }

    #[test]
    fn channel_filter_takes_an_id_or_a_handle_and_only_youtube_channels_are_followed() {
        let conn = db::memory();
        follow(
            &conn,
            "UCaaaaaaaaaaaaaaaaaaaaaa",
            Some("@Fireship · 4.3M subscribers"),
        );
        follow(&conn, "UCbbbbbbbbbbbbbbbbbbbbbb", None);
        db::upsert_channel(&conn, "UCcccccccccccccccccccccc", "Not followed").unwrap();
        db::upsert_channel(&conn, "pod-1", "Show").unwrap();
        db::set_enabled(&conn, "pod-1", true).unwrap();
        conn.execute(
            "UPDATE channels SET feed_url = 'https://x/feed' WHERE id = 'pod-1'",
            [],
        )
        .unwrap();
        let all = followed(&conn).unwrap();
        assert_eq!(
            all.len(),
            2,
            "podcasts and unfollowed channels are left out"
        );
        let matching = |w: &str| -> Vec<String> {
            all.iter()
                .filter(|c| is_channel(c, w))
                .map(|c| c.id[..4].to_string())
                .collect()
        };
        assert_eq!(matching("@fireship"), ["UCaa"]);
        assert_eq!(matching("UCbbbbbbbbbbbbbbbbbbbbbb"), ["UCbb"]);
        assert!(matching("@Fire").is_empty());
        assert!(matching("Fireship").is_empty());
    }

    #[test]
    fn only_undated_transcripts_are_looked_up_and_a_known_date_or_status_never_changes() {
        let conn = db::memory();
        follow(&conn, "UC1", SINCE);
        save(
            &conn,
            "UC1",
            &[
                found("undated", "", Standing::New("skipped")),
                found(
                    "dated",
                    "2026-10-01T08:00:00+00:00",
                    Standing::New("skipped"),
                ),
                found("no-captions", "", Standing::New("skipped")),
            ],
        )
        .unwrap();
        for id in ["undated", "dated"] {
            let t = Transcript {
                title: id.into(),
                url: watch_url(id),
                uploader: None,
                duration: None,
                source: "captions en".into(),
                segs: vec![Seg {
                    start: 0.0,
                    text: "hello".into(),
                }],
            };
            library::store(&conn, id, "captions", &t, None, None).unwrap();
        }
        assert_eq!(undated(&conn).unwrap(), ["undated"]);
        // Later than the follow date, yet a backfilled video must not enter the analysis queue.
        for id in ["undated", "dated"] {
            set_missing_date(&conn, id, "2027-01-01T00:00:00+00:00").unwrap();
        }
        assert!(undated(&conn).unwrap().is_empty());
        assert!(db::pending(&conn).unwrap().is_empty());
        let date = |id| {
            db::video(&conn, id)
                .unwrap()
                .map(|v| v.published)
                .unwrap_or_default()
        };
        assert_eq!(date("undated"), "2027-01-01T00:00:00+00:00");
        assert_eq!(date("dated"), "2026-10-01T08:00:00+00:00");
    }

    #[test]
    fn captions_already_in_the_library_are_not_fetched_again() {
        let conn = db::memory();
        follow(&conn, "UC1", None);
        let batch = [
            found("have", "2026-10-20T08:00:00+00:00", Standing::New("queued")),
            found("lack", "2026-10-20T09:00:00+00:00", Standing::New("queued")),
        ];
        save(&conn, "UC1", &batch).unwrap();
        let t = Transcript {
            title: "Title have".into(),
            url: watch_url("have"),
            uploader: None,
            duration: Some(600.0),
            source: "captions en".into(),
            segs: vec![Seg {
                start: 0.0,
                text: "hello".into(),
            }],
        };
        library::store(&conn, "have", "captions", &t, None, None).unwrap();
        let mut errors = Vec::new();
        assert_eq!(needing_captions(&conn, &batch, &mut errors), ["lack"]);
        assert!(errors.is_empty());
    }
}
