//! Desktop host adapter for `opencode-feature-reading` (`features/reading`): reads the shown
//! session's replies, writes the text they should show back into the transcript, and runs the
//! translation requests against the server's own models.

pub use opencode_feature_reading::*;

use opencode_kernel::{CommandEntry, CommandTitle, Feature, KernelBuilder, Slot};
use opencode_kit::model::{Message, Part};
use rune::Tx;

use crate::App;

static READING: Slot<ReadingState> = Slot::new();

/// The language replies are read in, and the two translators: a quick one, and a stronger one
/// whose answer replaces the quick one when it comes.
const LANGUAGE: &str = "Hebrew";
const FAST_MODEL: (&str, &str) = ("anthropic", "claude-haiku-5-5");
const BETTER_MODEL: (&str, &str) = ("anthropic", "claude-sonnet-5-6");
/// How far back from the end of the session replies are translated.
const WINDOW: usize = 60;

impl ReadingHost for App {
    fn state(&self) -> &ReadingState {
        self.kernel.slots.get(&READING)
    }

    fn state_mut(&mut self) -> &mut ReadingState {
        self.kernel.slots.get_mut(&READING)
    }
}

struct Seen {
    message: String,
    part: usize,
    ordinal: usize,
    text: String,
    streaming: bool,
}

/// The text parts of the session's last replies that changed since they were last planned.
fn collect(s: &App, sid: &str) -> Vec<Seen> {
    let Some(t) = rune::Tracked::untracked(&s.transcripts).get(sid) else { return Vec::new() };
    let st = s.kernel.slots.untracked(&READING);
    let from = t.messages.len().saturating_sub(WINDOW);
    let mut out = Vec::new();
    for m in &t.messages[from..] {
        let Message::Assistant(a) = m else { continue };
        let streaming = a.completed.is_none();
        let mut ordinal = 0;
        for (k, p) in a.parts.iter().enumerate() {
            let Part::Text { text } = p else { continue };
            let generation = a.part_gen(k).map_or(0, |g| g.get());
            let fresh = STAMPS.with_borrow(|stamps| stamps.get(&(a.id.clone(), k)).is_some_and(|&(g, rev)| g == generation && rev == st.rev));
            if !text.is_empty() && !fresh {
                out.push(Seen { message: a.id.clone(), part: k, ordinal, text: text.as_cow().into_owned(), streaming });
            }
            ordinal += 1;
        }
    }
    out
}

/// Stamps `(message, part)` as planned at its current generation and the state's `rev`.
fn stamp(s: &App, sid: &str, message: &str, part: usize) {
    let Some(t) = rune::Tracked::untracked(&s.transcripts).get(sid) else { return };
    let rev = s.kernel.slots.untracked(&READING).rev;
    let generation = t.messages.iter().rev().find_map(|m| match m {
        Message::Assistant(a) if a.id == message => Some(a.part_gen(part).map_or(0, |g| g.get())),
        _ => None,
    });
    if let Some(g) = generation {
        STAMPS.with_borrow_mut(|stamps| {
            if stamps.len() > 4096 {
                stamps.clear();
            }
            stamps.insert((message.to_owned(), part), (g, rev));
        });
    }
}

thread_local! {
    /// `(message, part)` to the part generation and state `rev` it was last planned at, so a
    /// streaming reply costs one part's text per delta, not the whole session's.
    static STAMPS: std::cell::RefCell<std::collections::HashMap<(String, usize), (u64, u64)>> = std::cell::RefCell::default();
}

fn log(line: impl FnOnce() -> String) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("OPENCODE_READING_LOG").is_some()) {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        eprintln!("reading: {:>7.2} {}", START.get_or_init(std::time::Instant::now).elapsed().as_secs_f32(), line());
    }
}

/// Translations kept between launches: one JSON line per paragraph, `[hash, tier, text]`.
fn cache_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(std::path::PathBuf::from(home).join(".local/share/opencode-reading").join(format!("{}.jsonl", LANGUAGE.to_lowercase())))
}

/// Whether the switch was left on, kept as a file that is there or not.
fn switch_path() -> Option<std::path::PathBuf> {
    cache_path().map(|p| p.with_file_name("on"))
}

fn save_switch(on: bool) {
    let Some(path) = switch_path() else { return };
    if on {
        if let Some(dir) = path.parent() {
            let _made = std::fs::create_dir_all(dir);
        }
        let _written = std::fs::write(path, "");
    } else {
        let _removed = std::fs::remove_file(path);
    }
}

fn load_cache(s: &mut App) {
    if s.kernel.slots.untracked(&READING).loaded {
        return;
    }
    let st = s.kernel.slots.get_mut(&READING);
    st.loaded = true;
    let Some(text) = cache_path().and_then(|p| std::fs::read_to_string(p).ok()) else { return };
    for line in text.lines() {
        let Ok(serde_json::Value::Array(row)) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let (Some(h), Some(tier), Some(he)) = (row.first().and_then(|v| v.as_str()).and_then(|h| h.parse::<u64>().ok()), row.get(1).and_then(|v| v.as_u64()), row.get(2).and_then(|v| v.as_str())) else { continue };
        st.cache.insert(h, Entry { text: he.into(), tier: if tier == 1 { Tier::Better } else { Tier::Fast } });
    }
    log(|| format!("cache: {} paragraphs", st.cache.len()));
}

fn save_cache(st: &mut ReadingState) {
    if !std::mem::take(&mut st.dirty_cache) {
        return;
    }
    let Some(path) = cache_path() else { return };
    let mut out = String::new();
    for (h, e) in &st.cache {
        out.push_str(&serde_json::json!([h.to_string(), if e.tier == Tier::Better { 1 } else { 0 }, &*e.text]).to_string());
        out.push('\n');
    }
    if let Some(dir) = path.parent() {
        let _made = std::fs::create_dir_all(dir);
    }
    let _written = std::fs::write(path, out);
}

fn shown_session(s: &App) -> Option<String> {
    let _paused = rune::tracked::Paused::new();
    match rune::Tracked::untracked(&s.route) {
        crate::Route::Session { id, .. } => Some(s.displayed_session(id).unwrap_or(id.as_str()).to_owned()),
        _ => None,
    }
}

fn send_next(s: &mut App) {
    while let Some(batch) = s.kernel.slots.get_mut(&READING).next_batch() {
        let refs: Vec<&str> = batch.paras.iter().map(String::as_str).collect();
        let prompt = format!("{}\n\n{}", instruction(LANGUAGE), text::pack(&refs));
        let model = if batch.tier == Tier::Fast { FAST_MODEL } else { BETTER_MODEL };
        log(|| format!("ask {:?}: {} paragraphs, {} chars", batch.tier, batch.paras.len(), prompt.len()));
        s.job_async(move |srv| async move {
            let answer = srv.generate_text(&prompt, Some(model)).await.map_err(|e| e.to_string());
            Box::new(move |s: &mut App, tx: &mut Tx| {
                let st = s.kernel.slots.get_mut(&READING);
                let had_error = st.last_error.is_some();
                log(|| format!("answer {:?}: {}", batch.tier, answer.as_ref().map_or_else(|e| format!("failed: {e}"), |a| format!("{} chars", a.len()))));
                st.settle(&batch, answer);
                save_cache(st);
                let error = (!had_error).then(|| st.last_error.clone()).flatten();
                if let Some(e) = error {
                    opencode_kernel::AppFeedback::toast_fail(s, "Reading language".to_owned(), e);
                }
                tx.instant();
            }) as crate::jobs::Apply
        });
    }
}

/// Brings the shown session's replies in line with the switches and the translations at hand.
fn sync(s: &mut App, tx: &mut Tx) -> bool {
    let st = s.kernel.slots.untracked(&READING);
    if !st.enabled && st.shadows.is_empty() {
        return false;
    }
    let Some(sid) = shown_session(s) else { return false };
    let key = (sid.clone(), s.own_transcript_version(&sid), st.rev);
    if st.seen == key {
        return false;
    }
    let mut wrote = false;
    load_cache(s);
    if st_session_changed(s, &sid) {
        s.kernel.slots.get_mut(&READING).drop_queue();
    }
    // Newest first: the end of the session is what is on screen.
    let parts = collect(s, &sid);
    if !parts.is_empty() {
        log(|| format!("sync v{}: {} parts changed, {} streaming", key.1, parts.len(), parts.iter().filter(|p| p.streaming).count()));
    }
    for part in parts.into_iter().rev() {
        // A reply still streaming: its closed paragraphs are translated, and the deltas that
        // follow append to what is there.
        let plan = s.kernel.slots.get_mut(&READING).plan(&part.message, part.part, &part.text, part.streaming);
        if let Some(text) = plan.write {
            wrote |= s.reading_write_text(&sid, &part.message, part.ordinal, &text);
        }
        stamp(s, &sid, &part.message, part.part);
    }
    if wrote {
        log(|| "wrote".to_owned());
    }
    send_next(s);
    let version = s.own_transcript_version(&sid);
    let st = s.kernel.slots.get_mut(&READING);
    st.seen = (sid, version, st.rev);
    if wrote {
        tx.instant();
    }
    wrote
}

fn st_session_changed(s: &App, sid: &str) -> bool {
    let seen = &s.kernel.slots.untracked(&READING).seen.0;
    !seen.is_empty() && seen != sid
}

fn toggle(s: &mut App, tx: &mut Tx) {
    let st = s.kernel.slots.get_mut(&READING);
    st.enabled = !st.enabled;
    st.peek = false;
    st.retry_failed();
    st.touch();
    let on = st.enabled;
    save_switch(on);
    log(|| format!("toggle: {on}"));
    opencode_kernel::AppFeedback::toast_say(s, format!("Reading in {LANGUAGE}"), if on { "On".to_owned() } else { "Off".to_owned() });
    sync(s, tx);
    tx.instant();
}

fn peek(s: &mut App, tx: &mut Tx) {
    let st = s.kernel.slots.get_mut(&READING);
    if !st.enabled {
        return;
    }
    st.peek = !st.peek;
    st.touch();
    sync(s, tx);
    tx.instant();
}

/// Kernel feature registration for Reading language.
pub struct ReadingFeature;

impl Feature<App> for ReadingFeature {
    fn id(&self) -> &'static str {
        "feature.reading"
    }

    fn register(&self, builder: &mut KernelBuilder<App>) {
        builder.register_slot(&READING);
        builder.add_setup("reading.switch", |s, _| {
            if switch_path().is_some_and(|p| p.exists()) {
                s.kernel.slots.get_mut(&READING).enabled = true;
            }
        });
        builder.schedule(crate::tick::stage::INGEST_STREAM, "reading.sync", |s, _, tx| sync(s, tx));
        builder.add_command(
            CommandEntry::<App>::new("reading.toggle", "Reading language: read replies in Hebrew", crate::commands::order::UNDO, toggle)
                .titled(|s| {
                    CommandTitle::Static(if s.kernel.slots.untracked(&READING).enabled {
                        "Reading language: back to the original"
                    } else {
                        "Reading language: read replies in Hebrew"
                    })
                })
                .slash("hebrew")
                .section("session")
                .keybind("mod+shift+h"),
        );
        builder.add_command(
            CommandEntry::<App>::new("reading.peek", "Reading language: peek at the original", crate::commands::order::UNDO, peek)
                .section("session")
                .keybind("mod+shift+e")
                .when(|s| s.kernel.slots.untracked(&READING).enabled),
        );
    }
}
