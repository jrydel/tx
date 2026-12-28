//! Let a caller screen videos itself, without spawning another agent or starting MCP.
use crate::{guide, output, review};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::json;
use std::{io::IsTerminal, path::PathBuf, sync::Mutex};
use tx_core::{db, debrief, feeds, history, podcasts};

#[derive(Subcommand)]
pub enum Command {
    /// Show followed source counts, pending reviews and schedule (no setup prompts)
    Status,
    /// Read the scoring profile, or update your own description without changing learned text
    Profile {
        #[arg(long, value_name = "TEXT")]
        set: Option<String>,
    },
    /// Import subscriptions without following them (Takeout CSV/ZIP, OPML or browser)
    Import {
        #[arg(long, required_unless_present = "browser", conflicts_with = "browser")]
        file: Option<PathBuf>,
        #[arg(long)]
        browser: Option<String>,
    },
    /// Find a podcast feed by title in Apple Podcasts
    Podcasts { query: String },
    /// Poll followed feeds and list pending uploads. No AI or audio downloads
    Check {
        /// List the current queue without polling
        #[arg(long)]
        offline: bool,
    },
    /// Show the most recent known uploads, including videos without captions
    Recent {
        /// Channel ID, @handle or part of the channel title
        #[arg(long)]
        channel: Option<String>,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: u16,
    },
    /// Show saved reviews, most recently analyzed first
    Feed {
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=5))]
        min_relevance: u8,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: u16,
    },
    /// Save a review JSON object from stdin, without calling an agent
    SaveAnalysis {
        #[arg(allow_hyphen_values = true)]
        video_id: String,
        #[arg(long, default_value = "cli")]
        model: String,
    },
    /// Mark a failed attempt for retry (up to the retry limit)
    Skip {
        #[arg(allow_hyphen_values = true)]
        video_id: String,
        #[arg(long)]
        reason: String,
    },
    /// Pass on an upload without further automatic screening
    Pass {
        #[arg(allow_hyphen_values = true)]
        video_id: String,
        #[arg(long)]
        reason: String,
    },
    /// Read the saved weekly debrief, or save a debrief JSON object from stdin
    Debrief {
        #[arg(long)]
        save: bool,
    },
}

pub fn status(json: bool) -> Result<()> {
    let mut state = guide::status(&Mutex::new(db::connect()?))?;
    // The host-specific MCP instructions and the private profile aren't status fields.
    let s = state.as_object_mut().unwrap();
    s.remove("next_step");
    s.remove("you_could_say");
    let configured = s.remove("profile").is_some_and(|p| !p.is_null());
    s.insert("profile_configured".into(), json!(configured));
    if json {
        return output::json(&state);
    }
    let following = &state["following"];
    println!(
        "{} YouTube channels, {} podcasts, {} pending, {} analyzed. Daily brief: {}.",
        following["youtube_channels"],
        following["podcasts"],
        state["waiting_for_analysis"],
        state["analyzed"],
        if state["daily_brief"] == true {
            "on"
        } else {
            "off"
        }
    );
    Ok(())
}

fn videos(items: &[db::Video], json: bool) -> Result<()> {
    if json {
        return output::json(&items);
    }
    for v in items {
        println!(
            "{}\t{}\t{}\t{}\t{}",
            v.id,
            v.channel,
            v.status,
            v.relevance
                .map_or_else(|| "-".into(), |score| score.to_string()),
            v.title
        );
    }
    Ok(())
}

fn input() -> Result<String> {
    ensure!(
        !std::io::stdin().is_terminal(),
        "pipe a JSON object to this command on stdin"
    );
    Ok(std::io::read_to_string(std::io::stdin().lock())?)
}

pub async fn run(command: Command, json: bool) -> Result<i32> {
    match command {
        Command::Status => status(json)?,
        Command::Profile { set } => {
            let conn = db::connect()?;
            if let Some(text) = set {
                db::set_value(&conn, "profile", text.trim())?;
            }
            let profile = db::profile(&conn)?;
            if json {
                output::json(
                    &json!({"profile":profile,"notify_min":db::get_settings(&conn)?.notify_min}),
                )?;
            } else {
                println!("{profile}");
            }
        }
        Command::Import { file, browser } => {
            let db = Mutex::new(db::connect()?);
            let (found, added) = if let Some(path) = file {
                if path.extension().is_some_and(|s| {
                    s.eq_ignore_ascii_case("opml") || s.eq_ignore_ascii_case("xml")
                }) {
                    podcasts::import_opml(&db, &path)?
                } else {
                    feeds::import_takeout(&db, &path)?
                }
            } else {
                feeds::import_subscriptions(
                    &db,
                    browser.as_deref().context("provide --file or --browser")?,
                )
                .await?
            };
            if json {
                output::json(&json!({"found":found,"added":added}))?;
            } else {
                println!(
                    "Imported {found} subscriptions, {added} new. Use `tx list --all` to choose which to follow."
                );
            }
        }
        Command::Podcasts { query } => {
            let shows = podcasts::search(&query).await?;
            if json {
                output::json(&shows)?;
            } else {
                for show in shows {
                    println!(
                        "{}\t{}",
                        show["title"].as_str().unwrap_or_default(),
                        show["feed_url"].as_str().unwrap_or_default()
                    );
                }
            }
        }
        Command::Check { offline } => {
            let db = Mutex::new(db::connect()?);
            let added = if offline {
                None
            } else {
                Some(feeds::poll(&db).await?)
            };
            let pending = db::pending(&db.lock().unwrap())?;
            if json {
                output::json(
                    &json!({"new_since_last_check":added,"waiting_for_analysis":pending}),
                )?;
            } else {
                println!("{} pending", pending.len());
                videos(&pending, false)?;
            }
        }
        Command::Recent { channel, limit } => {
            let conn = db::connect()?;
            let filter = match channel {
                Some(s) if s.starts_with('@') => Some(
                    crate::library::resolve_channel(&db::channels(&conn)?, &s)?
                        .id
                        .clone(),
                ),
                other => other,
            };
            videos(&db::recent(&conn, filter.as_deref(), limit.into())?, json)?;
        }
        Command::Feed {
            min_relevance,
            limit,
        } => videos(
            &db::analyzed(&db::connect()?, None, min_relevance.into(), limit.into())?,
            json,
        )?,
        Command::SaveAnalysis { video_id, model } => {
            let conn = db::connect()?;
            let video = db::video(&conn, &video_id)?
                .with_context(|| format!("unknown video {video_id}"))?;
            ensure!(!model.trim().is_empty(), "provide a model name");
            let analysis = review::parse(&input()?, video.duration)?;
            ensure!(
                history::save(&conn, &video_id, &analysis, video.duration, model.trim())?,
                "video no longer in the library"
            );
            if json {
                output::json(
                    &json!({"video_id":video_id,"model":model.trim(),"analysis":analysis}),
                )?;
            } else {
                println!("Saved review for {video_id}.");
            }
        }
        Command::Skip {
            ref video_id,
            ref reason,
        }
        | Command::Pass {
            ref video_id,
            ref reason,
        } => {
            let conn = db::connect()?;
            ensure!(!reason.trim().is_empty(), "provide a reason");
            let (saved, status) = if matches!(command, Command::Skip { .. }) {
                (db::mark_failed(&conn, video_id, reason)?, "error")
            } else {
                (db::mark_passed(&conn, video_id, reason)?, "passed")
            };
            ensure!(saved, "unknown video {video_id}");
            if json {
                output::json(&json!({"video_id":video_id,"status":status,"reason":reason}))?;
            } else {
                println!("{video_id}: {status} ({reason})");
            }
        }
        Command::Debrief { save } => {
            let conn = db::connect()?;
            let d = if save {
                Some(debrief::save(&conn, &serde_json::from_str(&input()?)?)?)
            } else {
                debrief::stored(&conn)?
            };
            if json {
                output::json(&d)?;
            } else if let Some(d) = d {
                println!("{}\n\n{}", d.headline, d.summary);
            } else {
                println!("No debrief saved.");
            }
        }
    }
    Ok(0)
}
