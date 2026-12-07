//! Local transcription with NVIDIA Parakeet TDT 0.6B v3 (ONNX Runtime via `parakeet-rs`) and
//! speaker diarization with NVIDIA's Sortformer (Nemotron-3 Diarization), also through
//! `parakeet-rs`. Both run on the CPU and download their models on first use.
//!
//! Parakeet is fast (a few times faster than Whisper large on the same CPU) and writes
//! punctuation and casing, but its attention needs the audio in pieces of about a minute: long
//! audio is cut at quiet points, each piece is transcribed with a little context on both sides,
//! and every word is kept by the piece whose span contains it.

use crate::audio::SAMPLE_RATE;
use crate::paths;
use crate::words::Word;
use crate::ytdlp::Progress;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::io::AsyncWriteExt;

pub const MODEL: &str = "parakeet-tdt-0.6b-v3";

/// The ONNX export parakeet-rs documents (file names are what it looks for). The int8 encoder is
/// 652 MB instead of 2.4 GB for fp32, loads in seconds and runs at about the same speed on CPU
/// (the exporter's benchmark: 30.5x vs 33.4x real time on x64); fp32 is a bad trade for a
/// download most users make once on a laptop.
const ASR_BASE: &str = "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main";
const ASR_FILES: &[&str] = &[
    "encoder-model.int8.onnx",       // 652 MB
    "decoder_joint-model.int8.onnx", // 18 MB
    "vocab.txt",                     // 94 KB
];

/// Nemotron-3 Diarization (Streaming Sortformer v3, up to 8 speakers), fp32, 402 MB, OpenMDW-1.1.
const DIAR_MODEL: &str = "nemotron-3-diarization";
const DIAR_BASE: &str =
    "https://huggingface.co/altunenes/parakeet-rs/resolve/main/nemotron-3-diarization";
const DIAR_FILE: &str = "nemotron3_diar_v3.onnx";

/// Cut points are searched between these distances from the previous cut: the attention cost grows
/// with the square of the piece length, and very short pieces lose context.
const CHUNK_MIN: f64 = 30.0;
const CHUNK_MAX: f64 = 50.0;
/// Context transcribed on each side of a piece and then discarded.
const CHUNK_PAD: f64 = 2.0;
/// Diarization is fed in blocks this long, so features for hours of audio never sit in memory at once.
const DIAR_BLOCK: usize = 120 * SAMPLE_RATE as usize;

/// Speaker turn; speakers are numbered from 0 in order of first appearance. Turns of different
/// speakers may overlap (cross-talk).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub start: f64,
    pub end: f64,
    pub speaker: u32,
}

/// One ONNX Runtime environment per process, shared by every model.
fn environment() -> Result<parakeet_rs::ExecutionConfig> {
    static ENV: OnceLock<parakeet_rs::ort::environment::Environment> = OnceLock::new();
    let env = match ENV.get() {
        Some(env) => env.clone(),
        None => {
            let env = parakeet_rs::ort::init()
                .build()
                .map_err(|e| anyhow!("starting ONNX Runtime: {e}"))?;
            ENV.get_or_init(|| env).clone()
        }
    };
    // Like whisper.cpp, ONNX Runtime's pool spins: about one thread per physical core.
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    Ok(parakeet_rs::ExecutionConfig::new()
        .with_environment(env)
        .with_intra_threads((logical / 2).clamp(1, 8)))
}

/// Engines are heavy; two at once only make both slower. Downloads overlap.
static ONE_AT_A_TIME: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

async fn wait_for_turn(progress: &Progress) -> Result<tokio::sync::SemaphorePermit<'static>> {
    match ONE_AT_A_TIME.try_acquire() {
        Ok(turn) => Ok(turn),
        Err(_) => {
            progress("waiting for another transcription…");
            Ok(ONE_AT_A_TIME.acquire().await?)
        }
    }
}

/// Download `files` of `base` into `dir` unless they are all there. One download at a time:
/// two runs starting together would write the same `.part` file.
async fn ensure_model(
    dir: PathBuf,
    base: &str,
    files: &[&str],
    label: &str,
    progress: &Progress,
) -> Result<PathBuf> {
    let missing = |dir: &Path| files.iter().any(|f| !dir.join(f).is_file());
    if !missing(&dir) {
        return Ok(dir);
    }
    static DOWNLOAD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = DOWNLOAD.lock().await;
    if !missing(&dir) {
        return Ok(dir);
    }
    tokio::fs::create_dir_all(&dir).await?;
    for file in files {
        let path = dir.join(file);
        if path.is_file() {
            continue;
        }
        let resp = reqwest::get(format!("{base}/{file}"))
            .await?
            .error_for_status()
            .with_context(|| format!("downloading {file}"))?;
        let total = resp.content_length();
        let part = path.with_extension("part");
        let mut out = tokio::fs::File::create(&part).await?;
        let (mut done, mut last_pct) = (0u64, u64::MAX);
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            out.write_all(&chunk).await?;
            done += chunk.len() as u64;
            if let Some(total) = total.filter(|t| *t > 1_000_000) {
                let pct = done * 100 / total;
                if pct / 10 != last_pct / 10 {
                    progress(&format!("downloading {label} model ({file}): {pct}%"));
                    last_pct = pct;
                }
            }
        }
        out.flush().await?;
        drop(out);
        if total.is_some_and(|t| t != done) {
            bail!(
                "downloading {file}: got {done} of {} bytes",
                total.unwrap_or(0)
            );
        }
        tokio::fs::rename(&part, &path).await?;
    }
    Ok(dir)
}

fn forward(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<u32>,
    last: &mut u32,
    what: &str,
    progress: &Progress,
) {
    while let Ok(pct) = rx.try_recv() {
        if pct / 10 != *last / 10 {
            progress(&format!("{what}: {pct}%"));
            *last = pct;
        }
    }
}

/// Words with timestamps from Parakeet TDT. `conf` is `None`: parakeet-rs does not expose the
/// decoder's token probabilities.
///
/// Downloads the model into `paths::data_dir()/models/parakeet-tdt-0.6b-v3/` on first use.
pub async fn transcribe(audio: Arc<Vec<f32>>, progress: &Progress) -> Result<Vec<Word>> {
    let dir = ensure_model(
        paths::data_dir().join("models").join(MODEL),
        ASR_BASE,
        ASR_FILES,
        "parakeet",
        progress,
    )
    .await?;
    let _turn = wait_for_turn(progress).await?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
    let job = tokio::task::spawn_blocking(move || -> Result<Vec<Word>> {
        use parakeet_rs::{ParakeetTDT, TimestampMode, Transcriber};
        let mut model = ParakeetTDT::from_pretrained(&dir, Some(environment()?))
            .map_err(|e| anyhow!("loading parakeet model: {e}"))?;
        let chunks = plan_chunks(&audio);
        let mut words = Vec::new();
        for (i, core) in chunks.iter().enumerate() {
            let pad = (CHUNK_PAD * SAMPLE_RATE as f64) as usize;
            let from = core.start.saturating_sub(pad);
            let to = (core.end + pad).min(audio.len());
            if to - from < SAMPLE_RATE as usize / 5 {
                continue; // nothing a model could hear
            }
            let result = model
                .transcribe_samples(
                    audio[from..to].to_vec(),
                    SAMPLE_RATE,
                    1,
                    Some(TimestampMode::Tokens),
                )
                .map_err(|e| anyhow!("parakeet failed on {}: {e}", fmt_span(from, to)))?;
            let pieces: Vec<Piece> = result
                .tokens
                .iter()
                .map(|t| Piece {
                    text: t.text.clone(),
                    start: t.start as f64,
                    end: t.end as f64,
                    p: None,
                })
                .collect();
            let offset = from as f64 / SAMPLE_RATE as f64;
            let span = (
                core.start as f64 / SAMPLE_RATE as f64,
                core.end as f64 / SAMPLE_RATE as f64,
            );
            let mut chunk_words = words_from_pieces(&pieces);
            for w in &mut chunk_words {
                w.start += offset;
                w.end += offset;
            }
            words.extend(keep_core(
                chunk_words,
                span.0,
                span.1,
                i + 1 == chunks.len(),
            ));
            let _ = tx.send(((i + 1) * 100 / chunks.len()) as u32);
        }
        Ok(words)
    });
    let mut job = job;
    let mut last = u32::MAX;
    loop {
        tokio::select! {
            result = &mut job => {
                forward(&mut rx, &mut last, "transcribing with parakeet", progress);
                return result?;
            }
            Some(pct) = rx.recv() => {
                if pct / 10 != last / 10 {
                    progress(&format!("transcribing with parakeet: {pct}%"));
                    last = pct;
                }
            }
        }
    }
}

/// Speaker turns from Sortformer (Nemotron-3 Diarization): who speaks when, up to 8 speakers,
/// speakers numbered from 0 in order of first appearance.
///
/// Downloads the model into `paths::data_dir()/models/nemotron-3-diarization/` on first use.
pub async fn diarize(audio: Arc<Vec<f32>>, progress: &Progress) -> Result<Vec<Turn>> {
    let dir = ensure_model(
        paths::data_dir().join("models").join(DIAR_MODEL),
        DIAR_BASE,
        &[DIAR_FILE],
        "speaker diarization",
        progress,
    )
    .await?;
    let _turn = wait_for_turn(progress).await?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
    let job = tokio::task::spawn_blocking(move || -> Result<Vec<Turn>> {
        use parakeet_rs::sortformer::{DiarizationConfig, Sortformer};
        let mut diarizer = Sortformer::with_config(
            dir.join(DIAR_FILE),
            Some(environment()?),
            DiarizationConfig::default(),
        )
        .map_err(|e| anyhow!("loading diarization model: {e}"))?;
        let mut segments: Vec<(f64, f64, usize)> = Vec::new();
        let mut take = |segs: Vec<parakeet_rs::sortformer::SpeakerSegment>| {
            segments.extend(segs.iter().map(|s| {
                (
                    s.start as f64 / SAMPLE_RATE as f64,
                    s.end as f64 / SAMPLE_RATE as f64,
                    s.speaker_id,
                )
            }));
        };
        // Streaming state (speaker cache) carries speakers across blocks.
        let blocks = audio.len().div_ceil(DIAR_BLOCK).max(1);
        for (i, block) in audio.chunks(DIAR_BLOCK).enumerate() {
            take(
                diarizer
                    .feed(block)
                    .map_err(|e| anyhow!("diarization failed: {e}"))?,
            );
            let _ = tx.send(((i + 1) * 100 / blocks) as u32);
        }
        take(
            diarizer
                .flush()
                .map_err(|e| anyhow!("diarization failed: {e}"))?,
        );
        Ok(turns_from_segments(segments))
    });
    let mut job = job;
    let mut last = u32::MAX;
    loop {
        tokio::select! {
            result = &mut job => return result?,
            Some(pct) = rx.recv() => {
                if pct / 10 != last / 10 {
                    progress(&format!("finding speakers: {pct}%"));
                    last = pct;
                }
            }
        }
    }
}

fn fmt_span(from: usize, to: usize) -> String {
    format!(
        "{}–{}",
        crate::captions::fmt_time(from as f64 / SAMPLE_RATE as f64),
        crate::captions::fmt_time(to as f64 / SAMPLE_RATE as f64)
    )
}

/// Cut points for pieces of 30–50 s at the quietest spot in that range, so a cut rarely lands
/// inside a word. Returns the sample ranges that tile the whole audio.
fn plan_chunks(audio: &[f32]) -> Vec<Range<usize>> {
    let sr = SAMPLE_RATE as f64;
    let (min, max) = ((CHUNK_MIN * sr) as usize, (CHUNK_MAX * sr) as usize);
    let mut cores = Vec::new();
    let mut pos = 0;
    while audio.len() - pos > max {
        let cut = quietest_point(audio, pos + min, pos + max);
        cores.push(pos..cut);
        pos = cut;
    }
    if pos < audio.len() || cores.is_empty() {
        cores.push(pos..audio.len());
    }
    cores
}

/// Centre of the lowest-energy 200 ms window with starts in `[from, to)` (50 ms hop), by RMS.
fn quietest_point(audio: &[f32], from: usize, to: usize) -> usize {
    let win = SAMPLE_RATE as usize / 5;
    let hop = SAMPLE_RATE as usize / 20;
    let last_start = to.min(audio.len()).saturating_sub(win);
    let mut best = (f32::INFINITY, (from + to) / 2);
    let mut start = from;
    while start <= last_start {
        let energy: f32 = audio[start..start + win].iter().map(|x| x * x).sum();
        if energy < best.0 {
            best = (energy, start + win / 2);
        }
        start += hop;
    }
    best.1.min(audio.len())
}

/// Words of a padded piece that belong to its core span `[from, to)` seconds, by midpoint. The
/// neighbouring piece sees the same words in its padding, so each word is kept exactly once.
/// The first piece keeps everything before its end and the last everything after its start,
/// so words whose time stamps run slightly outside the audio are not lost.
fn keep_core(words: Vec<Word>, from: f64, to: f64, last: bool) -> impl Iterator<Item = Word> {
    words.into_iter().filter(move |w| {
        let mid = (w.start + w.end) / 2.0;
        (mid >= from || from == 0.0) && (mid < to || last)
    })
}

/// A decoded sub-word piece: SentencePiece pieces carry a leading space where a word starts.
#[derive(Debug, Clone, PartialEq)]
struct Piece {
    text: String,
    start: f64,
    end: f64,
    p: Option<f32>,
}

/// Merge pieces into words: a piece with a leading space opens a word, anything else (word
/// pieces, punctuation) continues the word before it. `conf` is the mean piece probability when
/// the engine gives one.
fn words_from_pieces(pieces: &[Piece]) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    let mut probs: Vec<(f32, u32)> = Vec::new();
    // A lone "▁" piece (the model writes one before digits) only says the next piece starts a word.
    let mut space_pending = false;
    for piece in pieces {
        let text = piece.text.trim_start();
        if text.is_empty() {
            space_pending = true;
            continue;
        }
        let opens = space_pending || piece.text.starts_with(' ') || words.is_empty();
        space_pending = false;
        if let (false, Some(w)) = (opens, words.last_mut()) {
            w.text.push_str(text);
            w.end = w.end.max(piece.end);
            if let (Some(p), Some(acc)) = (piece.p, probs.last_mut()) {
                acc.0 += p;
                acc.1 += 1;
            }
        } else {
            words.push(Word {
                text: text.to_string(),
                start: piece.start,
                end: piece.end.max(piece.start),
                conf: None,
            });
            probs.push((piece.p.unwrap_or(0.0), u32::from(piece.p.is_some())));
        }
    }
    for (w, (sum, n)) in words.iter_mut().zip(probs) {
        w.conf = (n > 0).then(|| (sum / n as f32).clamp(0.0, 1.0));
    }
    // End of a word never passes the next word's start (TDT durations can overshoot).
    for i in 1..words.len() {
        let next = words[i].start;
        if words[i - 1].end > next {
            words[i - 1].end = next.max(words[i - 1].start);
        }
    }
    words
}

/// Sortformer binarizes each window on its own, so a long turn arrives as several segments:
/// join same-speaker segments within 0.5 s of each other, drop sample-rounding slivers, and renumber
/// speakers by first appearance.
fn turns_from_segments(mut segments: Vec<(f64, f64, usize)>) -> Vec<Turn> {
    const JOIN_GAP: f64 = 0.5;
    segments.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut ids: Vec<usize> = Vec::new();
    let mut turns: Vec<Turn> = Vec::new();
    for (start, end, id) in segments {
        let speaker = match ids.iter().position(|&i| i == id) {
            Some(n) => n,
            None => {
                ids.push(id);
                ids.len() - 1
            }
        } as u32;
        match turns.iter_mut().rev().find(|t| t.speaker == speaker) {
            Some(t) if start - t.end <= JOIN_GAP => t.end = t.end.max(end),
            _ => turns.push(Turn {
                start,
                end,
                speaker,
            }),
        }
    }
    turns
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(text: &str, start: f64, end: f64) -> Piece {
        Piece {
            text: text.into(),
            start,
            end,
            p: None,
        }
    }

    fn word(text: &str, start: f64, end: f64) -> Word {
        Word {
            text: text.into(),
            start,
            end,
            conf: None,
        }
    }

    #[test]
    fn pieces_merge_into_words_and_punctuation_sticks_to_the_word_before() {
        let words = words_from_pieces(&[
            piece(" Hel", 0.0, 0.1),
            piece("lo", 0.1, 0.3),
            piece(",", 0.3, 0.3),
            piece(" world", 0.5, 0.8),
            piece(".", 0.8, 0.8),
        ]);
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(text, ["Hello,", "world."]);
        assert_eq!((words[0].start, words[0].end), (0.0, 0.3));
        assert_eq!(words[1].start, 0.5);
    }

    #[test]
    fn lone_space_piece_opens_the_next_word() {
        let words = words_from_pieces(&[
            piece(" and", 0.0, 0.2),
            piece(" ", 0.2, 0.2),
            piece("2", 0.3, 0.4),
            piece("0", 0.4, 0.5),
            piece(" more", 0.6, 0.8),
        ]);
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(text, ["and", "20", "more"]);
        assert_eq!(words[1].start, 0.3);
    }

    #[test]
    fn word_end_does_not_overshoot_the_next_word() {
        let words = words_from_pieces(&[piece(" a", 1.0, 1.4), piece(" b", 1.2, 1.5)]);
        assert_eq!(words[0].end, 1.2);
    }

    #[test]
    fn mean_piece_probability_becomes_conf() {
        let mut a = piece(" fo", 0.0, 0.1);
        a.p = Some(0.5);
        let mut b = piece("o", 0.1, 0.2);
        b.p = Some(1.0);
        let words = words_from_pieces(&[a, b]);
        assert_eq!(words[0].text, "foo");
        assert_eq!(words[0].conf, Some(0.75));
    }

    /// 1 s of speech-like noise, 0.4 s of near silence at `quiet`, then loud again.
    fn noise_with_gap(total: usize, gap: usize) -> Vec<f32> {
        (0..total)
            .map(|i| {
                let loud = (i as f32 * 0.37).sin() * 0.5;
                if (gap..gap + SAMPLE_RATE as usize * 2 / 5).contains(&i) {
                    loud * 0.001
                } else {
                    loud
                }
            })
            .collect()
    }

    #[test]
    fn long_audio_is_cut_in_the_quiet_gap_and_tiled_without_holes() {
        let sr = SAMPLE_RATE as usize;
        let gap = 44 * sr;
        let audio = noise_with_gap(100 * sr, gap);
        let cores = plan_chunks(&audio);
        assert_eq!(cores[0].start, 0);
        assert_eq!(cores.last().unwrap().end, audio.len());
        assert!(cores.windows(2).all(|w| w[0].end == w[1].start));
        assert!(cores.iter().all(|c| c.len() <= 50 * sr + 1));
        let cut = cores[0].end;
        assert!((gap..gap + sr * 2 / 5).contains(&cut), "cut at {cut}");
    }

    #[test]
    fn short_audio_is_one_piece() {
        let audio = vec![0.1; SAMPLE_RATE as usize * 20];
        assert_eq!(plan_chunks(&audio), vec![0..audio.len()]);
    }

    #[test]
    fn overlapping_pieces_keep_each_word_once() {
        // The word at 29.9-30.3 sits in the padding of both pieces; only the one whose core holds
        // its midpoint (30.1) keeps it.
        let both = vec![
            word("a", 28.0, 28.4),
            word("edge", 29.9, 30.3),
            word("b", 31.0, 31.2),
        ];
        let first: Vec<_> = keep_core(both.clone(), 0.0, 30.0, false).collect();
        let second: Vec<_> = keep_core(both, 30.0, 60.0, true).collect();
        let all: Vec<&str> = first
            .iter()
            .chain(&second)
            .map(|w| w.text.as_str())
            .collect();
        assert_eq!(all, ["a", "edge", "b"]);
        assert_eq!(first.len(), 1);
    }

    #[test]
    fn diarization_windows_are_joined_and_speakers_renumbered_by_first_appearance() {
        let turns = turns_from_segments(vec![
            (10.2, 12.0, 3),
            (0.0, 4.0, 5),
            (4.1, 8.0, 5), // same speaker, window edge: joined
            (8.5, 9.5, 3),
            (12.1, 13.0, 3), // joined with the 10.2-12 turn
        ]);
        assert_eq!(
            turns,
            vec![
                Turn {
                    start: 0.0,
                    end: 8.0,
                    speaker: 0
                },
                Turn {
                    start: 8.5,
                    end: 9.5,
                    speaker: 1
                },
                Turn {
                    start: 10.2,
                    end: 13.0,
                    speaker: 1
                },
            ]
        );
    }
}
