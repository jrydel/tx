//! `tx learn`: learn who you are from your coding-agent sessions, so every video and episode is
//! scored for what you actually work on. Once saved, `tx run` refreshes it every week.

use crate::agents::Agent;
use anyhow::{Result, bail};
use dialoguer::console::style;
use dialoguer::{Confirm, theme::ColorfulTheme};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::IsTerminal;
use tx_core::sessions::{self, Activity, Source};
use tx_core::{db, learn};

pub struct Options {
    pub agent: Option<Agent>,
    pub days: u32,
    pub dry_run: bool,
    pub yes: bool,
}

/// What `tx learn --json` reports: the dry run's local summary and material, or the saved
/// profile.
#[derive(Serialize)]
struct Learned<'a> {
    /// Whether the profile was saved.
    saved: bool,
    dry_run: bool,
    days: u32,
    /// The user's prompts read from their sessions.
    prompts: usize,
    /// Redacted excerpts that are (dry run) or were sent to the agent.
    excerpts: usize,
    /// Prompts per tool, by its name.
    sources: BTreeMap<&'static str, usize>,
    /// The most active projects.
    projects: Vec<Project>,
    /// Dry run only: exactly what would be sent to the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    material: Option<&'a str>,
    /// The agent used; not set on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<&'static str>,
    /// The profile the agent wrote and tx saved; not set on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_days: Option<i64>,
}

#[derive(Serialize)]
struct Project {
    path: String,
    prompts: usize,
    days: usize,
}

/// `tx learn --show --json`.
#[derive(Serialize)]
struct Shown<'a> {
    learned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
    /// How many days of sessions it was learned from.
    #[serde(skip_serializing_if = "Option::is_none")]
    days: Option<u32>,
    /// When it was last learned, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<&'a str>,
    refresh_days: i64,
}

fn summary<'a>(
    a: &Activity,
    saved: bool,
    dry_run: bool,
    material: Option<&'a str>,
    agent: Option<Agent>,
    profile: Option<&'a str>,
) -> Learned<'a> {
    Learned {
        saved,
        dry_run,
        days: a.days,
        prompts: a.prompts,
        excerpts: a.excerpts(),
        sources: a.by_source.iter().map(|(s, n)| (s.name(), *n)).collect(),
        projects: a
            .projects
            .iter()
            .take(5)
            .map(|p| Project {
                path: sessions::display(&p.path),
                prompts: p.prompts,
                days: p.days,
            })
            .collect(),
        material,
        agent: agent.map(Agent::program),
        profile,
        refresh_days: saved.then_some(learn::REFRESH_DAYS),
    }
}

async fn gather(days: u32) -> Result<Activity> {
    let now = chrono::Utc::now();
    let prompts = tokio::task::spawn_blocking(move || sessions::collect(days, now)).await?;
    Ok(Activity::summarize(prompts, days, now))
}

/// What was found, for the user to check before anything is sent.
fn describe(a: &Activity) {
    let counts: Vec<String> = a
        .by_source
        .iter()
        .map(|(s, n)| format!("{} {n}", s.name()))
        .collect();
    eprintln!(
        "Read {} of your prompts from the last {} days ({}). Most active:",
        a.prompts,
        a.days,
        counts.join(" · ")
    );
    for p in a.projects.iter().take(5) {
        eprintln!(
            "  {:<36} {}",
            sessions::display(&p.path),
            style(format!("{} prompts · {} days", p.prompts, p.days)).dim()
        );
    }
}

/// Read the sessions, have the agent write the profile, and save it once the user agrees.
/// Returns whether it was saved. With `json` nothing is asked and stdout holds only the JSON
/// result: sending excerpts to the agent needs `--yes` (a dry run only reads locally).
pub async fn run(theme: &ColorfulTheme, o: Options, json: bool) -> Result<bool> {
    if json && !o.dry_run && !o.yes {
        bail!(
            "--json never asks: pass --yes to send redacted excerpts to your agent, or --dry-run"
        );
    }
    let activity = gather(o.days).await?;
    if activity.excerpts() == 0 {
        let looked: Vec<String> = Source::ALL
            .iter()
            .filter_map(|s| Some(sessions::display(&s.dir()?)))
            .collect();
        bail!(
            "found no prompts of yours from the last {} days (looked in {})",
            o.days,
            looked.join(", ")
        );
    }
    describe(&activity);
    let material = activity.render();
    if o.dry_run {
        if json {
            crate::output::json(&summary(
                &activity,
                false,
                true,
                Some(&material),
                None,
                None,
            ))?;
        } else {
            print!("{material}");
        }
        return Ok(false);
    }
    let agent = match o.agent {
        Some(a) => a,
        None => Agent::detect()?,
    };
    if !o.yes && !std::io::stdin().is_terminal() {
        bail!("run it in a terminal to confirm, or pass --yes");
    }
    let ask = |prompt: String| -> Result<bool> {
        Ok(o.yes
            || Confirm::with_theme(theme)
                .with_prompt(prompt)
                .default(true)
                .interact()?)
    };
    if !ask(format!(
        "Send {} redacted excerpts of your prompts ({} KB) to {} to write your profile? Agent replies, tool output and files stay here",
        activity.excerpts(),
        material.len().div_ceil(1024),
        agent.program()
    ))? {
        return Ok(false);
    }
    eprintln!("Asking {}…", agent.program());
    let about = db::get_settings(&db::connect()?)?.profile;
    let text = learn::write(&activity, &about, agent.one_shot()?).await?;
    if !json {
        println!("\n{text}\n");
    }
    if !ask(
        "Score your videos and episodes for this, and refresh it weekly from your sessions?".into(),
    )? {
        eprintln!("Not saved.");
        return Ok(false);
    }
    db::save_learned(&db::connect()?, &text, o.days)?;
    if json {
        crate::output::json(&summary(
            &activity,
            true,
            false,
            None,
            Some(agent),
            Some(&text),
        ))?;
        return Ok(true);
    }
    eprintln!(
        "{} Saved. `tx run` refreshes it every {} days. See it with `tx learn --show`; stop with `tx learn --off`.",
        style("✓").green(),
        learn::REFRESH_DAYS
    );
    Ok(true)
}

pub fn show(json: bool) -> Result<()> {
    let learned = db::learned(&db::connect()?)?;
    if json {
        return crate::output::json(&Shown {
            learned: learned.is_some(),
            profile: learned.as_ref().map(|l| l.text.as_str()),
            days: learned.as_ref().map(|l| l.days),
            updated_at: learned.as_ref().map(|l| l.at.as_str()),
            refresh_days: learn::REFRESH_DAYS,
        });
    }
    match learned {
        Some(l) => println!(
            "{}\n\n{}",
            style(format!(
                "Learned from {} days of your coding-agent sessions, updated {}. Refreshed every {} days by `tx run`.",
                l.days,
                l.at.get(..10).unwrap_or(&l.at),
                learn::REFRESH_DAYS
            ))
            .dim(),
            l.text
        ),
        None => println!("tx hasn't learned anything about you yet. Run `tx learn`."),
    }
    Ok(())
}

pub fn off(json: bool) -> Result<()> {
    let conn = db::connect()?;
    let was_learned = db::learned(&conn)?.is_some();
    db::forget_learned(&conn)?;
    if json {
        return crate::output::json(&serde_json::json!({
            "forgotten": true,
            "was_learned": was_learned,
        }));
    }
    println!("Forgot what tx learned from your sessions; it won't be refreshed.");
    Ok(())
}

/// For `tx run`: refresh a saved profile once it's a week old. Returns how many of the user's
/// prompts it was learned from, or None when nothing was due (or there's nothing new to read).
pub async fn refresh(agent: Agent) -> Result<Option<usize>> {
    let (old, about) = {
        let conn = db::connect()?;
        let Some(old) = db::learned(&conn)? else {
            return Ok(None);
        };
        (old, db::get_settings(&conn)?.profile)
    };
    if !db::learned_is_stale(&old, learn::REFRESH_DAYS) {
        return Ok(None);
    }
    let activity = gather(old.days).await?;
    if activity.excerpts() == 0 {
        return Ok(None);
    }
    let text = learn::write(&activity, &about, agent.one_shot()?).await?;
    db::save_learned(&db::connect()?, &text, old.days)?;
    Ok(Some(activity.prompts))
}
