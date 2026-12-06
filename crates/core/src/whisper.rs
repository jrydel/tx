//! Local transcription for videos without captions: yt-dlp fetches the audio, symphonia
//! decodes it (see `audio`), whisper.cpp (compiled in via whisper-rs; Metal/Vulkan/CUDA when built with
//! those features) transcribes it.

use crate::audio::{self, SAMPLE_RATE};
use crate::captions::{Seg, fmt_time};
use crate::paths;
use crate::words::Word;
use crate::ytdlp::Progress;
use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

/// Settings model name → ggml file published by the whisper.cpp project.
pub const MODELS: &[(&str, &str)] = &[
    ("tiny", "ggml-tiny.bin"),
    ("base", "ggml-base.bin"),
    ("small", "ggml-small.bin"),
    ("medium", "ggml-medium.bin"),
    ("large-v3-turbo", "ggml-large-v3-turbo-q5_0.bin"),
];

async fn model_path(name: &str, progress: &Progress) -> Result<PathBuf> {
    let file = MODELS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, f)| *f)
        .ok_or_else(|| anyhow!("unknown model: {name}"))?;
    let dir = paths::data_dir().join("models");
    let path = dir.join(file);
    if path.is_file() {
        return Ok(path);
    }
    // Two transcriptions starting at once would download the same model into the same .part file.
    static DOWNLOAD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = DOWNLOAD.lock().await;
    if path.is_file() {
        return Ok(path);
    }
    tokio::fs::create_dir_all(&dir).await?;
    let url = format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{file}");
    let resp = reqwest::get(&url).await?.error_for_status()?;
    let total = resp.content_length();
    let part = path.with_extension("part");
    let mut out = tokio::fs::File::create(&part).await?;
    let (mut done, mut last_pct) = (0u64, u64::MAX);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        out.write_all(&chunk).await?;
        done += chunk.len() as u64;
        if let Some(total) = total {
            let pct = done * 100 / total;
            if pct / 10 != last_pct / 10 {
                progress(&format!("downloading whisper {name} model: {pct}%"));
                last_pct = pct;
            }
        }
    }
    out.flush().await?;
    tokio::fs::rename(&part, &path).await?;
    Ok(path)
}

/// Whisper already uses most cores; two transcriptions at once only make both slower.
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

/// Load the model and set the parameters both entry points share.
fn prepare(model_file: &std::path::Path) -> Result<whisper_rs::WhisperState> {
    use whisper_rs::{WhisperContext, WhisperContextParameters};
    // whisper.cpp logs to stderr by default; route it through `log` (dropped below Info).
    static HOOKS: std::sync::Once = std::sync::Once::new();
    HOOKS.call_once(whisper_rs::install_logging_hooks);
    let ctx = WhisperContext::new_with_params(model_file, WhisperContextParameters::default())
        .map_err(|e| anyhow!("loading whisper model: {e}"))?;
    ctx.create_state().map_err(|e| anyhow!("{e}"))
}

fn quiet(params: &mut whisper_rs::FullParams) {
    // ggml's thread pool busy-waits: one worker per SMT sibling made a 40 s clip take 111 s
    // instead of 2.5 s on an 8-core/16-thread CPU. Use about one thread per physical core.
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    params.set_n_threads((logical / 2).clamp(1, 8) as i32);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_special(false);
    params.set_print_timestamps(false);
}

/// whisper-rs keeps the progress closure (and so the sender) alive, so the channel never
/// closes: forward progress until the job itself finishes.
async fn forward_progress<T>(
    mut job: tokio::task::JoinHandle<Result<T>>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<i32>,
    progress: &Progress,
) -> Result<T> {
    let mut last = -1;
    loop {
        tokio::select! {
            result = &mut job => return result?,
            Some(pct) = rx.recv() => {
                if pct / 10 != last / 10 {
                    progress(&format!("transcribing: {pct}%"));
                    last = pct;
                }
            }
        }
    }
}

pub async fn transcribe(
    url: &str,
    item: Option<u64>,
    duration: Option<f64>,
    lang: Option<&str>,
    model: &str,
    progress: &Progress,
) -> Result<(Vec<Seg>, String)> {
    let model_file = model_path(model, progress).await?;
    let tmp = tempfile::tempdir()?;
    progress("downloading audio…");
    let audio_file = audio::download(url, item, tmp.path()).await?;
    // Downloads overlap; the engine itself takes one turn at a time.
    let _turn = wait_for_turn(progress).await?;
    let audio = tokio::task::spawn_blocking(move || audio::decode(&audio_file)).await??;
    if audio.is_empty() {
        bail!("the audio track is empty");
    }
    let decoded = audio.len() as f64 / SAMPLE_RATE as f64;
    if duration.is_some_and(|d| (decoded - d).abs() > d * 0.1 + 5.0) {
        log::warn!(
            "decoded {decoded:.0}s of audio but the video is {:.0}s",
            duration.unwrap_or_default()
        );
    }
    progress(&format!(
        "transcribing {} of audio with whisper {model}…",
        fmt_time(decoded)
    ));
    let lang = lang.map(String::from);
    let model_name = model.to_string();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let job = tokio::task::spawn_blocking(move || -> Result<(Vec<Seg>, String)> {
        use whisper_rs::{FullParams, SamplingStrategy};
        let mut state = prepare(&model_file)?;
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_language(Some(lang.as_deref().unwrap_or("auto")));
        quiet(&mut params);
        params.set_progress_callback_safe(move |pct: i32| {
            let _ = tx.send(pct);
        });
        state
            .full(params, &audio)
            .map_err(|e| anyhow!("transcription failed: {e}"))?;
        let segs = (0..state.full_n_segments())
            .filter_map(|i| state.get_segment(i))
            .filter_map(|s| {
                let text = s.to_str_lossy().ok()?.trim().to_string();
                (!text.is_empty()).then(|| Seg {
                    start: s.start_timestamp() as f64 / 100.0,
                    text,
                })
            })
            .collect();
        let detected = whisper_rs::get_lang_str(state.full_lang_id_from_state()).unwrap_or("?");
        Ok((segs, format!("whisper {model_name} ({detected})")))
    });
    forward_progress(job, rx, progress).await
}

/// One decoded token as whisper.cpp reports it; times in 10 ms units.
#[derive(Debug, Clone, PartialEq)]
struct RawToken {
    text: String,
    p: f32,
    t0: i64,
    t1: i64,
}

/// Word-level Whisper: token timestamps from whisper.cpp merged into words, `prompt` (a glossary
/// of names and terms) as the decoder's initial prompt so spellings come out right. `conf` is the
/// mean token probability of the word. Greedy decoding, like `transcribe`.
pub async fn transcribe_words(
    audio: Arc<Vec<f32>>,
    lang: Option<&str>,
    model: &str,
    prompt: Option<&str>,
    progress: &Progress,
) -> Result<Vec<Word>> {
    let model_file = model_path(model, progress).await?;
    let _turn = wait_for_turn(progress).await?;
    progress(&format!(
        "transcribing {} of audio with whisper {model}…",
        fmt_time(audio.len() as f64 / SAMPLE_RATE as f64)
    ));
    let lang = lang.map(String::from);
    // whisper.cpp panics on interior NULs when it builds the C string.
    let prompt = prompt
        .map(|p| p.replace('\0', " "))
        .filter(|p| !p.trim().is_empty());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let job = tokio::task::spawn_blocking(move || -> Result<Vec<Word>> {
        use whisper_rs::{FullParams, SamplingStrategy};
        let mut state = prepare(&model_file)?;
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_language(Some(lang.as_deref().unwrap_or("auto")));
        quiet(&mut params);
        params.set_token_timestamps(true);
        if let Some(prompt) = &prompt {
            params.set_initial_prompt(prompt);
        }
        params.set_progress_callback_safe(move |pct: i32| {
            let _ = tx.send(pct);
        });
        state
            .full(params, &audio)
            .map_err(|e| anyhow!("transcription failed: {e}"))?;
        let mut tokens = Vec::new();
        for seg in (0..state.full_n_segments()).filter_map(|i| state.get_segment(i)) {
            for tok in (0..seg.n_tokens()).filter_map(|i| seg.get_token(i)) {
                let Ok(text) = tok.to_str_lossy() else {
                    continue;
                };
                let data = tok.token_data();
                tokens.push(RawToken {
                    text: text.into_owned(),
                    p: data.p,
                    t0: data.t0,
                    t1: data.t1,
                });
            }
        }
        Ok(words_from_tokens(&tokens))
    });
    forward_progress(job, rx, progress).await
}

/// Special tokens (`[_BEG_]`, `[_TT_150]`, `<|endoftext|>`) carry no speech.
fn is_special(text: &str) -> bool {
    (text.starts_with("[_") && text.ends_with(']'))
        || (text.starts_with("<|") && text.ends_with("|>"))
}

/// Merge sub-word tokens into words. A token starting with a space opens a new word; punctuation
/// and word pieces attach to the word before them. whisper.cpp's token times are heuristic and may
/// overlap or run backwards, so starts are made monotone and an end never passes the next start.
fn words_from_tokens(tokens: &[RawToken]) -> Vec<Word> {
    struct Acc {
        text: String,
        start: i64,
        end: i64,
        p_sum: f32,
        n: u32,
    }
    let mut acc: Vec<Acc> = Vec::new();
    // A lone space token only says the next token starts a word.
    let mut space_pending = false;
    for t in tokens.iter().filter(|t| !is_special(&t.text)) {
        let piece = t.text.trim_start();
        if piece.is_empty() {
            space_pending = true;
            continue;
        }
        let opens = space_pending || t.text.starts_with(' ') || acc.is_empty();
        space_pending = false;
        if opens {
            acc.push(Acc {
                text: piece.to_string(),
                start: t.t0,
                end: t.t1.max(t.t0),
                p_sum: t.p,
                n: 1,
            });
        } else if let Some(w) = acc.last_mut() {
            w.text.push_str(piece);
            w.end = w.end.max(t.t1);
            w.p_sum += t.p;
            w.n += 1;
        }
    }
    let mut words: Vec<Word> = acc
        .iter()
        .map(|a| Word {
            text: a.text.clone(),
            start: a.start as f64 / 100.0,
            end: a.end as f64 / 100.0,
            conf: Some((a.p_sum / a.n as f32).clamp(0.0, 1.0)),
        })
        .collect();
    for i in 0..words.len() {
        if i > 0 && words[i].start < words[i - 1].start {
            words[i].start = words[i - 1].start;
        }
        words[i].end = words[i].end.max(words[i].start);
        if let Some(next) = acc.get(i + 1) {
            let next_start = (next.start as f64 / 100.0).max(words[i].start);
            if words[i].end > next_start {
                words[i].end = next_start;
            }
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok(text: &str, p: f32, t0: i64, t1: i64) -> RawToken {
        RawToken {
            text: text.into(),
            p,
            t0,
            t1,
        }
    }

    #[test]
    fn subword_tokens_merge_into_one_word_with_mean_probability() {
        let words = words_from_tokens(&[
            tok("[_BEG_]", 1.0, 0, 0),
            tok(" Kub", 0.5, 10, 20),
            tok("ern", 0.9, 20, 30),
            tok("etes", 0.7, 30, 45),
            tok(",", 0.99, 45, 45),
            tok(" is", 0.8, 50, 60),
            tok("<|endoftext|>", 1.0, 60, 60),
        ]);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "Kubernetes,");
        assert_eq!((words[0].start, words[0].end), (0.10, 0.45));
        let conf = words[0].conf.unwrap();
        assert!((conf - (0.5 + 0.9 + 0.7 + 0.99) / 4.0).abs() < 1e-5);
        assert_eq!(words[1].text, "is");
    }

    #[test]
    fn overlapping_and_backwards_token_times_become_monotone() {
        let words = words_from_tokens(&[
            tok(" one", 0.9, 100, 180),
            tok(" two", 0.9, 150, 160),
            tok(" three", 0.9, 120, 90),
        ]);
        let times: Vec<(f64, f64)> = words.iter().map(|w| (w.start, w.end)).collect();
        assert_eq!(times, vec![(1.0, 1.5), (1.5, 1.5), (1.5, 1.5)]);
        assert!(words.iter().all(|w| w.end >= w.start));
    }

    #[test]
    fn whitespace_only_tokens_are_not_words_but_open_the_next_one() {
        let words = words_from_tokens(&[tok(" ", 0.9, 0, 5), tok(" Hi", 0.9, 5, 20)]);
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "Hi");
        let words = words_from_tokens(&[
            tok(" and", 0.9, 0, 5),
            tok(" ", 0.9, 5, 6),
            tok("20", 0.9, 6, 20),
        ]);
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(text, ["and", "20"]);
    }
}
