//! Word-level transcript hypotheses: alignment between independent transcripts of the same audio, and WER
//! tooling. Pure functions, no I/O.
//!
//! The aligner is the heart of `--precise`: words all sources agree on are kept as they are, and only the
//! disagreements (`Region::Differ`) need a decision.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Word {
    /// As produced, with the source's casing and punctuation.
    pub text: String,
    /// Seconds.
    pub start: f64,
    pub end: f64,
    /// 0..1 when the source has it (Parakeet token log-probs), `None` for captions.
    pub conf: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hypothesis {
    /// E.g. "captions en-orig (auto)", "parakeet-tdt-0.6b-v3", "whisper large-v3-turbo".
    pub source: String,
    pub words: Vec<Word>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Region {
    /// All hypotheses agree after normalisation; words come from the pivot (`hyps[0]`) so casing and
    /// punctuation survive.
    Agree { words: Vec<Word> },
    /// At least one hypothesis differs. `options[i]` is hypothesis i's words for this span (may be empty).
    Differ {
        start: f64,
        end: f64,
        options: Vec<Vec<Word>>,
    },
}

/// Matching key: lowercase, surrounding punctuation stripped, apostrophes unified; numbers kept.
pub fn key(token: &str) -> String {
    let lower: String = token
        .chars()
        .map(|c| match c {
            '’' | '‘' | 'ʼ' | '´' => '\'',
            c => c,
        })
        .flat_map(char::to_lowercase)
        .collect();
    lower
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string()
}

/// Words further apart than this (by start time) are never matched: the same word said 2 s later is a
/// different word.
const MAX_SKEW: f64 = 2.0;
/// Half-width of the DP band in seconds. Wider than `MAX_SKEW` so a path can wander through a few
/// insertions or deletions and still return.
const BAND: f64 = 6.0;
/// Cost of leaving a word unmatched. A substitution costs at most this much, so two different words
/// facing each other are paired (one `Differ` region) instead of becoming a deletion plus an insertion.
const INDEL: f32 = 1.0;
const INF: f32 = f32::INFINITY;

/// Levenshtein distance over chars; `row` is scratch space.
fn edit_distance(a: &[char], b: &[char], row: &mut Vec<usize>) -> usize {
    row.clear();
    row.extend(0..=b.len());
    for (i, &ca) in a.iter().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = (diag + usize::from(ca != cb)).min(up + 1).min(row[j] + 1);
            diag = up;
        }
    }
    row[b.len()]
}

/// 0 for equal keys, otherwise 0.35..1.0 growing with the relative edit distance: "open" vs "openai" is a
/// closer pair than "open" vs "banana".
fn sub_cost(a: &[char], b: &[char], row: &mut Vec<usize>) -> f32 {
    if a == b {
        return 0.0;
    }
    let ed = edit_distance(a, b, row) as f32;
    let longest = a.len().max(b.len()) as f32;
    0.35 + 0.65 * ed / longest
}

/// One hypothesis laid against the pivot.
struct Pairing {
    /// For every pivot word, the index of the hypothesis word it is paired with.
    matched: Vec<Option<usize>>,
    /// `ins[g]`: hypothesis words that sit before pivot word `g` (`g == n` for the tail) without a partner.
    ins: Vec<Vec<usize>>,
}

/// Edit-distance alignment of `h` to `p` restricted to a time band around the diagonal, so cost is
/// O(n * words per band) instead of O(n * m). Cell (i, j) means "first i pivot words and first j
/// hypothesis words consumed".
fn align_pair(p: &[Word], pk: &[Vec<char>], h: &[Word], hk: &[Vec<char>]) -> Pairing {
    let (n, m) = (p.len(), h.len());
    if n == 0 || m == 0 {
        let mut ins = vec![Vec::new(); n + 1];
        ins[n] = (0..m).collect();
        return Pairing {
            matched: vec![None; n],
            ins,
        };
    }

    // Row i holds columns lo[i]..=hi[i]. Time-monotone bounds keep rows connected: each row starts no
    // later than the previous row's last column, so a path can always step down into it.
    let mut hstart = Vec::with_capacity(m);
    let mut run = f64::NEG_INFINITY;
    for w in h {
        run = run.max(w.start);
        hstart.push(run);
    }
    let mut lo = Vec::with_capacity(n + 1);
    let mut hi = Vec::with_capacity(n + 1);
    let mut off = Vec::with_capacity(n + 2);
    let mut t = f64::NEG_INFINITY;
    let mut prev_hi = 0usize;
    let mut cells = 0usize;
    for i in 0..=n {
        t = t.max(p[i.min(n - 1)].start);
        let l = hstart.partition_point(|&s| s < t - BAND);
        let r = hstart.partition_point(|&s| s <= t + BAND);
        let lo_i = if i == 0 { 0 } else { l.min(prev_hi) };
        let hi_i = if i == n { m } else { r.max(prev_hi) };
        lo.push(lo_i);
        hi.push(hi_i);
        off.push(cells);
        cells += hi_i - lo_i + 1;
        prev_hi = hi_i;
    }

    let mut cost = vec![INF; cells];
    let mut dir = vec![0u8; cells]; // 0 diagonal, 1 skip pivot word, 2 skip hypothesis word
    let mut scratch = Vec::new();
    for i in 0..=n {
        for j in lo[i]..=hi[i] {
            let idx = off[i] + j - lo[i];
            let mut best = INF;
            let mut d = 0u8;
            if i == 0 && j == 0 {
                best = 0.0;
            } else {
                if i > 0 && j > 0 && j > lo[i - 1] && j - 1 <= hi[i - 1] {
                    let dt = (p[i - 1].start - h[j - 1].start).abs();
                    if dt <= MAX_SKEW {
                        let c = sub_cost(&pk[i - 1], &hk[j - 1], &mut scratch)
                            + 0.05 * (dt / MAX_SKEW) as f32;
                        best = cost[off[i - 1] + j - 1 - lo[i - 1]] + c;
                    }
                }
                if i > 0 && j >= lo[i - 1] && j <= hi[i - 1] {
                    let c = cost[off[i - 1] + j - lo[i - 1]] + INDEL;
                    if c < best {
                        best = c;
                        d = 1;
                    }
                }
                if j > lo[i] {
                    let c = cost[idx - 1] + INDEL;
                    if c < best {
                        best = c;
                        d = 2;
                    }
                }
            }
            cost[idx] = best;
            dir[idx] = d;
        }
    }

    let mut matched = vec![None; n];
    let mut ins = vec![Vec::new(); n + 1];
    let (mut i, mut j) = (n, m);
    while i > 0 || j > 0 {
        match dir[off[i] + j - lo[i]] {
            0 => {
                matched[i - 1] = Some(j - 1);
                i -= 1;
                j -= 1;
            }
            1 => i -= 1,
            _ => {
                ins[i].push(j - 1);
                j -= 1;
            }
        }
    }
    for v in &mut ins {
        v.reverse();
    }
    Pairing { matched, ins }
}

/// Collects regions while walking the merged alignment: runs of agreeing pivot words and runs of
/// everything else.
struct Regions {
    out: Vec<Region>,
    agree: Vec<Word>,
    run: Vec<Vec<Word>>,
}

impl Regions {
    fn flush_agree(&mut self) {
        if !self.agree.is_empty() {
            self.out.push(Region::Agree {
                words: std::mem::take(&mut self.agree),
            });
        }
    }

    fn flush_run(&mut self) {
        if self.run.iter().all(Vec::is_empty) {
            return;
        }
        let words = || self.run.iter().flatten();
        let start = words().map(|w| w.start).fold(f64::INFINITY, f64::min);
        let end = words().map(|w| w.end).fold(f64::NEG_INFINITY, f64::max);
        let blank = vec![Vec::new(); self.run.len()];
        let options = std::mem::replace(&mut self.run, blank);
        self.out.push(Region::Differ {
            start,
            end,
            options,
        });
    }
}

/// Align N>=1 hypotheses (pivot = `hyps[0]`) into consecutive regions that cover every word of every
/// hypothesis exactly once, in time order.
///
/// Each other hypothesis is aligned to the pivot on its own (time-banded edit distance over `key()`s,
/// never pairing words more than 2 s apart). The pairings are then walked together along the pivot:
/// a pivot word every hypothesis pairs with an equal key is `Agree`; anything else, including words a
/// hypothesis has no pivot partner for, accumulates into one `Differ` region until agreement resumes. That
/// is what keeps split words ("clawed md" vs "CLAUDE.md") together in one region.
pub fn align(hyps: &[Hypothesis]) -> Vec<Region> {
    let Some(first) = hyps.first() else {
        return vec![];
    };
    let pivot = &first.words;
    let n = pivot.len();
    let keys: Vec<Vec<Vec<char>>> = hyps
        .iter()
        .map(|h| {
            h.words
                .iter()
                .map(|w| key(&w.text).chars().collect())
                .collect()
        })
        .collect();
    let pairings: Vec<Pairing> = (1..hyps.len())
        .map(|k| align_pair(pivot, &keys[0], &hyps[k].words, &keys[k]))
        .collect();

    let mut b = Regions {
        out: vec![],
        agree: vec![],
        run: vec![Vec::new(); hyps.len()],
    };
    for g in 0..=n {
        if pairings.iter().any(|p| !p.ins[g].is_empty()) {
            b.flush_agree();
            for (k, p) in pairings.iter().enumerate() {
                for &j in &p.ins[g] {
                    b.run[k + 1].push(hyps[k + 1].words[j].clone());
                }
            }
        }
        if g == n {
            break;
        }
        let agree = pairings
            .iter()
            .enumerate()
            .all(|(k, p)| p.matched[g].is_some_and(|j| keys[k + 1][j] == keys[0][g]));
        if agree {
            b.flush_run();
            b.agree.push(pivot[g].clone());
        } else {
            b.flush_agree();
            b.run[0].push(pivot[g].clone());
            for (k, p) in pairings.iter().enumerate() {
                if let Some(j) = p.matched[g] {
                    b.run[k + 1].push(hyps[k + 1].words[j].clone());
                }
            }
        }
    }
    b.flush_agree();
    b.flush_run();
    b.out
}

static BRACKET_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^\]]*\]").unwrap());
const FILLERS: [&str; 6] = ["uh", "um", "er", "ah", "hmm", "mm"];
/// Spellings that are a transcription convention, not a different word: Parakeet writes "gonna" where
/// human captioners write "going to". Counting them would score style, not hearing.
const VARIANTS: [(&str, &[&str]); 7] = [
    ("gonna", &["going", "to"]),
    ("wanna", &["want", "to"]),
    ("gotta", &["got", "to"]),
    ("kinda", &["kind", "of"]),
    ("sorta", &["sort", "of"]),
    ("alright", &["all", "right"]),
    ("ok", &["okay"]),
];

/// Tokens for WER: lowercase, no punctuation (apostrophes inside words and separators inside numbers
/// like "3.5" or "1,000" stay), `[music]`-style tags and fillers dropped, colloquial spellings expanded
/// ("gonna" → "going to"). Hyphens split words. Numbers are left as written: "20" and "twenty" count as
/// an error.
pub fn normalize_for_wer(text: &str) -> Vec<String> {
    let text = BRACKET_TAG.replace_all(text, " ").to_lowercase();
    let chars: Vec<char> = text
        .chars()
        .map(|c| match c {
            '’' | '‘' | 'ʼ' | '´' => '\'',
            c => c,
        })
        .collect();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let before = i.checked_sub(1).map(|p| chars[p]);
        let after = chars.get(i + 1).copied();
        let inner = |ok: fn(char) -> bool, joiner_ok: fn(char) -> bool| {
            before.is_some_and(ok) && after.is_some_and(joiner_ok)
        };
        let keep = c.is_alphanumeric()
            || (c == '\'' && inner(char::is_alphanumeric, char::is_alphanumeric))
            || ((c == '.' || c == ',') && inner(|b| b.is_ascii_digit(), |a| a.is_ascii_digit()));
        if keep {
            cur.push(c);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
        .into_iter()
        .filter(|t| !FILLERS.contains(&t.as_str()))
        .flat_map(|t| match VARIANTS.iter().find(|(v, _)| *v == t) {
            Some((_, full)) => full.iter().map(|s| s.to_string()).collect(),
            None => vec![t],
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WerStats {
    pub ref_words: usize,
    pub sub: usize,
    pub del: usize,
    pub ins: usize,
}

impl WerStats {
    /// (sub + del + ins) / ref_words. With an empty reference the divisor is 1, so the result is the
    /// number of inserted words.
    pub fn wer(&self) -> f64 {
        (self.sub + self.del + self.ins) as f64 / self.ref_words.max(1) as f64
    }
}

/// Cell of the WER DP: total cost and how it splits into substitutions, deletions and insertions.
#[derive(Clone, Copy)]
struct Cell {
    cost: u32,
    sub: u32,
    del: u32,
    ins: u32,
}

/// Word error rate counts: standard Levenshtein over tokens. Keeps only two rows, with the error split
/// carried along, so an hour of speech (~10k x 10k) needs no traceback matrix. The common prefix and
/// suffix are trimmed first; that never changes the distance and makes near-identical texts cheap.
pub fn wer(reference: &[String], hypothesis: &[String]) -> WerStats {
    let ref_words = reference.len();
    let pre = reference
        .iter()
        .zip(hypothesis)
        .take_while(|(a, b)| a == b)
        .count();
    let (r, h) = (&reference[pre..], &hypothesis[pre..]);
    let suf = r
        .iter()
        .rev()
        .zip(h.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (r, h) = (&r[..r.len() - suf], &h[..h.len() - suf]);

    let mut prev: Vec<Cell> = (0..=h.len() as u32)
        .map(|j| Cell {
            cost: j,
            sub: 0,
            del: 0,
            ins: j,
        })
        .collect();
    let mut cur = prev.clone();
    for (i, rw) in r.iter().enumerate() {
        let i = i as u32 + 1;
        cur[0] = Cell {
            cost: i,
            sub: 0,
            del: i,
            ins: 0,
        };
        for (j, hw) in h.iter().enumerate() {
            let diag = prev[j];
            let mut best = if rw == hw {
                diag
            } else {
                Cell {
                    cost: diag.cost + 1,
                    sub: diag.sub + 1,
                    ..diag
                }
            };
            let up = prev[j + 1];
            if up.cost + 1 < best.cost {
                best = Cell {
                    cost: up.cost + 1,
                    del: up.del + 1,
                    ..up
                };
            }
            let left = cur[j];
            if left.cost + 1 < best.cost {
                best = Cell {
                    cost: left.cost + 1,
                    ins: left.ins + 1,
                    ..left
                };
            }
            cur[j + 1] = best;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let end = prev[h.len()];
    WerStats {
        ref_words,
        sub: end.sub as usize,
        del: end.del as usize,
        ins: end.ins as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn w(text: &str, start: f64) -> Word {
        Word {
            text: text.into(),
            start,
            end: start + 0.3,
            conf: None,
        }
    }

    /// Words of `text` spaced 0.4 s apart from `t0`.
    fn say(text: &str, t0: f64) -> Vec<Word> {
        text.split_whitespace()
            .enumerate()
            .map(|(i, t)| w(t, t0 + i as f64 * 0.4))
            .collect()
    }

    fn hyp(source: &str, words: Vec<Word>) -> Hypothesis {
        Hypothesis {
            source: source.into(),
            words,
        }
    }

    fn texts(ws: &[Word]) -> Vec<&str> {
        ws.iter().map(|w| w.text.as_str()).collect()
    }

    /// Regions as (is_agree, options as text) for compact assertions; Agree has one option.
    fn shape(regions: &[Region]) -> Vec<(bool, Vec<Vec<&str>>)> {
        regions
            .iter()
            .map(|r| match r {
                Region::Agree { words } => (true, vec![texts(words)]),
                Region::Differ { options, .. } => {
                    (false, options.iter().map(|o| texts(o)).collect())
                }
            })
            .collect()
    }

    /// The contract: every word of every hypothesis appears exactly once, in order, across the regions.
    fn assert_covers(hyps: &[Hypothesis], regions: &[Region]) {
        for (k, h) in hyps.iter().enumerate() {
            let mut got: Vec<&Word> = vec![];
            for r in regions {
                match r {
                    Region::Agree { words } => {
                        // Agree words come from the pivot; other hypotheses contribute equal-key words.
                        if k == 0 {
                            got.extend(words);
                        }
                    }
                    Region::Differ { options, .. } => got.extend(&options[k]),
                }
            }
            if k == 0 {
                assert_eq!(got.len(), h.words.len(), "pivot coverage");
                for (a, b) in got.iter().zip(&h.words) {
                    assert_eq!(*a, b, "pivot order");
                }
            } else {
                let agreed: usize = regions
                    .iter()
                    .map(|r| match r {
                        Region::Agree { words } => words.len(),
                        _ => 0,
                    })
                    .sum();
                assert_eq!(agreed + got.len(), h.words.len(), "hypothesis {k} coverage");
            }
        }
    }

    #[test]
    fn key_lowercases_strips_edges_and_unifies_apostrophes() {
        assert_eq!(key("“It’s,”"), "it's");
        assert_eq!(key("CLAUDE.md."), "claude.md");
        assert_eq!(key("3.5%"), "3.5");
        assert_eq!(key("—"), "");
    }

    #[test]
    fn identical_hypotheses_agree_with_pivot_casing() {
        let a = hyp("a", say("Hello, world. It's 5 pm", 0.0));
        let b = hyp("b", say("hello world it’s 5 PM", 0.05));
        let regions = align(&[a.clone(), b]);
        assert_eq!(regions, vec![Region::Agree { words: a.words }]);
    }

    #[test]
    fn single_hypothesis_is_one_agree_and_nothing_is_empty() {
        let a = hyp("a", say("one two three", 0.0));
        assert_eq!(
            align(std::slice::from_ref(&a)),
            vec![Region::Agree { words: a.words }]
        );
        assert!(align(&[]).is_empty());
        assert!(align(&[hyp("a", vec![])]).is_empty());
        assert!(align(&[hyp("a", vec![]), hyp("b", vec![])]).is_empty());
    }

    #[test]
    fn one_empty_hypothesis_is_a_single_differ_with_an_empty_option() {
        let a = hyp("a", say("one two", 0.0));
        let e = hyp("e", vec![]);
        let r = align(&[a.clone(), e.clone()]);
        assert_eq!(shape(&r), vec![(false, vec![vec!["one", "two"], vec![]])]);
        let r = align(&[e, a]);
        assert_eq!(shape(&r), vec![(false, vec![vec![], vec!["one", "two"]])]);
    }

    #[test]
    fn single_substitution_is_a_tight_differ() {
        let a = hyp("captions", say("we use the clawed model daily", 0.0));
        let b = hyp("parakeet", say("we use the Claude model daily", 0.05));
        let r = align(&[a.clone(), b.clone()]);
        assert_eq!(
            shape(&r),
            vec![
                (true, vec![vec!["we", "use", "the"]]),
                (false, vec![vec!["clawed"], vec!["Claude"]]),
                (true, vec![vec!["model", "daily"]]),
            ]
        );
        let Region::Differ { start, end, .. } = &r[1] else {
            panic!()
        };
        assert!((*start - 1.2).abs() < 1e-9 && (*end - 1.55).abs() < 1e-9);
        assert_covers(&[a, b], &r);
    }

    #[test]
    fn split_words_stay_in_one_differ_region() {
        let a = hyp(
            "captions",
            say("so open the clawed md file and open AI is", 0.0),
        );
        let b = hyp("parakeet", {
            // Parakeet emits one word where captions have two: times span both.
            let mut v = say("so open the", 0.0);
            v.push(Word {
                text: "CLAUDE.md".into(),
                start: 1.2,
                end: 1.9,
                conf: Some(0.8),
            });
            v.extend(say("file and OpenAI is", 2.0));
            v
        });
        let r = align(&[a.clone(), b.clone()]);
        assert_eq!(
            shape(&r),
            vec![
                (true, vec![vec!["so", "open", "the"]]),
                (false, vec![vec!["clawed", "md"], vec!["CLAUDE.md"]]),
                (true, vec![vec!["file", "and"]]),
                (false, vec![vec!["open", "AI"], vec!["OpenAI"]]),
                (true, vec![vec!["is"]]),
            ]
        );
        assert_covers(&[a, b], &r);
    }

    #[test]
    fn three_hypotheses_one_dissenter_makes_a_differ_with_all_options() {
        let a = hyp("a", say("the model is fast", 0.0));
        let b = hyp("b", say("the model is fast", 0.05));
        let c = hyp("c", say("the mottle is fast", 0.1));
        let hyps = [a, b, c];
        let r = align(&hyps);
        assert_eq!(
            shape(&r),
            vec![
                (true, vec![vec!["the"]]),
                (false, vec![vec!["model"], vec!["model"], vec!["mottle"]]),
                (true, vec![vec!["is", "fast"]]),
            ]
        );
        assert_covers(&hyps, &r);
    }

    #[test]
    fn words_more_than_two_seconds_apart_are_never_matched() {
        let a = hyp("a", vec![w("yes", 0.0)]);
        let b = hyp("b", vec![w("yes", 10.0)]);
        let r = align(&[a, b]);
        assert!(r.iter().all(|r| matches!(r, Region::Differ { .. })));
        assert_eq!(shape(&r), vec![(false, vec![vec!["yes"], vec!["yes"]])]);
    }

    #[test]
    fn repeated_word_pairs_with_the_closer_occurrence() {
        // Parakeet dropped the first "the"; the second must pair with the second, not the first.
        let a = hyp("a", say("the the end", 0.0));
        let b = hyp("b", vec![w("the", 0.4), w("end", 0.8)]);
        let r = align(&[a, b]);
        assert_eq!(
            shape(&r),
            vec![
                (false, vec![vec!["the"], vec![]]),
                (true, vec![vec!["the", "end"]]),
            ]
        );
    }

    #[test]
    fn late_starting_pivot_leaves_the_head_to_the_other_hypothesis() {
        let all = say(&"w ".repeat(300), 0.0); // 120 s of speech
        let late = all[200..].to_vec();
        let (full, part) = (hyp("full", all.clone()), hyp("late", late.clone()));

        let r = align(&[full.clone(), part.clone()]);
        assert_eq!(r.len(), 2);
        let Region::Differ { options, .. } = &r[0] else {
            panic!()
        };
        assert_eq!((options[0].len(), options[1].len()), (200, 0));
        assert!(matches!(&r[1], Region::Agree { words } if words.len() == 100));
        assert_covers(&[full.clone(), part.clone()], &r);

        // Same, pivot and other swapped: the pivot is the one that starts late (captions case).
        let r = align(&[part.clone(), full.clone()]);
        assert_eq!(r.len(), 2);
        let Region::Differ { options, .. } = &r[0] else {
            panic!()
        };
        assert_eq!((options[0].len(), options[1].len()), (0, 200));
        assert!(matches!(&r[1], Region::Agree { words } if words.len() == 100));
        assert_covers(&[part, full], &r);
    }

    #[test]
    fn early_ending_hypothesis_leaves_the_tail_as_differ() {
        let all = say(&"x ".repeat(100), 0.0);
        let r = align(&[hyp("a", all.clone()), hyp("b", all[..60].to_vec())]);
        assert_eq!(r.len(), 2);
        assert!(matches!(&r[0], Region::Agree { words } if words.len() == 60));
        let Region::Differ { options, .. } = &r[1] else {
            panic!()
        };
        assert_eq!((options[0].len(), options[1].len()), (40, 0));
    }

    /// Deterministic pseudo-random text and perturbations.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn corpus(n: usize, rng: &mut Lcg) -> Vec<Word> {
        let vocab = [
            "the", "model", "agent", "token", "open", "weights", "claude", "code", "runs", "fast",
            "and", "we", "ship", "it", "today", "context",
        ];
        (0..n)
            .map(|i| w(vocab[rng.next() as usize % vocab.len()], i as f64 * 0.3))
            .collect()
    }

    /// Drop, replace or jitter words, as a second recogniser would.
    fn perturb(words: &[Word], rng: &mut Lcg) -> Vec<Word> {
        let mut out = vec![];
        for x in words {
            let mut x = x.clone();
            x.start += (rng.next() % 200) as f64 / 1000.0 - 0.1;
            match rng.next() % 20 {
                0 => continue,
                1 => x.text = format!("{}s", x.text),
                2 => out.push(w("uh", x.start - 0.05)),
                _ => {}
            }
            out.push(x);
        }
        out
    }

    #[test]
    fn random_perturbations_cover_every_word_once() {
        let mut rng = Lcg(7);
        let base = corpus(400, &mut rng);
        let hyps = [
            hyp("a", base.clone()),
            hyp("b", perturb(&base, &mut rng)),
            hyp("c", perturb(&base[50..300], &mut rng)),
        ];
        let r = align(&hyps);
        assert_covers(&hyps, &r);
        // Agreement must dominate: otherwise the aligner is losing the diagonal.
        let agreed: usize = r
            .iter()
            .map(|r| {
                if let Region::Agree { words } = r {
                    words.len()
                } else {
                    0
                }
            })
            .sum();
        assert!(agreed > 150, "agreed only {agreed}");
    }

    #[test]
    fn twenty_thousand_words_align_fast() {
        let mut rng = Lcg(42);
        let base = corpus(20_000, &mut rng); // ~100 minutes
        let hyps = [
            hyp("a", base.clone()),
            hyp("b", perturb(&base, &mut rng)),
            hyp("c", perturb(&base, &mut rng)),
        ];
        let t = Instant::now();
        let r = align(&hyps);
        let took = t.elapsed();
        assert!(took.as_secs_f64() < 5.0, "took {took:?}");
        assert_covers(&hyps, &r);
    }

    #[test]
    fn normalize_for_wer_drops_tags_fillers_punctuation() {
        assert_eq!(
            normalize_for_wer(
                "[Music] Um, it’s a well-known 3.5 GB model, uh... ok? 1,000 times, gonna"
            ),
            [
                "it's", "a", "well", "known", "3.5", "gb", "model", "okay", "1,000", "times",
                "going", "to"
            ]
        );
        assert_eq!(normalize_for_wer("'quoted' 'tis"), ["quoted", "tis"]);
        assert!(normalize_for_wer("♪ [applause] hmm").is_empty());
    }

    fn toks(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn wer_counts_each_error_kind() {
        let s = wer(&toks("a b c d"), &toks("a x c d e"));
        assert_eq!((s.ref_words, s.sub, s.del, s.ins), (4, 1, 0, 1));
        assert!((s.wer() - 0.5).abs() < 1e-9);
        let s = wer(&toks("a b c d"), &toks("a d"));
        assert_eq!((s.sub, s.del, s.ins), (0, 2, 0));
        let s = wer(&toks("a b"), &toks("x y z"));
        assert_eq!((s.sub, s.del, s.ins), (2, 0, 1));
    }

    #[test]
    fn wer_edge_cases() {
        let same = toks("the quick brown fox");
        assert_eq!(wer(&same, &same).wer(), 0.0);
        let s = wer(&[], &toks("a b"));
        assert_eq!((s.ref_words, s.ins, s.wer()), (0, 2, 2.0));
        let s = wer(&toks("a b"), &[]);
        assert_eq!((s.del, s.wer()), (2, 1.0));
        assert_eq!(wer(&[], &[]).wer(), 0.0);
    }

    #[test]
    fn wer_is_the_levenshtein_distance_not_a_greedy_diff() {
        // Shifted by one: 1 deletion + 1 insertion beats four substitutions.
        let s = wer(&toks("a b c d e"), &toks("b c d e f"));
        assert_eq!((s.sub, s.del, s.ins), (0, 1, 1));
    }
}
