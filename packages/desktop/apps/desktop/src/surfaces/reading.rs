//! Desktop host adapter for `opencode-feature-reading` (`features/reading`): reads the shown
//! session's replies, writes the text they should show back into the transcript, and runs the
//! translation requests against the server's own models.

pub use opencode_feature_reading::*;

use opencode_kernel::{CommandEntry, CommandTitle, Feature, KernelBuilder, Slot};
use opencode_kit::model::{Message, Part};
use opencode_ui::palette::Pal;
use rune::{El, TextStyle, Tx, icon, row, text};
use rune_theme_opencode::icons as ic;

use crate::App;
use crate::popup::{Item, Menu, MenuButton as _};

static READING: Slot<ReadingState> = Slot::new();

/// The language replies are read in, and its name on the button that switches a reply to it.
const LANGUAGE: &str = "Hebrew";
const LANGUAGE_OWN: &str = "עברית";
/// How far back from the end of the session replies are translated by the session's switch.
/// A reply switched by its own button is translated wherever it is.
const WINDOW: usize = 60;
const LABEL: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0);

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
    for (at, m) in t.messages.iter().enumerate() {
        let Message::Assistant(a) = m else { continue };
        let near = at >= from || st.overrides.contains_key(a.id.as_str());
        let streaming = a.completed.is_none();
        let mut ordinal = 0;
        for (k, p) in a.parts.iter().enumerate() {
            let Part::Text { text } = p else { continue };
            let key = (a.id.clone(), k);
            if !near && !st.shadows.contains_key(&key) {
                ordinal += 1;
                continue;
            }
            let generation = a.part_gen(k).map_or(0, |g| g.get());
            // A reply that ends without another byte keeps its generation: the stamp holds
            // whether it was still being written, so its last paragraph is planned again.
            let fresh = STAMPS.with_borrow(|stamps| stamps.get(&key).is_some_and(|&(g, rev, open)| g == generation && rev == st.rev && open == streaming));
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
        Message::Assistant(a) if a.id == message => Some((a.part_gen(part).map_or(0, |g| g.get()), a.completed.is_none())),
        _ => None,
    });
    if let Some((g, open)) = generation {
        STAMPS.with_borrow_mut(|stamps| {
            if stamps.len() > 4096 {
                stamps.clear();
            }
            stamps.insert((message.to_owned(), part), (g, rev, open));
        });
    }
}

thread_local! {
    /// `(message, part)` to the part generation and state `rev` it was last planned at, and
    /// whether its reply was still being written, so a streaming reply costs one part's text
    /// per delta, not the whole session's.
    static STAMPS: std::cell::RefCell<std::collections::HashMap<(String, usize), (u64, u64, bool)>> = std::cell::RefCell::default();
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

/// The two translators, kept as two lines (`provider/model`; the second is empty for one pass).
fn models_path() -> Option<std::path::PathBuf> {
    cache_path().map(|p| p.with_file_name("models"))
}

fn save_models(st: &ReadingState) {
    let Some(path) = models_path() else { return };
    if let Some(dir) = path.parent() {
        let _made = std::fs::create_dir_all(dir);
    }
    let _written = std::fs::write(path, format!("{}\n{}\n", st.fast_model, st.better_model));
}

fn load_models(st: &mut ReadingState) {
    let Some(saved) = models_path().and_then(|p| std::fs::read_to_string(p).ok()) else { return };
    let mut lines = saved.lines();
    if let Some(fast) = lines.next().filter(|l| l.contains('/')) {
        st.fast_model = fast.to_owned();
        st.better_model = lines.next().unwrap_or_default().to_owned();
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
        let prompt = format!("{}\n\n{}", instruction(LANGUAGE), opencode_feature_reading::text::pack(&refs));
        let st = s.kernel.slots.untracked(&READING);
        let model = if batch.tier == Tier::Fast { st.fast_model.clone() } else { st.better_model.clone() };
        log(|| format!("ask {:?} ({model}): {} paragraphs, {} chars", batch.tier, batch.paras.len(), prompt.len()));
        s.job_async(move |srv| async move {
            let answer = match model.split_once('/') {
                Some(model) => srv.generate_text(&prompt, model).await.map_err(|e| e.to_string()),
                None => Err(format!("no translator chosen ({model:?})")),
            };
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
    if !st.active() && st.shadows.is_empty() {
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
    // Nothing reads translated any more: what waited is not sent. Requests in flight finish.
    if s.kernel.slots.untracked(&READING).active() {
        send_next(s);
    } else {
        s.kernel.slots.get_mut(&READING).drop_queue();
    }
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
    let on = !st.enabled;
    st.set_all(on);
    save_switch(on);
    log(|| format!("toggle: {on}"));
    opencode_kernel::AppFeedback::toast_say(s, format!("Reading in {LANGUAGE}"), if on { "On".to_owned() } else { "Off".to_owned() });
    sync(s, tx);
    tx.instant();
}

fn peek(s: &mut App, tx: &mut Tx) {
    let st = s.kernel.slots.get_mut(&READING);
    if !st.active() {
        return;
    }
    st.peek = !st.peek;
    st.touch();
    sync(s, tx);
    tx.instant();
}

/// The assistant messages of the turn that starts at `first`: one reply on screen.
fn turn_messages(s: &App, sid: &str, first: &str) -> Vec<String> {
    let alone = || vec![first.to_owned()];
    let Some(t) = rune::Tracked::untracked(&s.transcripts).get(sid) else { return alone() };
    let Some(at) = t.messages.iter().position(|m| m.id() == first) else { return alone() };
    let turn = t.messages[at..].iter().take_while(|m| !matches!(m, Message::User { .. } | Message::Note { .. }));
    turn.filter_map(|m| match m {
        Message::Assistant(a) => Some(a.id.clone()),
        _ => None,
    })
    .collect()
}

/// The button of one reply: its turn reads in the other language.
fn flip(s: &mut App, sid: &str, first: &str, tx: &mut Tx) {
    let turn = turn_messages(s, sid, first);
    let on = s.kernel.slots.get_mut(&READING).flip(&turn);
    log(|| format!("flip {first}: {on} ({} messages)", turn.len()));
    sync(s, tx);
    tx.instant();
}

/// Asks for one reply's translation again, from the translators chosen now.
fn again(s: &mut App, sid: &str, first: &str) {
    let turn = turn_messages(s, sid, first);
    let mut parts = Vec::new();
    if let Some(t) = rune::Tracked::untracked(&s.transcripts).get(sid) {
        for m in &t.messages {
            let Message::Assistant(a) = m else { continue };
            if !turn.contains(&a.id) {
                continue;
            }
            for (k, p) in a.parts.iter().enumerate() {
                if let Part::Text { text } = p {
                    parts.push((a.id.clone(), k, text.as_cow().into_owned()));
                }
            }
        }
    }
    let st = s.kernel.slots.get_mut(&READING);
    for (message, part, current) in &parts {
        st.forget(message, *part, current);
    }
    st.set_turn(&turn, true);
    save_cache(st);
}

/// The name a model goes by in the picker, for `provider/model`.
fn model_name(s: &App, model: &str) -> String {
    let found = model.split_once('/').and_then(|(provider, id)| s.composer_ext.pickers.catalog.models.iter().find(|m| m.provider() == provider && m.id() == id));
    found.map_or_else(|| model.to_owned(), |m| m.name.to_string())
}

/// The models to choose a translator from, by provider; ids are `<pass>:provider/model`.
fn models_menu(s: &App, title: &str, pass: &str, current: &str, optional: bool) -> Menu {
    let mut menu = Menu::new(title.to_owned());
    if optional {
        menu = menu.item(Item::new(format!("{pass}:"), "None, one pass only").checked(current.is_empty()));
    }
    let mut groups: Vec<(String, Menu)> = Vec::new();
    for m in s.composer_ext.pickers.catalog.models.iter() {
        let model = [m.provider(), "/", m.id()].concat();
        let item = Item::new(format!("{pass}:{model}"), m.name.to_string()).checked(model == current);
        let group = m.group.to_string();
        match groups.iter_mut().find(|(g, _)| *g == group) {
            Some((_, sub)) => *sub = std::mem::replace(sub, Menu::new(String::new())).item(item),
            None => groups.push((group.clone(), Menu::new(group).item(item))),
        }
    }
    for (group, sub) in groups {
        menu = menu.submenu(format!("reading-{pass}-{group}"), group, sub);
    }
    menu
}

fn open_menu(s: &mut App, sid: String, first: String, anchor: String, tx: &mut Tx) {
    let st = s.kernel.slots.untracked(&READING);
    let (fast, better, all) = (st.fast_model.clone(), st.better_model.clone(), st.enabled);
    let second = if better.is_empty() { "None".to_owned() } else { model_name(s, &better) };
    let menu = Menu::new("Reading language")
        .item(Item::new("again", "Translate this reply again"))
        .separator()
        .submenu_value("reading-fast", "First translator", model_name(s, &fast), models_menu(s, "First translator", "fast", &fast, false))
        .submenu_value("reading-better", "Second translator", second, models_menu(s, "Second translator", "better", &better, true))
        .separator()
        .item(Item::new("all", if all { "Every reply in English" } else { "Every reply in Hebrew" }));
    crate::popup::open(s, menu, anchor, tx, move |s: &mut App, picked, tx| {
        let Some(id) = picked else { return };
        if id == "all" {
            return toggle(s, tx);
        }
        if id == "again" {
            again(s, &sid, &first);
        } else if let Some((pass, model)) = id.split_once(':') {
            let st = s.kernel.slots.get_mut(&READING);
            if pass == "fast" { st.fast_model = model.to_owned() } else { st.better_model = model.to_owned() }
            st.retry_failed();
            st.touch();
            save_models(st);
            log(|| format!("translators: {} then {:?}", st.fast_model, st.better_model));
        }
        sync(s, tx);
        tx.instant();
    });
}

/// Moves with everything the buttons under the replies show; never 0, so they are drawn.
pub(crate) fn footer_version(s: &App, plugins: u64) -> u64 {
    let st = s.kernel.slots.untracked(&READING);
    (plugins ^ st.rev.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(st.busy())).max(1)
}

/// Under each reply: the language it switches to, and the menu of translators.
pub(crate) fn footer(s: &App, p: &Pal, info: &session_view::timeline::MessageFooterInfo<'_>) -> El {
    let st = s.kernel.slots.untracked(&READING);
    let on = st.wants(info.message_id);
    let label = if on { "English" } else { LANGUAGE_OWN };
    let help = if on { "Show this reply as it was written" } else { "Read this reply in Hebrew" };
    let (sid, first) = (info.session_id.to_owned(), info.message_id.to_owned());
    let switch = row()
        .key(format!("reading-switch-{first}"))
        .role("button")
        .label(label.to_owned())
        .help(help.to_owned())
        .h(20.0)
        .px(6.0)
        .radius(4.0)
        .center()
        .hover(p.hover)
        .press(p.pressed)
        .on_press({
            let (sid, first) = (sid.clone(), first.clone());
            move |s: &mut App, tx: &mut Tx| flip(s, &sid, &first, tx)
        })
        .child(text(label).font(LABEL).color(p.muted));
    let anchor = format!("reading-menu-{first}");
    let translators = row()
        .key(anchor.clone())
        .role("button")
        .label("Translators".to_owned())
        .help("Translators, and translating again".to_owned())
        .size(20.0, 20.0)
        .radius(4.0)
        .center()
        .hover(p.hover)
        .press(p.pressed)
        .menu_button(anchor.clone(), move |s: &mut App, tx: &mut Tx| open_menu(s, sid.clone(), first.clone(), anchor.clone(), tx))
        .child(icon(&ic::CHEVRON_DOWN, 12.0).color(p.icon_faint));
    let waiting = (on && st.busy()).then(|| text("…").key("reading-waiting").font(LABEL).color(p.faint));
    row().key(format!("reading-{}", info.message_id)).h(20.0).gap(2.0).center_y().child(switch).child(translators).children(waiting)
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
            let st = s.kernel.slots.get_mut(&READING);
            load_models(st);
            if switch_path().is_some_and(|p| p.exists()) {
                st.enabled = true;
            }
        });
        builder.schedule(crate::tick::stage::INGEST_STREAM, "reading.sync", |s, _, tx| sync(s, tx));
        builder.add_command(
            CommandEntry::<App>::new("reading.toggle", "Reading language: read replies in Hebrew", crate::commands::order::READING_TOGGLE, toggle)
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
            CommandEntry::<App>::new("reading.peek", "Reading language: peek at the original", crate::commands::order::READING_PEEK, peek)
                .section("session")
                .keybind("mod+shift+e")
                .when(|s| s.kernel.slots.untracked(&READING).active()),
        );
    }
}
