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

use text::Script;

/// A language replies can be read in: its place in [`LANGS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lang(pub u8);

pub struct LangInfo {
    /// Its English name, as the translator is told it, and as its file on disk is named.
    pub name: &'static str,
    /// Its name in itself, as the reader chooses it.
    pub own: &'static str,
    pub script: Script,
}

/// The languages on offer. They are kept on disk by name, so entries can be added anywhere.
pub const LANGS: &[LangInfo] = &[
    LangInfo { name: "Hebrew", own: "עברית", script: Script::Hebrew },
    LangInfo { name: "English", own: "English", script: Script::Latin },
    LangInfo { name: "Arabic", own: "العربية", script: Script::Arabic },
    LangInfo { name: "Russian", own: "Русский", script: Script::Cyrillic },
    LangInfo { name: "Greek", own: "Ελληνικά", script: Script::Greek },
    LangInfo { name: "French", own: "Français", script: Script::Latin },
    LangInfo { name: "Spanish", own: "Español", script: Script::Latin },
    LangInfo { name: "German", own: "Deutsch", script: Script::Latin },
    LangInfo { name: "Italian", own: "Italiano", script: Script::Latin },
    LangInfo { name: "Portuguese", own: "Português", script: Script::Latin },
];

impl Lang {
    pub const HEBREW: Lang = Lang(0);
    const ENGLISH: Lang = Lang(1);

    pub fn all() -> impl Iterator<Item = Lang> {
        (0..LANGS.len()).map(|i| Lang(i as u8))
    }

    pub fn info(self) -> &'static LangInfo {
        &LANGS[usize::from(self.0).min(LANGS.len() - 1)]
    }

    pub fn named(name: &str) -> Option<Lang> {
        Lang::all().find(|l| l.info().name.eq_ignore_ascii_case(name.trim()))
    }

    /// Whether `para` reads as this language already, and so stays as written. A script of its
    /// own tells; among the Latin ones only English is taken for granted, since that is what
    /// replies are written in, and the others are always asked for.
    fn reads(self, para: &str) -> bool {
        match self.info().script {
            Script::Latin => self == Lang::ENGLISH && text::mostly(para, Script::Latin),
            script => text::mostly(para, script),
        }
    }
}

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
    pub lang: Lang,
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
    /// Every reply reads in `language`, unless it was switched by itself.
    pub enabled: bool,
    pub language: Lang,
    /// The languages a reply offers, as chosen in the settings.
    pub offered: Vec<Lang>,
    /// Show what the model wrote while this holds, without forgetting the translation.
    pub peek: bool,
    /// Replies switched one by one: message id to the language it reads in, or `None` for as written.
    pub overrides: HashMap<String, Option<Lang>>,
    /// The quick translator, and the stronger one whose answer replaces the quick one's; each
    /// is `provider/model`, and the stronger one is empty when there is no second pass.
    pub fast_model: String,
    pub better_model: String,
    pub cache: HashMap<(u64, Lang), Entry>,
    pub shadows: HashMap<(String, usize), Shadow>,
    queued: HashSet<(u64, Tier, Lang)>,
    queue: VecDeque<(Tier, Lang, u64, String)>,
    failed: HashSet<(u64, Tier, Lang)>,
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
            language: Lang::HEBREW,
            offered: vec![Lang::HEBREW],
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
    /// What every reply reads in when it has no switch of its own.
    fn common(&self) -> Option<Lang> {
        self.enabled.then_some(self.language)
    }

    /// The language `message` is set to read in: by its own switch, or by the session's.
    pub fn wants(&self, message: &str) -> Option<Lang> {
        self.overrides.get(message).copied().unwrap_or_else(|| self.common())
    }

    /// The language `message` shows now (none while peeking at the original).
    pub fn shows(&self, message: &str) -> Option<Lang> {
        if self.peek { None } else { self.wants(message) }
    }

    /// Whether anything is set to read translated, so translations are worth asking for.
    pub fn active(&self) -> bool {
        self.enabled || self.overrides.values().any(Option::is_some)
    }

    /// The session's switch: every reply follows it again.
    pub fn set_all(&mut self, on: bool) {
        self.enabled = on;
        self.peek = false;
        self.overrides.clear();
        self.retry_failed();
        self.touch();
    }

    /// The replies of one turn read in `choice` together (`None`: as written).
    pub fn set_turn(&mut self, messages: &[String], choice: Option<Lang>) {
        let common = self.common();
        for m in messages {
            if choice == common {
                self.overrides.remove(m);
            } else {
                self.overrides.insert(m.clone(), choice);
            }
        }
        self.retry_failed();
        self.touch();
    }

    /// The languages on offer changed in the settings: `language` stays one of them.
    pub fn offer(&mut self, lang: Lang, on: bool) {
        self.offered.retain(|l| *l != lang);
        if on {
            self.offered.push(lang);
            self.offered.sort();
        }
        if !self.offered.contains(&self.language)
            && let Some(first) = self.offered.first()
        {
            self.language = *first;
        }
        self.touch();
    }

    /// Forgets the translations into `lang` of the paragraphs of part `(message, part)`, which
    /// holds `current`, so they are asked for again (from the translators chosen now).
    pub fn forget(&mut self, message: &str, part: usize, current: &str, lang: Lang) {
        let cur_hash = text::hash(current);
        let original = match self.shadows.get(&(message.to_owned(), part)) {
            Some(sh) if sh.applied == cur_hash => sh.original.clone(),
            _ => current.to_owned(),
        };
        for p in text::split(&original, false) {
            if p.prose {
                let h = text::hash(p.text);
                self.dirty_cache |= self.cache.remove(&(h, lang)).is_some();
                self.failed.remove(&(h, Tier::Fast, lang));
                self.failed.remove(&(h, Tier::Better, lang));
            }
        }
        self.touch();
    }

    pub fn touch(&mut self) {
        self.rev += 1;
    }

    fn want(&mut self, tier: Tier, lang: Lang, h: u64, para: &str) {
        if self.failed.contains(&(h, tier, lang)) || self.queued.contains(&(h, tier, lang)) {
            return;
        }
        self.queued.insert((h, tier, lang));
        self.queue.push_back((tier, lang, h, para.to_owned()));
    }

    /// The text of `original` as it should read in `lang` now: translated paragraphs where there
    /// are any, the rest as written. Paragraphs without a translation are queued.
    fn compose(&mut self, original: &str, streaming: bool, lang: Lang) -> String {
        let paras = text::split(original, streaming);
        let mut out = String::with_capacity(original.len() + original.len() / 4);
        for (i, p) in paras.iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            if !p.prose || lang.reads(p.text) {
                out.push_str(p.text);
                continue;
            }
            let h = text::hash(p.text);
            match self.cache.get(&(h, lang)) {
                Some(e) => {
                    out.push_str(&e.text);
                    if e.tier == Tier::Fast && !self.better_model.is_empty() {
                        self.want(Tier::Better, lang, h, p.text);
                    }
                }
                None => {
                    out.push_str(p.text);
                    self.want(Tier::Fast, lang, h, p.text);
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
        let desired = match self.shows(message) {
            Some(lang) => self.compose(&original, streaming, lang),
            None => original.clone(),
        };
        let write = (text::hash(&desired) != cur_hash).then(|| desired.clone());
        if self.wants(message).is_none() && write.is_none() {
            self.shadows.remove(&key);
            return Plan { write };
        }
        self.shadows.insert(key, Shadow { original, applied: text::hash(&desired), applied_len: desired.len() });
        Plan { write }
    }

    /// The next request to send, when a slot is free: quick translations before stronger ones,
    /// one language in a request.
    pub fn next_batch(&mut self) -> Option<Batch> {
        if self.running >= MAX_RUNNING || self.queue.is_empty() {
            return None;
        }
        let tier = if self.queue.iter().any(|(t, ..)| *t == Tier::Fast) { Tier::Fast } else { Tier::Better };
        let lang = self.queue.iter().find(|(t, ..)| *t == tier).map(|(_, l, ..)| *l)?;
        let mut paras = Vec::new();
        let mut chars = 0;
        let mut rest = VecDeque::with_capacity(self.queue.len());
        while let Some((t, l, h, p)) = self.queue.pop_front() {
            let fits = paras.is_empty() || (chars + p.len() <= BATCH_CHARS && paras.len() < BATCH_PARAS);
            // The stronger pass only makes sense while the quick answer is what is cached.
            let stale = t == Tier::Better && self.cache.get(&(h, l)).is_some_and(|e| e.tier == Tier::Better);
            if stale {
                self.queued.remove(&(h, t, l));
            } else if t == tier && l == lang && fits {
                chars += p.len();
                paras.push(p);
            } else {
                rest.push_back((t, l, h, p));
            }
        }
        self.queue = rest;
        if paras.is_empty() {
            return None;
        }
        self.running += 1;
        Some(Batch { tier, lang, paras })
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
        for (p, translated) in batch.paras.iter().zip(got) {
            let h = text::hash(p);
            self.queued.remove(&(h, batch.tier, batch.lang));
            match translated {
                Some(translated) => {
                    let keep = self.cache.get(&(h, batch.lang)).is_some_and(|e| e.tier > batch.tier);
                    if !keep {
                        self.cache.insert((h, batch.lang), Entry { text: translated.into(), tier: batch.tier });
                        self.dirty_cache = true;
                    }
                }
                None => {
                    self.failed.insert((h, batch.tier, batch.lang));
                }
            }
        }
        self.touch();
    }

    /// Drops what waits to be sent (another session is on screen now). Requests in flight finish.
    pub fn drop_queue(&mut self) {
        for (t, l, h, _) in self.queue.drain(..) {
            self.queued.remove(&(h, t, l));
        }
    }

    /// Lets paragraphs that failed be asked for again (the user flipped a switch).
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
