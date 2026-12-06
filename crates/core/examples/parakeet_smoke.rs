//! Real-audio smoke run for the Parakeet engine and diarization (downloads the models and the
//! audio on first use): `cargo run --release -p tx-core --example parakeet_smoke -- [URL] [--whisper]`.
//! `--secs N` keeps only the first N seconds; `--no-asr` skips Parakeet.
//! Prints word counts, the first 40 words with times, wall times and the speaker turns.

use std::sync::Arc;
use std::time::Instant;
use tx_core::{audio, parakeet, whisper, ytdlp::Progress};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let url = args.iter().find(|a| a.starts_with("http")).map_or(
        "https://www.youtube.com/watch?v=hWe-j78vNpc",
        String::as_str,
    );
    let progress: Progress = Box::new(|m| eprintln!("  .. {m}"));

    let tmp = tempfile::tempdir()?;
    let t = Instant::now();
    let file = audio::download(url, None, tmp.path()).await?;
    let mut samples = tokio::task::spawn_blocking(move || audio::decode(&file)).await??;
    if let Some(n) = args
        .iter()
        .position(|a| a == "--secs")
        .and_then(|i| args.get(i + 1))
    {
        samples.truncate(n.parse::<usize>()? * audio::SAMPLE_RATE as usize);
    }
    let samples = Arc::new(samples);
    let secs = samples.len() as f64 / audio::SAMPLE_RATE as f64;
    println!(
        "audio: {secs:.1}s, download+decode {:.1}s",
        t.elapsed().as_secs_f64()
    );

    let t = Instant::now();
    let words = if args.iter().any(|a| a == "--no-asr") {
        Vec::new()
    } else {
        parakeet::transcribe(samples.clone(), &progress).await?
    };
    let wall = t.elapsed().as_secs_f64();
    println!(
        "parakeet: {} words in {wall:.1}s ({:.1}x real time)",
        words.len(),
        secs / wall
    );
    for w in words.iter().take(40) {
        println!("  {:7.2} {:7.2}  {}", w.start, w.end, w.text);
    }
    let backwards = words.windows(2).filter(|p| p[1].start < p[0].start).count();
    println!("  words out of order: {backwards}");
    std::fs::write(
        "/tmp/parakeet_smoke.txt",
        words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    )?;

    let t = Instant::now();
    let turns = parakeet::diarize(samples.clone(), &progress).await?;
    let wall = t.elapsed().as_secs_f64();
    let speakers = turns.iter().map(|t| t.speaker).max().map_or(0, |m| m + 1);
    println!(
        "diarize: {} turns, {speakers} speakers in {wall:.1}s",
        turns.len()
    );
    for turn in turns.iter().take(40) {
        println!(
            "  {:7.2} {:7.2}  speaker {}",
            turn.start, turn.end, turn.speaker
        );
    }

    if args.iter().any(|a| a == "--whisper") {
        let t = Instant::now();
        let words = whisper::transcribe_words(
            samples,
            Some("en"),
            "large-v3-turbo",
            Some("Glossary: Claude Code, Anthropic."),
            &progress,
        )
        .await?;
        println!(
            "whisper: {} words in {:.1}s",
            words.len(),
            t.elapsed().as_secs_f64()
        );
        for w in words.iter().take(40) {
            println!(
                "  {:7.2} {:7.2}  {:.2}  {}",
                w.start,
                w.end,
                w.conf.unwrap_or(0.0),
                w.text
            );
        }
        std::fs::write(
            "/tmp/whisper_smoke.txt",
            words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        )?;
    }
    Ok(())
}
