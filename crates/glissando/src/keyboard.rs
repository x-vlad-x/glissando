//! The keyboard controller: owns layouts, the touch machine, the typing
//! engine and the glide decoder, and turns touches into [`Action`]s for the
//! platform layer and a [`View`] for the renderer. Free of Wayland so it can
//! be tested headless.

use crate::icons::Icon;
use crate::panels::{PanelHit, PanelKind, PanelState};
use crate::render::{KeyLabel, KeyView, Popup, PopupEntry, StripItem, StripView, View, popup_layout};
use crate::theme::Metrics;
use glissando_config::{Config, OneHanded};
use glissando_core::geometry::{GeometryParams, LayerGeometry, Rect};
use glissando_core::layout::{KeyAction, KeyDef, KeyStyle, Layer, Layout, RowDef, parse_row};
use glissando_core::text::{CasePattern, chars_for_words_back, tail_bytes};
use glissando_core::touch::{KeyKind, TouchConfig, TouchEvent, TouchMachine};
use glissando_lang::engine::{Engine, FieldInfo, Op, Purpose, SuggestionKind};
use glissando_lang::search::SpatialModel;
use glissando_swipe::{KeyMap, Pt, ShapeDecoder, clean_trace};

/// Vertical distance between rows in key widths on a typical phone layout
/// (row pitch / key pitch), used to normalise touch coordinates.
const ROW_ASPECT: f32 = 1.35;

/// How long the glide trail stays visible after the finger lifts, in ms.
const TRAIL_FADE_MS: u32 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Tab,
    Escape,
}

/// Ctrl/Alt latched from the terminal keys for the next key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
}

impl Mods {
    pub fn any(&self) -> bool {
        self.ctrl || self.alt
    }
}

/// A key sent together with modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordKey {
    Char(char),
    Nav(NavKey),
    Backspace,
    Enter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Haptic {
    Key,
    LongPress,
    Tick,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Text operations for the focused client.
    Ops(Vec<Op>),
    Nav(NavKey),
    /// A key with Ctrl and/or Alt held.
    Chord(ChordKey, Mods),
    Haptic(Haptic),
    Hide,
    OpenSettings,
    /// Delete the learned words of every language, not only the enabled ones.
    DeleteUserFiles,
    /// The desired surface height changed.
    Resize,
    /// Persist a configuration change made from the keyboard itself.
    SaveConfig,
    /// Start local speech recognition in the given language ("auto" allowed).
    VoiceStart(String),
    VoiceStop,
    VoiceCancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VoiceUi {
    Listening(f32),
    Processing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shift {
    Off,
    Once,
    Locked,
}

#[derive(Debug, Clone, PartialEq)]
enum PopupItem {
    Text(String),
    Action(KeyAction),
    Layout(usize),
}

#[derive(Debug, Clone)]
struct OpenPopup {
    items: Vec<PopupItem>,
    popup: Popup,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Target {
    Keys,
    Strip(usize),
    Panel,
    Side(usize),
    Ignored,
}

/// One rendered key: the definition plus its geometry index.
#[derive(Debug, Clone)]
struct LiveKey {
    def: KeyDef,
}

pub struct Keyboard {
    pub config: Config,
    layouts: Vec<Layout>,
    current: usize,
    layer: String,
    shift: Shift,
    /// The user switched shift off while auto-capitalisation wanted it on.
    shift_manual_off: bool,
    mods: Mods,
    touch: TouchMachine,
    pub engine: Engine,
    decoder: ShapeDecoder,
    keymap: KeyMap,
    keys: Vec<LiveKey>,
    geom: LayerGeometry,
    width: f32,
    landscape: bool,
    metrics: Metrics,
    keys_rev: u64,
    pressed: Vec<usize>,
    preview: Option<(usize, String)>,
    popup: Option<OpenPopup>,
    targets: Vec<(u32, Target)>,
    strip_pressed: Option<usize>,
    strip_message: Option<(String, bool)>,
    /// What a slide from Backspace would delete, shown in the strip instead
    /// of `strip_message` until the slide ends.
    delete_preview: Option<String>,
    trail: Vec<(f32, f32, u32)>,
    /// When the glide trail started to fade; `None` once it has faded.
    trail_fade_from: Option<u32>,
    actions: Vec<Action>,
    im_active: bool,
    field: FieldInfo,
    symbol_typed: bool,
    pub panel: Option<PanelState>,
    /// Emoji search query while searching with the letter keys.
    emoji_search: Option<String>,
    voice: Option<VoiceUi>,
    /// Set by the platform when a speech model and engine are installed.
    pub voice_available: bool,
    side: Vec<Rect>,
    now: u32,
}

fn key_kind(k: &KeyDef) -> KeyKind {
    match &k.action {
        KeyAction::Text(t) => KeyKind::Text {
            letter: t.chars().count() == 1 && t.chars().all(|c| c.is_alphabetic()),
            popup: !k.popup_entries().is_empty(),
        },
        KeyAction::Space => KeyKind::Space,
        KeyAction::Backspace => KeyKind::Backspace,
        KeyAction::Shift => KeyKind::Shift,
        KeyAction::NextLanguage => KeyKind::Other { popup: true },
        KeyAction::Left | KeyAction::Right | KeyAction::Up | KeyAction::Down => KeyKind::Repeat,
        _ => KeyKind::Other { popup: !k.popup_entries().is_empty() },
    }
}

impl Keyboard {
    pub fn new(config: Config, layouts: Vec<Layout>, engine: Engine) -> Keyboard {
        assert!(!layouts.is_empty());
        let metrics = Metrics::new(false, config.height, config.font_scale);
        let mut kb = Keyboard {
            touch: TouchMachine::new(TouchConfig::default()),
            config,
            layouts,
            current: 0,
            layer: "letters".into(),
            shift: Shift::Off,
            shift_manual_off: false,
            mods: Mods::default(),
            engine,
            decoder: ShapeDecoder::default(),
            keymap: KeyMap::default(),
            keys: Vec::new(),
            geom: LayerGeometry::default(),
            width: 360.0,
            landscape: false,
            metrics,
            keys_rev: 1,
            pressed: Vec::new(),
            preview: None,
            popup: None,
            targets: Vec::new(),
            strip_pressed: None,
            strip_message: None,
            delete_preview: None,
            trail: Vec::new(),
            trail_fade_from: None,
            actions: Vec::new(),
            im_active: false,
            field: FieldInfo::default(),
            symbol_typed: false,
            panel: None,
            emoji_search: None,
            voice: None,
            voice_available: false,
            side: Vec::new(),
            now: 0,
        };
        kb.apply_config_to_touch();
        kb.select_layout(0);
        kb
    }

    fn apply_config_to_touch(&mut self) {
        let c = &self.config;
        let t = &mut self.touch.config;
        t.long_press_ms = c.long_press_ms;
        // Glide candidates would show the typed word in the suggestion strip.
        t.swipe_enabled = c.glide && !self.field.private();
        t.space_cursor = c.glide_cursor;
        t.delete_glide = c.glide_delete;
        t.trackpad_on_space_long_press = c.trackpad_long_press_space;
    }

    pub fn set_config(&mut self, config: Config, layouts: Vec<Layout>) {
        let layout_id = self.layouts[self.current].id.clone();
        self.config = config;
        if !layouts.is_empty() {
            self.layouts = layouts;
        }
        self.apply_config_to_touch();
        let idx = self.layouts.iter().position(|l| l.id == layout_id).unwrap_or(0);
        self.metrics = Metrics::new(self.landscape, self.height_pref(), self.config.font_scale);
        self.select_layout(idx);
        // An open quick menu must not send back a copy from before this change.
        if let Some(p) = &mut self.panel {
            p.refresh(&self.config);
        }
        self.actions.push(Action::Resize);
    }

    fn height_pref(&self) -> f32 {
        if self.landscape { self.config.height_landscape } else { self.config.height }
    }

    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// Languages typed with the current layout: its own plus, in
    /// multilingual mode, those of other enabled layouts with the same script.
    fn layout_languages(&self) -> Vec<String> {
        let l = &self.layouts[self.current];
        let mut langs = l.languages.clone();
        if self.config.multilingual {
            let alpha = l.alphabet();
            let latin = alpha.iter().any(|c| c.is_ascii_alphabetic());
            for other in &self.layouts {
                let oa = other.alphabet();
                let other_latin = oa.iter().any(|c| c.is_ascii_alphabetic());
                if other.id != l.id && latin == other_latin {
                    for code in &other.languages {
                        if !langs.contains(code) {
                            langs.push(code.clone());
                        }
                    }
                }
            }
        }
        langs
    }

    pub fn select_layout(&mut self, idx: usize) {
        self.current = idx.min(self.layouts.len() - 1);
        self.layer = self.default_layer();
        self.rebuild();
        let spatial = SpatialModel::new(self.letter_centers());
        let langs = self.layout_languages();
        let ops = self.engine.set_layout(&langs, spatial);
        self.push_ops(ops);
        self.update_autoshift();
    }

    fn default_layer(&self) -> String {
        let name = match self.field.purpose {
            Purpose::Digits | Purpose::Pin => "digits",
            Purpose::Number => "numpad",
            Purpose::Phone => "phone",
            Purpose::Email => "letters@email",
            Purpose::Url => "letters@url",
            _ => "letters",
        };
        if self.layouts[self.current].layer(name).is_some() { name.to_string() } else { "letters".to_string() }
    }

    /// Surface position -> model units: x in key widths, y in row pitches
    /// scaled to a phone-like key aspect, so landscape (wide, low keys)
    /// does not make adjacent rows look closer than neighbouring keys.
    fn to_units(&self, x: f32, y: f32) -> (f32, f32) {
        let unit = self.geom.unit.max(1.0);
        let row = self.metrics.row_height.max(1.0);
        (x / unit, y / row * ROW_ASPECT)
    }

    fn letter_centers(&self) -> Vec<(char, f32, f32)> {
        self.keys
            .iter()
            .zip(&self.geom.keys)
            .filter_map(|(k, g)| {
                let c = k.def.action.letter()?;
                let (x, y) = g.visual.center();
                let (ux, uy) = self.to_units(x, y);
                Some((c, ux, uy))
            })
            .collect()
    }

    /// Current layer with runtime modifications (number row, language key).
    fn effective_layer(&self) -> Layer {
        let layout = &self.layouts[self.current];
        let mut layer = layout.layer(&self.layer).or_else(|| layout.layer("letters")).cloned().unwrap_or_default();
        let letters = self.layer.starts_with("letters");
        if letters && self.config.number_row {
            if let Some(first) = layer.rows.first_mut() {
                for k in first.keys.iter_mut() {
                    if k.hint.as_deref().map(|h| h.chars().all(|c| c.is_ascii_digit())).unwrap_or(false) {
                        k.hint = None;
                    }
                }
            }
            let units = layer.max_units();
            let mut row = parse_row("1 2 3 4 5 6 7 8 9 0").unwrap();
            let w = units / 10.0;
            for k in row.iter_mut() {
                k.width = w;
            }
            layer.rows.insert(0, RowDef { keys: row, height: 0.82 });
        }
        if self.terminal_row() && (letters || self.layer.starts_with("symbols")) {
            let mut row = parse_row("{esc} {tab} {ctrl} {alt} {left} {down} {up} {right}").unwrap();
            let w = layer.max_units() / row.len() as f32;
            for k in row.iter_mut() {
                k.width = w;
                k.label = match k.action {
                    KeyAction::Escape => Some("Esc".into()),
                    KeyAction::Ctrl => Some("Ctrl".into()),
                    KeyAction::Alt => Some("Alt".into()),
                    _ => None,
                };
            }
            layer.rows.insert(0, RowDef { keys: row, height: 0.82 });
        }
        if !self.config.hints {
            for r in layer.rows.iter_mut() {
                for k in r.keys.iter_mut() {
                    if k.action.letter().is_some() {
                        k.hint = None;
                    }
                }
            }
        }
        // The language key becomes the emoji key with a single layout.
        for r in layer.rows.iter_mut() {
            for k in r.keys.iter_mut() {
                if k.action == KeyAction::NextLanguage && self.layouts.len() < 2 {
                    k.action = KeyAction::Emoji;
                }
            }
        }
        layer
    }

    /// Esc, Tab, Ctrl, Alt and arrows above the keys in terminals (and when
    /// typing without an input-method client, which is mostly terminals too).
    fn terminal_row(&self) -> bool {
        self.config.terminal_keys && self.field.purpose == Purpose::Terminal
    }

    fn keys_area(&self) -> Rect {
        let top = self.metrics.strip_height;
        match self.config.one_handed {
            OneHanded::Off => Rect::new(0.0, top, self.width, 0.0),
            side => {
                let w = (self.width * 0.84).min(self.width - 48.0);
                let x = if side == OneHanded::Left { 0.0 } else { self.width - w };
                Rect::new(x, top, w, 0.0)
            }
        }
    }

    fn rebuild(&mut self) {
        let layer = self.effective_layer();
        let area = self.keys_area();
        let small = self.metrics.row_height < 46.0;
        let params = GeometryParams {
            area,
            row_height: self.metrics.row_height,
            gap_x: 6.0,
            gap_y: if small { 7.0 } else { 9.0 },
            pad_x: 3.0,
            pad_top: 3.0,
            pad_bottom: 5.0,
        };
        let geom = LayerGeometry::compute(&layer, &params);
        let defs: Vec<KeyDef> =
            layer.rows.iter().flat_map(|r| r.keys.iter()).filter(|k| k.style != KeyStyle::Invisible).cloned().collect();
        let kinds = defs.iter().map(key_kind).collect();
        let ended = self.touch.set_layer(geom.clone(), kinds);
        if ended.contains(&TouchEvent::DeleteCancel) {
            // The slide ends here, and no later event would clear its preview.
            self.delete_preview = None;
        }
        self.keys = defs.into_iter().map(|def| LiveKey { def }).collect();
        self.geom = geom;
        let unit = self.geom.unit.max(1.0);
        self.keymap = KeyMap::new(self.letter_centers());
        let _ = unit;
        self.pressed.clear();
        self.preview = None;
        self.popup = None;
        // Side buttons for one-handed mode.
        self.side.clear();
        if self.config.one_handed != OneHanded::Off {
            let top = self.metrics.strip_height;
            let h = self.geom.height;
            let (x, w) = if area.x > 0.0 { (0.0, area.x) } else { (area.right(), self.width - area.right()) };
            self.side.push(Rect::new(x, top + h * 0.15, w, h * 0.35));
            self.side.push(Rect::new(x, top + h * 0.5, w, h * 0.35));
        }
        self.keys_rev += 1;
    }

    pub fn resize(&mut self, width: f32, landscape: bool) {
        if (width - self.width).abs() < 0.5 && landscape == self.landscape {
            return;
        }
        self.width = width;
        self.landscape = landscape;
        self.metrics = Metrics::new(landscape, self.height_pref(), self.config.font_scale);
        self.rebuild();
        let spatial = SpatialModel::new(self.letter_centers());
        let langs = self.layout_languages();
        let ops = self.engine.set_layout(&langs, spatial);
        self.push_ops(ops);
    }

    pub fn desired_height(&self) -> f32 {
        (self.metrics.strip_height + self.geom.height).round()
    }

    // ---- input method state ----------------------------------------------

    pub fn activate(&mut self, field: FieldInfo) {
        self.im_active = true;
        self.field = field;
        self.engine.set_field(field);
        self.apply_config_to_touch();
        self.panel = None;
        self.emoji_search = None;
        self.layer = self.default_layer();
        self.shift = Shift::Off;
        self.shift_manual_off = false;
        self.mods = Mods::default();
        self.rebuild();
        self.update_autoshift();
        self.actions.push(Action::Resize);
    }

    pub fn deactivate(&mut self) {
        if self.voice.take().is_some() {
            self.actions.push(Action::VoiceCancel);
        }
        // The client has already dropped the preedit (GTK) or the compositor
        // committed it (phoc on a focus change). Typing it with virtual keys
        // would put the word into whatever has the focus now.
        self.engine.commit_composing();
        self.im_active = false;
        self.cancel_touches();
        self.engine.save_user_data();
    }

    /// Typing without an input-method client (shown manually): text goes
    /// through the virtual keyboard, so no composing or prediction.
    pub fn set_fallback_mode(&mut self) {
        self.im_active = false;
        self.field = FieldInfo { purpose: Purpose::Terminal, no_completion: true, ..Default::default() };
        self.engine.set_field(self.field);
        self.apply_config_to_touch();
        self.mods = Mods::default();
        self.layer = self.default_layer();
        self.rebuild();
        self.actions.push(Action::Resize);
    }

    /// Surrounding text from the client; `reply` when it answers one of our
    /// own edits.
    pub fn surrounding(&mut self, before: &str, after: &str, selection: bool, reply: bool) {
        // The shift state set on activation went by an empty text.
        let first = !self.engine.context_known();
        if self.engine.set_surrounding(before, after, selection, reply) || first {
            self.update_autoshift();
        }
    }

    /// The client changed something we did not cause and sent no text.
    pub fn client_changed(&mut self) {
        self.engine.client_changed();
    }

    pub fn cancel_touches(&mut self) {
        let ev = self.touch.cancel_all();
        self.handle_events(ev);
        self.targets.clear();
        self.strip_pressed = None;
        self.popup = None;
        self.preview = None;
        self.pressed.clear();
    }

    // ---- shift -------------------------------------------------------------

    fn update_autoshift(&mut self) {
        let want = self.engine.autocap() && self.layer.starts_with("letters");
        let before = self.shift;
        match self.shift {
            Shift::Off if want && !self.shift_manual_off => self.shift = Shift::Once,
            Shift::Once if !want => self.shift = Shift::Off,
            _ => {}
        }
        if !want {
            self.shift_manual_off = false;
        }
        if before != self.shift {
            self.keys_rev += 1;
        }
    }

    fn set_shift(&mut self, s: Shift) {
        if s != self.shift {
            self.shift = s;
            self.keys_rev += 1;
        }
    }

    fn case_pattern(&self) -> CasePattern {
        match self.shift {
            Shift::Off => CasePattern::Lower,
            Shift::Once => CasePattern::Capitalized,
            Shift::Locked => CasePattern::Upper,
        }
    }

    fn cased(&self, t: &str) -> String {
        if self.shift != Shift::Off && t.chars().count() == 1 { t.to_uppercase() } else { t.to_string() }
    }

    // ---- actions -------------------------------------------------------------

    fn push_ops(&mut self, ops: Vec<Op>) {
        if !ops.is_empty() {
            self.actions.push(Action::Ops(ops));
        }
    }

    fn after_text(&mut self) {
        if self.shift == Shift::Once {
            self.set_shift(Shift::Off);
        }
        self.update_autoshift();
    }

    fn type_text(&mut self, text: &str, touch: Option<(f32, f32)>) {
        let t = self.cased(text);
        let ops = self.engine.text(&t, touch);
        self.push_ops(ops);
        if !self.layer.starts_with("letters") {
            self.symbol_typed = true;
            if text == "'" && self.layer == "symbols" {
                self.switch_layer("letters");
            }
        }
        self.after_text();
    }

    fn switch_layer(&mut self, name: &str) {
        let target = if name == "letters" { self.default_letters() } else { name.to_string() };
        if target != self.layer {
            self.layer = target;
            self.symbol_typed = false;
            self.rebuild();
            self.update_autoshift();
        }
    }

    fn default_letters(&self) -> String {
        let d = self.default_layer();
        if d.starts_with("letters") { d } else { "letters".into() }
    }

    fn next_layout(&mut self) {
        if self.layouts.len() > 1 {
            let n = (self.current + 1) % self.layouts.len();
            self.select_layout(n);
        }
    }

    /// Ends the emoji search. A Backspace still held or sliding was meant for
    /// the query and must not go on in the app's field.
    fn close_search(&mut self) {
        self.emoji_search = None;
        let ev = self.touch.cancel_backspace();
        self.handle_events(ev);
    }

    /// Keys type into the emoji search query while searching.
    fn search_key(&mut self, action: &KeyAction) -> bool {
        let Some(q) = &mut self.emoji_search else { return false };
        match action {
            KeyAction::Text(t) => q.push_str(&t.to_lowercase()),
            KeyAction::Space => q.push(' '),
            KeyAction::Backspace => {
                if q.pop().is_none() {
                    self.close_search();
                    self.open_panel(PanelKind::Emoji);
                }
            }
            KeyAction::Enter | KeyAction::Hide => self.close_search(),
            KeyAction::Shift | KeyAction::Layer(_) => return false,
            _ => {}
        }
        true
    }

    fn activate_key_action(&mut self, action: &KeyAction, touch: Option<(f32, f32)>) {
        if self.search_key(action) {
            return;
        }
        if self.mods.any()
            && let Some(key) = chord_key(action)
        {
            let ops = self.engine.commit_composing();
            self.push_ops(ops);
            self.engine.client_key();
            self.actions.push(Action::Chord(key, self.mods));
            self.set_mods(Mods::default());
            return;
        }
        match action {
            KeyAction::Text(t) => self.type_text(&t.clone(), touch),
            KeyAction::Space => {
                let ops = self.engine.space();
                self.push_ops(ops);
                if self.symbol_typed && (self.layer == "symbols" || self.layer == "symbols2") {
                    self.switch_layer("letters");
                }
                self.after_text();
            }
            KeyAction::Backspace => {
                let ops = self.engine.backspace();
                self.push_ops(ops);
                self.update_autoshift();
            }
            KeyAction::Enter => {
                let ops = self.engine.enter();
                self.push_ops(ops);
                if self.shift == Shift::Once {
                    self.set_shift(Shift::Off);
                }
                self.update_autoshift();
            }
            KeyAction::Shift => {}
            KeyAction::Layer(l) => {
                let l = l.clone();
                self.switch_layer(&l);
            }
            KeyAction::NextLanguage => self.next_layout(),
            KeyAction::Emoji => self.open_panel(PanelKind::Emoji),
            KeyAction::Clipboard => self.open_panel(PanelKind::Clipboard),
            KeyAction::Settings => self.open_panel(PanelKind::Menu),
            KeyAction::OneHanded => self.toggle_one_handed(),
            KeyAction::Hide => self.actions.push(Action::Hide),
            KeyAction::Voice => {}
            KeyAction::Tab => self.nav(NavKey::Tab),
            KeyAction::Escape => self.nav(NavKey::Escape),
            KeyAction::Left => self.nav(NavKey::Left),
            KeyAction::Right => self.nav(NavKey::Right),
            KeyAction::Up => self.nav(NavKey::Up),
            KeyAction::Down => self.nav(NavKey::Down),
            KeyAction::Home => self.nav(NavKey::Home),
            KeyAction::End => self.nav(NavKey::End),
            KeyAction::Ctrl => self.set_mods(Mods { ctrl: !self.mods.ctrl, ..self.mods }),
            KeyAction::Alt => self.set_mods(Mods { alt: !self.mods.alt, ..self.mods }),
            KeyAction::Gap => {}
        }
    }

    fn set_mods(&mut self, m: Mods) {
        if m != self.mods {
            self.mods = m;
            self.keys_rev += 1;
        }
    }

    fn nav(&mut self, k: NavKey) {
        let ops = self.engine.commit_composing();
        self.push_ops(ops);
        self.engine.client_key();
        self.actions.push(Action::Nav(k));
    }

    pub fn toggle_one_handed(&mut self) {
        self.config.one_handed = match self.config.one_handed {
            OneHanded::Off => OneHanded::Right,
            _ => OneHanded::Off,
        };
        self.rebuild();
        self.actions.push(Action::SaveConfig);
    }

    pub fn open_panel(&mut self, kind: PanelKind) {
        let ops = self.engine.commit_composing();
        self.push_ops(ops);
        let area = Rect::new(0.0, self.metrics.strip_height, self.width, self.geom.height);
        self.panel = Some(PanelState::new(kind, area, &self.config));
        self.keys_rev += 1;
    }

    pub fn close_panel(&mut self) {
        if self.panel.take().is_some() {
            self.keys_rev += 1;
        }
    }

    // ---- touch input ---------------------------------------------------------

    fn target_of(&self, id: u32) -> Option<Target> {
        self.targets.iter().find(|t| t.0 == id).map(|t| t.1)
    }

    fn strip_items(&self) -> Vec<(Rect, StripItem, StripTap)> {
        let h = self.metrics.strip_height;
        let w = self.width;
        let mut v = Vec::new();
        if self.panel.is_some() {
            v.push((Rect::new(0.0, 0.0, 52.0, h), StripItem::Icon(Icon::Keyboard), StripTap::ClosePanel));
            v.push((Rect::new(w - 52.0, 0.0, 52.0, h), StripItem::Icon(Icon::Hide), StripTap::Hide));
            return v;
        }
        if let Some(vs) = self.voice {
            let (msg, tap) = match vs {
                VoiceUi::Listening(level) => {
                    let bars = (level * 8.0).round() as usize;
                    (format!("{} {}", crate::i18n::tr("voice-listening"), "▮".repeat(bars.max(1))), StripTap::VoiceStop)
                }
                VoiceUi::Processing => (crate::i18n::tr("voice-processing").to_string(), StripTap::None),
            };
            v.push((Rect::new(0.0, 0.0, 52.0, h), StripItem::Icon(Icon::Mic), StripTap::VoiceStop));
            v.push((Rect::new(52.0, 0.0, w - 104.0, h), StripItem::Text { text: msg, emphasized: false }, tap));
            v.push((Rect::new(w - 52.0, 0.0, 52.0, h), StripItem::Icon(Icon::Close), StripTap::VoiceCancel));
            return v;
        }
        if let Some(q) = &self.emoji_search {
            v.push((Rect::new(0.0, 0.0, 44.0, h), StripItem::Icon(Icon::Left), StripTap::SearchBack));
            let qw = 116.0;
            v.push((
                Rect::new(44.0, 0.0, qw, h),
                StripItem::Text { text: format!("🔍 {q}▏"), emphasized: false },
                StripTap::None,
            ));
            let n = ((w - 44.0 - qw) / 44.0).floor().max(0.0) as usize;
            for (i, e) in crate::panels::search_emoji(q, n).into_iter().enumerate() {
                v.push((
                    Rect::new(44.0 + qw + i as f32 * 44.0, 0.0, 44.0, h),
                    StripItem::Text { text: e.clone(), emphasized: false },
                    StripTap::Emoji(e),
                ));
            }
            return v;
        }
        let sugg = self.engine.suggestions();
        // Emoji matching the word being typed get a narrow slot on the right.
        let word_emoji = if self.config.emoji_suggestions && !self.engine.composing().is_empty() {
            let best = sugg
                .iter()
                .find(|s| s.autocorrect)
                .map(|s| s.text.clone())
                .unwrap_or_else(|| self.engine.composing().to_string());
            crate::panels::emoji_for_word(&best).into_iter().next()
        } else {
            None
        };
        let w = if word_emoji.is_some() { w - 48.0 } else { w };
        if let Some(e) = &word_emoji {
            v.push((
                Rect::new(w, 0.0, 48.0, h),
                StripItem::Text { text: e.clone(), emphasized: false },
                StripTap::WordEmoji(e.clone()),
            ));
        }
        if !sugg.is_empty() {
            // Gboard order: second, best, third.
            let order: Vec<usize> = match sugg.len() {
                1 => vec![0],
                2 => vec![1, 0],
                _ => vec![1, 0, 2],
            };
            let n = order.len() as f32;
            let sw = w / n.max(3.0);
            let x0 = (w - sw * n) / 2.0;
            for (slot, &i) in order.iter().enumerate() {
                let s = &sugg[i];
                let emphasized = i == 0 && (s.autocorrect || s.kind == SuggestionKind::Swipe);
                let text = if s.kind == SuggestionKind::Verbatim && sugg.iter().any(|x| x.autocorrect) {
                    format!("“{}”", s.text)
                } else {
                    s.text.clone()
                };
                v.push((
                    Rect::new(x0 + slot as f32 * sw, 0.0, sw, h),
                    StripItem::Text { text, emphasized },
                    StripTap::Suggestion(i),
                ));
            }
            return v;
        }
        let tools = [
            (Icon::Menu, StripTap::Panel(PanelKind::Menu)),
            (Icon::Emoji, StripTap::Panel(PanelKind::Emoji)),
            (Icon::Clipboard, StripTap::Panel(PanelKind::Clipboard)),
            (Icon::OneHanded, StripTap::OneHanded),
        ];
        for (i, (icon, tap)) in tools.into_iter().enumerate() {
            v.push((Rect::new(4.0 + i as f32 * 50.0, 0.0, 50.0, h), StripItem::Icon(icon), tap));
        }
        v.push((Rect::new(w - 54.0, 0.0, 50.0, h), StripItem::Icon(Icon::Hide), StripTap::Hide));
        if self.voice_available && !self.field.private() {
            v.push((Rect::new(w - 104.0, 0.0, 50.0, h), StripItem::Icon(Icon::Mic), StripTap::Voice));
        }
        v
    }

    fn strip_tap(&mut self, tap: StripTap) {
        match tap {
            StripTap::Suggestion(i) => {
                let ops = self.engine.pick(i);
                self.push_ops(ops);
                self.after_text();
            }
            StripTap::Panel(k) => {
                if self.panel.as_ref().map(|p| p.kind) == Some(k) {
                    self.close_panel();
                } else {
                    self.open_panel(k);
                }
            }
            StripTap::ClosePanel => self.close_panel(),
            StripTap::Hide => self.actions.push(Action::Hide),
            StripTap::OneHanded => self.toggle_one_handed(),
            StripTap::SearchBack => {
                self.close_search();
                self.open_panel(PanelKind::Emoji);
            }
            StripTap::Emoji(e) => {
                crate::panels::RECENTS.with(|r| r.borrow_mut().used(&e));
                let ops = self.engine.insert_raw(&e);
                self.push_ops(ops);
            }
            StripTap::WordEmoji(e) => {
                let mut ops = self.engine.space();
                ops.extend(self.engine.insert_raw(&e));
                self.push_ops(ops);
                self.after_text();
            }
            StripTap::Voice => self.start_voice(),
            StripTap::VoiceStop => {
                if matches!(self.voice, Some(VoiceUi::Listening(_))) {
                    self.voice = Some(VoiceUi::Processing);
                    self.actions.push(Action::VoiceStop);
                }
            }
            StripTap::VoiceCancel => {
                self.voice = None;
                self.actions.push(Action::VoiceCancel);
            }
            StripTap::None => {}
        }
    }

    fn start_voice(&mut self) {
        let ops = self.engine.commit_composing();
        self.push_ops(ops);
        let lang = voice_language(self.engine.language_probabilities());
        self.voice = Some(VoiceUi::Listening(0.0));
        self.actions.push(Action::VoiceStart(lang));
    }

    /// A message from the speech helper (see glissando-voice).
    pub fn voice_event(&mut self, line: &str) {
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        match kind {
            "level" => {
                if let Some(VoiceUi::Listening(_)) = self.voice {
                    self.voice = Some(VoiceUi::Listening(rest.parse().unwrap_or(0.0)));
                }
            }
            "processing" => {
                if self.voice.is_some() {
                    self.voice = Some(VoiceUi::Processing);
                }
            }
            "text" => {
                let was_active = self.voice.take().is_some();
                let t = rest.trim();
                if was_active && !t.is_empty() {
                    let before = self.engine.before().to_string();
                    let mut text = String::new();
                    if !before.is_empty() && !before.ends_with(char::is_whitespace) {
                        text.push(' ');
                    }
                    if self.engine.autocap() {
                        text.push_str(&glissando_core::text::capitalize(t));
                    } else {
                        text.push_str(t);
                    }
                    let ops = self.engine.insert_raw(&text);
                    self.push_ops(ops);
                    self.update_autoshift();
                } else if was_active {
                    // Closing the strip without a word looks like a failure
                    // nobody explains.
                    self.strip_message = Some((crate::i18n::tr("voice-nothing").to_string(), true));
                }
            }
            "error" => {
                self.voice = None;
                self.strip_message = Some((rest.to_string(), true));
            }
            "silent" => {
                if self.voice.take().is_some() {
                    self.strip_message = Some((crate::i18n::tr("voice-silent").to_string(), true));
                }
            }
            "end" => self.voice = None,
            _ => {}
        }
    }

    pub fn touch_down(&mut self, id: u32, x: f32, y: f32, t: u32) {
        self.now = t;
        let target = if let Some(i) = self.side.iter().position(|r| r.contains(x, y)) {
            Target::Side(i)
        } else if y < self.metrics.strip_height && !self.touch.is_active() {
            let items = self.strip_items();
            match items.iter().position(|(r, _, _)| r.contains(x, y)) {
                Some(i) => Target::Strip(i),
                None => Target::Ignored,
            }
        } else if self.panel.is_some() {
            Target::Panel
        } else {
            Target::Keys
        };
        self.targets.retain(|tg| tg.0 != id);
        self.targets.push((id, target));
        match target {
            Target::Keys => {
                self.strip_message = None;
                let ev = self.touch.down(id, x, y, t);
                self.handle_events(ev);
            }
            Target::Strip(i) => {
                self.strip_pressed = Some(i);
                self.actions.push(Action::Haptic(Haptic::Key));
            }
            Target::Panel => {
                if let Some(p) = &mut self.panel {
                    p.down(id, x, y, t);
                }
                self.actions.push(Action::Haptic(Haptic::Key));
            }
            Target::Side(_) => self.actions.push(Action::Haptic(Haptic::Key)),
            Target::Ignored => {}
        }
    }

    pub fn touch_motion(&mut self, id: u32, x: f32, y: f32, t: u32) {
        self.now = t;
        match self.target_of(id) {
            Some(Target::Keys) => {
                let ev = self.touch.motion(id, x, y, t);
                self.handle_events(ev);
            }
            Some(Target::Strip(i)) => {
                let items = self.strip_items();
                let inside = items.get(i).map(|(r, _, _)| r.inset(-8.0, -8.0).contains(x, y)).unwrap_or(false);
                self.strip_pressed = inside.then_some(i);
            }
            Some(Target::Panel) => {
                if let Some(p) = &mut self.panel {
                    p.motion(id, x, y, t);
                }
            }
            _ => {}
        }
    }

    pub fn touch_up(&mut self, id: u32, x: f32, y: f32, t: u32) {
        self.now = t;
        let target = self.target_of(id);
        self.targets.retain(|tg| tg.0 != id);
        match target {
            Some(Target::Keys) => {
                let ev = self.touch.up(id, t);
                self.handle_events(ev);
            }
            Some(Target::Strip(i)) => {
                let items = self.strip_items();
                if self.strip_pressed == Some(i)
                    && let Some((_, _, tap)) = items.get(i)
                {
                    let tap = tap.clone();
                    self.strip_tap(tap);
                }
                self.strip_pressed = None;
            }
            Some(Target::Panel) => {
                let hit = self.panel.as_mut().and_then(|p| p.up(id, x, y, t));
                if let Some(h) = hit {
                    self.panel_hit(h);
                }
            }
            Some(Target::Side(i))
                if self.side.get(i).map(|r| r.inset(-10.0, -10.0).contains(x, y)).unwrap_or(false) =>
            {
                if i == 0 {
                    self.config.one_handed = match self.config.one_handed {
                        OneHanded::Left => OneHanded::Right,
                        _ => OneHanded::Left,
                    };
                } else {
                    self.config.one_handed = OneHanded::Off;
                }
                self.rebuild();
                self.actions.push(Action::SaveConfig);
            }
            _ => {}
        }
    }

    pub fn touch_cancel(&mut self, id: u32) {
        let target = self.target_of(id);
        self.targets.retain(|tg| tg.0 != id);
        if target == Some(Target::Keys) {
            let ev = self.touch.cancel(id);
            self.handle_events(ev);
        }
        self.strip_pressed = None;
    }

    pub fn timer(&mut self, now: u32) {
        self.now = now;
        self.end_trail_fade(now);
        let ev = self.touch.timer(now);
        self.handle_events(ev);
        if let Some(p) = &mut self.panel {
            p.tick(now);
        }
    }

    pub fn next_deadline(&self) -> Option<u32> {
        let mut d = self.touch.next_deadline();
        if let Some(p) = &self.panel
            && let Some(pd) = p.next_deadline()
        {
            d = Some(d.map(|x| x.min(pd)).unwrap_or(pd));
        }
        d
    }

    /// True while something on screen still moves (trail fade-out, scrolling).
    pub fn animating(&self, now: u32) -> bool {
        self.trail_fading(now) || self.panel.as_ref().map(|p| p.animating()).unwrap_or(false)
    }

    /// The clock counts milliseconds in a `u32` and wraps after 49.7 days,
    /// so this compares the time since the fade started, not two instants.
    fn trail_fading(&self, now: u32) -> bool {
        self.trail_fade_from.is_some_and(|t| now.wrapping_sub(t) < TRAIL_FADE_MS)
    }

    /// Forgets a finished fade, so it cannot count again once the clock wraps.
    fn end_trail_fade(&mut self, now: u32) {
        if !self.trail_fading(now) {
            self.trail_fade_from = None;
        }
    }

    fn panel_hit(&mut self, hit: PanelHit) {
        match hit {
            PanelHit::Commit(text) => {
                let ops = self.engine.insert_raw(&text);
                self.push_ops(ops);
            }
            PanelHit::Search => {
                self.close_panel();
                // A slide that began before the search counts the words of
                // the app's field, not of the query.
                let ev = self.touch.cancel_backspace();
                self.handle_events(ev);
                self.emoji_search = Some(String::new());
                self.switch_layer("letters");
            }
            PanelHit::Paste(text) => {
                let ops = self.engine.paste(&text);
                self.push_ops(ops);
                self.update_autoshift();
            }
            PanelHit::Backspace => {
                let ops = self.engine.backspace();
                self.push_ops(ops);
            }
            PanelHit::Close => self.close_panel(),
            PanelHit::Config(c) => {
                let layouts = Vec::new();
                self.config = c;
                self.set_config(self.config.clone(), layouts);
                self.actions.push(Action::SaveConfig);
            }
            PanelHit::OpenSettings => {
                self.close_panel();
                self.actions.push(Action::OpenSettings);
            }
            PanelHit::ClearPersonalData => {
                self.engine.clear_user_data();
                self.actions.push(Action::DeleteUserFiles);
                self.strip_message = Some(("✓".into(), false));
            }
            PanelHit::Redraw => {}
        }
    }

    fn popup_entries_for(&self, key: usize) -> Vec<PopupItem> {
        let def = &self.keys[key].def;
        match &def.action {
            KeyAction::NextLanguage | KeyAction::Space => {
                if self.layouts.len() < 2 && def.action == KeyAction::Space {
                    return Vec::new();
                }
                (0..self.layouts.len()).map(PopupItem::Layout).collect()
            }
            _ => def
                .popup_entries()
                .into_iter()
                .filter_map(|e| {
                    if let Some(name) = e.strip_prefix('{').and_then(|n| n.strip_suffix('}')) {
                        KeyAction::from_name(name).map(PopupItem::Action)
                    } else {
                        Some(PopupItem::Text(self.cased(&e)))
                    }
                })
                .collect(),
        }
    }

    fn open_popup(&mut self, key: usize) {
        let items = self.popup_entries_for(key);
        if items.is_empty() {
            return;
        }
        let anchor = self.geom.keys[key].visual;
        let cell_w = (anchor.w.min(self.geom.unit * 1.1)).max(self.geom.unit * 0.9).max(34.0);
        let cell_w = if items.iter().any(|i| matches!(i, PopupItem::Layout(_))) { cell_w.max(64.0) } else { cell_w };
        let cell_h = (self.metrics.row_height * 0.95).max(40.0);
        let bounds = Rect::new(0.0, 0.0, self.width, self.desired_height());
        let (rect, cells) = popup_layout(anchor, items.len(), bounds, cell_w, cell_h);
        let entries = items
            .iter()
            .map(|i| match i {
                PopupItem::Text(t) => PopupEntry::Text(t.clone()),
                PopupItem::Action(a) => PopupEntry::Icon(action_icon(a)),
                PopupItem::Layout(l) => PopupEntry::Text(self.layouts[*l].short.clone()),
            })
            .collect();
        let selected = match &self.keys[key].def.action {
            KeyAction::NextLanguage | KeyAction::Space => Some(self.current),
            _ => Some(0),
        };
        self.popup = Some(OpenPopup { items, popup: Popup { rect, cells, entries, selected } });
        self.preview = None;
    }

    fn popup_select(&mut self, x: f32, y: f32) {
        if let Some(p) = &mut self.popup {
            let r = p.popup.rect;
            // Generous vertical tolerance: the finger usually stays below the popup.
            let yy = y.clamp(r.y + 1.0, r.bottom() - 1.0);
            let best = p
                .popup
                .cells
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.dist2(x, yy).total_cmp(&b.1.dist2(x, yy)))
                .map(|(i, _)| i);
            let far = y > r.bottom() + self.metrics.row_height * 1.5 || y < r.y - self.metrics.row_height;
            let sel = if far { None } else { best };
            if sel != p.popup.selected {
                p.popup.selected = sel;
                self.actions.push(Action::Haptic(Haptic::Tick));
            }
        }
    }

    fn popup_commit(&mut self) {
        let Some(p) = self.popup.take() else { return };
        let Some(sel) = p.popup.selected else { return };
        match p.items[sel].clone() {
            PopupItem::Text(t) => {
                if self.search_key(&KeyAction::Text(t.clone())) {
                    return;
                }
                let ops = self.engine.text(&t, None);
                self.push_ops(ops);
                self.after_text();
            }
            PopupItem::Action(a) => self.activate_key_action(&a, None),
            PopupItem::Layout(l) => {
                if l != self.current {
                    self.select_layout(l);
                }
            }
        }
    }

    /// Another key ends a held Backspace. Enter may move the focus, and the
    /// next repeat would reach the new field before the client tells us.
    /// Returns whether one was held.
    fn end_backspace_repeat(&mut self) -> bool {
        let ev = self.touch.end_backspace_repeat();
        let ended = !ev.is_empty();
        self.handle_events(ev);
        ended
    }

    /// Touch logs show which keys were pressed, so private fields stay out.
    fn input_loggable(&self) -> bool {
        !self.field.private()
    }

    pub fn log_input(&self) -> bool {
        self.input_loggable() && std::env::var_os("GLISSANDO_DEBUG_INPUT").is_some()
    }

    fn handle_events(&mut self, events: Vec<TouchEvent>) {
        if !events.is_empty() && self.log_input() {
            eprintln!("touch events {events:?}");
        }
        let searching = self.emoji_search.is_some();
        let mut backspace_ended = false;
        for e in events {
            // An earlier event of this batch closed the search, or ended a
            // held Backspace: a Backspace after it was meant for before.
            if (backspace_ended || (searching && self.emoji_search.is_none()))
                && let TouchEvent::Activate { key, .. } | TouchEvent::Repeat { key, .. } = e
                && self.keys.get(key).is_some_and(|k| k.def.action == KeyAction::Backspace)
            {
                continue;
            }
            match e {
                TouchEvent::Pressed { key } => {
                    if !self.pressed.contains(&key) {
                        self.pressed.push(key);
                    }
                    self.actions.push(Action::Haptic(Haptic::Key));
                    if self.config.key_popup
                        && let KeyAction::Text(t) = &self.keys[key].def.action
                        && t.chars().count() <= 2
                    {
                        self.preview = Some((key, self.cased(t)));
                    }
                }
                TouchEvent::Released { key } => {
                    self.pressed.retain(|&k| k != key);
                    if self.preview.as_ref().map(|p| p.0) == Some(key) {
                        self.preview = None;
                    }
                }
                TouchEvent::Activate { key, x, y } => {
                    let action = self.keys[key].def.action.clone();
                    if action == KeyAction::Shift {
                        let s = match self.shift {
                            Shift::Off => Shift::Once,
                            Shift::Once | Shift::Locked => {
                                self.shift_manual_off = true;
                                Shift::Off
                            }
                        };
                        self.set_shift(s);
                        continue;
                    }
                    if action != KeyAction::Backspace {
                        backspace_ended |= self.end_backspace_repeat();
                    }

                    let t = self.to_units(x, y);
                    self.activate_key_action(&action, Some(t));
                }
                TouchEvent::CapsLock { .. } => self.set_shift(Shift::Locked),
                TouchEvent::ShiftChordEnd { .. } => {
                    if self.shift != Shift::Locked {
                        self.set_shift(Shift::Off);
                    }
                }
                TouchEvent::LongPress { key, .. } => {
                    self.actions.push(Action::Haptic(Haptic::LongPress));
                    self.open_popup(key);
                }
                TouchEvent::PopupMove { x, y } => self.popup_select(x, y),
                TouchEvent::PopupCommit => {
                    backspace_ended |= self.end_backspace_repeat();
                    self.popup_commit();
                }
                TouchEvent::Repeat { key, count } if self.keys[key].def.action != KeyAction::Backspace => {
                    if count > 1 {
                        let action = self.keys[key].def.action.clone();
                        self.activate_key_action(&action, None);
                    }
                }
                TouchEvent::Repeat { count, .. } => {
                    // The first repeat event duplicates the press-activation.
                    if count > 1 {
                        if let Some(q) = &mut self.emoji_search {
                            // Holding clears the query. Only a new press on
                            // the empty query closes the search.
                            q.pop();
                            continue;
                        }
                        // Private fields go on letter by letter, at the same
                        // pace.
                        let ops = if count <= 25 || self.field.private() {
                            self.engine.backspace()
                        } else if count % 4 == 0 {
                            self.engine.delete_words(1)
                        } else {
                            Vec::new()
                        };
                        // Only the press vibrates: a tick every 50 ms blurs
                        // into one long buzz.
                        self.push_ops(ops);
                    }
                }
                TouchEvent::CursorStart | TouchEvent::TrackpadStart => {
                    backspace_ended |= self.end_backspace_repeat();
                    let ops = self.engine.commit_composing();
                    self.push_ops(ops);
                    self.preview = None;
                }
                TouchEvent::CursorMove { dx, dy } => {
                    self.engine.client_key();
                    let (kx, n) = if dx < 0 { (NavKey::Left, -dx) } else { (NavKey::Right, dx) };
                    for _ in 0..n {
                        self.actions.push(Action::Nav(kx));
                    }
                    let (ky, m) = if dy < 0 { (NavKey::Up, -dy) } else { (NavKey::Down, dy) };
                    for _ in 0..m {
                        self.actions.push(Action::Nav(ky));
                    }
                    self.actions.push(Action::Haptic(Haptic::Tick));
                }
                TouchEvent::CursorEnd => {}
                TouchEvent::DeletePreview { words } => {
                    self.delete_preview = if words == 0 {
                        None
                    } else {
                        let text = match &self.emoji_search {
                            Some(q) => Some(last_words(q, words).to_string()),
                            // One deletion takes the selection, whatever the
                            // count. We do not know its text.
                            None if self.engine.deletes_selection() => Some(String::new()),
                            None => self.engine.delete_preview(words),
                        };
                        let shown = match text {
                            Some(text) => {
                                let tail: Vec<char> = text.chars().rev().take(40).collect();
                                tail.into_iter().rev().collect::<String>().trim().to_string()
                            }
                            // Private, or the cursor position is not known:
                            // show the count.
                            None => format!("× {words}"),
                        };
                        Some(format!("⌫ {shown}").trim_end().to_string())
                    };
                    self.actions.push(Action::Haptic(Haptic::Tick));
                }
                TouchEvent::DeleteCommit { words } => {
                    self.delete_preview = None;
                    if let Some(q) = &mut self.emoji_search {
                        q.truncate(q.len() - last_words(q, words).len());
                        continue;
                    }
                    let ops = self.engine.delete_words(words);
                    self.push_ops(ops);
                    self.update_autoshift();
                }
                TouchEvent::DeleteCancel => self.delete_preview = None,
                TouchEvent::SwipeStart { .. } => {
                    self.preview = None;
                    self.pressed.clear();
                    self.trail.clear();
                    self.sync_trail();
                }
                TouchEvent::SwipeMove { .. } => self.sync_trail(),
                TouchEvent::SwipeEnd => {
                    self.sync_trail();
                    self.trail_fade_from = Some(self.now);
                    self.decode_swipe();
                }
            }
        }
    }

    fn sync_trail(&mut self) {
        if !self.config.glide_trail {
            return;
        }
        self.trail = self.touch.trace().iter().map(|p| (p.x, p.y, p.t)).collect();
    }

    fn decode_swipe(&mut self) {
        let raw: Vec<(f32, f32)> = self.touch.trace().iter().map(|p| self.to_units(p.x, p.y)).collect();
        let pts: Vec<Pt> = clean_trace(&raw, 0.05);
        let prev = self.engine.context_words(1).pop();
        let cands =
            self.decoder.decode(&pts, &self.keymap, &self.engine.langs, &self.engine.active_priors(), prev.as_deref());
        let words: Vec<String> = cands.into_iter().map(|c| c.word).collect();
        if words.is_empty() {
            return;
        }
        if let Some(q) = &mut self.emoji_search {
            *q = words[0].to_lowercase();
            return;
        }
        let pattern = self.case_pattern();
        let ops = self.engine.swipe(words, pattern);
        self.push_ops(ops);
        if self.shift == Shift::Once {
            self.set_shift(Shift::Off);
        }
        self.update_autoshift();
    }

    // ---- view ----------------------------------------------------------------

    fn key_label(&self, def: &KeyDef) -> KeyLabel {
        if let Some(l) = &def.label {
            return KeyLabel::Text(l.clone());
        }
        match &def.action {
            KeyAction::Text(t) => {
                KeyLabel::Text(if self.layer.starts_with("letters") { self.cased(t) } else { t.clone() })
            }
            KeyAction::Shift => KeyLabel::Icon(match self.shift {
                Shift::Off => Icon::Shift,
                Shift::Once => Icon::ShiftOn,
                Shift::Locked => Icon::CapsLock,
            }),
            KeyAction::Backspace => KeyLabel::Icon(Icon::Backspace),
            KeyAction::Enter => KeyLabel::Icon(Icon::Enter),
            KeyAction::Space => {
                let langs = self.layout_languages();
                let l = &self.layouts[self.current];
                if langs.len() > 1 && self.layer.starts_with("letters") {
                    KeyLabel::Space(langs.iter().map(|c| c.to_uppercase()).collect::<Vec<_>>().join(" · "))
                } else if self.layer.starts_with("letters") {
                    KeyLabel::Space(l.name.clone())
                } else {
                    KeyLabel::None
                }
            }
            KeyAction::Layer(name) => KeyLabel::Text(match name.as_str() {
                "letters" => self.layouts[self.current].letters_label(),
                "symbols" => "?123".to_string(),
                "symbols2" => "=\\<".to_string(),
                "numpad" => "1234".to_string(),
                other => other.to_string(),
            }),
            a => KeyLabel::Icon(action_icon(a)),
        }
    }

    pub fn view(&mut self, now: u32) -> View {
        self.now = now;
        self.end_trail_fade(now);
        let keys = if self.panel.is_some() {
            Vec::new()
        } else {
            self.keys
                .iter()
                .zip(&self.geom.keys)
                .map(|(k, g)| KeyView {
                    rect: g.visual,
                    label: self.key_label(&k.def),
                    hint: k.def.hint.clone().filter(|_| self.config.hints),
                    style: match k.def.action {
                        KeyAction::Ctrl if self.mods.ctrl => KeyStyle::Latched,
                        KeyAction::Alt if self.mods.alt => KeyStyle::Latched,
                        _ => k.def.style,
                    },
                })
                .collect()
        };
        let items = self.strip_items();
        let dividers = items.iter().all(|(_, i, _)| matches!(i, StripItem::Text { .. }));
        let trail = if self.trail_fading(now) || self.touch.swiping() { self.trail.clone() } else { Vec::new() };
        let side_area = if self.side.len() == 2 {
            let i1 = Icon::OneHanded;
            Some((self.side[0], i1, self.side[1], Icon::Keyboard))
        } else {
            None
        };
        View {
            width: self.width,
            height: self.desired_height(),
            metrics: self.metrics,
            keys,
            keys_rev: self.keys_rev,
            pressed: self.pressed.clone(),
            preview: self.preview.clone(),
            popup: self.popup.as_ref().map(|p| p.popup.clone()),
            strip: StripView {
                items: items.into_iter().map(|(r, i, _)| (r, i)).collect(),
                dividers,
                message: self.delete_preview.clone().map(|p| (p, true)).or_else(|| self.strip_message.clone()),
            },
            strip_pressed: self.strip_pressed,
            trail,
            now,
            panel: self.panel.as_ref().map(|p| p.view()),
            side_area,
        }
    }

    /// The view after the most likely next shift change, for pre-rendering.
    pub fn alternate_view(&mut self, now: u32) -> Option<View> {
        if self.panel.is_some() || !self.layer.starts_with("letters") {
            return None;
        }
        let saved = (self.shift, self.keys_rev);
        self.shift = if self.shift == Shift::Off { Shift::Once } else { Shift::Off };
        let v = self.view(now);
        (self.shift, self.keys_rev) = saved;
        Some(v)
    }

    /// Simulate a press for render benchmarks.
    pub fn bench_press(&mut self, key: usize) {
        self.pressed = vec![key];
        self.preview = Some((key, "q".into()));
    }

    pub fn bench_trail(&mut self, now: u32) {
        let y = self.metrics.strip_height + self.metrics.row_height * 1.5;
        self.trail = (0..40)
            .map(|i| {
                (10.0 + i as f32 * 8.0, y + (i as f32 * 0.3).sin() * 30.0, now.wrapping_sub(200).wrapping_add(i * 5))
            })
            .collect();
        self.trail_fade_from = Some(now);
    }

    pub fn toggle_shift_for_bench(&mut self) {
        let s = if self.shift == Shift::Off { Shift::Once } else { Shift::Off };
        self.set_shift(s);
    }

    /// Key rectangles for automated tests (`--dump-geometry`).
    pub fn geometry_dump(&self) -> String {
        let mut s = String::from("[\n");
        for (i, (k, g)) in self.keys.iter().zip(&self.geom.keys).enumerate() {
            let name = match &k.def.action {
                KeyAction::Text(t) => t.clone(),
                other => format!("{{{}}}", action_name(other)),
            };
            let (cx, cy) = g.visual.center();
            s.push_str(&format!(
                "  {{\"key\": {}, \"x\": {:.1}, \"y\": {:.1}, \"w\": {:.1}, \"h\": {:.1}}}{}\n",
                json_str(&name),
                cx,
                cy,
                g.visual.w,
                g.visual.h,
                if i + 1 < self.keys.len() { "," } else { "" }
            ));
        }
        s.push_str("]\n");
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StripTap {
    Suggestion(usize),
    Panel(PanelKind),
    ClosePanel,
    Hide,
    OneHanded,
    /// Leave emoji search (back to the emoji panel).
    SearchBack,
    Voice,
    VoiceStop,
    VoiceCancel,
    /// Insert an emoji (search result).
    Emoji(String),
    /// Finish the current word and append the emoji.
    WordEmoji(String),
    None,
}

/// The last `n` words of `text`, as a slide from Backspace counts them.
fn last_words(text: &str, n: u32) -> &str {
    &text[text.len() - tail_bytes(text, chars_for_words_back(text, n))..]
}

/// The key a tap sends when Ctrl/Alt are latched (None: typed as usual).
fn chord_key(a: &KeyAction) -> Option<ChordKey> {
    Some(match a {
        KeyAction::Text(t) => {
            let mut it = t.chars();
            let c = it.next()?;
            if it.next().is_some() {
                return None;
            }
            ChordKey::Char(c.to_lowercase().next().unwrap_or(c))
        }
        KeyAction::Space => ChordKey::Char(' '),
        KeyAction::Backspace => ChordKey::Backspace,
        KeyAction::Enter => ChordKey::Enter,
        KeyAction::Tab => ChordKey::Nav(NavKey::Tab),
        KeyAction::Escape => ChordKey::Nav(NavKey::Escape),
        KeyAction::Left => ChordKey::Nav(NavKey::Left),
        KeyAction::Right => ChordKey::Nav(NavKey::Right),
        KeyAction::Up => ChordKey::Nav(NavKey::Up),
        KeyAction::Down => ChordKey::Nav(NavKey::Down),
        KeyAction::Home => ChordKey::Nav(NavKey::Home),
        KeyAction::End => ChordKey::Nav(NavKey::End),
        _ => return None,
    })
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn action_name(a: &KeyAction) -> String {
    match a {
        KeyAction::Shift => "shift".into(),
        KeyAction::Backspace => "backspace".into(),
        KeyAction::Enter => "enter".into(),
        KeyAction::Space => "space".into(),
        KeyAction::Layer(l) => format!("layer={l}"),
        KeyAction::NextLanguage => "lang".into(),
        KeyAction::Emoji => "emoji".into(),
        other => format!("{other:?}").to_lowercase(),
    }
}

fn action_icon(a: &KeyAction) -> Icon {
    match a {
        KeyAction::NextLanguage => Icon::Globe,
        KeyAction::Emoji => Icon::Emoji,
        KeyAction::Clipboard => Icon::Clipboard,
        KeyAction::Settings => Icon::Settings,
        KeyAction::Voice => Icon::Mic,
        KeyAction::Tab => Icon::Tab,
        KeyAction::Hide => Icon::Hide,
        KeyAction::OneHanded => Icon::OneHanded,
        KeyAction::Left => Icon::Left,
        KeyAction::Right => Icon::Right,
        KeyAction::Up => Icon::Up,
        KeyAction::Down => Icon::Down,
        KeyAction::Escape => Icon::Close,
        KeyAction::Home => Icon::Left,
        KeyAction::End => Icon::Right,
        _ => Icon::Keyboard,
    }
}

trait LettersLabel {
    fn letters_label(&self) -> String;
}

impl LettersLabel for Layout {
    /// "ABC" / "АБВ" style label for returning to the letters layer.
    fn letters_label(&self) -> String {
        let a = self.alphabet();
        if a.iter().any(|c| ('а'..='я').contains(c)) { "АБВ".into() } else { "ABC".into() }
    }
}

/// The language for speech recognition: the one the typing so far points
/// to, or `auto` while the enabled languages are about equally likely. Words
/// known in several dictionaries do not move the detector, and the speech
/// engine recognises the language better than an even guess.
fn voice_language(probs: Vec<(String, f32)>) -> String {
    const MARGIN: f32 = 0.15;
    let mut probs = probs;
    probs.sort_by(|a, b| b.1.total_cmp(&a.1));
    match probs.as_slice() {
        [] => "auto".into(),
        [(only, _)] => only.clone(),
        [(top, p), (_, q), ..] if p - q >= MARGIN => top.clone(),
        _ => "auto".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::voice_language;

    #[test]
    fn voice_language_needs_a_clear_lead() {
        let p = |v: &[(&str, f32)]| v.iter().map(|(l, p)| (l.to_string(), *p)).collect::<Vec<_>>();
        // English typed words that the German dictionary also knows: no lead.
        assert_eq!(voice_language(p(&[("en", 0.5), ("de", 0.5)])), "auto");
        assert_eq!(voice_language(p(&[("en", 0.55), ("de", 0.45)])), "auto");
        assert_eq!(voice_language(p(&[("en", 0.3), ("de", 0.7)])), "de");
        assert_eq!(voice_language(p(&[("ru", 1.0)])), "ru");
        assert_eq!(voice_language(Vec::new()), "auto");
    }

    use super::*;
    use glissando_core::layout::SymbolSet;
    use glissando_lang::engine::{Key, Settings};
    use glissando_lang::model::Language;
    use glissando_lang::user::UserModel;

    #[test]
    fn open_quick_menu_follows_changes_from_the_settings_app() {
        let mut kb = test_keyboard(&["en"]);
        kb.open_panel(PanelKind::Menu);
        let newer = Config { user_data_epoch: 4, ..kb.config.clone() };

        kb.set_config(newer, Vec::new());

        assert_eq!(kb.panel.as_ref().unwrap().config.user_data_epoch, 4);
    }

    #[test]
    fn glide_is_off_in_private_fields() {
        let mut kb = test_keyboard(&["en"]);
        assert!(kb.touch.config.swipe_enabled);

        kb.activate(FieldInfo { purpose: Purpose::Password, ..Default::default() });
        assert!(!kb.touch.config.swipe_enabled);
        kb.activate(FieldInfo { sensitive: true, ..Default::default() });
        assert!(!kb.touch.config.swipe_enabled);

        kb.activate(FieldInfo::default());
        assert!(kb.touch.config.swipe_enabled);
    }

    #[test]
    fn shift_follows_the_text_reported_with_an_activation() {
        let mut kb = test_keyboard(&["en"]);
        // A touch in the middle of a sentence activates the input method again.
        kb.activate(FieldInfo::default());
        assert_eq!(kb.shift, Shift::Once, "empty field so far");
        kb.surrounding("Hello wor", "ld", false, false);
        assert_eq!(kb.shift, Shift::Off);
        // Later reports keep a shift the user set.
        kb.set_shift(Shift::Once);
        kb.surrounding("Hello wor", "ld", false, true);
        assert_eq!(kb.shift, Shift::Once);
    }

    #[test]
    fn a_held_backspace_repeats_and_vibrates_once() {
        let mut kb = test_keyboard(&["en"]);
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        for t in (400..=2400).step_by(50) {
            kb.timer(t);
        }
        kb.touch_up(1, x, y, 2410);

        let actions = kb.take_actions();
        assert!(actions.iter().filter(|a| matches!(a, Action::Ops(_))).count() > 25);
        let haptics: Vec<_> = actions.iter().filter(|a| matches!(a, Action::Haptic(_))).collect();
        assert!(matches!(haptics[..], [Action::Haptic(Haptic::Key)]), "{} vibrations", haptics.len());
    }

    #[test]
    fn a_held_backspace_keeps_its_pace_in_private_fields() {
        let mut kb = test_keyboard(&["en"]);
        kb.activate(FieldInfo { purpose: Purpose::Password, ..Default::default() });
        kb.surrounding(&"secret ".repeat(20), "", false, true);
        kb.take_actions();
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        let ticks: Vec<u32> = (400..=2900).step_by(50).collect();
        // The press deletes a letter, and the first tick repeats the press.
        let expected = ticks.len();
        for t in ticks {
            kb.timer(t);
        }
        kb.touch_up(1, x, y, 2910);

        let ops: Vec<Op> = kb
            .take_actions()
            .into_iter()
            .filter_map(|a| if let Action::Ops(ops) = a { Some(ops) } else { None })
            .flatten()
            .collect();
        assert!(ops.iter().all(|op| *op == Op::Key(Key::Backspace)), "{ops:?}");
        assert_eq!(ops.len(), expected);
    }

    #[test]
    fn a_held_backspace_stops_when_a_password_field_shows_its_text() {
        let mut kb = test_keyboard(&["en"]);
        kb.activate(FieldInfo { purpose: Purpose::Password, ..Default::default() });
        kb.surrounding("correct horse", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        // Past the letters a hold deletes before it goes on to whole words.
        for t in (400..=1900).step_by(50) {
            kb.timer(t);
        }
        kb.activate(FieldInfo::default());
        kb.surrounding("correct horse", "", false, true);
        kb.take_actions();
        for t in (1950..=2900).step_by(50) {
            kb.timer(t);
        }
        kb.touch_up(1, x, y, 2910);

        assert!(!kb.take_actions().iter().any(|a| matches!(a, Action::Ops(_))));
    }

    #[test]
    fn another_key_ends_a_held_backspace() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("one two three four five", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        for t in (400..=700).step_by(50) {
            kb.timer(t);
        }
        // Enter may move the focus to the next field, and the client tells
        // us only after the next repeat could have reached it.
        let (ex, ey) = center(&kb, "{enter}");
        kb.touch_down(2, ex, ey, 710);
        kb.touch_up(2, ex, ey, 740);
        let actions = sent_to_the_app(&mut kb);
        assert!(!actions.is_empty(), "Enter is sent");
        for t in (750..=1600).step_by(50) {
            kb.timer(t);
        }
        kb.touch_up(1, x, y, 1610);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
    }

    #[test]
    fn a_slide_on_the_space_bar_ends_a_held_backspace() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("one two three four five", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        let deletes = |actions: &[Action]| {
            actions.iter().any(|a| {
                matches!(a, Action::Ops(ops) if ops.iter().any(|op| matches!(
                    op,
                    Op::DeleteBefore { .. } | Op::Key(Key::Backspace) | Op::Key(Key::BackspaceWord)
                )))
            })
        };
        for t in (400..=700).step_by(50) {
            kb.timer(t);
        }
        assert!(deletes(&sent_to_the_app(&mut kb)), "Backspace repeats");
        let (sx, sy) = center(&kb, "{space}");
        kb.touch_down(2, sx, sy, 710);
        kb.touch_motion(2, sx - 30.0, sy, 720);
        let slide = sent_to_the_app(&mut kb);
        assert!(slide.iter().any(|a| matches!(a, Action::Nav(_))), "the slide moves the cursor: {slide:?}");
        for t in (750..=1600).step_by(50) {
            kb.timer(t);
        }
        kb.touch_up(2, sx - 30.0, sy, 1605);
        kb.touch_up(1, x, y, 1610);

        let after = sent_to_the_app(&mut kb);
        assert!(!deletes(&after), "{after:?}");
    }

    #[test]
    fn a_backspace_tap_under_another_key_still_deletes() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("one two", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        let (ex, ey) = center(&kb, "e");
        kb.touch_down(1, x, y, 0);
        kb.touch_down(2, ex, ey, 40);
        kb.touch_up(2, ex, ey, 90);
        kb.touch_up(1, x, y, 150);

        let ops: Vec<Vec<Op>> = sent_to_the_app(&mut kb)
            .into_iter()
            .filter_map(|a| if let Action::Ops(ops) = a { Some(ops) } else { None })
            .collect();
        assert_eq!(ops, vec![vec![Op::Preedit("e".into())], vec![Op::Preedit(String::new())]]);
    }

    #[test]
    fn a_backspace_that_finishes_a_letter_by_rollover_still_deletes() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("one two", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        let (ex, ey) = center(&kb, "e");
        kb.touch_down(2, ex, ey, 0);
        kb.touch_down(1, x, y, 40);
        kb.touch_up(2, ex, ey, 90);
        kb.touch_up(1, x, y, 150);

        let ops: Vec<Vec<Op>> = sent_to_the_app(&mut kb)
            .into_iter()
            .filter_map(|a| if let Action::Ops(ops) = a { Some(ops) } else { None })
            .collect();
        assert_eq!(ops, vec![vec![Op::Preedit("e".into())], vec![Op::Preedit(String::new())]]);
        assert!(kb.pressed.is_empty());
    }

    #[test]
    fn the_delete_preview_shows_only_the_count_in_private_fields() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("correct horse", "", false, true);
        kb.handle_events(vec![TouchEvent::DeletePreview { words: 1 }]);
        assert_eq!(kb.delete_preview.as_deref(), Some("⌫ horse"));

        kb.activate(FieldInfo { purpose: Purpose::Password, ..Default::default() });
        kb.surrounding("correct horse", "", false, true);
        kb.handle_events(vec![TouchEvent::DeletePreview { words: 1 }]);
        assert_eq!(kb.delete_preview.as_deref(), Some("⌫ × 1"));
    }

    /// A keyboard searching for an emoji while the field behind has text.
    fn searching_keyboard(query: &str) -> Keyboard {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("correct horse", "", false, true);
        kb.emoji_search = Some(query.to_string());
        kb.take_actions();
        kb
    }

    fn sent_to_the_app(kb: &mut Keyboard) -> Vec<Action> {
        kb.take_actions().into_iter().filter(|a| !matches!(a, Action::Haptic(_))).collect()
    }

    #[test]
    fn a_held_backspace_clears_only_the_emoji_query() {
        let mut kb = searching_keyboard("cat");
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        // Long enough to go on to whole words.
        for t in (400..=2900).step_by(50) {
            kb.timer(t);
        }
        kb.touch_up(1, x, y, 2910);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
        assert_eq!(kb.emoji_search.as_deref(), Some(""), "the search stays open for another query");
    }

    #[test]
    fn a_backspace_that_closes_the_search_does_not_go_on_into_the_field() {
        let mut kb = searching_keyboard("");
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        for t in (400..=2900).step_by(50) {
            kb.timer(t);
        }
        kb.touch_up(1, x, y, 2910);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
        assert_eq!(kb.emoji_search, None);
        assert!(kb.panel.is_some(), "back in the emoji panel");
    }

    #[test]
    fn closing_the_search_with_another_finger_stops_a_held_backspace() {
        let mut kb = searching_keyboard("cat");
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        kb.timer(400);
        let (ex, ey) = center(&kb, "{enter}");
        kb.touch_down(2, ex, ey, 410);
        kb.touch_up(2, ex, ey, 440);
        assert_eq!(kb.emoji_search, None);
        for t in (450..=2900).step_by(50) {
            kb.timer(t);
        }
        kb.touch_up(1, x, y, 2910);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
    }

    #[test]
    fn two_held_backspaces_that_close_the_search_spare_the_field() {
        let mut kb = searching_keyboard("");
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        kb.touch_down(2, x, y, 30);
        // One late wakeup reports both fingers at once.
        kb.timer(500);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
        assert_eq!(kb.emoji_search, None);
    }

    #[test]
    fn a_letter_from_a_popup_goes_into_the_emoji_query() {
        let mut kb = searching_keyboard("caf");
        let (x, y) = center(&kb, "e");
        kb.touch_down(1, x, y, 0);
        kb.timer(400);
        let p = kb.popup.as_ref().expect("long press opens the popup");
        let Some(PopupItem::Text(letter)) = p.popup.selected.map(|i| p.items[i].clone()) else { panic!("no letter") };
        kb.touch_up(1, x, y, 450);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
        assert_eq!(kb.emoji_search, Some(format!("caf{}", letter.to_lowercase())));
    }

    #[test]
    fn closing_the_search_keeps_the_other_fingers() {
        let mut kb = searching_keyboard("cat");
        let (ex, ey) = center(&kb, "{enter}");
        let (hx, hy) = center(&kb, "h");
        kb.touch_down(1, ex, ey, 0);
        kb.touch_down(2, hx, hy, 50);
        kb.touch_up(1, ex, ey, 80);
        assert_eq!(kb.emoji_search, None);
        kb.touch_up(2, hx, hy, 120);
        assert!(!sent_to_the_app(&mut kb).is_empty(), "the letter is typed");

        let mut kb = searching_keyboard("cat");
        let (sx, sy) = center(&kb, "{shift}");
        kb.touch_down(1, sx, sy, 0);
        assert_eq!(kb.shift, Shift::Once);
        kb.touch_down(2, ex, ey, 50);
        kb.touch_up(2, ex, ey, 80);
        kb.touch_up(1, sx, sy, 120);
        assert_eq!(kb.shift, Shift::Off, "a held shift ends with its finger");
    }

    #[test]
    fn sliding_from_backspace_deletes_words_of_the_emoji_query() {
        let mut kb = searching_keyboard("red big cat");
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        kb.touch_motion(1, x - 20.0, y, 10);
        assert_eq!(kb.delete_preview.as_deref(), Some("⌫ cat"));
        kb.touch_motion(1, x - 57.0, y, 20);
        assert_eq!(kb.delete_preview.as_deref(), Some("⌫ big cat"));
        kb.touch_up(1, x - 57.0, y, 30);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
        assert_eq!(kb.emoji_search.as_deref(), Some("red "));
        assert_eq!(kb.delete_preview, None);
    }

    #[test]
    fn opening_the_search_ends_a_slide_that_began_before_it() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("correct horse", "", false, true);
        let (ex, ey) = center(&kb, "{emoji}");
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, ex, ey, 0);
        kb.touch_down(2, x, y, 10);
        kb.touch_motion(2, x - 20.0, y, 20);
        assert_eq!(kb.delete_preview.as_deref(), Some("⌫ horse"));
        kb.touch_up(1, ex, ey, 30);
        assert!(kb.panel.is_some(), "the emoji panel opens");
        kb.take_actions();
        kb.panel_hit(PanelHit::Search);
        assert_eq!(kb.delete_preview, None);
        if let Some(q) = &mut kb.emoji_search {
            q.push_str("cat");
        }
        kb.touch_up(2, x - 20.0, y, 40);

        assert_eq!(sent_to_the_app(&mut kb), vec![]);
        assert_eq!(kb.emoji_search.as_deref(), Some("cat"));
    }

    #[test]
    fn a_field_that_turns_private_during_a_slide_hides_the_delete_preview() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("correct horse", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        kb.touch_motion(1, x - 20.0, y, 10);
        assert_eq!(kb.delete_preview.as_deref(), Some("⌫ horse"));
        kb.take_actions();

        kb.activate(FieldInfo { purpose: Purpose::Password, ..Default::default() });
        assert_eq!(kb.delete_preview, None);

        // The slide is over: nothing is deleted in the new field.
        kb.touch_motion(1, x - 57.0, y, 20);
        kb.touch_up(1, x - 57.0, y, 30);
        assert_eq!(kb.delete_preview, None);
        assert!(!kb.take_actions().iter().any(|a| matches!(a, Action::Ops(_))));
    }

    #[test]
    fn a_layout_change_during_a_slide_hides_the_delete_preview() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("correct horse", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        kb.touch_motion(1, x - 20.0, y, 10);
        kb.resize(720.0, true);
        assert_eq!(kb.delete_preview, None);
    }

    #[test]
    fn an_activation_keeps_other_strip_messages() {
        let mut kb = test_keyboard(&["en"]);
        let message = Some((crate::i18n::tr("voice-silent").to_string(), true));
        // A held key is released, but it has no preview to clear.
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        kb.strip_message = message.clone();
        kb.activate(FieldInfo { purpose: Purpose::Password, ..Default::default() });
        assert_eq!(kb.strip_message, message);
    }

    #[test]
    fn a_slide_cut_short_keeps_a_message_that_came_meanwhile() {
        let mut kb = test_keyboard(&["en"]);
        kb.surrounding("correct horse", "", false, true);
        let (x, y) = center(&kb, "{backspace}");
        kb.touch_down(1, x, y, 0);
        kb.touch_motion(1, x - 20.0, y, 10);
        kb.voice_event("error No microphone");
        let message = Some(("No microphone".to_string(), true));
        assert_eq!(kb.view(20).strip.message, Some(("⌫ horse".to_string(), true)));
        kb.activate(FieldInfo { purpose: Purpose::Password, ..Default::default() });
        assert_eq!(kb.view(30).strip.message, message);
    }

    #[test]
    fn the_delete_preview_of_a_selection_names_no_words() {
        for purpose in [Purpose::Normal, Purpose::Password] {
            let mut kb = test_keyboard(&["en"]);
            kb.activate(FieldInfo { purpose, ..Default::default() });
            kb.surrounding("correct horse", "", true, true);
            kb.handle_events(vec![TouchEvent::DeletePreview { words: 2 }]);
            assert_eq!(kb.delete_preview.as_deref(), Some("⌫"), "{purpose:?}");
        }
    }

    pub fn test_keyboard(layouts: &[&str]) -> Keyboard {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/layouts");
        let sym = SymbolSet::parse(&std::fs::read_to_string(format!("{dir}/symbols.toml")).unwrap()).unwrap();
        let ls: Vec<Layout> = layouts
            .iter()
            .map(|id| Layout::parse(&std::fs::read_to_string(format!("{dir}/{id}.toml")).unwrap(), &sym).unwrap())
            .collect();
        let langs = layouts.iter().map(|l| Language::new(l, None, UserModel::in_memory())).collect();
        let engine = Engine::new(langs, Settings::default());
        let mut kb = Keyboard::new(Config::default(), ls, engine);
        kb.resize(360.0, false);
        kb.activate(FieldInfo::default());
        kb.take_actions();
        kb
    }

    fn center(kb: &Keyboard, name: &str) -> (f32, f32) {
        let i = kb
            .keys
            .iter()
            .position(|k| match &k.def.action {
                KeyAction::Text(t) => t == name,
                a => format!("{{{}}}", action_name(a)) == name,
            })
            .unwrap_or_else(|| panic!("no key {name}"));
        kb.geom.keys[i].visual.center()
    }

    #[test]
    fn space_scrub_sends_arrows() {
        let mut kb = test_keyboard(&["en"]);
        let mut t = 100;
        for k in ["a", "b", "{space}", "c", "d", "{space}"] {
            let (x, y) = center(&kb, k);
            kb.touch_down(9, x, y, t);
            kb.touch_up(9, x, y, t + 40);
            t += 200;
        }
        kb.take_actions();
        let (x, y) = center(&kb, "{space}");
        kb.touch_down(1, x, y, 1000);
        for i in 1..=10 {
            kb.touch_motion(1, x - 6.0 * i as f32, y, 1000 + i * 10);
        }
        kb.touch_up(1, x - 60.0, y, 1200);
        let navs = kb.take_actions().into_iter().filter(|a| matches!(a, Action::Nav(NavKey::Left))).count();
        assert!(navs >= 3, "{navs}");
    }

    #[test]
    fn voice_without_text_says_so() {
        let mut kb = test_keyboard(&["en"]);
        kb.start_voice();
        kb.voice_event("listening");
        kb.voice_event("text ");
        assert_eq!(kb.voice, None);
        assert_eq!(kb.strip_message, Some((crate::i18n::tr("voice-nothing").to_string(), true)));
        kb.start_voice();
        kb.voice_event("silent");
        assert_eq!(kb.voice, None);
        assert_eq!(kb.strip_message, Some((crate::i18n::tr("voice-silent").to_string(), true)));
        // A cancelled recording stays quiet.
        kb.strip_message = None;
        kb.start_voice();
        kb.strip_tap(StripTap::VoiceCancel);
        kb.voice_event("text ");
        assert_eq!(kb.strip_message, None);
    }

    #[test]
    fn trail_fade_ends_when_the_clock_wraps() {
        let mut kb = test_keyboard(&["en"]);
        kb.trail_fade_from = Some(u32::MAX - 100);
        assert!(kb.animating(u32::MAX - 50));
        assert!(kb.animating(150), "wrapped, 251 ms after the glide");
        assert!(!kb.animating(250));

        // A finished fade is forgotten, so the next wrap does not start it again.
        kb.view(250);
        assert_eq!(kb.trail_fade_from, None);
        assert!(!kb.animating(u32::MAX - 50));
    }

    #[test]
    fn touches_in_private_fields_are_not_loggable() {
        let mut kb = test_keyboard(&["en"]);
        assert!(kb.input_loggable());
        kb.activate(FieldInfo { purpose: Purpose::Password, ..FieldInfo::default() });
        assert!(!kb.input_loggable());
        kb.activate(FieldInfo { sensitive: true, ..FieldInfo::default() });
        assert!(!kb.input_loggable());
    }

    pub fn tap(kb: &mut Keyboard, name: &str, t: u32) -> Vec<Action> {
        let (x, y) = center(kb, name);
        kb.touch_down(1, x, y, t);
        kb.touch_up(1, x, y, t + 40);
        kb.take_actions()
    }

    #[test]
    fn terminal_keys_send_chords() {
        let mut kb = test_keyboard(&["en"]);
        let has = |kb: &Keyboard, a: KeyAction| kb.keys.iter().any(|k| k.def.action == a);
        assert!(!has(&kb, KeyAction::Ctrl), "no terminal row in normal fields");
        kb.activate(FieldInfo { purpose: Purpose::Terminal, ..Default::default() });
        kb.take_actions();
        for a in [KeyAction::Escape, KeyAction::Tab, KeyAction::Ctrl, KeyAction::Alt, KeyAction::Left, KeyAction::Up] {
            assert!(has(&kb, a.clone()), "{a:?}");
        }
        assert!(tap(&mut kb, "{escape}", 100).contains(&Action::Nav(NavKey::Escape)));
        tap(&mut kb, "{ctrl}", 200);
        let ctrl = kb.keys.iter().position(|k| k.def.action == KeyAction::Ctrl).unwrap();
        assert_eq!(kb.view(300).keys[ctrl].style, KeyStyle::Latched);
        let acts = tap(&mut kb, "c", 400);
        assert!(acts.contains(&Action::Chord(ChordKey::Char('c'), Mods { ctrl: true, alt: false })), "{acts:?}");
        assert_eq!(kb.view(500).keys[ctrl].style, KeyStyle::Function, "one-shot");
        tap(&mut kb, "{alt}", 600);
        let acts = tap(&mut kb, "{left}", 700);
        assert!(
            acts.contains(&Action::Chord(ChordKey::Nav(NavKey::Left), Mods { ctrl: false, alt: true })),
            "{acts:?}"
        );
        let acts = tap(&mut kb, "c", 800);
        assert!(acts.iter().any(|a| matches!(a, Action::Ops(_))), "typed normally again: {acts:?}");
    }
}

#[cfg(test)]
mod typing_tests {
    use super::tests::test_keyboard;
    use super::*;

    #[test]
    fn typing_hello_updates_preedit_every_key() {
        let mut kb = test_keyboard(&["en"]);
        crate::panels::init_emoji(
            crate::emoji::EmojiDb::load(std::path::Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../data/emoji/emoji.tsv"
            ))),
            crate::emoji::Recents::default(),
        );
        let mut last = String::new();
        let mut t = 100;
        for k in ["h", "e", "l", "l", "o"] {
            let i = kb.keys.iter().position(|x| x.def.action == KeyAction::Text(k.into())).unwrap();
            let (x, y) = kb.geom.keys[i].visual.center();
            kb.touch_down(1, x, y, t);
            kb.touch_up(1, x, y, t + 40);
            let _ = kb.view(t + 50);
            t += 200;
            for a in kb.take_actions() {
                if let Action::Ops(ops) = a {
                    for op in ops {
                        if let Op::Preedit(p) = op {
                            last = p;
                        }
                    }
                }
            }
        }
        assert_eq!(last, "Hello");
    }
}

/// Keys and pastes that change the client's text or cursor without the engine typing it.
#[cfg(test)]
mod client_edit_tests {
    use super::tests::{tap, test_keyboard};
    use super::*;
    use glissando_lang::engine::Key;

    /// A text field that follows the keyboard's actions.
    struct Client {
        before: String,
        after: String,
        preedit: String,
        /// Tells the keyboard its text after every change.
        reports: bool,
    }

    impl Client {
        fn new(kb: &mut Keyboard, reports: bool) -> Client {
            kb.activate(FieldInfo { multiline: true, ..FieldInfo::default() });
            let mut c = Client { before: String::new(), after: String::new(), preedit: String::new(), reports };
            c.follow(kb);
            c
        }

        fn follow(&mut self, kb: &mut Keyboard) {
            for a in kb.take_actions() {
                match a {
                    Action::Ops(ops) => ops.into_iter().for_each(|op| self.apply(op)),
                    Action::Nav(NavKey::Left) => {
                        if let Some(c) = self.before.pop() {
                            self.after.insert(0, c);
                        }
                    }
                    // To the end of the line above.
                    Action::Nav(NavKey::Up) => {
                        if let Some(i) = self.before.rfind('\n') {
                            self.after.insert_str(0, &self.before.split_off(i));
                        }
                    }
                    Action::Chord(ChordKey::Backspace, Mods { ctrl: true, alt: false }) => {
                        self.apply(Op::Key(Key::BackspaceWord))
                    }
                    Action::Nav(_) | Action::Chord(..) => panic!("not modelled: {a:?}"),
                    _ => {}
                }
            }
            if self.reports {
                kb.surrounding(&self.before, &self.after, false, true);
            }
        }

        fn apply(&mut self, op: Op) {
            match op {
                Op::Commit(s) => {
                    self.preedit.clear();
                    self.before.push_str(&s);
                }
                Op::DeleteBefore { bytes, .. } => self.before.truncate(self.before.len() - bytes),
                Op::Preedit(p) => self.preedit = p,
                Op::Key(Key::Backspace) => {
                    self.before.pop();
                }
                Op::Key(Key::BackspaceWord) => {
                    let keep = self.before.trim_end().trim_end_matches(|c: char| !c.is_whitespace()).len();
                    self.before.truncate(keep);
                }
                Op::Key(Key::Enter) => self.before.push('\n'),
            }
        }

        fn tap(&mut self, kb: &mut Keyboard, key: &str) {
            let t = kb.now + 1000;
            let actions = tap(kb, key, t);
            kb.actions.extend(actions);
            self.follow(kb);
        }

        fn type_str(&mut self, kb: &mut Keyboard, s: &str) {
            for c in s.chars() {
                match c {
                    ' ' => self.tap(kb, "{space}"),
                    '\n' => self.tap(kb, "{enter}"),
                    c => self.tap(kb, &c.to_string()),
                }
            }
        }

        /// Slide on the space bar.
        fn slide(&mut self, kb: &mut Keyboard, dx: i32, dy: i32) {
            kb.handle_events(vec![TouchEvent::TrackpadStart]);
            self.follow(kb);
            kb.handle_events(vec![TouchEvent::CursorMove { dx, dy }, TouchEvent::CursorEnd]);
            self.follow(kb);
        }

        fn hit(&mut self, kb: &mut Keyboard, hit: PanelHit) {
            kb.panel_hit(hit);
            self.follow(kb);
        }

        fn text(&self) -> (String, &str) {
            (format!("{}{}", self.before, self.preedit), &self.after)
        }
    }

    /// Arrows and Ctrl in every field: the built-in layouts show them in
    /// terminals only, but a local layout can place them anywhere.
    fn keyboard_with_arrows() -> Keyboard {
        let mut kb = test_keyboard(&["en"]);
        let mut row = parse_row("{ctrl} {left} {up}").unwrap();
        row.iter_mut().for_each(|k| k.width = 2.0);
        let letters = kb.layouts[0].layers.get_mut("letters").unwrap();
        letters.rows.insert(0, RowDef { keys: row, height: 0.82 });
        kb.rebuild();
        kb
    }

    #[test]
    fn space_after_sliding_the_cursor_is_not_a_double_space() {
        for reports in [false, true] {
            let mut kb = test_keyboard(&["en"]);
            let mut c = Client::new(&mut kb, reports);
            c.type_str(&mut kb, "hello world ");
            c.slide(&mut kb, -1, 0);
            c.tap(&mut kb, "{space}");
            assert_eq!(c.text(), ("Hello world ".into(), " "), "reports: {reports}");
        }
    }

    #[test]
    fn space_after_sliding_to_another_line_is_not_a_double_space() {
        // The text before the cursor is the same as when "one" was typed.
        for reports in [false, true] {
            let mut kb = test_keyboard(&["en"]);
            let mut c = Client::new(&mut kb, reports);
            c.type_str(&mut kb, "one\ntwo ");
            c.slide(&mut kb, 0, -1);
            c.tap(&mut kb, "{space}");
            assert_eq!(c.text().0, "One ", "reports: {reports}");
        }
    }

    #[test]
    fn space_after_an_arrow_key_is_not_a_double_space() {
        for reports in [false, true] {
            let mut kb = keyboard_with_arrows();
            let mut c = Client::new(&mut kb, reports);
            c.type_str(&mut kb, "hello world ");
            c.tap(&mut kb, "{left}");
            c.tap(&mut kb, "{space}");
            assert_eq!(c.text(), ("Hello world ".into(), " "), "reports: {reports}");
        }
    }

    #[test]
    fn space_after_a_shortcut_is_not_a_double_space() {
        for reports in [false, true] {
            let mut kb = keyboard_with_arrows();
            let mut c = Client::new(&mut kb, reports);
            c.type_str(&mut kb, "hello world ");
            c.tap(&mut kb, "{ctrl}");
            c.tap(&mut kb, "{backspace}");
            assert_eq!(c.text().0, "Hello ");
            c.tap(&mut kb, "{space}");
            assert_eq!(c.text().0, "Hello  ", "reports: {reports}");
        }
    }

    #[test]
    fn keys_after_sliding_away_from_unanswered_typing_act_at_the_cursor() {
        for (key, expected) in [("{space}", "One "), ("{backspace}", "On")] {
            let mut kb = test_keyboard(&["en"]);
            let mut c = Client::new(&mut kb, true);
            c.type_str(&mut kb, "one\n");
            // The client falls behind until the cursor has moved.
            c.reports = false;
            c.type_str(&mut kb, "two ");
            kb.handle_events(vec![TouchEvent::TrackpadStart, TouchEvent::CursorMove { dx: 0, dy: -1 }]);
            c.reports = true;
            c.follow(&mut kb);
            c.tap(&mut kb, key);
            assert_eq!(c.text().0, expected, "{key}");
        }
    }

    #[test]
    fn a_late_report_after_a_cursor_key_does_not_turn_shift_on() {
        let mut kb = test_keyboard(&["en"]);
        let mut c = Client::new(&mut kb, true);
        c.type_str(&mut kb, "hi. ");
        // The client falls behind.
        c.reports = false;
        c.type_str(&mut kb, "bob");
        assert_eq!(c.text().0, "Hi. Bob");
        assert_eq!(kb.shift, Shift::Off);
        // The cursor is at the end of the text and stays there.
        kb.handle_events(vec![TouchEvent::TrackpadStart, TouchEvent::CursorMove { dx: 1, dy: 0 }]);
        kb.take_actions();
        kb.surrounding("Hi. ", "", false, true);
        assert_eq!(kb.shift, Shift::Off);
    }

    #[test]
    fn backspace_after_sliding_to_another_line_deletes_there() {
        let mut kb = test_keyboard(&["en"]);
        let mut c = Client::new(&mut kb, true);
        c.type_str(&mut kb, "one\nthree");
        c.slide(&mut kb, 0, -1);
        c.tap(&mut kb, "{backspace}");
        assert_eq!(c.text().0, "On");
    }

    #[test]
    fn space_after_a_paste_is_not_a_double_space() {
        for reports in [false, true] {
            let mut kb = test_keyboard(&["en"]);
            let mut c = Client::new(&mut kb, reports);
            c.type_str(&mut kb, "hello ");
            kb.open_panel(PanelKind::Clipboard);
            c.hit(&mut kb, PanelHit::Paste("foo".into()));
            kb.close_panel();
            c.tap(&mut kb, "{space}");
            assert_eq!(c.text().0, "Hello foo ", "reports: {reports}");
            c.tap(&mut kb, "{space}");
            assert_eq!(c.text().0, "Hello foo. ", "reports: {reports}");
        }
    }

    #[test]
    fn a_paste_from_the_panel_is_not_learned() {
        for reports in [false, true] {
            let mut kb = test_keyboard(&["en"]);
            let mut c = Client::new(&mut kb, reports);
            kb.open_panel(PanelKind::Clipboard);
            c.hit(&mut kb, PanelHit::Paste("swordfish".into()));
            kb.close_panel();
            c.type_str(&mut kb, " hello there ");
            assert_eq!(c.text().0, "swordfish hello there ", "reports: {reports}");
            let user = &kb.engine.langs[0].user;
            assert!(!user.words.contains_key("swordfish"), "reports: {reports}");
            let pairs: Vec<_> = user.bigrams.keys().map(|(a, b)| (a.as_str(), b.as_str())).collect();
            assert_eq!(pairs, [("hello", "there")], "reports: {reports}");
        }
    }

    #[test]
    fn a_letter_after_a_paste_is_not_a_capital() {
        for reports in [false, true] {
            let mut kb = test_keyboard(&["en"]);
            let mut c = Client::new(&mut kb, reports);
            assert_eq!(kb.shift, Shift::Once);
            kb.open_panel(PanelKind::Clipboard);
            c.hit(&mut kb, PanelHit::Paste("foo".into()));
            kb.close_panel();
            c.type_str(&mut kb, "b");
            assert_eq!(c.text().0, "foob", "reports: {reports}");
        }
    }

    #[test]
    fn double_space_survives_opening_a_panel() {
        for reports in [false, true] {
            let mut kb = test_keyboard(&["en"]);
            let mut c = Client::new(&mut kb, reports);
            c.type_str(&mut kb, "hello ");
            kb.open_panel(PanelKind::Clipboard);
            c.follow(&mut kb);
            kb.close_panel();
            c.tap(&mut kb, "{space}");
            assert_eq!(c.text().0, "Hello. ", "reports: {reports}");
        }
    }
}
