//! Durable transcripts, keyed by video and source. Keep exact exports separate from
//! structured segments: a timestamped paragraph loses the original cue timings.
use crate::captions::{self, Transcript};
use crate::{db, ytdlp};
use anyhow::{Result, ensure};
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

pub(crate) fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS videos_url ON videos(url);
         CREATE TABLE IF NOT EXISTS transcripts (
            id INTEGER PRIMARY KEY,
            video_id TEXT NOT NULL REFERENCES videos(id) ON DELETE CASCADE,
            variant TEXT NOT NULL,
            source TEXT NOT NULL,
            language TEXT,
            body TEXT NOT NULL,
            transcript TEXT NOT NULL,
            detail TEXT,
            saved_at TEXT NOT NULL,
            UNIQUE(video_id, variant)
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS transcripts_fts USING fts5(
            body, content='transcripts', content_rowid='id'
         );
         CREATE TRIGGER IF NOT EXISTS transcript_insert AFTER INSERT ON transcripts BEGIN
            INSERT INTO transcripts_fts(rowid,body) VALUES(new.id,new.body);
         END;
         CREATE TRIGGER IF NOT EXISTS transcript_delete AFTER DELETE ON transcripts BEGIN
            INSERT INTO transcripts_fts(transcripts_fts,rowid,body) VALUES('delete',old.id,old.body);
         END;
         CREATE TRIGGER IF NOT EXISTS transcript_update AFTER UPDATE OF body ON transcripts
         WHEN old.body <> new.body BEGIN
            INSERT INTO transcripts_fts(transcripts_fts,rowid,body) VALUES('delete',old.id,old.body);
            INSERT INTO transcripts_fts(rowid,body) VALUES(new.id,new.body);
         END;
         CREATE TABLE IF NOT EXISTS precise_cache (key TEXT PRIMARY KEY, data BLOB NOT NULL);",
    )?;
    Ok(())
}

/// The same YouTube video can arrive from a shortened link, a feed, or a pasted URL.
fn youtube_id(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?;
    let id = if host == "youtu.be" {
        url.path_segments()?.next()?.to_owned()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        let mut path = url.path_segments()?;
        match path.next()? {
            "watch" => url.query_pairs().find(|(k, _)| k == "v")?.1.into_owned(),
            "shorts" | "embed" | "live" => path.next()?.to_owned(),
            _ => return None,
        }
    } else {
        return None;
    };
    (id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some(id)
}

pub fn video_id(conn: &Connection, url: &str) -> Result<Option<String>> {
    let id = youtube_id(url);
    Ok(conn
        .query_row(
            "SELECT id FROM videos WHERE id=?1 OR url=?2 ORDER BY id=?1 DESC LIMIT 1",
            params![id, url],
            |r| r.get(0),
        )
        .optional()?)
}

/// A direct link is a library item, not a follow. Never reassign existing feed
/// entries (in particular podcast episodes) or change their screening status.
pub(crate) fn save_link(
    conn: &Connection,
    t: &Transcript,
    info: &serde_json::Value,
    variant: &str,
    rendered: Option<&str>,
    detail: Option<&str>,
) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let id = match video_id(&tx, &t.url)? {
        Some(id) => id,
        None => {
            let youtube = youtube_id(&t.url);
            let channel_id = info["channel_id"]
                .as_str()
                .filter(|s| youtube.is_some() && s.starts_with("UC"));
            let (cid, channel) = match channel_id {
                Some(cid) => (cid, t.uploader.as_deref().unwrap_or(cid)),
                None => (db::LINKS_CHANNEL, "Saved links"),
            };
            let id = youtube.unwrap_or_else(|| {
                format!("link-{}", sha1_smol::Sha1::from(t.url.as_str()).digest())
            });
            let published = ytdlp::upload_time(info).unwrap_or_default();
            tx.execute(
                "INSERT OR IGNORE INTO channels(id,title) VALUES (?1,?2)",
                params![cid, channel],
            )?;
            tx.execute(
                "INSERT INTO videos(id,channel_id,title,url,published,status,duration,views)
                VALUES (?1,?2,?3,?4,?5,'skipped',?6,?7)",
                params![
                    id,
                    cid,
                    t.title,
                    t.url,
                    published,
                    t.duration,
                    info["view_count"].as_i64()
                ],
            )?;
            id
        }
    };
    store(&tx, &id, variant, t, rendered, detail)?;
    tx.commit()?;
    Ok(())
}

pub fn store(
    conn: &Connection,
    video_id: &str,
    variant: &str,
    t: &Transcript,
    rendered: Option<&str>,
    detail: Option<&str>,
) -> Result<()> {
    ensure!(
        t.segs.iter().any(|s| !s.text.trim().is_empty()),
        "empty transcript for {video_id}"
    );
    let output;
    let body = match rendered {
        Some(text) => text,
        None => {
            output = captions::render(t, true);
            &output
        }
    };
    let lang = t
        .source
        .strip_prefix("captions ")
        .and_then(|s| s.split_whitespace().next())
        .map(|s| s.trim_end_matches("-orig"))
        .or_else(|| {
            t.source
                .strip_prefix("whisper ")?
                .rsplit_once('(')?
                .1
                .strip_suffix(')')
        });
    conn.execute(
        "INSERT INTO transcripts(video_id,variant,source,language,body,transcript,detail,saved_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(video_id,variant) DO UPDATE SET source=excluded.source,language=excluded.language,
         body=excluded.body,transcript=excluded.transcript,detail=excluded.detail,saved_at=excluded.saved_at",
        params![video_id,variant,t.source,lang,body,serde_json::to_string(t)?,detail,db::now()],
    )?;
    Ok(())
}

pub fn has(conn: &Connection, id: &str, variant: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM transcripts WHERE video_id=?1 AND variant=?2")?
        .exists([id, variant])?)
}

fn read<T>(
    conn: &Connection,
    id: &str,
    variant: Option<&str>,
    column: &str,
    decode: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>> {
    Ok(conn.prepare_cached(&format!(
        "SELECT {column} FROM transcripts WHERE video_id=?1 AND (?2 IS NULL OR variant=?2)
         ORDER BY CASE variant WHEN 'captions' THEN 0 WHEN 'published' THEN 1 WHEN 'timedout' THEN 3 ELSE 2 END,
                  saved_at DESC,id DESC LIMIT 1"
    ))?.query_row(params![id,variant], decode).optional()?)
}

pub fn get(conn: &Connection, id: &str, variant: Option<&str>) -> Result<Option<Transcript>> {
    read(conn, id, variant, "transcript", |r| r.get::<_, String>(0))?
        .map(|s| Ok(serde_json::from_str(&s)?))
        .transpose()
}

pub fn text(conn: &Connection, id: &str, variant: Option<&str>) -> Result<Option<String>> {
    read(conn, id, variant, "body", |r| r.get(0))
}

#[derive(Serialize)]
pub struct Stored {
    pub video_id: String,
    pub variant: String,
    pub text: String,
    #[serde(flatten)]
    pub transcript: Transcript,
}

/// Read all parts from the same row, even when another process refreshes the transcript.
pub fn stored(conn: &Connection, id: &str, variant: Option<&str>) -> Result<Option<Stored>> {
    read(conn, id, variant, "variant,body,transcript", |r| {
        Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?))
    })?
    .map(|(variant, text, encoded)| {
        Ok(Stored {
            video_id: id.to_owned(),
            variant,
            text,
            transcript: serde_json::from_str(&encoded)?,
        })
    })
    .transpose()
}

#[derive(Serialize)]
pub struct Hit {
    pub video_id: String,
    pub title: String,
    pub channel: String,
    /// RFC 3339 upload time; empty when unknown.
    pub published: String,
    pub variant: String,
    pub snippet: String,
}

/// Literal phrase search: punctuation in user text is never an FTS operator. `since` keeps videos
/// uploaded on or after that day (UTC), leaving out those without a known date.
pub fn search(
    conn: &Connection,
    query: &str,
    since: Option<NaiveDate>,
    limit: i64,
) -> Result<Vec<Hit>> {
    let query = query.trim();
    ensure!(
        !query.is_empty() && limit > 0,
        "provide a search phrase and a positive limit"
    );
    let phrase = format!("\"{}\"", query.replace('"', "\"\""));
    let hits = conn
        .prepare(
            "SELECT v.id,v.title,c.title,v.published,t.variant,snippet(transcripts_fts,0,'[',']','…',22)
         FROM transcripts_fts JOIN transcripts t ON t.id=transcripts_fts.rowid
         JOIN videos v ON v.id=t.video_id JOIN channels c ON c.id=v.channel_id
         WHERE transcripts_fts MATCH ?1 AND (?3 IS NULL OR date(v.published)>=?3)
         ORDER BY rank,t.id LIMIT ?2",
        )?
        .query_map(params![phrase, limit, since.map(|d| d.to_string())], |r| {
            Ok(Hit {
                video_id: r.get(0)?,
                title: r.get(1)?,
                channel: r.get(2)?,
                published: r.get(3)?,
                variant: r.get(4)?,
                snippet: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::captions::Seg;

    #[test]
    fn refresh_replaces_the_index_but_keeps_other_sources_and_cues() {
        let db = db::memory();
        let mut t = Transcript {
            title: "Test".into(),
            url: "https://youtu.be/-abcde12345?t=60".into(),
            uploader: None,
            duration: None,
            source: "captions en (manual)".into(),
            segs: vec![Seg {
                start: 0.25,
                text: "used to say one".into(),
            }],
        };
        let info = serde_json::json!({"channel_id":"UC1"});
        save_link(&db, &t, &info, "captions", None, None).unwrap();
        let id = "-abcde12345";
        assert_eq!(
            video_id(&db, "https://www.youtube.com/watch?v=-abcde12345")
                .unwrap()
                .as_deref(),
            Some(id)
        );
        assert!(
            video_id(&db, "https://notyoutube.com/watch?v=-abcde12345")
                .unwrap()
                .is_none()
        );
        store(&db, id, "precise", &t, Some("alternative"), None).unwrap();
        t.segs[0].text = "a quoted phrase".into();
        save_link(&db, &t, &info, "captions", None, None).unwrap();
        assert_eq!(get(&db, id, None).unwrap().unwrap().segs, t.segs);
        assert_eq!(
            text(&db, id, Some("precise")).unwrap().unwrap(),
            "alternative"
        );
        assert!(search(&db, "used to", None, 10).unwrap().is_empty());
        assert_eq!(
            search(&db, "\"quoted phrase\"", None, 10).unwrap()[0].video_id,
            id
        );
        db.execute("DELETE FROM transcripts WHERE video_id=?1", [id])
            .unwrap();
        assert!(search(&db, "quoted", None, 10).unwrap().is_empty());
    }

    #[test]
    fn since_includes_its_day_in_utc_and_leaves_out_undated_videos() {
        let db = db::memory();
        for (id, published) in [
            ("undated", ""),
            ("before", "2026-05-31T23:59:59+00:00"),
            ("same-day", "2026-06-01T00:00:00+00:00"),
            // 31 May 23:30 in UTC.
            ("offset", "2026-06-01T01:30:00+02:00"),
        ] {
            let t = Transcript {
                title: id.into(),
                url: format!("https://example.com/{id}"),
                uploader: None,
                duration: None,
                source: "captions en".into(),
                segs: vec![Seg {
                    start: 0.0,
                    text: "shared words".into(),
                }],
            };
            save_link(&db, &t, &serde_json::json!({}), "captions", None, None).unwrap();
            db.execute(
                "UPDATE videos SET published=?1 WHERE title=?2",
                [published, id],
            )
            .unwrap();
        }
        assert_eq!(search(&db, "shared words", None, 10).unwrap().len(), 4);
        let hits = search(&db, "shared words", NaiveDate::from_ymd_opt(2026, 6, 1), 10).unwrap();
        let titles: Vec<_> = hits.iter().map(|h| h.title.as_str()).collect();
        assert_eq!(titles, ["same-day"]);
    }
}
