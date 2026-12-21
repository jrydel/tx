//! Score transcripts against a human reference: `cargo run --release --example wer -- REF HYP...`.
//! Prints WER (tx's `normalize_for_wer` on both sides) and name accuracy: the share of the reference's
//! name tokens (capitalised mid-sentence and never written in lower case, or containing digits) that the
//! hypothesis reproduces at the aligned position. Names are where captions fail visibly, so a good WER
//! can still hide a transcript that misspells every product.

use std::collections::HashSet;
use tx_core::words::{WerStats, normalize_for_wer, wer};

/// Keys of name-like tokens in raw reference text.
fn names(raw: &str) -> HashSet<String> {
    let (mut caps, mut lower) = (HashSet::new(), HashSet::new());
    let mut sentence_start = true;
    for tok in raw.split_whitespace() {
        let core = tok.trim_matches(|c: char| !c.is_alphanumeric());
        let ends = tok.ends_with(['.', '?', '!']);
        if !core.is_empty() {
            for k in normalize_for_wer(core) {
                let first = core.chars().next().unwrap();
                if core.chars().any(|c| c.is_ascii_digit())
                    && core.chars().any(|c| c.is_alphabetic())
                {
                    caps.insert(k);
                } else if first.is_lowercase() {
                    lower.insert(k);
                } else if !sentence_start && first.is_uppercase() && k != "i" {
                    caps.insert(k);
                }
            }
        }
        sentence_start = ends;
    }
    caps.difference(&lower).cloned().collect()
}

/// Join adjacent tokens whose concatenation is one token of the other text: "code base" vs "codebase",
/// "anti gravity" vs "Antigravity". Captioners split compounds by taste; scoring that would reward
/// whichever convention the reference happened to use.
fn join_compounds(tokens: &[String], other: &HashSet<&str>) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if let Some(next) = tokens.get(i + 1) {
            let joined = format!("{}{next}", tokens[i]);
            if other.contains(joined.as_str()) {
                out.push(joined);
                i += 2;
                continue;
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

/// Levenshtein alignment; for each reference token, whether the hypothesis has the same token there.
fn matched(r: &[String], h: &[String]) -> Vec<bool> {
    let (n, m) = (r.len(), h.len());
    let mut d = vec![vec![0u32; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i as u32;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j as u32;
    }
    for i in 1..=n {
        for j in 1..=m {
            let sub = d[i - 1][j - 1] + u32::from(r[i - 1] != h[j - 1]);
            d[i][j] = sub.min(d[i - 1][j] + 1).min(d[i][j - 1] + 1);
        }
    }
    let mut ok = vec![false; n];
    let (mut i, mut j) = (n, m);
    while i > 0 && j > 0 {
        let same = r[i - 1] == h[j - 1];
        if d[i][j] == d[i - 1][j - 1] + u32::from(!same) {
            ok[i - 1] = same;
            i -= 1;
            j -= 1;
        } else if d[i][j] == d[i - 1][j] + 1 {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    ok
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    anyhow::ensure!(args.len() >= 2, "usage: wer REF HYP...");
    let raw = std::fs::read_to_string(&args[0])?;
    let r0 = normalize_for_wer(&raw);
    let name_keys = names(&raw);
    println!("ref\twords\tWER\tsub\tdel\tins\tnames_ok\tnames\thyp");
    for path in &args[1..] {
        let h0 = normalize_for_wer(&std::fs::read_to_string(path)?);
        let r = join_compounds(&r0, &h0.iter().map(String::as_str).collect());
        let h = join_compounds(&h0, &r0.iter().map(String::as_str).collect());
        // Denominator stays the reference as written, so joining cannot shrink it.
        let s = WerStats {
            ref_words: r0.len(),
            ..wer(&r, &h)
        };
        let ok = matched(&r, &h);
        let (mut hit, mut total) = (0, 0);
        for (t, good) in r.iter().zip(&ok) {
            if name_keys.contains(t) {
                total += 1;
                hit += usize::from(*good);
            }
        }
        println!(
            "{}\t{}\t{:.4}\t{}\t{}\t{}\t{:.4}\t{}\t{}",
            args[0],
            s.ref_words,
            s.wer(),
            s.sub,
            s.del,
            s.ins,
            hit as f64 / total.max(1) as f64,
            total,
            path
        );
    }
    Ok(())
}
