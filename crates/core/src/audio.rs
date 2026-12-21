//! Getting audio ready for the speech engines (whisper.cpp, Parakeet): yt-dlp fetches it, symphonia
//! decodes it, and everything downstream works on mono f32 at 16 kHz.

use crate::ytdlp;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Every engine expects this rate.
pub const SAMPLE_RATE: u32 = 16_000;

/// Fetch the audio track of `url` into `dir` (yt-dlp; a plain audio file is its own only format).
pub async fn download(url: &str, item: Option<u64>, dir: &Path) -> Result<PathBuf> {
    // AAC in MP4 first: what symphonia decodes (YouTube's opus/webm is not). X labels its
    // audio-only HLS streams "mp4" with an unknown codec. Smallest muxed video as a last resort,
    // and for a plain audio file (a podcast episode's MP3) its only format.
    let mut args: Vec<OsString> = vec![
        "-q".into(),
        "-f".into(),
        "bestaudio[ext=m4a]/bestaudio[ext=mp4]/bestaudio[acodec^=mp4a]/worst[ext=mp4][acodec!=none]/bestaudio/best".into(),
        "-o".into(),
        dir.join("audio.%(ext)s").into_os_string(),
    ];
    match item {
        Some(i) => args.extend(["--playlist-items".into(), i.to_string().into()]),
        None => args.push("--no-playlist".into()),
    }
    args.push(url.into());
    ytdlp::run(args).await?;
    std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.file_stem().is_some_and(|s| s == "audio"))
        .context("yt-dlp produced no audio file")
}

/// Decode to mono f32 at 16 kHz.
pub fn decode(path: &Path) -> Result<Vec<f32>> {
    use symphonia::core::{
        audio::SampleBuffer, codecs::DecoderOptions, errors::Error, formats::FormatOptions,
        io::MediaSourceStream, meta::MetadataOptions, probe::Hint,
    };
    let mss = MediaSourceStream::new(Box::new(std::fs::File::open(path)?), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("unsupported audio container")?;
    let mut format = probed.format;
    // The first track symphonia can decode is the audio one (muxed files also carry video).
    let codecs = symphonia::default::get_codecs();
    let (track_id, mut rate, mut decoder) = format
        .tracks()
        .iter()
        .find_map(|t| {
            codecs
                .make(&t.codec_params, &DecoderOptions::default())
                .ok()
                .map(|d| (t.id, t.codec_params.sample_rate, d))
        })
        .context("unsupported audio codec (tx decodes AAC, MP3 and PCM)")?;
    // Fragmented MP4 (HLS, e.g. X) may not declare a rate up front; decoded frames always do.
    let mut mono = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(Error::ResetRequired) => break,
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let buf = match decoder.decode(&packet) {
            Ok(b) => b,
            Err(Error::DecodeError(_)) => continue, // corrupt frame: skip, as players do
            Err(e) => return Err(e.into()),
        };
        let spec = *buf.spec();
        rate = Some(spec.rate);
        let channels = spec.channels.count().max(1);
        let mut samples = SampleBuffer::<f32>::new(buf.capacity() as u64, spec);
        samples.copy_interleaved_ref(buf);
        mono.extend(
            samples
                .samples()
                .chunks(channels)
                .map(|f| f.iter().sum::<f32>() / channels as f32),
        );
    }
    Ok(resample(
        &mono,
        rate.context("audio has no decodable frames")?,
        SAMPLE_RATE,
    ))
}

/// Windowed-sinc low-pass at the target Nyquist, then linear interpolation. Plenty for speech.
fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let len = input.len() as i64;
    // Low-pass taps (empty when upsampling: nothing to remove).
    let half = 32i64;
    let taps: Vec<f32> = if from > to {
        let cutoff = 0.45 * to as f32 / from as f32; // cycles per input sample, just under the target Nyquist
        (-half..=half)
            .map(|n| {
                let x = n as f32;
                let sinc = if n == 0 {
                    2.0 * cutoff
                } else {
                    (2.0 * std::f32::consts::PI * cutoff * x).sin() / (std::f32::consts::PI * x)
                };
                let hann = 0.5 + 0.5 * (std::f32::consts::PI * x / (half as f32 + 1.0)).cos();
                sinc * hann
            })
            .collect()
    } else {
        Vec::new()
    };
    // Filtered value at input index j, computed only where an output sample needs it.
    let at = |j: i64| -> f32 {
        if taps.is_empty() {
            return input[j.clamp(0, len - 1) as usize];
        }
        taps.iter()
            .enumerate()
            .map(|(k, t)| input[(j + k as i64 - half).clamp(0, len - 1) as usize] * t)
            .sum()
    };
    let ratio = from as f64 / to as f64;
    let n = (input.len() as f64 / ratio) as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * ratio;
            let j = pos as i64;
            let frac = (pos - j as f64) as f32;
            let a = at(j);
            a + (at(j + 1) - a) * frac
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::resample;

    #[test]
    fn resample_keeps_duration_and_passes_low_tones() {
        let tone: Vec<f32> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        let out = resample(&tone, 48_000, 16_000);
        assert_eq!(out.len(), 16_000);
        let rms = (out.iter().map(|x| x * x).sum::<f32>() / out.len() as f32).sqrt();
        assert!(
            (rms - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.05,
            "440 Hz should pass the 7.2 kHz low-pass, rms={rms}"
        );
    }

    #[test]
    fn resample_removes_tones_above_target_nyquist() {
        let tone: Vec<f32> = (0..48_000)
            .map(|i| (2.0 * std::f32::consts::PI * 12_000.0 * i as f32 / 48_000.0).sin())
            .collect();
        let out = resample(&tone, 48_000, 16_000);
        let rms = (out[100..out.len() - 100].iter().map(|x| x * x).sum::<f32>()
            / (out.len() - 200) as f32)
            .sqrt();
        assert!(
            rms < 0.05,
            "12 kHz would alias into the 16 kHz signal, rms={rms}"
        );
    }
}
