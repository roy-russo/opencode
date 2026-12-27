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

/// The id of this feature's page in Settings.
pub(crate) const PAGE: &str = "reading";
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

/// Where this feature keeps its files.
fn dir() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/share/opencode-reading"))
}

fn write(name: &str, contents: String) {
    let Some(dir) = dir() else { return };
    let _made = std::fs::create_dir_all(&dir);
    let _written = std::fs::write(dir.join(name), contents);
}

fn read(name: &str) -> Option<String> {
    std::fs::read_to_string(dir()?.join(name)).ok()
}

/// Whether the session's switch was left on, kept as a file that is there or not.
fn save_switch(on: bool) {
    if on {
        write("on", String::new());
    } else if let Some(dir) = dir() {
        let _removed = std::fs::remove_file(dir.join("on"));
    }
}

/// The choices of the settings page, a line each: the two translators (`provider/model`; the
/// second is empty for one pass), the languages on offer, and the one every reply reads in.
fn save_settings(st: &ReadingState) {
    let offered: Vec<&str> = st.offered.iter().map(|l| l.info().name).collect();
    write("settings", format!("{}\n{}\n{}\n{}\n", st.fast_model, st.better_model, offered.join(","), st.language.info().name));
}

fn load_settings(st: &mut ReadingState) {
    // `models` held the first two lines before there was a settings page.
    let Some(saved) = read("settings").or_else(|| read("models")) else { return };
    let mut lines = saved.lines();
    if let Some(fast) = lines.next().filter(|l| l.contains('/')) {
        st.fast_model = fast.to_owned();
        st.better_model = lines.next().unwrap_or_default().to_owned();
    }
    let offered: Vec<Lang> = lines.next().unwrap_or_default().split(',').filter_map(Lang::named).collect();
    if !offered.is_empty() {
        st.offered = offered;
        st.offered.sort();
        st.offered.dedup();
    }
    st.language = lines.next().and_then(Lang::named).filter(|l| st.offered.contains(l)).unwrap_or(st.offered[0]);
}

/// Translations kept between launches, a file for each language (`hebrew.jsonl`): one JSON
/// line per paragraph, `[hash, tier, text]`.
fn cache_file(lang: Lang) -> String {
    format!("{}.jsonl", lang.info().name.to_lowercase())
}

fn load_cache(s: &mut App) {
    if s.kernel.slots.untracked(&READING).loaded {
        return;
    }
    let st = s.kernel.slots.get_mut(&READING);
    st.loaded = true;
    for lang in Lang::all() {
        let Some(text) = read(&cache_file(lang)) else { continue };
        for line in text.lines() {
            let Ok(serde_json::Value::Array(row)) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            let (Some(h), Some(tier), Some(translated)) = (row.first().and_then(|v| v.as_str()).and_then(|h| h.parse::<u64>().ok()), row.get(1).and_then(|v| v.as_u64()), row.get(2).and_then(|v| v.as_str())) else { continue };
            st.cache.insert((h, lang), Entry { text: translated.into(), tier: if tier == 1 { Tier::Better } else { Tier::Fast } });
        }
    }
    log(|| format!("cache: {} paragraphs", st.cache.len()));
}

fn save_cache(st: &mut ReadingState) {
    if !std::mem::take(&mut st.dirty_cache) {
        return;
    }
    let mut files: std::collections::HashMap<Lang, String> = std::collections::HashMap::new();
    for ((h, lang), e) in &st.cache {
        let out = files.entry(*lang).or_default();
        out.push_str(&serde_json::json!([h.to_string(), if e.tier == Tier::Better { 1 } else { 0 }, &*e.text]).to_string());
        out.push('\n');
    }
    for (lang, out) in files {
        write(&cache_file(lang), out);
    }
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
        let prompt = format!("{}\n\n{}", instruction(batch.lang.info().name), opencode_feature_reading::text::pack(&refs));
        let st = s.kernel.slots.untracked(&READING);
        let model = if batch.tier == Tier::Fast { st.fast_model.clone() } else { st.better_model.clone() };
        log(|| format!("ask {:?} ({model}) for {}: {} paragraphs, {} chars", batch.tier, batch.lang.info().name, batch.paras.len(), prompt.len()));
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
    let language = st.language.info().name;
    save_switch(on);
    log(|| format!("toggle: {on}"));
    opencode_kernel::AppFeedback::toast_say(s, format!("Reading in {language}"), if on { "On".to_owned() } else { "Off".to_owned() });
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

/// One reply reads in `choice` (`None`: as it was written).
fn choose(s: &mut App, sid: &str, first: &str, choice: Option<Lang>) {
    let turn = turn_messages(s, sid, first);
    s.kernel.slots.get_mut(&READING).set_turn(&turn, choice);
    log(|| format!("reply {first}: {} ({} messages)", choice.map_or("original", |l| l.info().name), turn.len()));
}

/// Asks for one reply's translation again, from the translators chosen now.
fn again(s: &mut App, sid: &str, first: &str) {
    let Some(lang) = s.kernel.slots.untracked(&READING).wants(first) else { return };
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
        st.forget(message, *part, current, lang);
    }
    st.retry_failed();
    save_cache(st);
}

/// The name a model goes by in the picker, for `provider/model`.
fn model_name(s: &App, model: &str) -> String {
    let found = model.split_once('/').and_then(|(provider, id)| s.composer_ext.pickers.catalog.models.iter().find(|m| m.provider() == provider && m.id() == id));
    found.map_or_else(|| model.to_owned(), |m| m.name.to_string())
}

/// The models to choose a translator from, by provider; an item's id is `provider/model`.
fn models_menu(s: &App, title: &str, current: &str, optional: bool) -> Menu {
    let mut menu = Menu::new(title.to_owned()).align(rune::Align::End).gap(4.0);
    if optional {
        menu = menu.item(Item::new("", "None, one pass only").checked(current.is_empty()));
    }
    let mut groups: Vec<(String, Menu)> = Vec::new();
    for m in s.composer_ext.pickers.catalog.models.iter() {
        let model = [m.provider(), "/", m.id()].concat();
        let item = Item::new(model.clone(), m.name.to_string()).checked(model == current);
        let group = m.group.to_string();
        match groups.iter_mut().find(|(g, _)| *g == group) {
            Some((_, sub)) => *sub = std::mem::replace(sub, Menu::new(String::new())).item(item),
            None => groups.push((group.clone(), Menu::new(group).item(item))),
        }
    }
    for (group, sub) in groups {
        menu = menu.submenu(format!("reading-models-{group}"), group, sub);
    }
    menu
}

/// The dropdown of one reply: as written, each language on offer, and the settings.
fn open_menu(s: &mut App, sid: String, first: String, anchor: String, tx: &mut Tx) {
    let st = s.kernel.slots.untracked(&READING);
    let current = st.wants(&first);
    let mut menu = Menu::new("Reading language").item(Item::new("original", "Original").checked(current.is_none()));
    for lang in &st.offered {
        menu = menu.item(Item::new(format!("lang:{}", lang.info().name), lang.info().own).checked(current == Some(*lang)));
    }
    let menu = menu.separator().item(Item::new("again", "Translate again").enabled(current.is_some())).item(Item::new("settings", "Reading settings…"));
    crate::popup::open(s, menu, anchor, tx, move |s: &mut App, picked, tx| {
        match picked {
            Some("original") => choose(s, &sid, &first, None),
            Some("again") => again(s, &sid, &first),
            Some("settings") => return s.open_settings_page(crate::settings::pages::Page::Plugin(PAGE.to_owned()), tx),
            Some(id) => match id.strip_prefix("lang:").and_then(Lang::named) {
                Some(lang) => choose(s, &sid, &first, Some(lang)),
                None => return,
            },
            None => return,
        }
        sync(s, tx);
        tx.instant();
    });
}

/// Moves with everything the dropdowns under the replies show; never 0, so they are drawn.
pub(crate) fn footer_version(s: &App, plugins: u64) -> u64 {
    let st = s.kernel.slots.untracked(&READING);
    (plugins ^ st.rev.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(st.busy())).max(1)
}

/// Under each reply: the language it reads in, as a dropdown.
pub(crate) fn footer(s: &App, p: &Pal, info: &session_view::timeline::MessageFooterInfo<'_>) -> El {
    let st = s.kernel.slots.untracked(&READING);
    let current = st.wants(info.message_id);
    let label = current.map_or("Original", |l| l.info().own);
    let (sid, first) = (info.session_id.to_owned(), info.message_id.to_owned());
    let anchor = format!("reading-menu-{first}");
    let select = row()
        .key(anchor.clone())
        .role("button")
        .label(format!("Reading language: {label}"))
        .help("The language this reply reads in".to_owned())
        .h(20.0)
        .px(6.0)
        .gap(4.0)
        .radius(4.0)
        .center_y()
        .hover(p.hover)
        .press(p.pressed)
        .menu_button(anchor.clone(), move |s: &mut App, tx: &mut Tx| open_menu(s, sid.clone(), first.clone(), anchor.clone(), tx))
        .child(text(label).font(LABEL).color(p.muted))
        .child(icon(&ic::CHEVRON_DOWN, 12.0).color(p.icon_faint));
    let waiting = (current.is_some() && st.busy()).then(|| text("…").key("reading-waiting").font(LABEL).color(p.faint));
    row().key(format!("reading-{}", info.message_id)).h(20.0).gap(2.0).center_y().child(select).children(waiting)
}

/// A settings row's dropdown: what is chosen, and the menu it opens.
fn dropdown(s: &App, p: &Pal, key: &'static str, label: &str, menu: fn(&App) -> Menu, pick: fn(&mut ReadingState, &str)) -> El {
    use opencode_ui::popup::PopupHost as _;
    crate::settings::pages::ghost_menu_button(p, key, label, None, false, true, s.popup().open_at(key), move |s: &mut App, tx: &mut Tx| {
        crate::popup::open(s, menu(s), key, tx, move |s: &mut App, picked, tx| {
            let Some(id) = picked else { return };
            let st = s.kernel.slots.get_mut(&READING);
            pick(st, id);
            st.retry_failed();
            st.touch();
            save_settings(st);
            log(|| format!("settings: {} then {:?}, into {}", st.fast_model, st.better_model, st.language.info().name));
            tx.instant();
        });
    })
}

/// This feature's page in Settings: the languages a reply offers, and the two translators.
pub(crate) fn settings_page(s: &App, p: &Pal) -> (String, String, El, Option<El>) {
    use crate::settings::{list, pages::section, setting, switch};
    let st = s.kernel.slots.get(&READING);
    let languages = Lang::all()
        .map(|lang| {
            let (info, on) = (lang.info(), st.offered.contains(&lang));
            let control = switch(p, &format!("reading-offer-{}-switch", info.name), on).on_press(move |s: &mut App| {
                let st = s.kernel.slots.get_mut(&READING);
                // The last language stays: a reply always has one to offer.
                if on && st.offered.len() == 1 {
                    return;
                }
                st.offer(lang, !on);
                save_settings(st);
            });
            setting(p, &format!("reading-offer-{}", info.name), info.own, if info.own == info.name { "" } else { info.name }, control)
        })
        .collect();
    let every = dropdown(
        s,
        p,
        "reading-language-select",
        st.language.info().own,
        |s| {
            let st = s.kernel.slots.untracked(&READING);
            Menu::picker("Language", st.offered.iter().map(|l| (l.info().name, l.info().own)), st.language.info().name).align(rune::Align::End).gap(4.0)
        },
        |st, id| st.language = Lang::named(id).unwrap_or(st.language),
    );
    let first = dropdown(s, p, "reading-fast-select", &model_name(s, &st.fast_model), |s| models_menu(s, "First translator", &s.kernel.slots.untracked(&READING).fast_model, false), |st, id| st.fast_model = id.to_owned());
    let second_name = if st.better_model.is_empty() { "None".to_owned() } else { model_name(s, &st.better_model) };
    let second = dropdown(s, p, "reading-better-select", &second_name, |s| models_menu(s, "Second translator", &s.kernel.slots.untracked(&READING).better_model, true), |st, id| st.better_model = id.to_owned());
    let body = rune::col()
        .w_full()
        .gap(32.0)
        .child(section(p, "reading-languages", Some("Languages"), list(p, "reading-languages-list", languages)))
        .child(section(
            p,
            "reading-every",
            Some("Every reply"),
            list(p, "reading-every-list", vec![setting(p, "reading-language", "Language", "What ⌘⇧H turns every reply into. Each reply can still be switched by itself.", every)]),
        ))
        .child(section(
            p,
            "reading-translators",
            Some("Translators"),
            list(
                p,
                "reading-translators-list",
                vec![
                    setting(p, "reading-fast", "First translator", "A quick model: its translation is shown first.", first),
                    setting(p, "reading-better", "Second translator", "A stronger model: its translation replaces the first one's when it arrives.", second),
                ],
            ),
        ));
    ("Reading language".to_owned(), "Read the agent's replies in your own language. The languages switched on here are offered under each reply.".to_owned(), body, None)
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
            load_settings(st);
            if dir().is_some_and(|d| d.join("on").exists()) {
                st.enabled = true;
            }
        });
        builder.schedule(crate::tick::stage::INGEST_STREAM, "reading.sync", |s, _, tx| sync(s, tx));
        builder.add_command(
            CommandEntry::<App>::new("reading.toggle", "Reading language: read every reply translated", crate::commands::order::READING_TOGGLE, toggle)
                .titled(|s| {
                    CommandTitle::Static(if s.kernel.slots.untracked(&READING).enabled {
                        "Reading language: back to the original"
                    } else {
                        "Reading language: read every reply translated"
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
