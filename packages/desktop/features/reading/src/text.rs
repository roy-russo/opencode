//! Splitting a reply into paragraphs, and putting translated paragraphs back among the ones
//! that stay as written (code fences, and text already in the reading language).

use std::hash::{Hash, Hasher};

/// One block of a reply: lines with no blank line between them, or a whole code fence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Para<'a> {
    pub text: &'a str,
    /// Whether it is prose in another language, worth sending to the translator.
    pub send: bool,
}

pub fn hash(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn is_fence(line: &str) -> bool {
    let t = line.trim_start_matches(' ');
    line.len() - t.len() <= 3 && (t.starts_with("```") || t.starts_with("~~~"))
}

fn is_hebrew_char(c: char) -> bool {
    ('\u{0590}'..='\u{05ff}').contains(&c)
}

/// Mostly Hebrew already: at least 6 Hebrew letters for every 10 Latin ones.
pub fn is_hebrew(text: &str) -> bool {
    let (mut he, mut latin) = (0usize, 0usize);
    for c in text.chars() {
        if is_hebrew_char(c) {
            he += 1;
        } else if c.is_ascii_alphabetic() {
            latin += 1;
        }
    }
    he > 0 && he * 10 >= latin * 6
}

fn has_word(text: &str) -> bool {
    let mut run = 0;
    for c in text.chars() {
        if c.is_ascii_alphabetic() {
            run += 1;
            if run >= 2 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// The blocks of `text`, in order. With `open_tail`, the last block may still be growing (a
/// reply that is streaming) and is never sent.
pub fn split(text: &str, open_tail: bool) -> Vec<Para<'_>> {
    let mut out: Vec<(usize, usize, bool)> = Vec::new();
    let mut start: Option<usize> = None;
    let mut fence = false;
    let mut at = 0usize;
    for line in text.split_inclusive('\n') {
        let (from, to) = (at, at + line.len());
        at = to;
        let body = line.trim_end_matches(['\n', '\r']);
        if is_fence(body) {
            if !fence {
                if let Some(s) = start.take() {
                    out.push((s, from, false));
                }
                start = Some(from);
                fence = true;
            } else {
                out.push((start.take().unwrap_or(from), to, true));
                fence = false;
            }
            continue;
        }
        if fence {
            continue;
        }
        if body.trim().is_empty() {
            if let Some(s) = start.take() {
                out.push((s, from, false));
            }
            continue;
        }
        if start.is_none() {
            start = Some(from);
        }
    }
    if let Some(s) = start {
        out.push((s, text.len(), fence));
    }
    let last = out.len().saturating_sub(1);
    out.iter()
        .enumerate()
        .map(|(i, &(s, e, code))| {
            let t = text[s..e].trim_end_matches(['\n', '\r']);
            let closed = !(open_tail && i == last);
            Para { text: t, send: closed && !code && !is_hebrew(t) && has_word(t) }
        })
        .collect()
}

const MARK: &str = "@@@";

/// Paragraphs under marker lines, as the translator is asked to return them.
pub fn pack(paras: &[&str]) -> String {
    let mut out = String::new();
    for (i, p) in paras.iter().enumerate() {
        if i > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&format!("{MARK} {} {MARK}\n{p}", i + 1));
    }
    out
}

/// The translator's answer by marker number (1-based). A marker that did not come back is absent.
pub fn unpack(answer: &str, count: usize) -> Vec<Option<String>> {
    let mut got: Vec<Option<String>> = vec![None; count];
    let mut cur: Option<usize> = None;
    let mut buf = String::new();
    let flush = |cur: Option<usize>, buf: &mut String, got: &mut Vec<Option<String>>| {
        if let Some(n) = cur {
            let t = buf.trim();
            if n >= 1 && n <= count && !t.is_empty() {
                got[n - 1] = Some(t.to_owned());
            }
        }
        buf.clear();
    };
    for line in answer.lines() {
        let t = line.trim();
        let num = t
            .strip_prefix(MARK)
            .and_then(|r| r.strip_suffix(MARK))
            .and_then(|n| n.trim().parse::<usize>().ok());
        if let Some(n) = num {
            flush(cur, &mut buf, &mut got);
            cur = Some(n);
        } else if cur.is_some() {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    flush(cur, &mut buf, &mut got);
    got
}
