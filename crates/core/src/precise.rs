//! `tx --precise`: the most accurate transcript tx can make without a paid speech API.
//!
//! Independent transcripts of the same audio (YouTube captions with word timings, Parakeet, optionally a
//! glossary-prompted Whisper) are aligned word by word (`words::align`). Words every source agrees on are
//! kept; each disagreement is settled by a fixed order of rules (all equal, only one source has words,
//! 2-of-3 majority) and, when those do not decide it, by the user's own coding agent, which may only choose
//! among the candidates or spell a name from the glossary. Optional speaker labels come from diarization.

use crate::captions::{self, Seg, Transcript, fmt_time};
use crate::parakeet::{self, Turn};
use crate::words::{Hypothesis, Region, Word, align, key};
use crate::ytdlp::{self, Progress};
use crate::{agent, audio, db, library, paths, whisper};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Disagreements per agent call, at most.
pub const BATCH_ITEMS: usize = 60;
/// Agent calls running at once.
pub const PARALLEL_CALLS: usize = 3;
/// Characters of items per agent call, at most (a batch is cut earlier than `BATCH_ITEMS` when it is long).
const BATCH_CHARS: usize = 24_000;
/// Agreed words shown on each side of a disagreement.
const CONTEXT_WORDS: usize = 12;
/// A disagreement whose longest option has more words than this is not sent to the agent: it is an
/// alignment failure, not a spelling question.
const MAX_REGION_WORDS: usize = 40;
/// A disagreement in which a source has no words and the others have more than this many is aligned
/// again without the missing source (captions that start late or end early).
const REALIGN_MIN: usize = 8;
/// Glossary characters shown to the agent, and handed to Whisper as its initial prompt.
const AGENT_GLOSSARY_CHARS: usize = 3_000;
const WHISPER_PROMPT_CHARS: usize = 400;
const MAX_TERMS: usize = 400;

// ---------------------------------------------------------------------------------------------
// Output types
// ---------------------------------------------------------------------------------------------

/// How a word of the final transcript was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Every source heard it.
    Agree,
    /// Two of three sources heard it.
    Majority,
    /// Only one source had words for the stretch.
    Single,
    /// The agent chose it.
    Adjudicated,
    /// The agent was not asked, failed, or its answer was rejected; the first source's wording stands.
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FinalWord {
    pub text: String,
    pub start: f64,
    pub end: f64,
    pub conf: Option<f32>,
    pub speaker: Option<u32>,
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionOption {
    pub source: String,
    pub text: String,
}

/// One disagreement the rules could not settle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub id: usize,
    pub start: f64,
    pub end: f64,
    pub options: Vec<DecisionOption>,
    pub chosen: String,
    /// The agent's answer passed validation. `false`: `chosen` is the fallback wording.
    pub accepted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub agree: usize,
    pub majority: usize,
    pub single: usize,
    pub adjudicated: usize,
    pub unresolved: usize,
    /// Disagreements that needed a decision beyond the fixed rules.
    pub decisions: usize,
    pub accepted: usize,
    pub agent_calls: usize,
    /// Windows re-transcribed by `whisper-differ`, seconds of audio in them, and seconds Whisper ran
    /// (windows already in the cache cost nothing).
    #[serde(default)]
    pub whisper_windows: usize,
    #[serde(default)]
    pub whisper_audio_s: f64,
    #[serde(default)]
    pub whisper_s: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Output {
    pub title: String,
    pub url: String,
    pub sources: Vec<String>,
    pub agent: Option<String>,
    pub counts: Counts,
    pub words: Vec<FinalWord>,
    pub decisions: Vec<Decision>,
    /// Every call to the agent, with the full prompt and the raw reply, for traces.
    pub agent_calls: Vec<AgentCall>,
}

/// One attempt to ask the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentCall {
    /// Instructions and items, as the agent got them.
    pub prompt: String,
    /// The agent's raw reply (empty when the call failed).
    pub reply: String,
    pub latency_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// Glossary
// ---------------------------------------------------------------------------------------------

/// Names and terms the video is likely to contain: they steer Whisper and the agent's spelling choices.
#[derive(Debug, Clone, Default)]
pub struct Glossary {
    terms: Vec<String>,
    tokens: HashSet<String>,
}

impl Glossary {
    /// Terms in priority order; duplicates (ignoring case) are dropped.
    pub fn new(terms: Vec<String>) -> Self {
        let mut seen = HashSet::new();
        let mut kept = Vec::new();
        let mut tokens = HashSet::new();
        for t in terms {
            let t = t.trim().to_string();
            if t.is_empty() || !seen.insert(t.to_lowercase()) {
                continue;
            }
            tokens.insert(key(&t));
            tokens.extend(t.split_whitespace().map(key));
            kept.push(t);
        }
        tokens.remove("");
        Self {
            terms: kept,
            tokens,
        }
    }

    pub fn terms(&self) -> &[String] {
        &self.terms
    }

    /// Whether `token` (compared by `key`) is a glossary term or part of one.
    pub fn knows(&self, token: &str) -> bool {
        self.tokens.contains(&key(token))
    }

    /// Terms joined by ", ", whole terms only, at most `max_chars` characters.
    pub fn joined(&self, max_chars: usize) -> String {
        let mut out = String::new();
        for t in &self.terms {
            let extra = t.chars().count() + if out.is_empty() { 0 } else { 2 };
            if out.chars().count() + extra > max_chars {
                break;
            }
            if !out.is_empty() {
                out.push_str(", ");
            }
            out.push_str(t);
        }
        out
    }

    /// Initial prompt for Whisper, within its prompt budget.
    pub fn whisper_prompt(&self) -> Option<String> {
        Some(self.joined(WHISPER_PROMPT_CHARS)).filter(|p| !p.is_empty())
    }
}

/// Words that start a sentence or head a title without being names.
const STOP: &[&str] = &[
    "the",
    "a",
    "an",
    "and",
    "or",
    "but",
    "so",
    "if",
    "then",
    "than",
    "that",
    "this",
    "these",
    "those",
    "there",
    "here",
    "what",
    "when",
    "where",
    "which",
    "who",
    "whom",
    "whose",
    "why",
    "how",
    "for",
    "with",
    "without",
    "from",
    "into",
    "onto",
    "over",
    "under",
    "about",
    "after",
    "before",
    "between",
    "through",
    "during",
    "while",
    "your",
    "you",
    "yours",
    "our",
    "ours",
    "its",
    "his",
    "her",
    "their",
    "they",
    "them",
    "she",
    "him",
    "we",
    "me",
    "my",
    "mine",
    "are",
    "was",
    "were",
    "been",
    "being",
    "have",
    "has",
    "had",
    "does",
    "did",
    "doing",
    "will",
    "would",
    "could",
    "should",
    "can",
    "may",
    "might",
    "must",
    "not",
    "yes",
    "all",
    "any",
    "some",
    "more",
    "most",
    "much",
    "many",
    "very",
    "just",
    "also",
    "only",
    "even",
    "still",
    "now",
    "new",
    "best",
    "top",
    "get",
    "got",
    "getting",
    "use",
    "using",
    "used",
    "make",
    "making",
    "build",
    "building",
    "learn",
    "learning",
    "guide",
    "tutorial",
    "introduction",
    "complete",
    "full",
    "free",
    "part",
    "episode",
    "vs",
    "review",
    "watch",
    "subscribe",
    "like",
    "comment",
    "share",
    "follow",
    "join",
    "check",
    "see",
    "let",
    "lets",
    "today",
    "thanks",
    "thank",
    "please",
    "welcome",
    "hello",
    "hey",
    "let's",
    "don't",
    "it's",
    "i'm",
    "i've",
    "i'll",
    "i'd",
    "we're",
    "we've",
    "you're",
    "you've",
    "they're",
    "ok",
    "okay",
    "one",
    "two",
    "three",
    "first",
    "second",
    "next",
    "last",
    "every",
    "each",
    "other",
    "another",
    "such",
    "own",
    "same",
    "both",
    "either",
    "neither",
    "through",
    "again",
    "once",
    "chapter",
    "intro",
    "outro",
    "link",
    "links",
    "video",
    "videos",
    "channel",
    "sponsor",
    "sponsored",
];

fn is_dotted(tok: &str) -> bool {
    let parts: Vec<&str> = tok.split('.').collect();
    if parts.len() < 2
        || parts.iter().any(|p| p.is_empty())
        || !parts.iter().all(|p| {
            p.chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        })
        || parts.iter().all(|p| p.chars().count() < 2)
    {
        return false;
    }
    // "works.Then" is a missing space; "Node.js", "CLAUDE.md", "ASP.NET", "example.com" end in a short
    // all-lowercase or all-uppercase extension.
    let last = parts[parts.len() - 1];
    last.chars().count() <= 5
        && (!last.chars().any(char::is_uppercase) || !last.chars().any(char::is_lowercase))
}

fn is_camel(tok: &str) -> bool {
    let chars: Vec<char> = tok.chars().collect();
    chars
        .windows(2)
        .any(|w| w[0].is_lowercase() && w[1].is_uppercase())
}

fn is_term(tok: &str, sentence_start: bool) -> bool {
    let letters = tok.chars().filter(|c| c.is_alphabetic()).count();
    if letters == 0 || tok.chars().count() < 2 || STOP.contains(&tok.to_lowercase().as_str()) {
        return false;
    }
    if tok.chars().any(|c| c.is_ascii_digit()) {
        // "3rd", "10x", "5min" are quantities, "GPT-5", "o3", "H100" are names.
        let rest = tok.trim_start_matches(|c: char| c.is_ascii_digit());
        let quantity = rest.len() < tok.len()
            && rest.chars().count() <= 3
            && rest.chars().all(char::is_lowercase);
        return !quantity;
    }
    if is_dotted(tok) || is_camel(tok) {
        return true;
    }
    if tok
        .chars()
        .filter(|c| c.is_alphabetic())
        .all(char::is_uppercase)
    {
        return true;
    }
    tok.chars().next().is_some_and(char::is_uppercase) && letters >= 3 && !sentence_start
}

/// Candidate names and terms in free text: CamelCase, dotted names (`CLAUDE.md`), words with digits,
/// ALL-CAPS acronyms, and capitalised words that are neither stop words nor sentence starts. First
/// appearance order, case-insensitive dedup; URLs are skipped.
pub fn extract_terms(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let mut start = true;
        for raw in line.split_whitespace() {
            let sentence_start = std::mem::replace(&mut start, raw.ends_with(['.', '?', '!', ':']));
            if raw.contains("://") || raw.contains('/') || raw.to_lowercase().starts_with("www.") {
                continue;
            }
            let mut tok = raw.trim_matches(|c: char| !c.is_alphanumeric());
            for possessive in ["'s", "’s"] {
                tok = tok.strip_suffix(possessive).unwrap_or(tok);
            }
            if is_term(tok, sentence_start) && seen.insert(tok.to_lowercase()) {
                out.push(tok.to_string());
            }
        }
    }
    out
}

/// One term per line; blank lines and `#` comments skipped.
pub fn parse_glossary_file(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Terms from a video's metadata, most reliable first: the user's own terms, the channel, the title,
/// chapter titles, tags, then the description.
pub fn video_terms(
    user: Vec<String>,
    uploader: Option<&str>,
    title: &str,
    chapters: &[String],
    tags: &[String],
    description: &str,
) -> Vec<String> {
    let mut terms = user;
    if let Some(u) = uploader.map(str::trim).filter(|u| !u.is_empty()) {
        if u.split_whitespace().count() <= 4 {
            terms.push(u.to_string());
        }
        terms.extend(extract_terms(u));
    }
    terms.extend(extract_terms(title));
    for c in chapters {
        terms.extend(extract_terms(c));
    }
    terms.extend(extract_terms(&tags.join("\n")));
    terms.extend(extract_terms(description));
    terms.truncate(MAX_TERMS);
    terms
}

fn info_terms(info: &Value, user: Vec<String>) -> Vec<String> {
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let chapters: Vec<String> = info["chapters"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| c["title"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    video_terms(
        user,
        info["channel"].as_str().or(info["uploader"].as_str()),
        info["title"].as_str().unwrap_or_default(),
        &chapters,
        &strings(&info["tags"]),
        info["description"].as_str().unwrap_or_default(),
    )
}

// ---------------------------------------------------------------------------------------------
// Combining
// ---------------------------------------------------------------------------------------------

/// A disagreement waiting for the agent. `options[i]` is hypothesis i's wording (may be empty).
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub id: usize,
    pub start: f64,
    pub end: f64,
    pub options: Vec<Vec<Word>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Slot {
    Done(Vec<FinalWord>),
    Pending(Pending),
}

/// Alignment of all hypotheses with every disagreement either settled by a rule or pending.
#[derive(Debug, Clone)]
pub struct Combined {
    /// Short source names, one per hypothesis, in hypothesis order.
    pub labels: Vec<String>,
    pub slots: Vec<Slot>,
}

/// "parakeet-tdt-0.6b-v3" → "parakeet", "captions en-orig (auto)" → "captions".
fn short_label(source: &str) -> String {
    source
        .split([' ', '-'])
        .next()
        .unwrap_or(source)
        .to_string()
}

fn finalize(words: &[Word], status: Status) -> Vec<FinalWord> {
    words
        .iter()
        .map(|w| FinalWord {
            text: w.text.clone(),
            start: w.start,
            end: w.end,
            conf: w.conf,
            speaker: None,
            status,
        })
        .collect()
}

fn keys(words: &[Word]) -> Vec<String> {
    words.iter().map(|w| key(&w.text)).collect()
}

/// The wording that stands when nothing better is known: the pivot's, or the first source that has words.
fn fallback(options: &[Vec<Word>]) -> &[Word] {
    options
        .iter()
        .find(|o| !o.is_empty())
        .map_or(&[][..], Vec::as_slice)
}

/// Settle one disagreement: (a) all sources with words agree, (b) only one has words, (c) two of three
/// agree, (d) otherwise it goes to the agent. A source without words for a long stretch (captions that
/// start late) is dropped and the others aligned again, so only their real differences remain.
fn resolve(options: Vec<Vec<Word>>, realigned: bool, slots: &mut Vec<Slot>, next_id: &mut usize) {
    let present: Vec<usize> = (0..options.len())
        .filter(|&i| !options[i].is_empty())
        .collect();
    let Some(&first) = present.first() else {
        return;
    };
    if present.len() == 1 {
        slots.push(Slot::Done(finalize(&options[first], Status::Single)));
        return;
    }
    let k: Vec<Vec<String>> = options.iter().map(|o| keys(o)).collect();
    if present.iter().all(|&i| k[i] == k[first]) {
        slots.push(Slot::Done(finalize(&options[first], Status::Agree)));
        return;
    }
    if options.len() == 3
        && let Some(&(a, _)) = [(0, 1), (0, 2), (1, 2)]
            .iter()
            .find(|&&(a, b)| k[a] == k[b])
    {
        slots.push(Slot::Done(finalize(&options[a], Status::Majority)));
        return;
    }
    let longest = options.iter().map(Vec::len).max().unwrap_or(0);
    if !realigned && present.len() < options.len() && longest > REALIGN_MIN {
        let hyps: Vec<Hypothesis> = present
            .iter()
            .map(|&i| Hypothesis {
                source: String::new(),
                words: options[i].clone(),
            })
            .collect();
        for region in align(&hyps) {
            match region {
                Region::Agree { words } => {
                    slots.push(Slot::Done(finalize(&words, Status::Agree)));
                }
                Region::Differ { options: sub, .. } => {
                    let mut full = vec![Vec::new(); options.len()];
                    for (j, &i) in present.iter().enumerate() {
                        full[i] = sub[j].clone();
                    }
                    resolve(full, true, slots, next_id);
                }
            }
        }
        return;
    }
    if longest > MAX_REGION_WORDS {
        slots.push(Slot::Done(finalize(&options[first], Status::Unresolved)));
        return;
    }
    let all = || options.iter().flatten();
    let start = all().map(|w| w.start).fold(f64::INFINITY, f64::min);
    let end = all().map(|w| w.end).fold(f64::NEG_INFINITY, f64::max);
    slots.push(Slot::Pending(Pending {
        id: *next_id,
        start,
        end,
        options,
    }));
    *next_id += 1;
}

/// Align `hyps` (pivot = `hyps[0]`) and settle every disagreement the fixed rules can.
pub fn combine(hyps: &[Hypothesis]) -> Combined {
    let mut slots = Vec::new();
    let mut next_id = 1;
    for region in align(hyps) {
        match region {
            Region::Agree { words } => slots.push(Slot::Done(finalize(&words, Status::Agree))),
            Region::Differ { options, .. } => resolve(options, false, &mut slots, &mut next_id),
        }
    }
    Combined {
        labels: hyps.iter().map(|h| short_label(&h.source)).collect(),
        slots,
    }
}

impl Combined {
    pub fn pending(&self) -> impl Iterator<Item = &Pending> {
        self.slots.iter().filter_map(|s| match s {
            Slot::Pending(p) => Some(p),
            Slot::Done(_) => None,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Adjudication: prompt, parsing, validation, applying
// ---------------------------------------------------------------------------------------------

/// What the agent sees of one disagreement.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: usize,
    pub start: f64,
    pub before: String,
    pub after: String,
    /// Sources that wrote the same words are listed together; an empty text means "nothing".
    pub options: Vec<(String, String)>,
}

fn join_words<'a>(words: impl Iterator<Item = &'a str>) -> String {
    words.collect::<Vec<_>>().join(" ")
}

/// The disagreements with `CONTEXT_WORDS` words of settled (or, next to another disagreement, fallback)
/// text on both sides.
pub fn items(c: &Combined) -> Vec<Item> {
    let provisional = |slot: &Slot| -> Vec<String> {
        match slot {
            Slot::Done(ws) => ws.iter().map(|w| w.text.clone()).collect(),
            Slot::Pending(p) => fallback(&p.options)
                .iter()
                .map(|w| w.text.clone())
                .collect(),
        }
    };
    let mut out = Vec::new();
    for (s, slot) in c.slots.iter().enumerate() {
        let Slot::Pending(p) = slot else { continue };
        let mut before: Vec<String> = Vec::new();
        for prev in c.slots[..s].iter().rev() {
            let mut ws = provisional(prev);
            ws.reverse();
            before.extend(ws);
            if before.len() >= CONTEXT_WORDS {
                break;
            }
        }
        before.truncate(CONTEXT_WORDS);
        before.reverse();
        let mut after: Vec<String> = Vec::new();
        for next in &c.slots[s + 1..] {
            after.extend(provisional(next));
            if after.len() >= CONTEXT_WORDS {
                break;
            }
        }
        after.truncate(CONTEXT_WORDS);

        let mut options: Vec<(Vec<String>, Vec<String>, String)> = Vec::new(); // (keys, labels, text)
        for (i, o) in p.options.iter().enumerate() {
            let k = keys(o);
            let label = c.labels.get(i).cloned().unwrap_or_default();
            let confs: Vec<f32> = o.iter().filter_map(|w| w.conf).collect();
            let label = if confs.is_empty() {
                label
            } else {
                format!(
                    "{label} (p={:.2})",
                    confs.iter().sum::<f32>() / confs.len() as f32
                )
            };
            match options.iter_mut().find(|(ok, _, _)| *ok == k) {
                Some((_, labels, _)) => labels.push(label),
                None => options.push((
                    k,
                    vec![label],
                    join_words(o.iter().map(|w| w.text.as_str())),
                )),
            }
        }
        out.push(Item {
            id: p.id,
            start: p.start,
            before: before.join(" "),
            after: after.join(" "),
            options: options
                .into_iter()
                .map(|(_, labels, text)| (labels.join(", "), text))
                .collect(),
        });
    }
    out
}

fn render_item(it: &Item) -> String {
    let mut s = format!(
        "[{}] at {}\nbefore: {}\n",
        it.id,
        fmt_time(it.start),
        it.before
    );
    for (labels, text) in &it.options {
        let text = if text.is_empty() { "(nothing)" } else { text };
        s.push_str(&format!("- {labels}: {text}\n"));
    }
    s.push_str(&format!("after: {}\n", it.after));
    s
}

/// Consecutive item ranges, each within `max_items` and (unless one item alone is longer) `max_chars`.
fn batch_ranges(rendered: &[String], max_items: usize, max_chars: usize) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let (mut from, mut chars) = (0, 0);
    for (i, r) in rendered.iter().enumerate() {
        let len = r.len() + 1;
        if i > from && (i - from >= max_items || chars + len > max_chars) {
            out.push(from..i);
            (from, chars) = (i, 0);
        }
        chars += len;
    }
    if from < rendered.len() {
        out.push(from..rendered.len());
    }
    out
}

/// The standing instructions of every agent call.
pub const INSTRUCTIONS: &str = r#"You settle disagreements between automatic transcripts of the same audio. In each numbered item, several transcribers heard the same stretch of speech differently. Decide which wording was most likely spoken, using the words around it, the video title and the glossary of names and terms from the video.

Rules:
- Choose one of the listed options, or build the stretch only from the words of the options, changing nothing but the spelling of a name or term to match the glossary. Example: options "clawed md" and "Claude MD" with the glossary term CLAUDE.md can be answered "CLAUDE.md".
- Never paraphrase, summarize, reorder, correct grammar or style, or add or remove words beyond choosing between the options or spelling a term. Do not write a word that no option and no glossary term contains.
- Keep the casing and punctuation of the option you choose.
- "(nothing)" means that transcriber heard no words there. To choose it, answer with an empty string.
- A transcriber's p, when shown, is its mean token probability for those words: a low p means it was unsure.
- Answer with ONLY a JSON object mapping every item id to the text of the stretch, for example {"12": "Claude Code", "13": ""}. No other text and no code fences."#;

fn prompt_body(title: &str, glossary: &Glossary, rendered: &[String]) -> String {
    format!(
        "Video title: {title}\n\nGlossary: {}\n\nItems:\n\n{}",
        glossary.joined(AGENT_GLOSSARY_CHARS),
        rendered.join("\n")
    )
}

/// `{"12": "text"}` from an agent's reply, tolerating code fences and chatter around the object. Values may
/// be strings or arrays of strings. Keys may carry decoration (`"[12]"`, `"#12"`).
pub fn parse_answers(reply: &str) -> HashMap<usize, String> {
    let (Some(a), Some(b)) = (reply.find('{'), reply.rfind('}')) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&reply[a..=b]) else {
        return HashMap::new();
    };
    map.into_iter()
        .filter_map(|(k, v)| {
            let digits: String = k.chars().filter(char::is_ascii_digit).collect();
            let text = match v {
                Value::String(s) => s,
                Value::Array(a) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => return None,
            };
            Some((digits.parse().ok()?, text))
        })
        .collect()
}

fn nonempty_keys(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(key)
        .filter(|k| !k.is_empty())
        .collect()
}

/// Accept an answer if it equals one option by key sequence, or if every one of its tokens occurs in the
/// options or the glossary and its length is plausible for a respelling or a recombination of the options.
pub fn accept(answer: &str, options: &[Vec<Word>], glossary: &Glossary) -> bool {
    let ans = nonempty_keys(answer);
    let opt_keys: Vec<Vec<String>> = options
        .iter()
        .map(|o| {
            o.iter()
                .map(|w| key(&w.text))
                .filter(|k| !k.is_empty())
                .collect()
        })
        .collect();
    if opt_keys.contains(&ans) {
        return true;
    }
    if ans.is_empty() {
        return false;
    }
    let lens = opt_keys.iter().map(Vec::len).filter(|&n| n > 0);
    let (min, max) = lens.fold((usize::MAX, 0), |(lo, hi), n| (lo.min(n), hi.max(n)));
    if ans.len() < min.div_ceil(2) || ans.len() > max + 1 {
        return false;
    }
    let known: HashSet<&str> = opt_keys.iter().flatten().map(String::as_str).collect();
    ans.iter()
        .all(|t| known.contains(t.as_str()) || glossary.tokens.contains(t))
}

/// Words for an accepted answer, timed from the option it is closest to: one token per word of that
/// option keeps the word's own timing and confidence, otherwise the option's span is shared evenly.
fn answer_words(answer: &str, p: &Pending) -> Vec<FinalWord> {
    let tokens: Vec<&str> = answer.split_whitespace().collect();
    if tokens.is_empty() {
        return vec![];
    }
    let ans: HashSet<String> = tokens.iter().map(|t| key(t)).collect();
    let (best, _) = p
        .options
        .iter()
        .enumerate()
        .filter(|(_, o)| !o.is_empty())
        .map(|(i, o)| (i, o.iter().filter(|w| ans.contains(&key(&w.text))).count()))
        .fold((usize::MAX, 0), |acc, (i, n)| {
            if acc.0 == usize::MAX || n > acc.1 {
                (i, n)
            } else {
                acc
            }
        });
    let status = Status::Adjudicated;
    let src: &[Word] = p.options.get(best).map_or(&[][..], Vec::as_slice);
    if src.len() == tokens.len() {
        return tokens
            .iter()
            .zip(src)
            .map(|(t, w)| FinalWord {
                text: (*t).to_string(),
                start: w.start,
                end: w.end,
                conf: w.conf,
                speaker: None,
                status,
            })
            .collect();
    }
    let (start, end) = match (src.first(), src.last()) {
        (Some(f), Some(l)) => (f.start, l.end),
        _ => (p.start, p.end),
    };
    let step = (end - start).max(0.0) / tokens.len() as f64;
    tokens
        .iter()
        .enumerate()
        .map(|(i, t)| FinalWord {
            text: (*t).to_string(),
            start: start + step * i as f64,
            end: start + step * (i + 1) as f64,
            conf: None,
            speaker: None,
            status,
        })
        .collect()
}

fn settle(
    p: &Pending,
    labels: &[String],
    answer: Option<&str>,
    glossary: &Glossary,
) -> (Vec<FinalWord>, Decision) {
    let options = p
        .options
        .iter()
        .enumerate()
        .map(|(i, o)| DecisionOption {
            source: labels.get(i).cloned().unwrap_or_default(),
            text: join_words(o.iter().map(|w| w.text.as_str())),
        })
        .collect();
    let (words, chosen, accepted) = match answer.filter(|a| accept(a, &p.options, glossary)) {
        Some(a) => (
            answer_words(a, p),
            a.split_whitespace().collect::<Vec<_>>().join(" "),
            true,
        ),
        None => {
            let f = fallback(&p.options);
            (
                finalize(f, Status::Unresolved),
                join_words(f.iter().map(|w| w.text.as_str())),
                false,
            )
        }
    };
    (
        words,
        Decision {
            id: p.id,
            start: p.start,
            end: p.end,
            options,
            chosen,
            accepted,
        },
    )
}

/// The final words and the decisions, given the agent's answers by id (empty: nobody was asked, every
/// pending disagreement falls back to the first source's wording and is marked unresolved).
pub fn finish(
    c: &Combined,
    answers: &HashMap<usize, String>,
    glossary: &Glossary,
) -> (Vec<FinalWord>, Vec<Decision>) {
    let (mut words, mut decisions) = (Vec::new(), Vec::new());
    for slot in &c.slots {
        match slot {
            Slot::Done(ws) => words.extend(ws.iter().cloned()),
            Slot::Pending(p) => {
                let (ws, d) = settle(
                    p,
                    &c.labels,
                    answers.get(&p.id).map(String::as_str),
                    glossary,
                );
                words.extend(ws);
                decisions.push(d);
            }
        }
    }
    (words, decisions)
}

/// The user's agent: `label` for display, `command` as `agents::Selection` resolves it.
#[derive(Debug, Clone)]
pub struct AgentCmd {
    pub label: String,
    pub command: (PathBuf, Vec<String>),
}

/// Ask the agent about every pending disagreement, `BATCH_ITEMS` per call, `PARALLEL_CALLS` calls at once.
/// A failed or unparseable call is tried once more; what stays unanswered falls back. Returns the answers
/// by id and a record of every attempt.
pub async fn adjudicate(
    c: &Combined,
    glossary: &Glossary,
    title: &str,
    agent: &AgentCmd,
    progress: &Progress,
) -> (HashMap<usize, String>, Vec<AgentCall>) {
    let items = items(c);
    if items.is_empty() {
        return (HashMap::new(), Vec::new());
    }
    let rendered: Vec<String> = items.iter().map(render_item).collect();
    let ranges = batch_ranges(&rendered, BATCH_ITEMS, BATCH_CHARS);
    let total = ranges.len();
    progress(&format!(
        "{} disagreements to settle with {} ({total} call{})",
        items.len(),
        agent.label,
        if total == 1 { "" } else { "s" }
    ));
    let results: Vec<(HashMap<usize, String>, Vec<AgentCall>)> =
        stream::iter(ranges.into_iter().enumerate())
            .map(|(n, range)| {
                let body = prompt_body(title, glossary, &rendered[range]);
                async move {
                    let prompt = format!("{INSTRUCTIONS}\n\n{body}");
                    let mut log = Vec::new();
                    for _ in 0..2 {
                        let started = std::time::Instant::now();
                        let result =
                            agent::ask_stream(INSTRUCTIONS, &body, agent.command.clone(), |_| {})
                                .await;
                        let latency_s = started.elapsed().as_secs_f64();
                        match result {
                            Ok(reply) => {
                                let answers = parse_answers(&reply);
                                log.push(AgentCall {
                                    prompt: prompt.clone(),
                                    reply,
                                    latency_s,
                                    error: None,
                                });
                                if !answers.is_empty() {
                                    progress(&format!("agent call {}/{total} done", n + 1));
                                    return (answers, log);
                                }
                                progress(&format!("agent call {}/{total}: no JSON answer", n + 1));
                            }
                            Err(e) => {
                                progress(&format!("agent call {}/{total} failed: {e:#}", n + 1));
                                log.push(AgentCall {
                                    prompt: prompt.clone(),
                                    reply: String::new(),
                                    latency_s,
                                    error: Some(format!("{e:#}")),
                                });
                            }
                        }
                    }
                    (HashMap::new(), log)
                }
            })
            .buffer_unordered(PARALLEL_CALLS)
            .collect()
            .await;
    let mut answers = HashMap::new();
    let mut calls = Vec::new();
    for (a, log) in results {
        answers.extend(a);
        calls.extend(log);
    }
    (answers, calls)
}

// ---------------------------------------------------------------------------------------------
// Whisper as a vote on the disagreements only
// ---------------------------------------------------------------------------------------------

/// Disagreements closer than this share one Whisper window (a call costs about as much as the audio in it, so
/// fewer, fuller windows are much cheaper).
const WINDOW_MERGE_GAP: f64 = 6.0;
/// A merged window never spans more than this much of disagreements (Whisper works in 30 s pieces).
const WINDOW_MAX_CORE: f64 = 25.0;
/// Audio added on each side of the disagreements, and the shortest window (Whisper does badly on tiny
/// clips).
const WINDOW_PAD: f64 = 1.5;
const WINDOW_MIN: f64 = 4.0;
/// Whisper's word times are rough: a word counts as inside a disagreement when its midpoint is within
/// this many seconds of the span.
const MIDPOINT_SLACK: f64 = 0.15;

/// A stretch of audio handed to Whisper.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub start: f64,
    pub end: f64,
}

/// Windows covering the disagreement `spans` (start, end seconds): spans closer than `WINDOW_MERGE_GAP`
/// merge (up to `WINDOW_MAX_CORE`), each is padded by `WINDOW_PAD` on both sides, widened to at least
/// `WINDOW_MIN`, and kept within `0..=limit`.
pub fn plan_windows(spans: &[(f64, f64)], limit: f64) -> Vec<Window> {
    let mut spans = spans.to_vec();
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut cores: Vec<(f64, f64)> = Vec::new();
    for (s, e) in spans {
        match cores.last_mut() {
            Some(last)
                if s - last.1 < WINDOW_MERGE_GAP && e.max(last.1) - last.0 <= WINDOW_MAX_CORE =>
            {
                last.1 = last.1.max(e);
            }
            _ => cores.push((s, e)),
        }
    }
    cores
        .into_iter()
        .map(|(s, e)| {
            let (mut a, mut b) = (s - WINDOW_PAD, e + WINDOW_PAD);
            if b - a < WINDOW_MIN {
                let extra = (WINDOW_MIN - (b - a)) / 2.0;
                (a, b) = (a - extra, b + extra);
            }
            if a < 0.0 {
                (a, b) = (0.0, b - a);
            }
            if limit > 0.0 && b > limit {
                (a, b) = ((a - (b - limit)).max(0.0), limit);
            }
            Window { start: a, end: b }
        })
        .collect()
}

/// The words whose midpoint lies inside `start..end` (with `MIDPOINT_SLACK` on both sides).
pub fn words_in_span(words: &[Word], start: f64, end: f64) -> Vec<Word> {
    words
        .iter()
        .filter(|w| {
            let mid = (w.start + w.end) / 2.0;
            mid >= start - MIDPOINT_SLACK && mid <= end + MIDPOINT_SLACK
        })
        .cloned()
        .collect()
}

/// `c` with one more source, `label`, whose words for pending disagreement `id` are `extra[id]` (none:
/// the source heard nothing there). The fixed rules run again over the enlarged options: what two of
/// three now agree on is settled, the rest stays pending under fresh ids.
pub fn with_option(c: &Combined, label: &str, extra: &HashMap<usize, Vec<Word>>) -> Combined {
    let mut slots = Vec::new();
    let mut next_id = 1;
    for slot in &c.slots {
        match slot {
            Slot::Done(ws) => slots.push(Slot::Done(ws.clone())),
            Slot::Pending(p) => {
                let mut options = p.options.clone();
                options.push(extra.get(&p.id).cloned().unwrap_or_default());
                resolve(options, true, &mut slots, &mut next_id);
            }
        }
    }
    let mut labels = c.labels.clone();
    labels.push(label.to_string());
    Combined { labels, slots }
}

// ---------------------------------------------------------------------------------------------
// Speakers and paragraphs
// ---------------------------------------------------------------------------------------------

/// Label every word with the speaker whose turn overlaps it most; a word between turns takes the nearest
/// turn's speaker.
pub fn label_speakers(words: &mut [FinalWord], turns: &[Turn]) {
    for w in words {
        let overlap = |t: &Turn| w.end.min(t.end) - w.start.max(t.start);
        let gap = |t: &Turn| (t.start - w.end).max(w.start - t.end).max(0.0);
        let best = turns
            .iter()
            .filter(|t| overlap(t) > 0.0)
            .max_by(|a, b| overlap(a).total_cmp(&overlap(b)))
            .or_else(|| turns.iter().min_by(|a, b| gap(a).total_cmp(&gap(b))));
        w.speaker = best.map(|t| t.speaker);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Para {
    pub start: f64,
    pub speaker: Option<u32>,
    pub text: String,
}

/// Paragraphs: a new one at every speaker change, at a sentence end after `soft` seconds, and
/// unconditionally after `hard` seconds.
pub fn paragraphs(words: &[FinalWord], soft: f64, hard: f64) -> Vec<Para> {
    let mut out: Vec<Para> = Vec::new();
    for w in words {
        match out.last_mut() {
            Some(cur)
                if cur.speaker == w.speaker
                    && w.start - cur.start < hard
                    && !(w.start - cur.start >= soft && cur.text.ends_with(['.', '?', '!'])) =>
            {
                cur.text.push(' ');
                cur.text.push_str(&w.text);
            }
            _ => out.push(Para {
                start: w.start,
                speaker: w.speaker,
                text: w.text.clone(),
            }),
        }
    }
    out
}

fn speaker_name(n: u32) -> String {
    format!("S{}", n + 1)
}

// ---------------------------------------------------------------------------------------------
// The pipeline
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Captions,
    Parakeet,
    Whisper,
    /// Whisper on short windows around the disagreements of the other sources, as a third vote.
    WhisperDiffer,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub url: String,
    pub lang: Option<String>,
    pub sources: Vec<Source>,
    pub speakers: bool,
    /// Skip manual captions and use the auto-generated track.
    pub auto_captions: bool,
    /// One term per line, on top of `paths::data_dir()/glossary.txt`.
    pub glossary_file: Option<PathBuf>,
    pub whisper_model: String,
    pub refresh: bool,
    /// `None`: no adjudication.
    pub agent: Option<AgentCmd>,
}

#[derive(Debug, Clone)]
pub struct Report {
    /// Video id, for file names.
    pub id: String,
    pub uploader: Option<String>,
    pub duration: Option<f64>,
    pub hypotheses: Vec<Hypothesis>,
    /// What the rules alone give, before the agent.
    pub noadj: Vec<FinalWord>,
    pub output: Output,
    pub source_line: String,
}

fn sha(s: &str) -> String {
    sha1_smol::Sha1::from(s).digest().to_string()[..16].to_string()
}

fn cache_key(scope: &str, kind: &str) -> String {
    format!("{scope}|{kind}")
}

fn read_cache<T: DeserializeOwned>(key: &str, refresh: bool) -> Result<Option<T>> {
    if refresh {
        return Ok(None);
    }
    let data: Option<Vec<u8>> = db::connect()?
        .query_row("SELECT data FROM precise_cache WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(data.and_then(|bytes| serde_json::from_slice(&bytes).ok()))
}

fn write_cache<T: Serialize>(key: &str, value: &T) -> Result<()> {
    db::connect()?.execute(
        "INSERT INTO precise_cache(key,data) VALUES (?1,?2)
         ON CONFLICT(key) DO UPDATE SET data=excluded.data",
        rusqlite::params![key, serde_json::to_vec(value)?],
    )?;
    Ok(())
}

async fn cached<T: Serialize + DeserializeOwned>(
    key: String,
    refresh: bool,
    make: impl Future<Output = Result<T>>,
) -> Result<T> {
    if let Some(v) = read_cache(&key, refresh)? {
        return Ok(v);
    }
    let v = make.await?;
    write_cache(&key, &v)?;
    Ok(v)
}

/// The decoded audio, fetched when the first engine needs it.
struct LazyAudio<'a> {
    url: &'a str,
    item: Option<u64>,
    samples: Option<Arc<Vec<f32>>>,
}

impl LazyAudio<'_> {
    async fn get(&mut self, progress: &Progress) -> Result<Arc<Vec<f32>>> {
        if let Some(s) = &self.samples {
            return Ok(s.clone());
        }
        progress("downloading audio…");
        let tmp = tempfile::tempdir()?;
        let file = audio::download(self.url, self.item, tmp.path()).await?;
        let samples = tokio::task::spawn_blocking(move || audio::decode(&file)).await??;
        ensure!(!samples.is_empty(), "the audio track is empty");
        let samples = Arc::new(samples);
        self.samples = Some(samples.clone());
        Ok(samples)
    }
}

/// Word-timed captions: the manual track of the video's language when there is one (unless
/// `auto_only`), else the auto-generated one (`<lang>-orig` preferred).
async fn caption_hypothesis(
    info: &Value,
    lang: Option<&str>,
    auto_only: bool,
) -> Result<Option<Hypothesis>> {
    let prefs: Vec<String> = match lang {
        Some(l) => vec![l.to_string()],
        None => [info["language"].as_str(), Some("en")]
            .into_iter()
            .flatten()
            .map(String::from)
            .collect(),
    };
    for (field, kind) in [("subtitles", "manual"), ("automatic_captions", "auto")] {
        if auto_only && kind == "manual" {
            continue;
        }
        let Some(tracks) = info[field].as_object() else {
            continue;
        };
        // Word timings come only from json3; a preferred track without it (YouTube lists `en-US` auto
        // captions as vtt only) must not hide an `en-orig` track that has it.
        let has_json3 = |formats: &Value| {
            formats
                .as_array()
                .is_some_and(|f| f.iter().any(|f| f["ext"] == "json3"))
        };
        let names: Vec<&str> = tracks
            .iter()
            .filter(|(_, formats)| has_json3(formats))
            .map(|(name, _)| name.as_str())
            .collect();
        let Some(name) = ytdlp::pick_track(&names, &prefs) else {
            continue;
        };
        let Some(url) = tracks[name]
            .as_array()
            .and_then(|f| f.iter().find(|f| f["ext"] == "json3"))
            .and_then(|f| f["url"].as_str())
        else {
            continue;
        };
        let body = reqwest::get(url).await?.error_for_status()?.text().await?;
        let words = captions::json3_words(&serde_json::from_str(&body)?);
        if !words.is_empty() {
            return Ok(Some(Hypothesis {
                source: format!("captions {name} ({kind})"),
                words,
            }));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Default)]
struct WhisperStats {
    windows: usize,
    audio_s: f64,
    secs: f64,
}

/// Whisper over `win`, times offset to the whole recording.
async fn whisper_window(
    samples: Arc<Vec<f32>>,
    win: &Window,
    lang: &str,
    model: &str,
    prompt: Option<&str>,
) -> Result<Vec<Word>> {
    let rate = f64::from(audio::SAMPLE_RATE);
    let from = ((win.start * rate) as usize).min(samples.len());
    let to = ((win.end * rate).ceil() as usize).min(samples.len());
    if to - from < audio::SAMPLE_RATE as usize / 5 {
        return Ok(Vec::new());
    }
    let quiet: Progress = Box::new(|_| {});
    let mut words = whisper::transcribe_words(
        Arc::new(samples[from..to].to_vec()),
        Some(lang),
        model,
        prompt,
        &quiet,
    )
    .await?;
    let offset = from as f64 / rate;
    for w in &mut words {
        w.start += offset;
        w.end += offset;
    }
    Ok(words)
}

/// Run Whisper over the stretches the other sources disagree about and add what it heard as one more
/// option of each disagreement. Windows are cached one by one. `None`: nothing to settle.
#[allow(clippy::too_many_arguments)]
async fn whisper_differ(
    o: &Options,
    c: &Combined,
    limit: f64,
    lang: &str,
    scope: &str,
    glossary: &Glossary,
    audio: &mut LazyAudio<'_>,
    progress: &Progress,
) -> Result<Option<(Combined, Hypothesis, WhisperStats)>> {
    let pending: Vec<&Pending> = c.pending().collect();
    if pending.is_empty() {
        return Ok(None);
    }
    let spans: Vec<(f64, f64)> = pending.iter().map(|p| (p.start, p.end)).collect();
    let windows = plan_windows(&spans, limit);
    let prompt = glossary.whisper_prompt();
    let prompt_hash = sha(prompt.as_deref().unwrap_or_default());
    let mut stats = WhisperStats::default();
    let mut heard: Vec<Vec<Word>> = Vec::with_capacity(windows.len());
    for (n, win) in windows.iter().enumerate() {
        let key = format!(
            "whisper-window|{}|{lang}|{prompt_hash}|{}|{}",
            o.whisper_model,
            (win.start * 1000.0).round() as i64,
            (win.end * 1000.0).round() as i64
        );
        let path = cache_key(scope, &key);
        stats.windows += 1;
        stats.audio_s += win.end - win.start;
        let words = match read_cache::<Vec<Word>>(&path, o.refresh)? {
            Some(w) => w,
            None => {
                if n % 10 == 0 {
                    progress(&format!(
                        "whisper {} on the disagreements: window {}/{} at {}",
                        o.whisper_model,
                        n + 1,
                        windows.len(),
                        fmt_time(win.start)
                    ));
                }
                let samples = audio.get(progress).await?;
                let started = std::time::Instant::now();
                let words =
                    whisper_window(samples, win, lang, &o.whisper_model, prompt.as_deref()).await?;
                stats.secs += started.elapsed().as_secs_f64();
                write_cache(&path, &words)?;
                words
            }
        };
        heard.push(words);
    }
    let mut extra: HashMap<usize, Vec<Word>> = HashMap::new();
    let mut kept: Vec<Word> = Vec::new();
    for p in &pending {
        let mid = (p.start + p.end) / 2.0;
        let window = windows
            .iter()
            .position(|w| w.start <= p.start && p.end <= w.end)
            .or_else(|| windows.iter().position(|w| w.start <= mid && mid <= w.end));
        if let Some(i) = window {
            let words = words_in_span(&heard[i], p.start, p.end);
            kept.extend(words.iter().cloned());
            extra.insert(p.id, words);
        }
    }
    kept.sort_by(|a, b| a.start.total_cmp(&b.start));
    let label = short_label("whisper");
    Ok(Some((
        with_option(c, &label, &extra),
        Hypothesis {
            source: format!("whisper {} (differ windows)", o.whisper_model),
            words: kept,
        },
        stats,
    )))
}

/// Make the precise transcript of `o.url`.
pub async fn run(o: &Options, progress: &Progress) -> Result<Report> {
    let (info, item) = ytdlp::info(&o.url, progress).await?;
    let title = info["title"].as_str().unwrap_or(&o.url).to_string();
    let video_id = info["id"]
        .as_str()
        .map_or_else(|| sha(&o.url), String::from);
    let scope = format!(
        "{}:{video_id}",
        info["extractor_key"].as_str().unwrap_or("video")
    );

    let mut user_terms = Vec::new();
    if let Ok(text) = tokio::fs::read_to_string(paths::data_dir().join("glossary.txt")).await {
        user_terms.extend(parse_glossary_file(&text));
    }
    if let Some(f) = &o.glossary_file {
        let text = tokio::fs::read_to_string(f)
            .await
            .with_context(|| format!("reading glossary {}", f.display()))?;
        user_terms.extend(parse_glossary_file(&text));
    }
    let glossary = Glossary::new(info_terms(&info, user_terms));
    let wants = |s: Source| o.sources.contains(&s);

    let mut audio = LazyAudio {
        url: &o.url,
        item,
        samples: None,
    };
    let mut hyps: Vec<Hypothesis> = Vec::new();
    if wants(Source::Parakeet) {
        let path = cache_key(&scope, &format!("parakeet|{}", parakeet::MODEL));
        let hyp = cached(path, o.refresh, async {
            let samples = audio.get(progress).await?;
            Ok(Hypothesis {
                source: parakeet::MODEL.to_string(),
                words: parakeet::transcribe(samples, progress).await?,
            })
        })
        .await?;
        hyps.push(hyp);
    }
    if wants(Source::Captions) {
        let path = cache_key(
            &scope,
            &format!(
                "captions|{}|{}",
                o.lang.as_deref().unwrap_or_default(),
                o.auto_captions
            ),
        );
        match read_cache::<Hypothesis>(&path, o.refresh)? {
            Some(h) => hyps.push(h),
            None => match caption_hypothesis(&info, o.lang.as_deref(), o.auto_captions).await {
                Ok(Some(h)) => {
                    write_cache(&path, &h)?;
                    hyps.push(h);
                }
                Ok(None) => progress("no word-timed captions; continuing without them"),
                Err(e) => progress(&format!(
                    "captions unavailable ({e:#}); continuing without them"
                )),
            },
        }
    }
    if wants(Source::Whisper) {
        let prompt = glossary.whisper_prompt();
        let path = cache_key(
            &scope,
            &format!(
                "whisper|{}|{}|{}",
                o.whisper_model,
                o.lang.as_deref().unwrap_or_default(),
                sha(prompt.as_deref().unwrap_or_default())
            ),
        );
        let hyp = cached(path, o.refresh, async {
            let samples = audio.get(progress).await?;
            Ok(Hypothesis {
                source: format!("whisper {}", o.whisper_model),
                words: whisper::transcribe_words(
                    samples,
                    o.lang.as_deref(),
                    &o.whisper_model,
                    prompt.as_deref(),
                    progress,
                )
                .await?,
            })
        })
        .await?;
        hyps.push(hyp);
    }
    if hyps.is_empty() {
        bail!("no source produced a transcript");
    }

    progress(&format!(
        "aligning {} sources ({} words)",
        hyps.len(),
        hyps.iter().map(|h| h.words.len()).sum::<usize>()
    ));
    let mut combined = combine(&hyps);
    let mut whisper_stats = WhisperStats::default();
    if wants(Source::WhisperDiffer) && !wants(Source::Whisper) {
        let limit = hyps
            .iter()
            .filter_map(|h| h.words.last())
            .map(|w| w.end)
            .fold(0.0, f64::max)
            + 1.0;
        let lang = o
            .lang
            .clone()
            .or_else(|| info["language"].as_str().map(String::from))
            .unwrap_or_else(|| "en".into());
        if let Some((c, heard, stats)) = whisper_differ(
            o, &combined, limit, &lang, &scope, &glossary, &mut audio, progress,
        )
        .await?
        {
            combined = c;
            hyps.push(heard);
            whisper_stats = stats;
        }
    }
    let (noadj, _) = finish(&combined, &HashMap::new(), &glossary);
    let (answers, calls) = match &o.agent {
        Some(agent) => adjudicate(&combined, &glossary, &title, agent, progress).await,
        None => (HashMap::new(), Vec::new()),
    };
    let (mut words, decisions) = finish(&combined, &answers, &glossary);

    if o.speakers {
        let path = cache_key(&scope, "diarize|nemotron-3-diarization");
        let turns: Vec<Turn> = cached(path, o.refresh, async {
            parakeet::diarize(audio.get(progress).await?, progress).await
        })
        .await?;
        label_speakers(&mut words, &turns);
    }

    let mut counts = Counts {
        decisions: decisions.len(),
        accepted: decisions.iter().filter(|d| d.accepted).count(),
        agent_calls: calls.len(),
        whisper_windows: whisper_stats.windows,
        whisper_audio_s: whisper_stats.audio_s,
        whisper_s: whisper_stats.secs,
        ..Counts::default()
    };
    for w in &words {
        match w.status {
            Status::Agree => counts.agree += 1,
            Status::Majority => counts.majority += 1,
            Status::Single => counts.single += 1,
            Status::Adjudicated => counts.adjudicated += 1,
            Status::Unresolved => counts.unresolved += 1,
        }
    }
    let sources: Vec<String> = hyps.iter().map(|h| h.source.clone()).collect();
    let mut source_line = format!("precise: {}", sources.join(" + "));
    match &o.agent {
        Some(a) => source_line.push_str(&format!(" · agent {}", a.label)),
        None => source_line.push_str(" · not adjudicated"),
    }
    if o.speakers {
        source_line.push_str(" · speakers");
    }
    let report = Report {
        id: video_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect(),
        uploader: info["uploader"]
            .as_str()
            .or(info["channel"].as_str())
            .map(String::from),
        duration: info["duration"].as_f64(),
        hypotheses: hyps,
        noadj,
        output: Output {
            title,
            url: o.url.clone(),
            sources,
            agent: o.agent.as_ref().map(|a| a.label.clone()),
            counts,
            words,
            decisions,
            agent_calls: calls,
        },
        source_line,
    };
    library::save_link(
        &db::connect()?,
        &report.transcript(true),
        &info,
        "precise",
        Some(&report.render(true)),
        Some(&serde_json::to_string(&report.output)?),
    )?;
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// Rendering and dumping
// ---------------------------------------------------------------------------------------------

fn slug(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn plain<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    let mut s = words.into_iter().collect::<Vec<_>>().join(" ");
    s.push('\n');
    s
}

impl Report {
    /// The transcript as `tx` shows it: `captions::render`'s header, then `[mm:ss]` paragraphs, each led by
    /// its speaker (`S1:`) when speakers were labelled.
    pub fn render(&self, timestamps: bool) -> String {
        let mut out = captions::render(&self.transcript(false), timestamps);
        let labelled = self.output.words.iter().any(|w| w.speaker.is_some());
        for p in paragraphs(&self.output.words, 30.0, 60.0) {
            if timestamps {
                out.push_str(&format!("[{}] ", fmt_time(p.start)));
            }
            if labelled && let Some(s) = p.speaker {
                out.push_str(&format!("{}: ", speaker_name(s)));
            }
            out.push_str(&p.text);
            out.push_str("\n\n");
        }
        out
    }

    /// A plain `Transcript` for reviews, questions and chats; `with_segs` adds the paragraphs.
    pub fn transcript(&self, with_segs: bool) -> Transcript {
        Transcript {
            title: self.output.title.clone(),
            url: self.output.url.clone(),
            uploader: self.uploader.clone(),
            duration: self.duration,
            source: self.source_line.clone(),
            segs: if with_segs {
                paragraphs(&self.output.words, 30.0, 60.0)
                    .into_iter()
                    .map(|p| Seg {
                        start: p.start,
                        text: match p.speaker {
                            Some(s) => format!("{}: {}", speaker_name(s), p.text),
                            None => p.text,
                        },
                    })
                    .collect()
            } else {
                vec![]
            },
        }
    }

    /// `<id>.<source>.txt` per hypothesis, `<id>.combined-noadj.txt`, `<id>.final.txt` and `<id>.json`.
    pub fn dump(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let put = |name: String, text: String| {
            std::fs::write(dir.join(&name), text).with_context(|| format!("writing {name}"))
        };
        for h in &self.hypotheses {
            put(
                format!("{}.{}.txt", self.id, slug(&h.source)),
                plain(h.words.iter().map(|w| w.text.as_str())),
            )?;
        }
        put(
            format!("{}.combined-noadj.txt", self.id),
            plain(self.noadj.iter().map(|w| w.text.as_str())),
        )?;
        put(
            format!("{}.final.txt", self.id),
            plain(self.output.words.iter().map(|w| w.text.as_str())),
        )?;
        put(format!("{}.json", self.id), self.json()?)
    }

    pub fn json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(&self.output)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, start: f64) -> Word {
        Word {
            text: text.into(),
            start,
            end: start + 0.4,
            conf: None,
        }
    }

    /// Words one per 0.5 s from `t0`.
    fn ws(text: &str, t0: f64) -> Vec<Word> {
        text.split_whitespace()
            .enumerate()
            .map(|(i, t)| w(t, t0 + 0.5 * i as f64))
            .collect()
    }

    fn hyp(source: &str, text: &str) -> Hypothesis {
        Hypothesis {
            source: source.into(),
            words: ws(text, 0.0),
        }
    }

    fn texts(slot: &Slot) -> String {
        match slot {
            Slot::Done(ws) => ws
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            Slot::Pending(_) => "<pending>".into(),
        }
    }

    fn resolved(options: Vec<Vec<Word>>) -> Vec<Slot> {
        let mut slots = vec![];
        resolve(options, false, &mut slots, &mut 1);
        slots
    }

    fn status_of(slot: &Slot) -> Status {
        match slot {
            Slot::Done(ws) => ws[0].status,
            Slot::Pending(_) => panic!("pending"),
        }
    }

    #[test]
    fn rule_a_equal_options_take_the_pivot_form() {
        let slots = resolved(vec![ws("Hello, World", 0.0), ws("hello world", 0.0)]);
        assert_eq!(slots.len(), 1);
        assert_eq!(texts(&slots[0]), "Hello, World");
        assert_eq!(status_of(&slots[0]), Status::Agree);
    }

    #[test]
    fn rule_b_single_nonempty_option_is_taken_even_when_the_pivot_is_empty() {
        let slots = resolved(vec![vec![], ws("only captions here", 0.0), vec![]]);
        assert_eq!(texts(&slots[0]), "only captions here");
        assert_eq!(status_of(&slots[0]), Status::Single);
    }

    #[test]
    fn rule_c_majority_prefers_the_pivot_form_else_the_majority_words() {
        let slots = resolved(vec![
            ws("Claude Code", 0.0),
            ws("clawed code", 0.0),
            ws("claude code", 0.0),
        ]);
        assert_eq!(texts(&slots[0]), "Claude Code");
        assert_eq!(status_of(&slots[0]), Status::Majority);

        let slots = resolved(vec![
            ws("clawed code", 0.0),
            ws("Claude Code", 0.0),
            ws("claude code", 0.0),
        ]);
        assert_eq!(texts(&slots[0]), "Claude Code");
        assert_eq!(status_of(&slots[0]), Status::Majority);
    }

    #[test]
    fn rule_d_three_way_and_two_way_disagreements_go_to_the_agent() {
        let slots = resolved(vec![ws("a b", 0.0), ws("a c", 0.0), ws("a d", 0.0)]);
        assert!(matches!(&slots[0], Slot::Pending(p) if p.id == 1));
        let slots = resolved(vec![ws("clawed md", 0.0), ws("Claude MD", 0.0)]);
        assert!(matches!(&slots[0], Slot::Pending(_)));
    }

    #[test]
    fn a_source_that_missed_a_long_stretch_is_dropped_and_the_others_realigned() {
        // Captions start late: for the first 12 words only parakeet and whisper have words, and they
        // differ in one of them. Only that word goes to the agent.
        let p = "we were talking about the new model and how it handles long context windows well";
        let wh = "we were talking about the new model and how it handles long contact windows well";
        let slots = resolved(vec![ws(p, 0.0), vec![], ws(wh, 0.0)]);
        let pending: Vec<&Pending> = slots
            .iter()
            .filter_map(|s| match s {
                Slot::Pending(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].options[0][0].text, "context");
        assert_eq!(pending[0].options[2][0].text, "contact");
        let kept: usize = slots
            .iter()
            .map(|s| if let Slot::Done(w) = s { w.len() } else { 0 })
            .sum();
        assert_eq!(kept, 14);
    }

    #[test]
    fn regions_too_long_for_a_spelling_question_fall_back_unresolved() {
        let long_a = vec!["alpha"; 45].join(" ");
        let long_b = vec!["bravo"; 45].join(" ");
        let slots = resolved(vec![ws(&long_a, 0.0), ws(&long_b, 0.0)]);
        assert_eq!(status_of(&slots[0]), Status::Unresolved);
    }

    #[test]
    fn combine_keeps_agreed_words_and_pends_only_the_disagreement() {
        let c = combine(&[
            hyp("parakeet-tdt-0.6b-v3", "Today we use clawed md daily."),
            hyp("captions en-orig (auto)", "today we use Claude MD daily"),
        ]);
        assert_eq!(c.labels, ["parakeet", "captions"]);
        let pending: Vec<&Pending> = c.pending().collect();
        assert_eq!(pending.len(), 1);
        let it = items(&c);
        assert_eq!(it[0].before, "Today we use");
        assert_eq!(it[0].after, "md daily.");
        assert_eq!(
            it[0].options,
            [
                ("parakeet".into(), "clawed".into()),
                ("captions".into(), "Claude".into())
            ]
        );
        // No agent: pivot wording, marked unresolved.
        let (words, decisions) = finish(&c, &HashMap::new(), &Glossary::default());
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(text, ["Today", "we", "use", "clawed", "md", "daily."]);
        assert_eq!(words[3].status, Status::Unresolved);
        assert!(!decisions[0].accepted);
    }

    #[test]
    fn items_merge_identical_options_and_show_missing_ones() {
        let c = combine(&[
            hyp("parakeet-tdt", "we ship it"),
            hyp("captions en", "we sip it"),
            hyp("whisper small", "we ship it"),
        ]);
        // Two of three agree: settled by majority, nothing pending.
        assert_eq!(c.pending().count(), 0);
        let slots = vec![Slot::Pending(Pending {
            id: 7,
            start: 1.0,
            end: 2.0,
            options: vec![ws("a b", 1.0), ws("a b", 1.0), vec![]],
        })];
        let c = Combined {
            labels: vec!["parakeet".into(), "captions".into(), "whisper".into()],
            slots,
        };
        let it = items(&c);
        assert_eq!(
            it[0].options,
            [
                ("parakeet, captions".into(), "a b".into()),
                ("whisper".into(), "".into())
            ]
        );
        assert!(render_item(&it[0]).contains("- whisper: (nothing)"));
    }

    #[test]
    fn answers_parse_through_fences_chatter_and_decorated_keys() {
        let reply = "Here you go:\n```json\n{\"12\": \"Claude Code\", \"[13]\": [\"a\", \"b\"], \"14\": 5}\n```";
        let a = parse_answers(reply);
        assert_eq!(a.len(), 2);
        assert_eq!(a[&12], "Claude Code");
        assert_eq!(a[&13], "a b");
        assert!(parse_answers("no json").is_empty());
        assert!(parse_answers("{broken").is_empty());
    }

    fn opts(list: &[&str]) -> Vec<Vec<Word>> {
        list.iter().map(|t| ws(t, 0.0)).collect()
    }

    #[test]
    fn validation_accepts_an_option_by_key_whatever_its_casing_or_punctuation() {
        let o = opts(&["clawed code", "Claude Code"]);
        let g = Glossary::default();
        assert!(accept("claude code,", &o, &g));
        assert!(accept("Clawed Code", &o, &g));
    }

    #[test]
    fn validation_accepts_a_glossary_spelling_of_the_options_words() {
        let o = opts(&["clawed md", "Claude MD"]);
        let g = Glossary::new(vec!["CLAUDE.md".into()]);
        assert!(accept("CLAUDE.md", &o, &g));
        // ... but not without the glossary term.
        assert!(!accept("CLAUDE.md", &o, &Glossary::default()));
    }

    #[test]
    fn validation_accepts_a_mix_of_the_options_words() {
        let o = opts(&["we ship it", "we sip it now"]);
        assert!(accept("we ship it now", &o, &Glossary::default()));
    }

    #[test]
    fn validation_rejects_paraphrases_additions_and_runaway_answers() {
        let o = opts(&["we shipped it", "we ship it"]);
        let g = Glossary::new(vec!["Claude Code".into()]);
        assert!(!accept("we launched it", &o, &g)); // paraphrase
        assert!(!accept("we shipped it yesterday and it went well", &o, &g)); // addition
        assert!(!accept("we shipped it again", &o, &g)); // new word
        assert!(!accept("we we we we we we", &o, &g)); // too long
        assert!(!accept("", &o, &g)); // deleting words no option deletes
        assert!(!accept("it", &o, &g)); // too short for these options
    }

    #[test]
    fn an_empty_answer_is_valid_only_when_an_option_is_empty() {
        let g = Glossary::default();
        let with_nothing = vec![ws("uh", 0.0), vec![]];
        assert!(accept("", &with_nothing, &g));
        assert!(!accept("", &opts(&["uh", "um"]), &g));
    }

    #[test]
    fn accepted_answers_keep_option_timing_and_rejected_ones_fall_back() {
        let g = Glossary::new(vec!["CLAUDE.md".into()]);
        let p = Pending {
            id: 3,
            start: 10.0,
            end: 11.4,
            options: vec![ws("clawed md", 10.0), ws("Claude MD", 10.2)],
        };
        let labels = vec!["parakeet".to_string(), "captions".to_string()];
        let (words, d) = settle(&p, &labels, Some("CLAUDE.md"), &g);
        assert!(d.accepted);
        assert_eq!(d.chosen, "CLAUDE.md");
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].status, Status::Adjudicated);
        // Spread over the span of the option it came from (first with most shared keys: parakeet's).
        assert!((words[0].start - 10.0).abs() < 1e-9 && (words[0].end - 10.9).abs() < 1e-9);

        let (words, d) = settle(&p, &labels, Some("claude is great"), &g);
        assert!(!d.accepted);
        assert_eq!(d.chosen, "clawed md");
        assert!(words.iter().all(|w| w.status == Status::Unresolved));

        let (words, d) = settle(&p, &labels, None, &g);
        assert!(!d.accepted);
        assert_eq!(words.len(), 2);
        assert_eq!(d.options[1].source, "captions");
        assert_eq!(d.options[1].text, "Claude MD");
    }

    #[test]
    fn an_answer_with_one_token_per_option_word_keeps_that_words_timing() {
        let p = Pending {
            id: 1,
            start: 0.0,
            end: 1.0,
            options: vec![ws("sip it", 0.0), ws("ship it", 5.0)],
        };
        let (words, _) = settle(
            &p,
            &["a".into(), "b".into()],
            Some("Ship it"),
            &Glossary::default(),
        );
        assert_eq!(words[0].text, "Ship");
        assert!((words[0].start - 5.0).abs() < 1e-9);
        assert!((words[1].start - 5.5).abs() < 1e-9);
    }

    #[test]
    fn batches_respect_item_and_character_limits() {
        let r: Vec<String> = (0..7).map(|_| "x".repeat(10)).collect();
        assert_eq!(batch_ranges(&r, 3, 1000), [0..3, 3..6, 6..7]);
        assert_eq!(batch_ranges(&r, 100, 25), [0..2, 2..4, 4..6, 6..7]);
        assert_eq!(batch_ranges(&r[..1], 3, 5).len(), 1);
        assert!(batch_ranges(&[], 3, 5).is_empty());
    }

    #[test]
    fn terms_include_names_acronyms_dotted_and_digit_words() {
        let t = extract_terms(
            "Today Claude Code and CLAUDE.md in TypeScript with GPT-5 on MCP servers, see https://x.com/a \
             and node.js. Then we shipped it. Also Anthropic's Opus 4 is 3rd.",
        );
        for want in [
            "Claude",
            "Code",
            "CLAUDE.md",
            "TypeScript",
            "GPT-5",
            "MCP",
            "node.js",
            "Anthropic",
            "Opus",
        ] {
            assert!(t.contains(&want.to_string()), "{want} missing from {t:?}");
        }
        for not in [
            "and",
            "Then",
            "we",
            "3rd",
            "https://x.com/a",
            "x.com",
            "servers",
            "4",
        ] {
            assert!(!t.contains(&not.to_string()), "{not} in {t:?}");
        }
    }

    #[test]
    fn terms_skip_sentence_starts_missing_spaces_and_dedup_by_case() {
        let t =
            extract_terms("Great stuff.Next one\nWorks with Rust. Rust and rust again. e.g. i.e.");
        assert_eq!(t, ["Rust"]);
    }

    #[test]
    fn video_terms_are_ordered_by_source_and_the_glossary_knows_their_tokens() {
        let terms = video_terms(
            vec!["Hindsight".into()],
            Some("Theo - t3.gg"),
            "How I Use Claude Code",
            &["Setting up CLAUDE.md".into()],
            &["AI".into()],
            "Sponsored by Vercel.",
        );
        assert_eq!(terms[0], "Hindsight");
        assert_eq!(terms[1], "Theo - t3.gg");
        let g = Glossary::new(terms);
        assert!(g.knows("CLAUDE.md,"));
        assert!(g.knows("claude"));
        assert!(g.knows("Vercel"));
        assert!(!g.knows("setting"));
        assert!(
            g.whisper_prompt()
                .unwrap()
                .starts_with("Hindsight, Theo - t3.gg")
        );
    }

    #[test]
    fn glossary_prompt_keeps_whole_terms_within_the_budget() {
        let g = Glossary::new(vec!["Alpha".into(), "Bravo".into(), "Charlie".into()]);
        assert_eq!(g.joined(12), "Alpha, Bravo");
        assert_eq!(g.joined(3), "");
        assert_eq!(
            parse_glossary_file("# c\n Foo \n\nBar baz\n"),
            ["Foo", "Bar baz"]
        );
    }

    fn fw(text: &str, start: f64, end: f64) -> FinalWord {
        FinalWord {
            text: text.into(),
            start,
            end,
            conf: None,
            speaker: None,
            status: Status::Agree,
        }
    }

    #[test]
    fn speakers_follow_the_largest_overlap_and_nearest_turn() {
        let turns = vec![
            Turn {
                start: 0.0,
                end: 5.0,
                speaker: 0,
            },
            Turn {
                start: 4.0,
                end: 10.0,
                speaker: 1,
            },
            Turn {
                start: 20.0,
                end: 25.0,
                speaker: 0,
            },
        ];
        let mut words = vec![
            fw("a", 1.0, 1.5),   // only speaker 0
            fw("b", 4.6, 5.4),   // overlaps 0 by 0.4 (4.6..5), 1 by 0.8 (4.6..5.4)
            fw("c", 12.0, 12.5), // in a gap: speaker 1's turn ended at 10, speaker 0's starts at 20
            fw("d", 19.0, 19.5), // gap, nearer to speaker 0's turn at 20
        ];
        label_speakers(&mut words, &turns);
        let s: Vec<_> = words.iter().map(|w| w.speaker).collect();
        assert_eq!(s, [Some(0), Some(1), Some(1), Some(0)]);
        let mut none = vec![fw("x", 0.0, 1.0)];
        label_speakers(&mut none, &[]);
        assert_eq!(none[0].speaker, None);
    }

    #[test]
    fn paragraphs_break_on_speaker_change_sentence_end_and_hard_limit() {
        let mut words = vec![
            fw("Hi", 0.0, 0.3),
            fw("there.", 0.4, 0.8),
            fw("Hello.", 1.0, 1.4),
            fw("Fine", 2.0, 2.3),
            fw("then.", 31.0, 31.4),
            fw("Next", 32.0, 32.3),
            fw("part", 100.0, 100.3),
        ];
        for (i, s) in [0, 0, 1, 1, 1, 1, 1].into_iter().enumerate() {
            words[i].speaker = Some(s);
        }
        let paras = paragraphs(&words, 30.0, 60.0);
        let got: Vec<(f64, Option<u32>, &str)> = paras
            .iter()
            .map(|p| (p.start, p.speaker, p.text.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (0.0, Some(0), "Hi there."),
                (1.0, Some(1), "Hello. Fine then."),
                (32.0, Some(1), "Next"),
                (100.0, Some(1), "part"),
            ]
        );
    }

    #[test]
    fn render_prefixes_speakers_and_honours_timestamps() {
        let mut words = vec![fw("Hi.", 0.0, 0.5), fw("Yes.", 1.0, 1.5)];
        words[0].speaker = Some(0);
        words[1].speaker = Some(1);
        let report = Report {
            id: "x".into(),
            uploader: Some("Chan".into()),
            duration: Some(90.0),
            hypotheses: vec![],
            noadj: vec![],
            source_line: "precise: parakeet".into(),
            output: Output {
                title: "T".into(),
                url: "https://u".into(),
                sources: vec![],
                agent: None,
                counts: Counts::default(),
                words,
                decisions: vec![],
                agent_calls: vec![],
            },
        };
        let text = report.render(true);
        assert!(text.starts_with("# T\nChan · 01:30 · https://u\nsource: precise: parakeet\n\n"));
        assert!(text.contains("[00:00] S1: Hi.\n\n[00:01] S2: Yes.\n\n"));
        assert!(report.render(false).contains("\nS2: Yes.\n"));
        assert_eq!(report.transcript(true).segs.len(), 2);
    }

    #[test]
    fn slugs_name_dump_files() {
        assert_eq!(slug("captions en-orig (auto)"), "captions-en-orig-auto");
        assert_eq!(slug("parakeet-tdt-0.6b-v3"), "parakeet-tdt-0-6b-v3");
    }

    #[test]
    fn windows_merge_close_disagreements_and_pad() {
        // 10-10.4 and 11.5-12 are 1.1 s apart: one window; 40-40.2 is far away: its own, widened to 4 s.
        let spans = [(40.0, 40.2), (10.0, 10.4), (11.5, 12.0)];
        let wins = plan_windows(&spans, 100.0);
        assert_eq!(wins.len(), 2);
        assert_eq!(
            wins[0],
            Window {
                start: 8.5,
                end: 13.5
            }
        );
        let (a, b) = (wins[1].start, wins[1].end);
        assert!(
            (b - a - 4.0).abs() < 1e-9 && a < 40.0 && b > 40.2,
            "{a}..{b}"
        );
    }

    #[test]
    fn windows_stay_inside_the_recording_and_do_not_chain_forever() {
        let wins = plan_windows(&[(0.2, 0.5)], 60.0);
        assert_eq!(
            wins,
            vec![Window {
                start: 0.0,
                end: 4.0
            }]
        );
        let wins = plan_windows(&[(59.0, 59.5)], 60.0);
        assert_eq!(
            wins,
            vec![Window {
                start: 56.0,
                end: 60.0
            }]
        );
        // A chain of disagreements a second apart is cut into windows of at most 25 s of disagreements.
        let chain: Vec<(f64, f64)> = (0..60)
            .map(|i| (f64::from(i) * 1.4, f64::from(i) * 1.4 + 0.4))
            .collect();
        let wins = plan_windows(&chain, 200.0);
        assert!(wins.len() >= 4);
        assert!(
            wins.iter()
                .all(|w| w.end - w.start <= 25.0 + 2.0 * WINDOW_PAD + 1e-9)
        );
    }

    #[test]
    fn only_words_whose_midpoint_is_in_the_span_are_kept() {
        let words = vec![
            w("before", 9.0),
            w("in", 10.0),
            w("edge", 10.55),
            w("late", 11.0),
        ];
        // Span 10.0-10.5: "in" (mid 10.2) and "edge" (mid 10.75, within the slack of 10.5? no: 0.25 off).
        let got: Vec<_> = words_in_span(&words, 10.0, 10.5)
            .into_iter()
            .map(|w| w.text)
            .collect();
        assert_eq!(got, ["in"]);
        // A word straddling the start whose midpoint is just outside still counts within the slack.
        let words = vec![Word {
            text: "x".into(),
            start: 9.7,
            end: 10.1,
            conf: Some(0.9),
        }];
        assert_eq!(words_in_span(&words, 10.0, 10.5).len(), 1);
    }

    #[test]
    fn a_third_vote_settles_two_of_three_and_leaves_the_rest_pending() {
        let a = Hypothesis {
            source: "parakeet".into(),
            words: ws("we use clawed md daily and gonna ship", 0.0),
        };
        let b = Hypothesis {
            source: "captions".into(),
            words: ws("we use Claude MD daily and going to ship", 0.0),
        };
        let c = combine(&[a, b]);
        let ids: Vec<usize> = c.pending().map(|p| p.id).collect();
        assert_eq!(
            ids.len(),
            2,
            "{:?}",
            c.slots.iter().map(texts).collect::<Vec<_>>()
        );
        let first = c.pending().next().unwrap().start;
        let mut extra = HashMap::new();
        // Whisper sides with captions on the first disagreement and says something else on the second.
        extra.insert(ids[0], ws("Claude", first));
        extra.insert(ids[1], ws("gone to", 3.0));
        let d = with_option(&c, "whisper", &extra);
        assert_eq!(d.labels, ["parakeet", "captions", "whisper"]);
        let left: Vec<&Pending> = d.pending().collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, 1);
        assert_eq!(left[0].options.len(), 3);
        let text: Vec<String> = d.slots.iter().map(texts).collect();
        assert!(text.iter().any(|t| t == "Claude"), "{text:?}");
    }

    #[test]
    fn a_silent_third_vote_changes_nothing() {
        let a = hyp("parakeet", "one two three");
        let b = hyp("captions", "one too three");
        let c = combine(&[a, b]);
        let d = with_option(&c, "whisper", &HashMap::new());
        assert_eq!(d.pending().count(), 1);
        assert_eq!(d.pending().next().unwrap().options.len(), 3);
    }
}
