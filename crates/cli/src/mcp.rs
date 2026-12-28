//! `tx mcp`: an MCP server over stdio. tx fetches (channels, feeds, transcripts) on this computer;
//! the user's agent (Claude Code, Claude Desktop, Codex…) does the analysis on their subscription.

use crate::guide;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::SecondsFormat;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tx_core::captions::Transcript;
use tx_core::db::{self, Db};
use tx_core::debrief;
use tx_core::report::{self, AgentAnalysis};
use tx_core::sessions::{self, Activity};
use tx_core::{captions, feeds, history, learn, library, podcasts, sync, tts, ytdlp};

/// Transcript parts stay under typical MCP tool-output limits (~25k tokens).
const PART_CHARS: usize = 60_000;

const INSTRUCTIONS: &str = "tx watches YouTube channels and podcasts on this computer. To screen new uploads: get_profile, \
check_new_videos, then for each video or episode get_transcript and save_analysis (or skip_video, or pass_video for a \
podcast episode that clearly doesn't fit from its title and notes), then write_digest, then save_debrief when it asks for \
one. For a channel's or show's latest use get_profile, then recent_videos. Every analysis is for the profile's owner. Show \
results to the user with show_videos: without ids it is their brief for the last 7 days, with the debrief on top; pass ids \
only to show specific videos. At the start of a conversation about tx, call status and guide the user to its next step; \
while setup isn't finished, show the onboarding panel. When the user asks tx to learn who they are (or what they work on), \
call learn_from_sessions, write the profile it asks for, save it with save_learned_profile and show it to them. To find \
what was said in the videos and episodes tx has stored, use search_transcripts, then get_stored_transcript (offline); \
sync_transcripts stores the transcripts of followed channels' videos that are published as captions, with no AI. The \
screen-videos skill has the full procedure and scoring rubric.";

/// How long get_transcript waits for a transcription before telling the agent to come back; under
/// the tool-call timeouts of common hosts, while the transcription keeps running.
const TRANSCRIPT_WAIT: Duration = Duration::from_secs(40);

/// MCP Apps: hosts that render them (Claude Desktop, claude.ai, the Codex app) show `show_videos`
/// results as cards from this page; others get markdown.
const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
const CARDS_URI: &str = "ui://tx/videos.html";
const CARDS_MIME: &str = "text/html;profile=mcp-app";
const CARDS_HTML: &str = include_str!("videos.html");

fn tools() -> Value {
    let video_id = json!({ "type": "string", "description": "Video or episode id from check_new_videos, recent_videos or feed" });
    let stamp = json!({ "type": "string", "description": "Timestamp mm:ss or h:mm:ss from the transcript" });
    let segment = json!({ "type": "object", "required": ["video_id", "intro", "parts"], "properties": {
        "video_id": { "type": "string", "description": "An analyzed YouTube video of the week (not a podcast episode)" },
        "intro": { "type": "string", "description": "The narrator's takeaway for this video, third person, 200 characters at most: what the creator says and why it matters to this user. E.g. \"Theo on this week's security leaks: he argues the real story is stolen API keys, and why that matters for you.\" No hype, no invented facts, in the profile's language" },
        "parts": { "type": "array", "minItems": 3, "maxItems": 4, "description": "3-4 parts of this video, taken from the analyses' takeaway timestamps; they must not overlap and are played in time order. Fewer than 2 valid parts drops the segment", "items": { "type": "object", "required": ["say", "moment_from", "moment_to"], "properties": {
            "say": { "type": "string", "description": "The narrator line that sets the part up, third person, 160 characters at most (it is the cut), ending by pointing at the part: \"He then shows how … — watch the next bit.\"" },
            "moment_from": { "type": "string", "description": "mm:ss or h:mm:ss in the video where the part starts" },
            "moment_to": { "type": "string", "description": "mm:ss or h:mm:ss where it ends; 6-25 seconds after moment_from (longer is cut at 25, shorter dropped)" } } } } } });
    json!([
        { "name": "status", "description": "Where the user stands with tx (profile, what they follow, what's waiting, daily brief) and the next step to guide them to, with things they could say. Call it at the start of a conversation about tx and whenever the user seems unsure what to do.",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "set_daily_brief", "description": "Turn the daily brief on or off: every day at a set time, new uploads are screened with the user's agent, a digest is written and a notification shows what's worth their time. Needs Claude Code or Codex installed.",
          "inputSchema": { "type": "object", "properties": {
            "at": { "type": "string", "description": "Local time HH:MM", "default": "08:00" },
            "off": { "type": "boolean", "default": false } } } },
        { "name": "onboarding", "description": "Show the setup panel: the user writes what they want to learn, picks what to follow (import buttons, then a checklist of their channels and podcasts) and turns on the daily brief, step by step. Use it when status says setup isn't finished, or when the user asks to set up tx or continue onboarding. Once they've imported channels, pass `suggest` with the ids that fit their profile so they see your picks pre-ticked.",
          "inputSchema": { "type": "object", "properties": {
            "suggest": { "type": "array", "description": "Channel or show ids (from list_channels) that fit the profile", "items": { "type": "object", "required": ["id"], "properties": {
                "id": { "type": "string" }, "why": { "type": "string", "description": "A few words: why it fits" } } } },
            "step": { "type": "string", "enum": ["about", "follow", "daily", "done"], "description": "Open this step instead of the first unfinished one" } } },
          "_meta": { "ui": { "resourceUri": CARDS_URI }, "openai/ui": { "preferredModelDisplayMode": "fullscreen" } } },
        { "name": "search_sources", "description": "Search YouTube channels and podcasts by name for the setup panel's autocomplete.",
          "inputSchema": { "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] },
          "_meta": { "ui": { "visibility": ["app"] } } },
        { "name": "channel_details", "description": "Avatars and subtitles (@handle · subscribers) of channels and shows the setup panel lists; reads them from YouTube when tx doesn't have them yet (for the setup panel).",
          "inputSchema": { "type": "object", "properties": { "ids": { "type": "array", "maxItems": 30, "items": { "type": "string" }, "description": "Channel or show ids from the onboarding panel" } }, "required": ["ids"] },
          "_meta": { "ui": { "visibility": ["app"] } } },
        { "name": "suggest_channels", "description": "Have the user's AI pick which imported channels fit their profile (for the setup panel).",
          "inputSchema": { "type": "object", "properties": {} },
          "_meta": { "ui": { "visibility": ["app"] } } },
        { "name": "screen_now", "description": "Check for new uploads and have the user's AI analyze them in the background (for the setup panel's first brief).",
          "inputSchema": { "type": "object", "properties": {} },
          "_meta": { "ui": { "visibility": ["app"] } } },
        { "name": "video_stream", "description": "A direct, playable URL of a YouTube video (picture and sound in one file) for the debrief video's <video> element (for the view).",
          "inputSchema": { "type": "object", "properties": { "video_id": { "type": "string", "description": "YouTube video id" } }, "required": ["video_id"] },
          "_meta": { "ui": { "visibility": ["app"] } } },
        { "name": "narrate", "description": "Speak a line in the narrator's voice (Kokoro for English, Piper for Czech, on this computer; downloaded on first use) as a WAV (for the debrief video's view).",
          "inputSchema": { "type": "object", "properties": {
            "text": { "type": "string", "maxLength": 400 },
            "lang": { "type": "string", "enum": ["en", "cs"], "default": "en" } }, "required": ["text"] },
          "_meta": { "ui": { "visibility": ["app"] } } },
        { "name": "get_profile", "description": "Who the user is and what they want to learn, in their own words and, if they turned it on with `tx learn`, what tx learned from their recent coding-agent sessions (what they work on now). Plus the score that counts as worth their time.",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "set_profile", "description": "Save the user's own description of who they are and what they want to learn. It doesn't change what tx learned from their sessions (`tx learn`).",
          "inputSchema": { "type": "object", "properties": { "profile": { "type": "string" } }, "required": ["profile"] } },
        { "name": "learn_from_sessions", "description": "Learn who the user is from their coding-agent sessions on this computer (Claude Code, Codex, Oh My Pi): returns redacted excerpts of what they typed over the last `days` days, grouped by project, with instructions for writing a short profile (what they work on now, strengths, what to keep up with). Call it only when the user asks tx to learn who they are, or from the setup panel; the excerpts reach your provider. Then save the profile with save_learned_profile.",
          "inputSchema": { "type": "object", "properties": { "days": { "type": "integer", "minimum": 1, "maximum": 365, "default": learn::DEFAULT_DAYS } } } },
        { "name": "save_learned_profile", "description": "Save the profile you wrote from learn_from_sessions. Every analysis is then scored for it, and scheduled runs (`tx run`) refresh it every 7 days. An empty profile forgets it.",
          "inputSchema": { "type": "object", "properties": {
            "profile": { "type": "string", "description": "The profile in exactly the format learn_from_sessions asked for" },
            "days": { "type": "integer", "minimum": 1, "maximum": 365, "default": learn::DEFAULT_DAYS, "description": "The days you passed to learn_from_sessions" } }, "required": ["profile"] } },
        { "name": "watch_channel", "description": "Start watching YouTube channels and podcasts. Only uploads published from now on are analyzed automatically; recent_videos still lists earlier ones.",
          "inputSchema": { "type": "object", "properties": { "channels": { "type": "array", "minItems": 1, "items": { "type": "string" }, "description": "Each an @handle, channel URL, channel or show id (from list_channels), a URL of one of its videos, or a podcast feed URL (from find_podcasts)" } }, "required": ["channels"] } },
        { "name": "find_podcasts", "description": "Search Apple's podcast directory by name or topic; returns shows with their feed URLs for watch_channel.",
          "inputSchema": { "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] } },
        { "name": "unwatch_channel", "description": "Stop watching a channel.",
          "inputSchema": { "type": "object", "properties": { "channel_id": { "type": "string" } }, "required": ["channel_id"] } },
        { "name": "list_channels", "description": "YouTube channels and podcasts tx knows about.",
          "inputSchema": { "type": "object", "properties": { "watching_only": { "type": "boolean", "default": true } } } },
        { "name": "import_subscriptions", "description": "Import the user's YouTube subscriptions (from a browser signed in to YouTube on this computer, or a Google Takeout export) or podcast subscriptions (an OPML file exported from their podcast app). Imported channels and shows are not watched until the user picks them.",
          "inputSchema": { "type": "object", "properties": {
            "browser": { "type": "string", "description": "chrome, firefox, edge, safari, brave; another profile as chrome:Profile 2" },
            "file": { "type": "string", "description": "Path to a Google Takeout .zip or its subscriptions.csv, or a podcast app's .opml export" } } } },
        { "name": "check_new_videos", "description": "Check watched channels and podcasts for new uploads and list everything waiting for analysis. Podcast episodes include their show notes and whether a transcript is published.",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "get_transcript", "description": "Timestamped transcript ([mm:ss] paragraphs) of a tx video or episode id, or any video URL (YouTube, X, Vimeo…). One tx has already stored is returned as saved, without fetching. Long ones come in parts. Audio without captions or a published transcript is transcribed on this computer, which can take minutes: if it isn't ready, the reply says so and you call again later.",
          "inputSchema": { "type": "object", "properties": { "video": { "type": "string", "description": "Video id or URL" }, "part": { "type": "integer", "minimum": 1, "default": 1 } }, "required": ["video"] } },
        { "name": "search_transcripts", "description": "Search the text of every transcript tx has stored (followed channels' videos, podcast episodes, anything you have transcribed), offline. Returns the matching videos with a snippet each; read one with get_stored_transcript.",
          "inputSchema": { "type": "object", "properties": {
            "query": { "type": "string", "description": "Words or a phrase to find" },
            "since": { "type": "string", "description": "Only videos uploaded on or after this day, YYYY-MM-DD; leaves out videos without a known date" },
            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 } }, "required": ["query"] },
          "annotations": { "readOnlyHint": true, "openWorldHint": false } },
        { "name": "get_stored_transcript", "description": "The transcript tx has stored for a video or episode id, exactly as saved. Strictly offline: it never fetches or transcribes anything; use get_transcript for that. Long ones come in parts.",
          "inputSchema": { "type": "object", "properties": {
            "video_id": video_id,
            "variant": { "type": "string", "description": "Which stored version: captions, precise, timedout or published (a podcast's own transcript). Omit for the default: captions, then published, then any other" },
            "part": { "type": "integer", "minimum": 1, "default": 1 } }, "required": ["video_id"] },
          "annotations": { "readOnlyHint": true, "openWorldHint": false } },
        { "name": "analysis_history", "description": "Every analysis tx has stored for a video or episode, newest first, so you can see how an earlier verdict and score compare with a redo.",
          "inputSchema": { "type": "object", "properties": { "video_id": video_id }, "required": ["video_id"] },
          "annotations": { "readOnlyHint": true, "openWorldHint": false } },
        { "name": "list_digests", "description": "The digests tx has written, newest first, with their markdown.",
          "inputSchema": { "type": "object", "properties": { "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 } } },
          "annotations": { "readOnlyHint": true, "openWorldHint": false } },
        { "name": "sync_transcripts", "description": "Store the published transcripts of followed channels' latest videos (captions) in tx so they can be searched and read offline. It checks YouTube but never runs AI, Whisper or Parakeet, and never analyzes anything.",
          "inputSchema": { "type": "object", "properties": {
            "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50, "description": "How many videos at most" },
            "channel": { "type": "string", "description": "Only this channel: its id or @handle (see list_channels); omit for everything followed" } } },
          "annotations": { "readOnlyHint": false, "idempotentHint": true, "openWorldHint": true } },
        { "name": "save_analysis", "description": "Store your analysis of a video in tx (any video from check_new_videos, recent_videos or feed), so it shows in feed, show_videos and the digest and is never redone.",
          "inputSchema": { "type": "object", "required": ["video_id", "relevance", "verdict", "tldr", "takeaways", "watch"], "properties": {
            "video_id": video_id,
            "relevance": { "type": "integer", "minimum": 0, "maximum": 5, "description": "0 irrelevant … 5 must-watch, for this user" },
            "verdict": { "type": "string", "description": "One sentence: why, for this user" },
            "tldr": { "type": "string", "description": "2-3 sentences: the core content or claim" },
            "takeaways": { "type": "array", "description": "3-5 points for this user: what they should know, try or change because of that moment, with the concrete number, tool or technique. Not a retelling of the video; the TL;DR does that.",
              "items": { "type": "object", "required": ["text"], "properties": { "at": stamp, "text": { "type": "string" } } } },
            "watch": { "type": "object", "required": ["advice", "reason"], "properties": {
                "advice": { "type": "string", "enum": ["skip", "skim", "watch"] }, "from": stamp, "to": stamp, "reason": { "type": "string" } } } } } },
        { "name": "skip_video", "description": "Give up on a video for now (e.g. no usable transcript). It is retried on later runs, up to 3 attempts.",
          "inputSchema": { "type": "object", "properties": { "video_id": video_id, "reason": { "type": "string" } }, "required": ["video_id", "reason"] } },
        { "name": "pass_video", "description": "Pass on a podcast episode whose title and show notes clearly don't fit the profile, without transcribing it. It isn't retried or shown.",
          "inputSchema": { "type": "object", "properties": { "video_id": video_id, "reason": { "type": "string", "description": "One line: why it doesn't fit" } }, "required": ["video_id", "reason"] } },
        { "name": "recent_videos", "description": "Latest uploads of channels tx knows, newest first, including ones published before watching started and whether each is analyzed. Use it for \"the latest videos from X\"; analyze any of them with get_transcript and save_analysis.",
          "inputSchema": { "type": "object", "properties": { "channel": { "type": "string", "description": "Channel id or part of its name (see list_channels); omit for all channels" }, "limit": { "type": "integer", "default": 10 } } } },
        { "name": "feed", "description": "Videos analyzed recently, best first within the time window.",
          "inputSchema": { "type": "object", "properties": { "min_relevance": { "type": "integer", "default": 0 }, "limit": { "type": "integer", "default": 20 } } } },
        { "name": "show_videos", "description": "Show videos to the user as cards: thumbnail, score, verdict, TL;DR, timestamped takeaways. Without ids it is the user's brief for the last 7 days (what their channels and shows uploaded, a headline, the debrief across the week's videos, the picks, a page per video): call it that way whenever you talk with the user about their videos. With ids it shows exactly those videos (shown Watch first, then Skim, then Skip, best score first).",
          "inputSchema": { "type": "object", "properties": {
            "video_ids": { "type": "array", "items": { "type": "string" }, "description": "Only these videos; omit for the last 7 days' brief" },
            "min_relevance": { "type": "integer", "default": 0, "description": "Without video_ids: lowest score to include" },
            "limit": { "type": "integer", "description": "Without video_ids: how many (default 60 for the week; 10 for the latest analyzed when the week has none)" } } },
          "_meta": { "ui": { "resourceUri": CARDS_URI }, "openai/ui": { "preferredModelDisplayMode": "fullscreen" } } },
        { "name": "write_digest", "description": "Write a markdown digest of everything analyzed since the last digest, and notify the user if something is worth their time. When the last 7 days' analyzed videos changed since the last debrief, the reply asks you to write one with save_debrief.",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "save_debrief", "description": "Store your debrief across the last 7 days' analyzed videos: what they add up to for this user, what to watch first, and the themes that run through two or more of them, plus a script for a narrated video over the week's best YouTube videos (an intro, then one segment per channel: the narrator's takeaway for the video and 3-4 parts, each a narrator line that sets the part up and the 6-25 second moment where it is said, then a short outro). Call it when write_digest asks for it. It shows on top of the user's brief; the narrated video plays from its Watch your debrief button.",
          "inputSchema": { "type": "object", "required": ["headline", "summary"], "properties": {
            "headline": { "type": "string", "description": "One sentence, 200 characters at most" },
            "summary": { "type": "string", "description": "2-4 sentences, 800 characters at most: what the week adds up to for this user and what to watch first" },
            "threads": { "type": "array", "maxItems": 3, "description": "Themes that run through two or more videos", "items": { "type": "object", "required": ["title", "text", "video_ids"], "properties": {
                "title": { "type": "string", "description": "A few words" },
                "text": { "type": "string", "description": "1-2 sentences" },
                "video_ids": { "type": "array", "minItems": 1, "items": { "type": "string" }, "description": "Ids from the analyses write_digest listed" } } } },
            "script": { "type": "object", "required": ["intro", "segments"], "description": "A narrated video over the week for this user: one chapter per channel. Each chapter opens with the narrator's takeaway, then 3-4 parts: the narrator's line shows as captions while the video runs fast in the background, then the part plays at normal speed with sound. Best segment first. Invalid segments and parts are dropped.", "properties": {
                "intro": { "type": "string", "description": "One sentence framing the week, 160 characters at most" },
                "segments": { "type": "array", "minItems": 1, "maxItems": 8, "description": "One per channel, best first; a later segment of a channel already used is dropped", "items": segment },
                "outro": { "type": "string", "description": "One short closing line, 120 characters at most" } } } } } }
    ])
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("missing {key}"))
}

fn video_json(v: &db::Video) -> Value {
    let tldr = v
        .analysis
        .as_deref()
        .map(|a| report::section(a, "TL;DR"))
        .unwrap_or_default();
    let mut j = json!({ "id": v.id, "title": v.title, "channel": v.channel, "published": v.published, "url": v.url,
            "status": v.status, "relevance": v.relevance, "verdict": v.verdict, "tldr": tldr,
            "length": v.duration.map(captions::fmt_time), "error": v.error });
    if v.podcast {
        // What the agent needs to judge an episode before spending minutes transcribing it.
        j["kind"] = json!("podcast");
        j["show_notes"] = json!(v.description);
        j["transcript_published"] = json!(v.transcript_url.is_some());
    }
    j
}

/// One part of a long transcript: split at paragraph boundaries, with a note on how to ask for the
/// next part (`call` is the tool call, without the part).
fn page(text: &str, args: &Value, call: &str) -> String {
    let mut offsets = vec![0];
    let mut end = 0;
    for para in text.split_inclusive("\n\n") {
        let start = *offsets.last().unwrap();
        if end > start && end - start + para.len() > PART_CHARS {
            offsets.push(end);
        }
        end += para.len();
    }
    let n = offsets.len();
    offsets.push(end);
    let part = (args["part"].as_u64().unwrap_or(1) as usize).clamp(1, n);
    let chunk = &text[offsets[part - 1]..offsets[part]];
    if n == 1 {
        chunk.to_owned()
    } else if part == n {
        format!("[Part {part} of {n}. End of transcript.]\n\n{chunk}")
    } else {
        format!(
            "[Part {part} of {n}. Call {call} with part={} for more.]\n\n{chunk}",
            part + 1
        )
    }
}

type Job = tokio::sync::watch::Receiver<Option<Result<Transcript, String>>>;
/// Transcripts being fetched or transcribed, by video id or URL. A job outlives the tool call that
/// started it, so a long local transcription never hits the host's tool-call timeout.
static JOBS: LazyLock<Mutex<HashMap<String, Job>>> = LazyLock::new(Default::default);

/// Transcript of a tx video or episode id, or of a URL; None while it's still being made after
/// TRANSCRIPT_WAIT. Episodes use the transcript their feed publishes when there is one.
async fn transcript(db: &Db, video: &str) -> Result<Option<Transcript>> {
    let model = db::get_settings(&db.lock().unwrap())?.model;
    let v = if video.contains("://") {
        None
    } else {
        Some(
            db::video(&db.lock().unwrap(), video)?
                .with_context(|| format!("no video {video} in tx; pass a URL instead"))?,
        )
    };
    let url = v
        .as_ref()
        .map_or_else(|| video.to_string(), |v| v.url.clone());
    let mut rx = JOBS
        .lock()
        .unwrap()
        .entry(video.to_string())
        .or_insert_with(|| {
            let (tx, rx) = tokio::sync::watch::channel(None);
            tokio::spawn(async move {
                let silent: ytdlp::Progress = Box::new(|_| {});
                let got = crate::pipeline::transcript(
                    v.as_ref(),
                    &url,
                    &model,
                    &Default::default(),
                    &silent,
                )
                .await;
                let _ = tx.send(Some(got.map_err(|e| format!("{e:#}"))));
            });
            rx
        })
        .clone();
    let Ok(done) = tokio::time::timeout(TRANSCRIPT_WAIT, rx.wait_for(Option::is_some)).await else {
        return Ok(None);
    };
    let got = done.map_err(|_| anyhow!("transcription stopped"))?.clone();
    JOBS.lock().unwrap().remove(video);
    let t = got.expect("waited for Some").map_err(|e| anyhow!(e))?;
    Ok(Some(t))
}

async fn call(db: &Db, name: &str, args: &Value) -> Result<String> {
    Ok(match name {
        "get_profile" => {
            let conn = db.lock().unwrap();
            let learned = db::learned(&conn)?;
            serde_json::to_string_pretty(&json!({
                "profile": db::profile(&conn)?,
                "learned_from_sessions_at": learned.map(|l| l.at),
                "worth_your_time_from_score": db::get_settings(&conn)?.notify_min,
            }))?
        }
        "set_profile" => {
            let conn = db.lock().unwrap();
            let mut s = db::get_settings(&conn)?;
            s.profile = str_arg(args, "profile")?.trim().to_string();
            db::save_settings(&conn, &s)?;
            "Saved.".into()
        }
        "learn_from_sessions" => {
            let days = args["days"]
                .as_u64()
                .map_or(learn::DEFAULT_DAYS, |d| d.clamp(1, 365) as u32);
            let now = chrono::Utc::now();
            let prompts = tokio::task::spawn_blocking(move || sessions::collect(days, now)).await?;
            let activity = Activity::summarize(prompts, days, now);
            if activity.excerpts() == 0 {
                bail!(
                    "no prompts of theirs from the last {days} days in Claude Code, Codex or Oh My Pi sessions on this computer; ask them to describe themselves instead and save it with set_profile"
                );
            }
            let about = db::get_settings(&db.lock().unwrap())?.profile;
            format!(
                "{}\n\nThen call save_learned_profile with that profile and days={days}, show it to the user in full, and tell them \
                 they can ask for changes or to forget it. If they're setting tx up, call onboarding next.\n\n---\n\n{}",
                learn::prompt(days, &about, learn::Material::Below),
                activity.render()
            )
        }
        "save_learned_profile" => {
            let text = args["profile"].as_str().context("profile is required")?;
            let days = args["days"]
                .as_u64()
                .map_or(learn::DEFAULT_DAYS, |d| d.clamp(1, 365) as u32);
            let conn = db.lock().unwrap();
            if text.trim().is_empty() {
                db::forget_learned(&conn)?;
                "Forgot what tx learned from their sessions; it won't be refreshed.".into()
            } else {
                db::save_learned(&conn, &learn::profile(text)?, days)?;
                "Saved. Every analysis is now scored for it, and scheduled runs refresh it every 7 days.".into()
            }
        }
        "watch_channel" => {
            let refs: Vec<&str> = args["channels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if refs.is_empty() {
                bail!("missing channels");
            }
            let (mut watching, mut failed) = (Vec::new(), Vec::new());
            for r in refs {
                match feeds::add_channel(db, r).await {
                    Ok(title) => watching.push(title),
                    Err(e) => failed.push(format!("{r}: {e:#}")),
                }
            }
            let mut text = format!("Watching {}.", watching.join(", "));
            if !failed.is_empty() {
                text.push_str(&format!("\nNot found:\n{}", failed.join("\n")));
            }
            text
        }
        "unwatch_channel" => {
            if !db::set_enabled(&db.lock().unwrap(), str_arg(args, "channel_id")?, false)? {
                bail!("no such channel");
            }
            "Stopped watching.".into()
        }
        "list_channels" => {
            let only = args["watching_only"].as_bool().unwrap_or(true);
            let list: Vec<Value> = db::channels(&db.lock().unwrap())?
                .into_iter()
                .filter(|c| !only || c.enabled)
                .map(|c| json!({ "id": c.id, "title": c.title, "kind": if c.podcast { "podcast" } else { "youtube" },
                                 "watching": c.enabled, "analyzed": c.analyzed, "checked_at": c.checked_at }))
                .collect();
            serde_json::to_string_pretty(&list)?
        }
        "import_subscriptions" => {
            let (found, new) = match (args["file"].as_str(), args["browser"].as_str()) {
                (Some(f), _) if !f.trim().is_empty() => {
                    let f = f.trim();
                    let path: std::path::PathBuf = f
                        .strip_prefix("~/")
                        .and_then(|rest| dirs::home_dir().map(|h| h.join(rest)))
                        .unwrap_or_else(|| f.into());
                    let opml = path.extension().is_some_and(|e| {
                        e.eq_ignore_ascii_case("opml") || e.eq_ignore_ascii_case("xml")
                    });
                    if opml {
                        podcasts::import_opml(db, &path)?
                    } else {
                        feeds::import_takeout(db, &path)?
                    }
                }
                (_, Some(b)) if !b.trim().is_empty() => {
                    feeds::import_subscriptions(db, b.trim()).await?
                }
                _ => bail!("pass browser or file.\n\n{}", feeds::TAKEOUT_HINT),
            };
            format!(
                "Imported {found} subscriptions ({new} new to tx); imported channels aren't watched until chosen. Next: read the profile with \
                 get_profile, list the channels with list_channels (watching_only=false), and suggest the ones that fit \
                 the profile, with a few words on why. Watch them with watch_channel only after the user confirms or \
                 changes the list; don't watch all of them unless the user asks, since every watched channel's new \
                 videos get analyzed."
            )
        }
        "check_new_videos" => {
            let queued = feeds::poll(db).await?;
            let conn = db.lock().unwrap();
            let watched = db::channels(&conn)?.iter().filter(|c| c.enabled).count();
            let pending: Vec<Value> = db::pending(&conn)?.iter().map(video_json).collect();
            serde_json::to_string_pretty(
                &json!({ "watched_channels": watched, "new_since_last_check": queued, "waiting_for_analysis": pending }),
            )?
        }
        "get_transcript" => {
            let video = str_arg(args, "video")?;
            let stored = library::text(&db.lock().unwrap(), video, None)?;
            let text = match stored {
                Some(stored) => stored,
                None => {
                    let Some(t) = transcript(db, video).await? else {
                        return Ok("Still transcribing this one on the user's computer (long audio takes a few minutes). \
                                   Analyze other videos meanwhile, then call get_transcript again for it."
                            .into());
                    };
                    captions::render(&t, true)
                }
            };
            page(&text, args, "get_transcript")
        }
        "get_stored_transcript" => {
            let id = str_arg(args, "video_id")?;
            let variant = args["variant"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let conn = db.lock().unwrap();
            let Some(text) = library::text(&conn, id, variant)? else {
                let mut have = Vec::new();
                for v in ["captions", "precise", "timedout", "published"] {
                    if library::has(&conn, id, v)? {
                        have.push(v);
                    }
                }
                bail!(
                    "no stored {}transcript for {id}{}; use get_transcript to fetch or make one",
                    variant.map_or(String::new(), |v| format!("{v} ")),
                    if have.is_empty() {
                        String::new()
                    } else {
                        format!(" (stored: {})", have.join(", "))
                    }
                );
            };
            drop(conn);
            let call = match variant {
                Some(v) => format!("get_stored_transcript with video_id={id:?}, variant={v:?}"),
                None => format!("get_stored_transcript with video_id={id:?}"),
            };
            page(&text, args, &call)
        }
        "search_transcripts" => {
            let limit = args["limit"].as_i64().unwrap_or(10).clamp(1, 50);
            let since = args["since"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.parse().context("since must be a date, YYYY-MM-DD"))
                .transpose()?;
            let hits = library::search(&db.lock().unwrap(), str_arg(args, "query")?, since, limit)?;
            serde_json::to_string_pretty(&hits)?
        }
        "analysis_history" => {
            let list = history::analyses(&db.lock().unwrap(), str_arg(args, "video_id")?)?;
            serde_json::to_string_pretty(&list)?
        }
        "list_digests" => {
            let limit = args["limit"].as_i64().unwrap_or(10).clamp(1, 50);
            let list = history::digests(&db.lock().unwrap(), limit)?;
            serde_json::to_string_pretty(&list)?
        }
        "sync_transcripts" => {
            let limit = args["limit"].as_u64().map_or(50, |n| n.clamp(1, 500)) as usize;
            let channel = args["channel"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let summary = sync::collect(db, limit, channel).await?;
            serde_json::to_string_pretty(&summary)?
        }
        "save_analysis" => {
            let id = str_arg(args, "video_id")?;
            let a: AgentAnalysis =
                serde_json::from_value(args.clone()).context("invalid analysis")?;
            let md = report::compose(&a)?;
            let v = db::video(&db.lock().unwrap(), id)?
                .with_context(|| format!("no video {id} in tx"))?;
            // YouTube's feed has no lengths; a stored transcript does (looked up locally: reading
            // the transcript for the analysis stored it). Podcast feeds list them.
            let duration = if v.duration.is_some() || v.podcast {
                None
            } else {
                library::get(&db.lock().unwrap(), id, None)?.and_then(|t| t.duration)
            };
            if !db::save_analysis(
                &db.lock().unwrap(),
                id,
                a.relevance,
                a.verdict.trim(),
                &md,
                duration,
            )? {
                bail!("no video {id} in tx");
            }
            "Saved.".into()
        }
        "skip_video" => {
            if !db::mark_failed(
                &db.lock().unwrap(),
                str_arg(args, "video_id")?,
                str_arg(args, "reason")?,
            )? {
                bail!("no such video");
            }
            "Skipped; it will be retried on a later run.".into()
        }
        "pass_video" => {
            if !db::mark_passed(
                &db.lock().unwrap(),
                str_arg(args, "video_id")?,
                str_arg(args, "reason")?,
            )? {
                bail!("no such video");
            }
            "Passed; it won't be transcribed or shown.".into()
        }
        "find_podcasts" => {
            let found = podcasts::search(str_arg(args, "query")?).await?;
            if found.is_empty() {
                bail!(
                    "no podcasts found; try other words, or watch_channel with the show's RSS feed URL"
                );
            }
            serde_json::to_string_pretty(&found)?
        }
        "feed" => {
            let min = args["min_relevance"].as_i64().unwrap_or(0);
            let limit = args["limit"].as_i64().unwrap_or(20).clamp(1, 100);
            let list: Vec<Value> = db::analyzed(&db.lock().unwrap(), None, min, limit)?
                .iter()
                .map(video_json)
                .collect();
            serde_json::to_string_pretty(&list)?
        }
        "recent_videos" => {
            if let Err(e) = feeds::poll(db).await {
                eprintln!("tx: checking channels failed, listing known videos: {e:#}");
            }
            let channel = args["channel"]
                .as_str()
                .map(|s| s.trim().trim_start_matches('@'))
                .filter(|s| !s.is_empty());
            let limit = args["limit"].as_i64().unwrap_or(10).clamp(1, 50);
            let list: Vec<Value> = db::recent(&db.lock().unwrap(), channel, limit)?
                .iter()
                .map(video_json)
                .collect();
            if list.is_empty() {
                bail!("no videos for that channel in tx; watch it with watch_channel first");
            }
            serde_json::to_string_pretty(&list)?
        }
        "write_digest" => {
            let conn = db.lock().unwrap();
            let d = report::write_digest(&conn)?;
            crate::notify_digest(&d);
            let digest = match &d.path {
                Some(p) => format!("Digest written to {}\n\n{}", p.display(), d.markdown),
                None => d.markdown,
            };
            format!("{digest}\n\n---\n\n{}", debrief::request(&conn)?)
        }
        "save_debrief" => {
            let d = debrief::save(&db.lock().unwrap(), args)?;
            format!(
                "Saved: \"{}\", {} threads over {} videos, {} segments. Next, if you're talking with the user, show_videos without ids.",
                d.headline,
                d.threads.len(),
                d.video_ids.len(),
                d.script.as_ref().map_or(0, |s| s.segments.len())
            )
        }
        other => bail!("unknown tool {other}"),
    })
}

fn card_state(status: &str) -> &'static str {
    match status {
        "done" => "done",
        "error" => "failed",
        "passed" => "passed",
        _ => "new",
    }
}

/// The debrief as markdown, with the titles of the videos each thread runs through.
fn debrief_markdown(d: &debrief::Debrief, videos: &[db::Video]) -> String {
    let mut md = format!("## {}\n\n{}\n\n", d.headline, d.summary);
    for t in &d.threads {
        let titles: Vec<&str> = t
            .video_ids
            .iter()
            .filter_map(|id| videos.iter().find(|v| &v.id == id))
            .map(|v| v.title.as_str())
            .collect();
        md.push_str(&format!("**{}** {}", t.title, t.text));
        if !titles.is_empty() {
            md.push_str(&format!(" ({})", titles.join("; ")));
        }
        md.push_str("\n\n");
    }
    md
}

/// `show_videos`: cards (`structuredContent`, rendered by CARDS_HTML) for hosts with MCP Apps, and
/// the same content as markdown for the rest. Without ids it's the last week's brief, or the
/// latest analyzed videos when the week has none.
fn show_videos(db: &Db, args: &Value, ui: bool) -> Result<Value> {
    let conn = db.lock().unwrap();
    let profile = db::profile(&conn)?;
    let min_relevance = args["min_relevance"].as_i64().unwrap_or(0);
    let mut days = None;
    let mut videos: Vec<db::Video> = match args["video_ids"].as_array() {
        Some(ids) if !ids.is_empty() => ids
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|id| db::video(&conn, id).transpose())
            .collect::<Result<_>>()?,
        _ => {
            let mut week = db::week(
                &conn,
                debrief::DAYS,
                false,
                args["limit"]
                    .as_i64()
                    .unwrap_or(debrief::MAX_VIDEOS)
                    .clamp(1, debrief::MAX_VIDEOS),
            )?;
            week.retain(|v| v.relevance.unwrap_or(0) >= min_relevance);
            if week.is_empty() {
                db::analyzed(
                    &conn,
                    None,
                    min_relevance,
                    args["limit"].as_i64().unwrap_or(10).clamp(1, 50),
                )?
            } else {
                days = Some(debrief::DAYS);
                week
            }
        }
    };
    let debrief =
        debrief::stored(&conn)?.filter(|d| videos.iter().any(|v| d.video_ids.contains(&v.id)));
    drop(conn);
    if videos.is_empty() {
        bail!("none of these videos are in tx");
    }
    // Watch first, then skim, skip, not analyzed; best score, then newest, first within each.
    let rank = |v: &db::Video| match v.analysis.as_deref().map(|a| report::parts(a).advice) {
        _ if v.status != "done" => 3,
        Some(a) if a == "watch" => 0,
        Some(a) if a == "skim" => 1,
        _ => 2,
    };
    videos.sort_by_cached_key(|v| {
        (
            rank(v),
            std::cmp::Reverse((v.relevance, v.published.clone())),
        )
    });
    let mut cards = Vec::new();
    let mut md = String::new();
    for v in &videos {
        let state = card_state(&v.status);
        let p = report::parts(v.analysis.as_deref().unwrap_or_default());
        // Podcast timestamps open the audio file at that second (a media fragment).
        let at_url = |at: &Option<String>| {
            at.as_deref().and_then(report::seconds).map(|s| {
                if v.podcast {
                    format!("{}#t={s}", v.url)
                } else {
                    format!("{}&t={s}s", v.url)
                }
            })
        };
        let page = if v.podcast {
            v.link.as_deref().unwrap_or(&v.url)
        } else {
            &v.url
        };
        let length = v.duration.map(captions::fmt_time);
        let title = v.title.replace(['[', ']'], "");
        md.push_str(&format!("### [{title}]({page})\n"));
        let mut meta = vec![
            v.channel.clone(),
            chrono::DateTime::parse_from_rfc3339(&v.published)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_else(|_| v.published.clone()),
        ];
        meta.extend(length.clone());
        match v.relevance {
            Some(r) if v.status == "done" => {
                md.push_str(&format!(
                    "**{r}/5 · {}** · {}\n\n",
                    p.advice,
                    meta.join(" · ")
                ));
                md.push_str(&format!(
                    "{}\n\n{}\n\n",
                    v.verdict.as_deref().unwrap_or_default(),
                    p.tldr
                ));
                if !p.takeaways.is_empty() {
                    md.push_str("**For you:**\n");
                }
                for t in &p.takeaways {
                    match (&t.at, at_url(&t.at)) {
                        (Some(at), Some(u)) => md.push_str(&format!("- [{at}]({u}) {}\n", t.text)),
                        _ => md.push_str(&format!("- {}\n", t.text)),
                    }
                }
                md.push('\n');
            }
            _ => md.push_str(&format!(
                "{} · {}\n\n",
                meta.join(" · "),
                match (state, &v.error) {
                    ("failed", Some(e)) => format!("couldn't be analyzed: {e}"),
                    ("passed", Some(e)) => format!("passed: {e}"),
                    _ => "not analyzed yet".into(),
                }
            )),
        }
        let mut card = json!({
            "id": v.id, "title": v.title, "channel": v.channel, "url": page, "published": v.published,
            "podcast": v.podcast, "length": length, "state": state,
            "thumbnail": if v.podcast { v.image.clone() } else { Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", v.id)) },
            "analyzed": v.status == "done", "relevance": v.relevance, "verdict": v.verdict, "tldr": p.tldr,
            "takeaways": p.takeaways.iter().map(|t| json!({ "text": t.text, "at": t.at, "url": at_url(&t.at) })).collect::<Vec<_>>(),
            "advice": p.advice, "skim_from": p.skim_from, "skim_to": p.skim_to, "skim_url": at_url(&p.skim_from),
            "reason": p.reason,
        });
        if matches!(state, "failed" | "passed") {
            card["error"] = json!(v.error);
        }
        cards.push(card);
    }
    let debrief_md = debrief.as_ref().map(|d| debrief_markdown(d, &videos));
    let text = if ui {
        let list: Vec<String> = videos
            .iter()
            .map(|v| {
                format!(
                    "- {} ({}): {}",
                    v.title,
                    v.id,
                    v.relevance
                        .map_or("not analyzed".into(), |r| format!("{r}/5"))
                )
            })
            .collect();
        let shown = match &debrief {
            Some(d) => format!(
                " with the debrief on top (\"{}\"), so don't restate it either",
                d.headline
            ),
            None => String::new(),
        };
        format!(
            "The user now sees these {} videos as cards with thumbnails, scores, TL;DRs and timestamped takeaways{shown}. \
             Don't repeat them; add at most two sentences (for example, which to watch first).\n\n{}",
            videos.len(),
            list.join("\n")
        )
    } else {
        format!(
            "Show the user this markdown as is, then add at most two sentences:\n\n{}{md}",
            debrief_md.unwrap_or_default()
        )
    };
    let mut structured = json!({ "videos": cards, "profile": profile, "debrief": debrief });
    if let Some(days) = days {
        structured["days"] = json!(days);
    }
    Ok(json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
    }))
}

/// What the connected app told us about itself at `initialize`.
#[derive(Default)]
struct Session {
    /// It renders MCP Apps (the brief and the setup panel).
    ui: bool,
    /// Its name (clientInfo), to run the daily brief with the same agent.
    client: String,
}

async fn handle(db: &Db, session: &mut Session, msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone(); // notifications get no reply
    let method = msg["method"].as_str().unwrap_or_default();
    let params = &msg["params"];
    let result = match method {
        "initialize" => {
            session.ui = params["capabilities"]["extensions"]
                .get(UI_EXTENSION)
                .is_some();
            session.client = params["clientInfo"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
                "serverInfo": { "name": "tx", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "prompts/list" => Ok(json!({ "prompts": guide::prompts() })),
        "prompts/get" => guide::prompt(
            params["name"].as_str().unwrap_or_default(),
            &params["arguments"],
        )
        .map_err(|e| json!({ "code": -32602, "message": format!("{e:#}") })),
        "resources/list" => Ok(json!({ "resources": [
            { "uri": CARDS_URI, "name": "Video cards", "mimeType": CARDS_MIME }
        ] })),
        "resources/read" if params["uri"] == CARDS_URI => {
            // Podcast artwork lives on each show's own host; allow the hosts of watched shows.
            // Video thumbnails, channel avatars (setup search), and Apple's podcast artwork; video
            // streams from Google's CDN (media-src), and the narration audio as blob:/data: URLs.
            let mut hosts: Vec<String> = [
                "https://i.ytimg.com",
                "https://yt3.ggpht.com",
                "https://yt3.googleusercontent.com",
                "https://*.mzstatic.com",
                "https://*.googlevideo.com",
                "blob:",
                "data:",
            ]
            .map(String::from)
            .to_vec();
            for c in db::channels(&db.lock().unwrap()).unwrap_or_default() {
                let origin = c.image.as_deref().and_then(|u| {
                    let (scheme, rest) = u.split_once("://")?;
                    Some(format!("{scheme}://{}", rest.split('/').next()?))
                });
                if let Some(o) = origin.filter(|o| o.starts_with("https://") && !hosts.contains(o))
                {
                    hosts.push(o);
                }
            }
            Ok(json!({ "contents": [{
                "uri": CARDS_URI, "mimeType": CARDS_MIME, "text": CARDS_HTML,
                "_meta": { "ui": { "csp": {
                    "resourceDomains": hosts,
                }, "prefersBorder": false } },
            }] }))
        }
        "resources/read" => Err(json!({ "code": -32002, "message": "resource not found" })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let empty = json!({});
            let args = params.get("arguments").unwrap_or(&empty);
            let text = |t: String| json!({ "content": [{ "type": "text", "text": t }] });
            let result = match name {
                "show_videos" => show_videos(db, args, session.ui),
                "onboarding" => guide::onboarding(db, args, session.ui),
                "status" => {
                    guide::status(db).and_then(|s| Ok(text(serde_json::to_string_pretty(&s)?)))
                }
                "set_daily_brief" => guide::set_daily_brief(db, args, &session.client).map(text),
                // The setup panel's own tools: structured results for the view, plus text for any agent.
                "search_sources" | "channel_details" | "suggest_channels" | "screen_now" => {
                    let out = match name {
                        "search_sources" => {
                            guide::search_sources(db, args["query"].as_str().unwrap_or_default())
                                .await
                        }
                        "channel_details" => guide::channel_details(db, args).await,
                        "suggest_channels" => guide::suggest_channels(db, &session.client).await,
                        _ => guide::screen_now(db, &session.client).await,
                    };
                    out.and_then(|v| Ok(json!({ "content": [{ "type": "text", "text": serde_json::to_string(&v)? }], "structuredContent": v })))
                }
                _ => call(db, name, args).await.map(text),
            };
            // First use in an app: until setup is done, steer the agent to the setup panel.
            const SETUP: [&str; 16] = [
                "status",
                "onboarding",
                "set_profile",
                "learn_from_sessions",
                "save_learned_profile",
                "get_profile",
                "watch_channel",
                "unwatch_channel",
                "import_subscriptions",
                "find_podcasts",
                "list_channels",
                "set_daily_brief",
                "search_sources",
                "channel_details",
                "suggest_channels",
                "screen_now",
            ];
            let result = match result {
                Ok(mut r) if !SETUP.contains(&name) && guide::needs_setup(db).unwrap_or(false) => {
                    let how = if session.ui {
                        "show the onboarding panel so they can set it up in a minute"
                    } else {
                        "call onboarding and walk them through setup in chat"
                    };
                    let note = format!(
                        "Note: tx isn't set up yet (no profile, or nothing followed). Before going on, {how}; then come back to this."
                    );
                    if let Some(c) = r["content"].as_array_mut() {
                        c.insert(0, json!({ "type": "text", "text": note }));
                    }
                    Ok(r)
                }
                other => other,
            };
            Ok(result.unwrap_or_else(|e| {
                json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
            }))
        }
        _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    })
}

/// The view's media tools. A first call downloads yt-dlp or the voice and a call can take seconds,
/// so `serve` runs them beside other requests: the view asks for a video URL and narration lines
/// at once.
const MEDIA_TOOLS: [&str; 2] = ["video_stream", "narrate"];

async fn media(name: &str, args: &Value) -> Result<Value> {
    let (text, structured) = match name {
        "video_stream" => {
            let s = ytdlp::stream(str_arg(args, "video_id")?).await?;
            let expires_at = s.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true);
            (
                format!("{} ({}p, valid until {expires_at})", s.url, s.height),
                json!({ "url": s.url, "mime": s.mime, "height": s.height, "expires_at": expires_at }),
            )
        }
        _ => {
            let lang = args["lang"].as_str().unwrap_or("en");
            let n = tts::narrate(str_arg(args, "text")?, lang).await?;
            (
                format!("{:.1} s of narration", n.ms as f64 / 1000.0),
                json!({ "audio": STANDARD.encode(&n.wav), "ms": n.ms }),
            )
        }
    };
    Ok(json!({ "content": [{ "type": "text", "text": text }], "structuredContent": structured }))
}

async fn send(out: &tokio::sync::Mutex<tokio::io::Stdout>, reply: &Value) -> Result<()> {
    let mut out = out.lock().await;
    out.write_all(format!("{reply}\n").as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

pub async fn serve() -> Result<()> {
    let db: Db = Mutex::new(db::connect()?);
    let mut session = Session::default();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let out = Arc::new(tokio::sync::Mutex::new(tokio::io::stdout()));
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => {
                let params = &msg["params"];
                match (params["name"].as_str(), msg.get("id")) {
                    (Some(name), Some(id))
                        if msg["method"] == "tools/call" && MEDIA_TOOLS.contains(&name) =>
                    {
                        let (id, name, args, out) = (
                            id.clone(),
                            name.to_string(),
                            params["arguments"].clone(),
                            out.clone(),
                        );
                        tokio::spawn(async move {
                            let result = media(&name, &args).await.unwrap_or_else(|e| {
                                json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
                            });
                            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                            if let Err(e) = send(&out, &reply).await {
                                eprintln!("tx mcp: can't reply: {e}");
                            }
                        });
                        continue;
                    }
                    _ => handle(&db, &mut session, &msg).await,
                }
            }
            Err(e) => Some(
                json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } }),
            ),
        };
        if let Some(r) = reply {
            send(&out, &r).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_transcripts_come_in_parts_at_paragraph_boundaries() {
        let para = format!("{}\n\n", "x".repeat(PART_CHARS / 2 - 10));
        let text = para.repeat(5);
        let first = page(
            &text,
            &json!({}),
            "get_stored_transcript with video_id=\"a\"",
        );
        assert!(first.starts_with(
            "[Part 1 of 3. Call get_stored_transcript with video_id=\"a\" with part=2"
        ));
        let middle = page(&text, &json!({ "part": 2 }), "c");
        let last = page(&text, &json!({ "part": 3 }), "c");
        assert!(last.starts_with("[Part 3 of 3. End of transcript."));
        let joined: String = [&first, &middle, &last]
            .iter()
            .map(|p| p.split_once("\n\n").unwrap().1)
            .collect();
        assert_eq!(joined, text);
        // A short one has no note and is returned whole.
        assert_eq!(page("short\n\n", &json!({ "part": 9 }), "c"), "short\n\n");
    }
}
