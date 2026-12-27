//! Reading language feature crate (`features/reading`): replies read in the user's language,
//! in place in the timeline.
//!
//! The conversation itself is untouched: the model keeps writing its own language and the server
//! keeps that text. This crate holds, per window, a translation of each paragraph and the original
//! text of every reply part it rewrote, and says what a part should show. The desktop adapter
//! (`apps/desktop/src/surfaces/reading.rs`) reads the transcript, writes the shown text back into
//! it as a local `session.text.ended`, and runs the translation requests.

#![forbid(unsafe_code)]

pub mod text;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// Which translator produced a paragraph: the quick one first, the stronger one over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Fast,
    Better,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub text: Arc<str>,
    pub tier: Tier,
}

/// A reply part this feature rewrote: what the model wrote, and what the transcript holds now.
#[derive(Clone, Debug)]
pub struct Shadow {
    pub original: String,
    /// Hash of the text this feature last wrote into the part (or first saw there).
    pub applied: u64,
    pub applied_len: usize,
}

/// A batch of paragraphs for one request, in reply order.
#[derive(Clone, Debug)]
pub struct Batch {
    pub tier: Tier,
    pub paras: Vec<String>,
}

/// What the adapter should do next for one part.
#[derive(Debug, Default)]
pub struct Plan {
    /// The text the part should hold, when it differs from what it holds.
    pub write: Option<String>,
}

/// Per-window tracked state stored in `opencode_kernel::StateSlots`.
#[derive(Debug)]
pub struct ReadingState {
    pub enabled: bool,
    /// Show what the model wrote while this holds, without forgetting the translation.
    pub peek: bool,
    /// Replies switched one by one, against `enabled`: message id to whether it reads translated.
    pub overrides: HashMap<String, bool>,
    /// The quick translator, and the stronger one whose answer replaces the quick one's; each
    /// is `provider/model`, and the stronger one is empty when there is no second pass.
    pub fast_model: String,
    pub better_model: String,
    pub cache: HashMap<u64, Entry>,
    pub shadows: HashMap<(String, usize), Shadow>,
    queued: HashSet<(u64, Tier)>,
    queue: VecDeque<(Tier, u64, String)>,
    failed: HashSet<(u64, Tier)>,
    pub running: usize,
    /// Moves when a translation lands or a switch flips, so the adapter syncs again.
    pub rev: u64,
    /// What the adapter last synced against: session, transcript version, `rev`.
    pub seen: (String, u64, u64),
    pub last_error: Option<String>,
    pub loaded: bool,
    pub dirty_cache: bool,
}

impl Default for ReadingState {
    fn default() -> Self {
        Self {
            enabled: false,
            peek: false,
            overrides: HashMap::new(),
            fast_model: "anthropic/claude-haiku-5-5".to_owned(),
            better_model: "anthropic/claude-sonnet-5-6".to_owned(),
            cache: HashMap::new(),
            shadows: HashMap::new(),
            queued: HashSet::new(),
            queue: VecDeque::new(),
            failed: HashSet::new(),
            running: 0,
            rev: 1,
            seen: (String::new(), 0, 0),
            last_error: None,
            loaded: false,
            dirty_cache: false,
        }
    }
}

/// Requests in flight at once, and the size of one request.
pub const MAX_RUNNING: usize = 3;
const BATCH_CHARS: usize = 2400;
const BATCH_PARAS: usize = 12;

impl ReadingState {
    /// Whether `message` is set to read translated: by its own switch, or by the session's.
    pub fn wants(&self, message: &str) -> bool {
        self.overrides.get(message).copied().unwrap_or(self.enabled)
    }

    /// Whether `message` shows its translation now (not while peeking at the original).
    pub fn shows(&self, message: &str) -> bool {
        !self.peek && self.wants(message)
    }

    /// Whether anything is set to read translated, so translations are worth asking for.
    pub fn active(&self) -> bool {
        self.enabled || self.overrides.values().any(|on| *on)
    }

    /// The session's switch: every reply follows it again.
    pub fn set_all(&mut self, on: bool) {
        self.enabled = on;
        self.peek = false;
        self.overrides.clear();
        self.retry_failed();
        self.touch();
    }

    /// Switches the replies of one turn together, to the opposite of its first. Returns the new state.
    pub fn flip(&mut self, messages: &[String]) -> bool {
        let Some(first) = messages.first() else { return false };
        let on = !self.wants(first);
        self.set_turn(messages, on);
        on
    }

    pub fn set_turn(&mut self, messages: &[String], on: bool) {
        for m in messages {
            if on == self.enabled {
                self.overrides.remove(m);
            } else {
                self.overrides.insert(m.clone(), on);
            }
        }
        self.retry_failed();
        self.touch();
    }

    /// Forgets the translations of the paragraphs of part `(message, part)`, which holds
    /// `current`, so they are asked for again (from the translators chosen now).
    pub fn forget(&mut self, message: &str, part: usize, current: &str) {
        let cur_hash = text::hash(current);
        let original = match self.shadows.get(&(message.to_owned(), part)) {
            Some(sh) if sh.applied == cur_hash => sh.original.clone(),
            _ => current.to_owned(),
        };
        for p in text::split(&original, false) {
            if p.send {
                let h = text::hash(p.text);
                self.dirty_cache |= self.cache.remove(&h).is_some();
                self.failed.remove(&(h, Tier::Fast));
                self.failed.remove(&(h, Tier::Better));
            }
        }
        self.touch();
    }

    pub fn touch(&mut self) {
        self.rev += 1;
    }

    fn want(&mut self, tier: Tier, h: u64, para: &str) {
        if self.failed.contains(&(h, tier)) || self.queued.contains(&(h, tier)) {
            return;
        }
        self.queued.insert((h, tier));
        self.queue.push_back((tier, h, para.to_owned()));
    }

    /// The text of `original` as it should read now: translated paragraphs where there are any,
    /// the rest as written. Paragraphs without a translation are queued.
    fn compose(&mut self, original: &str, streaming: bool) -> String {
        let paras = text::split(original, streaming);
        let mut out = String::with_capacity(original.len() + original.len() / 4);
        for (i, p) in paras.iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            if !p.send {
                out.push_str(p.text);
                continue;
            }
            let h = text::hash(p.text);
            match self.cache.get(&h) {
                Some(e) => {
                    out.push_str(&e.text);
                    if e.tier == Tier::Fast && !self.better_model.is_empty() {
                        self.want(Tier::Better, h, p.text);
                    }
                }
                None => {
                    out.push_str(p.text);
                    self.want(Tier::Fast, h, p.text);
                }
            }
        }
        out
    }

    /// Decides what part `(message, part)` should hold, given that it holds `current`.
    pub fn plan(&mut self, message: &str, part: usize, current: &str, streaming: bool) -> Plan {
        let key = (message.to_owned(), part);
        let cur_hash = text::hash(current);
        let original = match self.shadows.get(&key) {
            Some(sh) if sh.applied == cur_hash => sh.original.clone(),
            // The stream appended to what this feature wrote: the tail is new original text.
            Some(sh) if streaming && current.len() > sh.applied_len && current.is_char_boundary(sh.applied_len) && text::hash(&current[..sh.applied_len]) == sh.applied => {
                let mut o = sh.original.clone();
                o.push_str(&current[sh.applied_len..]);
                o
            }
            // Never seen, or the server put its own text back (a reload, the step's end).
            _ => current.to_owned(),
        };
        let desired = if self.shows(message) { self.compose(&original, streaming) } else { original.clone() };
        let write = (text::hash(&desired) != cur_hash).then(|| desired.clone());
        if !self.wants(message) && write.is_none() {
            self.shadows.remove(&key);
            return Plan { write };
        }
        self.shadows.insert(key, Shadow { original, applied: text::hash(&desired), applied_len: desired.len() });
        Plan { write }
    }

    /// The next request to send, when a slot is free: quick translations before stronger ones.
    pub fn next_batch(&mut self) -> Option<Batch> {
        if self.running >= MAX_RUNNING || self.queue.is_empty() {
            return None;
        }
        let tier = if self.queue.iter().any(|(t, ..)| *t == Tier::Fast) { Tier::Fast } else { Tier::Better };
        let mut paras = Vec::new();
        let mut chars = 0;
        let mut rest = VecDeque::with_capacity(self.queue.len());
        while let Some((t, h, p)) = self.queue.pop_front() {
            let fits = paras.is_empty() || (chars + p.len() <= BATCH_CHARS && paras.len() < BATCH_PARAS);
            // The stronger pass only makes sense while the quick answer is what is cached.
            let stale = t == Tier::Better && self.cache.get(&h).is_some_and(|e| e.tier == Tier::Better);
            if stale {
                self.queued.remove(&(h, t));
            } else if t == tier && fits {
                chars += p.len();
                paras.push(p);
            } else {
                rest.push_back((t, h, p));
            }
        }
        self.queue = rest;
        if paras.is_empty() {
            return None;
        }
        self.running += 1;
        Some(Batch { tier, paras })
    }

    /// A request came back: `answer` is the translator's text, or why there is none.
    pub fn settle(&mut self, batch: &Batch, answer: Result<String, String>) {
        self.running = self.running.saturating_sub(1);
        let got = match &answer {
            Ok(a) => text::unpack(a, batch.paras.len()),
            Err(_) => vec![None; batch.paras.len()],
        };
        if let Err(e) = answer {
            self.last_error = Some(e);
        }
        for (p, he) in batch.paras.iter().zip(got) {
            let h = text::hash(p);
            self.queued.remove(&(h, batch.tier));
            match he {
                Some(he) => {
                    let keep = self.cache.get(&h).is_some_and(|e| e.tier > batch.tier);
                    if !keep {
                        self.cache.insert(h, Entry { text: he.into(), tier: batch.tier });
                        self.dirty_cache = true;
                    }
                }
                None => {
                    self.failed.insert((h, batch.tier));
                }
            }
        }
        self.touch();
    }

    /// Drops what waits to be sent (another session is on screen now). Requests in flight finish.
    pub fn drop_queue(&mut self) {
        for (t, h, _) in self.queue.drain(..) {
            self.queued.remove(&(h, t));
        }
    }

    /// Lets paragraphs that failed be asked for again (the user flipped the switch).
    pub fn retry_failed(&mut self) {
        self.failed.clear();
        self.last_error = None;
    }

    pub fn busy(&self) -> bool {
        self.running > 0 || !self.queue.is_empty()
    }
}

/// The instruction sent ahead of the packed paragraphs.
pub fn instruction(language: &str) -> String {
    format!(
        "The text below is part of a coding assistant's reply, in parts, each under a marker line of the form `@@@ N @@@`. \
Translate each part into {language} and return every marker line exactly as it is, above its part. \
Write plain, natural {language}, the way a developer would say it. \
Keep the Markdown (tables, lists, headings, bold), line breaks, inline code, commands, file paths, URLs, identifiers, names, product names and figures exactly as they are, in Latin letters. \
Return only the markers and the translations."
    )
}

/// Object-safe host boundary implemented by the desktop adapter (`apps/desktop/src/surfaces/reading.rs`).
pub trait ReadingHost: opencode_kernel::AppEnv + opencode_kernel::AppFeedback + opencode_kernel::AppOverlays {
    fn state(&self) -> &ReadingState;
    fn state_mut(&mut self) -> &mut ReadingState;
}
