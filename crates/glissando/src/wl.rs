//! Wayland side: globals, the layer-shell surface, input-method-v2,
//! virtual-keyboard-v1, touch/pointer input, shm rendering and clipboard
//! monitoring. Everything runs on the glib main loop.

use crate::clipboard;
use crate::dbus::{self, Haptics, OskService};
use crate::keyboard::{Action, ChordKey, Haptic, Keyboard, Mods};
use crate::render::Renderer;
use crate::theme::Theme;
use crate::vk::{Keymap, MOD_ALT, MOD_CTRL, VkKey};
use glissando_config::{Config, ThemeMode};
use glissando_lang::engine::{FieldInfo, Key, Op, Purpose};
use std::cell::{Cell, RefCell};
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{ContentHint, ContentPurpose};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_misc::zwp_input_method_v2::client::{zwp_input_method_manager_v2, zwp_input_method_v2};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1, zwlr_foreign_toplevel_manager_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

/// glissando-trial always passes the variable on, empty unless it was set.
/// A surrounding-text report this soon after our last edit answers it. GTK
/// answers within about 20 ms on the FLX1s; a finger needs longer to reach
/// the text and move the cursor.
const REPLY_WINDOW: std::time::Duration = std::time::Duration::from_millis(150);

/// Repaints after each configure of the keyboard surface: `SETTLE_REPAINTS`
/// of them, `SETTLE_INTERVAL` apart.
///
/// Observed on the FLX1s (phoc 0.58, GTK 4.24, FuriOS Telephony): after the
/// keyboard was hidden and shown again, the app stayed full height under it
/// in 20 of 35 shows, although phoc had sent it the smaller size. Anything
/// that repainted the screen, such as a `grim` capture, made the app shrink
/// at once. One extra capture 150 ms after showing gave 0 stuck shows in 10,
/// and these repaints 0 in 50.
///
/// Presumed cause, not proven: phoc presents the app's resized frame only on
/// its next output repaint, and nothing else causes one while the keyboard is
/// idle.
const SETTLE_REPAINTS: u32 = 2;
const SETTLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);
/// Ticks after which a series gives up on repaints that could not run.
const SETTLE_TRIES: u32 = 4 * SETTLE_REPAINTS;

/// A one-shot series of repaints, see [`SETTLE_REPAINTS`]. Starting it again
/// replaces a running series.
#[derive(Default)]
struct Settle {
    source: Rc<Cell<Option<glib::SourceId>>>,
}

impl Settle {
    /// `repaint` returns whether it repainted. One that could not is tried
    /// again on the next tick, up to `SETTLE_TRIES` ticks in all.
    fn start(&mut self, mut repaint: impl FnMut() -> bool + 'static) {
        self.cancel();
        let slot = self.source.clone();
        let mut left = SETTLE_REPAINTS;
        let mut tries = SETTLE_TRIES;
        let id = glib::timeout_add_local(SETTLE_INTERVAL, move || {
            if repaint() {
                left -= 1;
            }
            tries -= 1;
            if left == 0 || tries == 0 {
                // The source ends with `Break`; it must not be removed again.
                slot.take();
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
        self.source.set(Some(id));
    }

    fn cancel(&mut self) {
        if let Some(id) = self.source.take() {
            id.remove();
        }
    }

    #[cfg(test)]
    fn running(&self) -> bool {
        let id = self.source.take();
        let running = id.is_some();
        self.source.set(id);
        running
    }
}

fn debug_flag(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

fn debug() -> bool {
    debug_flag(std::env::var_os("GLISSANDO_DEBUG").as_deref())
}

macro_rules! dlog {
    ($($t:tt)*) => { if debug() { eprintln!("glissando: {}", format!($($t)*)); } };
}

/// The hints we know, and the bits we do not. One unknown bit makes the
/// bindings reject the whole value, and a field must not stop being private
/// because its app also set a newer hint.
fn split_hints(hint: WEnum<ContentHint>) -> (ContentHint, u32) {
    match hint {
        WEnum::Value(known) => (known, 0),
        WEnum::Unknown(raw) => (ContentHint::from_bits_truncate(raw), raw & !ContentHint::all().bits()),
    }
}

struct Buffer {
    wl: wl_buffer::WlBuffer,
    map: memmap2::MmapMut,
    w: i32,
    h: i32,
    busy: Arc<AtomicBool>,
}

struct ImState {
    active: bool,
    /// An `activate` event arrived since the last `done`. `starts_field`
    /// tells whether it starts a new field.
    activated: bool,
    /// That `activate` came while the field was active, with no `deactivate`
    /// in between.
    reactivated: bool,
    surrounding: Option<(String, u32, u32)>,
    hint: ContentHint,
    purpose: Option<ContentPurpose>,
}

impl Default for ImState {
    fn default() -> Self {
        ImState {
            active: false,
            activated: false,
            reactivated: false,
            surrounding: None,
            hint: ContentHint::empty(),
            purpose: None,
        }
    }
}

impl ImState {
    fn activate(&mut self) {
        // A second `activate` in one batch does not undo a `deactivate` before
        // the first.
        let reactivated = self.active && (!self.activated || self.reactivated);
        // Activation resets the double-buffered text input state.
        *self = ImState { active: true, activated: true, reactivated, ..Default::default() };
    }

    /// Take the state a `done` applies. Content type persists until the next
    /// `activate`.
    fn apply(&mut self) -> ImState {
        let p = std::mem::take(self);
        *self = ImState { active: p.active, hint: p.hint, purpose: p.purpose, ..Default::default() };
        p
    }

    /// Does this state start a new field after `current`? `answers_key` when
    /// it arrived right after a key that stays in its field.
    ///
    /// Not every `activate` does: phoc turns text-input-v3's
    /// `show_input_panel` into one that repeats the field's last state, and
    /// Telegram (Qt 6) asks for that after every Backspace or arrow key.
    /// Taking it for a new field would release a held Backspace after its
    /// first deletion and leave the symbols layer. GTK sends the same after a
    /// touch that moved the cursor, which must start afresh. The two look
    /// alike, so only one that comes right after a key is let through.
    fn starts_field(&self, current: &ImState, answers_key: bool) -> bool {
        let repeats = self.reactivated
            && current.active
            && self.hint == current.hint
            && self.purpose == current.purpose
            && self.surrounding == current.surrounding;
        self.active && (self.activated || !current.active) && !(answers_key && repeats)
    }
}

/// When we last sent keys to the client, to tell its answer to a key from a
/// new field.
#[derive(Default)]
struct KeysSent {
    /// A key that edits or moves within its field.
    in_field: Option<std::time::Instant>,
    /// Any other key, such as Enter or Tab: it may move the focus.
    other: Option<std::time::Instant>,
}

impl KeysSent {
    /// `key` is `None` for a character sent with modifiers.
    fn sent(&mut self, key: Option<VkKey>, mods: u32, now: std::time::Instant) {
        use VkKey::*;
        let in_field =
            mods & MOD_ALT == 0 && matches!(key, Some(BackSpace | Delete | Left | Right | Up | Down | Home | End));
        if in_field {
            self.in_field = Some(now);
        } else {
            self.other = Some(now);
        }
    }

    /// Would an event at `now` answer a key that stays in its field? Every
    /// repeat of a held key counts as a key of its own.
    fn answered_in_field(&self, now: std::time::Instant) -> bool {
        let recent = |t: Option<std::time::Instant>| t.is_some_and(|t| now.duration_since(t) < REPLY_WINDOW);
        recent(self.in_field) && !recent(self.other)
    }
}

/// A window as seen through wlr-foreign-toplevel (pending values until `done`).
struct Toplevel {
    handle: zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    app_id: String,
    activated: bool,
    pending_app_id: Option<String>,
    pending_activated: Option<bool>,
}

struct SurfaceState {
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    viewport: Option<wp_viewport::WpViewport>,
    _fractional: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    configured: bool,
    width: u32,
    height: u32,
    /// Fractional scale in 1/120 units, 0 when unknown.
    scale120: u32,
    int_scale: i32,
    /// The frame callback of the last commit. Only its `done` starts the
    /// next frame, so there is never more than one chain of frames.
    frame_cb: Option<wl_callback::WlCallback>,
    buffers: Vec<Buffer>,
}

pub struct App {
    conn: Connection,
    qh: QueueHandle<App>,
    me: Weak<RefCell<App>>,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    viewporter: Option<wp_viewporter::WpViewporter>,
    fractional: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    _seat: Option<wl_seat::WlSeat>,
    touch: Option<wl_touch::WlTouch>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_pos: (f32, f32),
    pointer_down: bool,
    touch_pos: Vec<(u32, f32, f32)>,
    im: Option<zwp_input_method_v2::ZwpInputMethodV2>,
    im_pending: ImState,
    im_current: ImState,
    im_serial: u32,
    last_preedit: String,
    /// Serial of the last input-method commit and how many commits used it.
    im_commit_serial: u32,
    im_commits_at_serial: u32,
    /// When we last sent text, a deletion or a key to the client. A report
    /// that follows soon after answers it.
    last_edit_sent: Option<std::time::Instant>,
    keys_sent: KeysSent,
    vk: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    keymap: Keymap,
    keymap_sent: u64,
    data_device: Option<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1>,
    _data_control: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    outputs: Vec<(wl_output::WlOutput, i32)>,
    _toplevel_manager: Option<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1>,
    toplevels: Vec<Toplevel>,
    /// app_id of the focused window, when the compositor tells us.
    active_app: Option<String>,
    surface: Option<SurfaceState>,
    pub kb: Keyboard,
    renderer: Renderer,
    theme: Theme,
    start: Instant,
    dirty: bool,
    settle: Settle,
    timer: Option<glib::SourceId>,
    anim: Option<glib::SourceId>,
    prewarm: Option<glib::SourceId>,
    user_hidden: bool,
    forced_visible: bool,
    osk: Option<Rc<OskService>>,
    haptics: Haptics,
    auto_show: bool,
    /// The settings `kb.config` was based on, to tell what the quick menu
    /// changed from what another process wrote to the file.
    saved_config: Config,
    /// Keeps the desktop settings being followed alive.
    _desktop_settings: Vec<gio::Settings>,
    dump_geometry: Option<std::path::PathBuf>,
    last_geometry: String,
    save_timer: Option<glib::SourceId>,
    pub quit: bool,
    frames: u64,
    /// Buffer size at which cairo last failed, so the error is logged once
    /// rather than on every frame.
    cairo_failed: Option<(i32, i32)>,
    voice: Option<(std::process::Child, std::process::ChildStdin)>,
}

/// Path of a helper binary installed next to the keyboard (or in PATH).
fn helper(name: &str) -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .filter(|p| p.exists())
        .unwrap_or_else(|| name.into())
}

pub fn voice_available() -> bool {
    std::process::Command::new(helper("glissando-voice"))
        .arg("--check")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn auto_show_wanted() -> bool {
    std::env::var_os("GLISSANDO_AUTOSHOW").is_some() || dbus::osk_enabled()
}

pub struct Options {
    pub replace: bool,
    pub show: bool,
    pub dump_geometry: Option<std::path::PathBuf>,
    pub no_dbus: bool,
}

impl App {
    pub fn now(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn theme_for(config: &Config) -> Theme {
        let dark = match config.theme {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => dbus::prefers_dark(),
        };
        let t = if dark { Theme::dark() } else { Theme::light() };
        if config.key_borders { t.with_borders() } else { t }
    }

    /// Write what the quick menu changed. A failed write is tried again the
    /// next time the file changes, for example once a typo in it is fixed.
    pub fn save_config_changes(&mut self) {
        if self.kb.config == self.saved_config {
            return;
        }
        match Config::save_changes(&self.saved_config, &self.kb.config) {
            Ok(()) => self.saved_config = self.kb.config.clone(),
            Err(e) => eprintln!("glissando: saving config failed: {e}"),
        }
    }

    pub fn apply_config(&mut self, config: Config, layouts: Vec<glissando_core::layout::Layout>) {
        self.saved_config = config.clone();
        self.theme = Self::theme_for(&config);
        self.renderer.set_font(&config.font);
        self.haptics.enabled = config.haptics;
        self.haptics.strength = config.haptic_strength as f64;
        self.haptics.ms = config.haptic_ms;
        clipboard::HISTORY.with(|h| {
            h.borrow_mut().configure(
                config.clipboard_history,
                config.clipboard_hours,
                Some(glissando_config::state_dir().join("pinned-clips")),
            )
        });
        self.kb.engine.settings = crate::engine_settings(&config);
        self.kb.set_config(config, layouts);
        self.after_input();
    }

    // ---- visibility ----------------------------------------------------------

    fn want_visible(&self) -> bool {
        self.forced_visible || (self.im_current.active && self.auto_show && !self.user_hidden && !self.app_blocked())
    }

    /// The focused app is on the user's list of apps where the keyboard
    /// opens only on request (e.g. a calculator with its own keypad).
    fn app_blocked(&self) -> bool {
        self.active_app.as_deref().map(|a| self.kb.config.auto_show_blocked(a)).unwrap_or(false)
    }

    /// `screen-keyboard-enabled` changed. It only governs showing on focus: an
    /// explicit `SetVisible` from Phosh's home bar still works, as at startup.
    fn osk_enabled_changed(&mut self) {
        self.auto_show = auto_show_wanted();
        dlog!("auto show {}", self.auto_show);
        self.update_visibility();
        self.flush();
    }

    /// The system colour scheme changed. A theme chosen in the settings stays.
    fn color_scheme_changed(&mut self) {
        if self.kb.config.theme != ThemeMode::System {
            return;
        }
        self.theme = Self::theme_for(&self.kb.config);
        dlog!("system theme {}", if self.theme.dark { "dark" } else { "light" });
        self.after_input();
        self.flush();
    }

    fn toplevels_changed(&mut self) {
        let active = self.toplevels.iter().find(|t| t.activated).map(|t| t.app_id.clone());
        if active != self.active_app {
            dlog!("active app {active:?}");
            self.active_app = active;
            self.update_visibility();
            self.flush();
        }
    }

    fn update_visibility(&mut self) {
        let want = self.want_visible();
        if want && self.surface.is_none() {
            self.create_surface();
        } else if !want && self.surface.is_some() {
            self.destroy_surface();
        }
        if let Some(osk) = &self.osk {
            osk.set_visible(want);
        }
    }

    pub fn set_visible_request(&mut self, v: bool) {
        dlog!("SetVisible({v})");
        if v {
            self.forced_visible = true;
            self.user_hidden = false;
            if !self.im_current.active {
                self.kb.set_fallback_mode();
            }
        } else {
            self.forced_visible = false;
            self.user_hidden = true;
        }
        self.update_visibility();
        self.flush();
    }

    fn create_surface(&mut self) {
        let surface = self.compositor.create_surface(&self.qh, ());
        let layer = self.layer_shell.get_layer_surface(
            &surface,
            self.outputs.first().map(|o| &o.0),
            zwlr_layer_shell_v1::Layer::Top,
            "osk".into(),
            &self.qh,
            (),
        );
        use zwlr_layer_surface_v1::Anchor;
        layer.set_anchor(Anchor::Bottom | Anchor::Left | Anchor::Right);
        let h = self.kb.desired_height() as u32;
        layer.set_size(0, h);
        layer.set_exclusive_zone(h as i32);
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        let viewport = self.viewporter.as_ref().map(|v| v.get_viewport(&surface, &self.qh, ()));
        let fractional = self.fractional.as_ref().map(|f| f.get_fractional_scale(&surface, &self.qh, ()));
        surface.commit();
        self.surface = Some(SurfaceState {
            surface,
            layer,
            viewport,
            _fractional: fractional,
            configured: false,
            width: 0,
            height: h,
            scale120: 0,
            int_scale: self.outputs.iter().map(|o| o.1).max().unwrap_or(1),
            frame_cb: None,
            buffers: Vec::new(),
        });
        dlog!("surface created, height {h}");
    }

    /// Repaint a few times after a configure, see [`SETTLE_REPAINTS`]. A
    /// repaint goes through `request_redraw`, so it waits for a pending frame
    /// callback instead of starting a second frame chain.
    fn start_settle(&mut self) {
        let me = self.me.clone();
        self.settle.start(move || {
            let Some(app) = me.upgrade() else { return true };
            let Ok(mut app) = app.try_borrow_mut() else {
                dlog!("settle repaint deferred: keyboard busy");
                return false;
            };
            app.request_redraw();
            app.flush();
            true
        });
    }

    fn destroy_surface(&mut self) {
        self.settle.cancel();
        if let Some(s) = self.surface.take() {
            for b in s.buffers {
                b.wl.destroy();
            }
            if let Some(v) = s.viewport {
                v.destroy();
            }
            s.layer.destroy();
            s.surface.destroy();
        }
        self.kb.cancel_touches();
        dlog!("surface destroyed");
    }

    fn update_height(&mut self) {
        let h = self.kb.desired_height() as u32;
        if let Some(s) = &mut self.surface
            && s.height != h
        {
            s.layer.set_size(0, h);
            s.layer.set_exclusive_zone(h as i32);
            s.surface.commit();
            s.height = h;
        }
        self.write_geometry();
    }

    fn write_geometry(&mut self) {
        if let Some(p) = &self.dump_geometry {
            let dump = self.kb.geometry_dump();
            if dump != self.last_geometry {
                let tmp = p.with_extension("tmp");
                if std::fs::write(&tmp, &dump).is_ok() {
                    let _ = std::fs::rename(&tmp, p);
                }
                self.last_geometry = dump;
            }
        }
    }

    // ---- rendering -----------------------------------------------------------

    pub fn request_redraw(&mut self) {
        self.dirty = true;
        let can = self.surface.as_ref().map(|s| s.configured && s.frame_cb.is_none()).unwrap_or(false);
        if can {
            self.draw();
        }
    }

    fn draw(&mut self) {
        let now = self.now();
        let view = self.kb.view(now);
        let Some(s) = &mut self.surface else { return };
        if !s.configured || s.width == 0 {
            return;
        }
        let (bw, bh, scale) = if s.scale120 > 0 && s.viewport.is_some() {
            let f = s.scale120 as f64 / 120.0;
            ((s.width as f64 * f).round() as i32, (s.height as f64 * f).round() as i32, f)
        } else {
            let f = s.int_scale.max(1);
            (s.width as i32 * f, s.height as i32 * f, f as f64)
        };
        // Drop buffers of the wrong size that the compositor no longer uses.
        s.buffers.retain(|b| {
            let keep = (b.w == bw && b.h == bh) || b.busy.load(Ordering::Acquire);
            if !keep {
                b.wl.destroy();
            }
            keep
        });
        let idx = match s.buffers.iter().position(|b| b.w == bw && b.h == bh && !b.busy.load(Ordering::Acquire)) {
            Some(i) => i,
            None => {
                if s.buffers.len() >= 4 {
                    // Everything is busy; try again on the next frame.
                    return;
                }
                let stride = bw * 4;
                let size = (stride * bh) as usize;
                let fd = match rustix::fs::memfd_create("glissando-buffer", rustix::fs::MemfdFlags::CLOEXEC) {
                    Ok(fd) => fd,
                    Err(e) => {
                        eprintln!("glissando: memfd_create: {e}");
                        return;
                    }
                };
                let file = std::fs::File::from(fd);
                if let Err(e) = file.set_len(size as u64) {
                    eprintln!("glissando: buffer size: {e}");
                    return;
                }
                let map = match unsafe { memmap2::MmapMut::map_mut(&file) } {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("glissando: mmap: {e}");
                        return;
                    }
                };
                let pool = self.shm.create_pool(file.as_fd(), size as i32, &self.qh, ());
                let busy = Arc::new(AtomicBool::new(false));
                let wl = pool.create_buffer(0, bw, bh, stride, wl_shm::Format::Argb8888, &self.qh, busy.clone());
                pool.destroy();
                s.buffers.push(Buffer { wl, map, w: bw, h: bh, busy });
                s.buffers.len() - 1
            }
        };
        let buf = &mut s.buffers[idx];
        {
            let stride = buf.w * 4;
            // SAFETY: the mapping outlives the cairo surface, which is dropped
            // before the buffer is handed to the compositor.
            let surf = unsafe {
                cairo::ImageSurface::create_for_data_unsafe(
                    buf.map.as_mut_ptr(),
                    cairo::Format::ARgb32,
                    buf.w,
                    buf.h,
                    stride,
                )
            };
            let surf = match surf {
                Ok(surf) => {
                    self.cairo_failed = None;
                    surf
                }
                Err(e) => {
                    // Committing the buffer would show an empty keyboard.
                    if self.cairo_failed != Some((bw, bh)) {
                        eprintln!("glissando: cairo surface {bw}x{bh}: {e}");
                        self.cairo_failed = Some((bw, bh));
                    }
                    return;
                }
            };
            let t0 = Instant::now();
            self.renderer.render(&surf, scale, &view, &self.theme);
            surf.finish();
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            self.frames += 1;
            if debug() && (self.frames <= 3 || ms > 12.0) {
                eprintln!("glissando: frame {} {bw}x{bh} scale {scale:.2}: {ms:.1} ms", self.frames);
            }
        }
        buf.busy.store(true, Ordering::Release);
        if let Some(vp) = &s.viewport {
            if s.scale120 > 0 {
                vp.set_destination(s.width as i32, s.height as i32);
                s.surface.set_buffer_scale(1);
            } else {
                vp.set_destination(-1, -1);
                s.surface.set_buffer_scale(s.int_scale.max(1));
            }
        } else {
            s.surface.set_buffer_scale(s.int_scale.max(1));
        }
        s.surface.attach(Some(&buf.wl), 0, 0);
        s.surface.damage_buffer(0, 0, bw, bh);
        s.frame_cb = Some(s.surface.frame(&self.qh, ()));
        s.surface.commit();
        self.dirty = false;
        if self.kb.animating(now) {
            self.dirty = true;
        }
        self.schedule_prewarm(bw, bh, scale);
    }

    /// While idle, render the key layer for the other shift state so that
    /// auto-capitalisation and shift taps never wait for a full redraw.
    fn schedule_prewarm(&mut self, bw: i32, bh: i32, scale: f64) {
        if self.prewarm.is_some() {
            return;
        }
        let me = self.me.clone();
        self.prewarm = Some(glib::idle_add_local_full(glib::Priority::LOW, move || {
            if let Some(app) = me.upgrade()
                && let Ok(mut app) = app.try_borrow_mut()
            {
                app.prewarm = None;
                if app.kb_busy() {
                    return glib::ControlFlow::Break;
                }
                let now = app.now();
                if let Some(v) = app.kb.alternate_view(now) {
                    let theme = app.theme.clone();
                    app.renderer.prewarm(bw, bh, scale, &v, &theme);
                }
            }
            glib::ControlFlow::Break
        }));
    }

    fn kb_busy(&self) -> bool {
        self.dirty || self.kb.animating(self.now()) || self.kb.next_deadline().is_some()
    }

    fn frame_done(&mut self, cb: &wl_callback::WlCallback) {
        match &mut self.surface {
            Some(s) if s.frame_cb.as_ref() == Some(cb) => s.frame_cb = None,
            // A callback replaced on configure, or one of a closed surface.
            _ => return,
        }
        if self.dirty {
            self.draw();
        }
        self.flush();
    }

    // ---- input method --------------------------------------------------------

    fn field_info(&self) -> FieldInfo {
        let h = self.im_current.hint;
        let purpose = match self.im_current.purpose {
            Some(ContentPurpose::Alpha) => Purpose::Alpha,
            Some(ContentPurpose::Digits) => Purpose::Digits,
            Some(ContentPurpose::Number) => Purpose::Number,
            Some(ContentPurpose::Phone) => Purpose::Phone,
            Some(ContentPurpose::Url) => Purpose::Url,
            Some(ContentPurpose::Email) => Purpose::Email,
            Some(ContentPurpose::Name) => Purpose::Name,
            Some(ContentPurpose::Password) => Purpose::Password,
            Some(ContentPurpose::Pin) => Purpose::Pin,
            Some(ContentPurpose::Date) => Purpose::Date,
            Some(ContentPurpose::Time) => Purpose::Time,
            Some(ContentPurpose::Datetime) => Purpose::Datetime,
            Some(ContentPurpose::Terminal) => Purpose::Terminal,
            _ => Purpose::Normal,
        };
        FieldInfo {
            purpose,
            sensitive: h.contains(ContentHint::SensitiveData) || h.contains(ContentHint::HiddenText),
            multiline: h.contains(ContentHint::Multiline),
            lowercase: h.contains(ContentHint::Lowercase),
            uppercase: h.contains(ContentHint::Uppercase),
            titlecase: h.contains(ContentHint::Titlecase),
            no_completion: false,
        }
    }

    fn im_done(&mut self) {
        self.im_serial = self.im_serial.wrapping_add(1);
        let reply = self.last_edit_sent.map(|t| t.elapsed() < REPLY_WINDOW).unwrap_or(false);
        dlog!("im done -> serial {}{}", self.im_serial, if reply { "" } else { " (unprompted)" });
        let was_active = self.im_current.active;
        let p = self.im_pending.apply();
        let answers_key = self.keys_sent.answered_in_field(std::time::Instant::now());
        let activated = p.starts_field(&self.im_current, answers_key);
        let shown_again = p.activated && p.active && !activated;
        let content_changed = p.hint != self.im_current.hint || p.purpose != self.im_current.purpose;
        self.im_current.active = p.active;
        self.im_current.hint = p.hint;
        self.im_current.purpose = p.purpose;
        if activated {
            dlog!("activate");
            self.keys_sent = KeysSent::default();
            self.user_hidden = false;
            self.last_preedit.clear();
            // A field that sends no surrounding text must not inherit the
            // previous field's (deletes would go by stale byte counts).
            self.im_current.surrounding = None;
            self.kb.activate(self.field_info());
        } else if !p.active && was_active {
            dlog!("deactivate");
            self.kb.deactivate();
            self.forced_visible = false;
        } else if p.active && content_changed {
            self.kb.activate(self.field_info());
        }
        // The text sent with an activation is the client's last report, and
        // GTK re-activates on every touch on the field after moving the
        // cursor without reporting it.
        let reply = reply && !activated;
        if let Some((text, cursor, anchor)) = p.surrounding {
            let c = (cursor as usize).min(text.len());
            if text.is_char_boundary(c) {
                self.kb.surrounding(&text[..c], &text[c..], anchor != cursor, reply);
            }
            self.im_current.surrounding = Some((text, cursor, anchor));
        } else if p.active && !reply {
            self.kb.client_changed();
        }
        if shown_again {
            dlog!("shown again");
            // Should this be GTK's after all, the cursor is not where the text
            // says, and neither this text nor a repetition of it may tell the
            // next Backspace what to delete. Only an answer to a later edit
            // may.
            self.kb.client_changed();
            self.last_edit_sent = None;
        }
        if p.active && !activated {
            self.resend_dropped_preedit();
        }
        self.update_visibility();
        self.after_input();
    }

    fn note_im_commit(&mut self) {
        if self.im_commit_serial == self.im_serial {
            self.im_commits_at_serial = self.im_commits_at_serial.saturating_add(1);
        } else {
            self.im_commit_serial = self.im_serial;
            self.im_commits_at_serial = 1;
        }
    }

    /// The compositor drops a commit whose serial is out of date. When several
    /// commits went out with one serial and a `done` followed, the later ones
    /// may have crossed that `done` and been dropped, leaving the field with an
    /// older preedit than `last_preedit`. Setting the same preedit again is
    /// harmless, so send it once more with the current serial. Committed text
    /// and deletions are not repeated: if they did arrive, repeating them would
    /// duplicate the edit, so a dropped commit that carried them stays lost.
    ///
    /// A single commit that crosses a `done` is not resent. The resend itself
    /// is such a commit, and resending it would answer every `done` with
    /// another commit and loop.
    fn resend_dropped_preedit(&mut self) {
        if self.im_commits_at_serial < 2 || self.im_commit_serial == self.im_serial || self.last_preedit.is_empty() {
            return;
        }
        let Some(im) = &self.im else { return };
        let len = self.last_preedit.len() as i32;
        im.set_preedit_string(self.last_preedit.clone(), len, len);
        im.commit(self.im_serial);
        dlog!("im commit serial {} (preedit {} bytes, resent)", self.im_serial, self.last_preedit.len());
        self.note_im_commit();
        self.last_edit_sent = Some(std::time::Instant::now());
    }

    fn send_vk_key(&mut self, key: VkKey, mods: u32) {
        let code = self.keymap.code(key);
        self.send_vk_code(code, mods);
        self.keys_sent.sent(Some(key), mods, std::time::Instant::now());
    }

    fn send_chord(&mut self, key: ChordKey, mods: Mods) {
        let mask = if mods.ctrl { MOD_CTRL } else { 0 } | if mods.alt { MOD_ALT } else { 0 };
        let key = match key {
            ChordKey::Char(c) => {
                let code = self.keymap.char_code(c).0;
                self.send_vk_code(code, mask);
                self.keys_sent.sent(None, mask, std::time::Instant::now());
                return;
            }
            ChordKey::Nav(k) => k.into(),
            ChordKey::Backspace => VkKey::BackSpace,
            ChordKey::Enter => VkKey::Return,
        };
        self.send_vk_key(key, mask);
    }

    fn send_vk_code(&mut self, code: u32, mods: u32) {
        if self.vk.is_none() {
            return;
        }
        self.ensure_keymap();
        let Some(vk) = self.vk.as_ref() else { return };
        let t = self.now();
        self.last_edit_sent = Some(std::time::Instant::now());
        if mods != 0 {
            vk.modifiers(mods, 0, 0, 0);
        }
        vk.key(t, code, 1);
        vk.key(t, code, 0);
        if mods != 0 {
            vk.modifiers(0, 0, 0, 0);
        }
    }

    fn ensure_keymap(&mut self) {
        if self.keymap_sent == self.keymap.generation + 1 {
            return;
        }
        let Some(vk) = &self.vk else { return };
        let text = self.keymap.text();
        let mut bytes = text.into_bytes();
        bytes.push(0);
        if let Ok(fd) = rustix::fs::memfd_create("glissando-keymap", rustix::fs::MemfdFlags::CLOEXEC) {
            let mut f = std::fs::File::from(fd);
            use std::io::Write;
            if f.write_all(&bytes).is_ok() {
                vk.keymap(1, f.as_fd(), bytes.len() as u32);
                self.keymap_sent = self.keymap.generation + 1;
            }
        }
    }

    fn type_via_vk(&mut self, text: &str) {
        for c in text.chars() {
            match c {
                '\n' => self.send_vk_key(VkKey::Return, 0),
                '\t' => self.send_vk_key(VkKey::Tab, 0),
                c => {
                    let (code, changed) = self.keymap.char_code(c);
                    if changed {
                        self.ensure_keymap();
                    }
                    if let Some(vk) = &self.vk {
                        let t = self.now();
                        vk.key(t, code, 1);
                        vk.key(t, code, 0);
                        self.last_edit_sent = Some(std::time::Instant::now());
                    }
                }
            }
        }
    }

    fn apply_ops(&mut self, ops: Vec<Op>) {
        let use_im = self.im_current.active && self.im.is_some();
        if !use_im {
            for op in ops {
                match op {
                    Op::Commit(s) => self.type_via_vk(&s),
                    Op::DeleteBefore { chars, .. } => {
                        for _ in 0..chars {
                            self.send_vk_key(VkKey::BackSpace, 0);
                        }
                    }
                    Op::Preedit(_) => {}
                    Op::Key(Key::Backspace) => self.send_vk_key(VkKey::BackSpace, 0),
                    Op::Key(Key::BackspaceWord) => self.send_vk_key(VkKey::BackSpace, MOD_CTRL),
                    Op::Key(Key::Enter) => self.send_vk_key(VkKey::Return, 0),
                }
            }
            return;
        }
        let mut commit = String::new();
        let mut delete: Option<usize> = None;
        let mut preedit: Option<String> = None;
        let flush = |app: &mut App, commit: &mut String, delete: &mut Option<usize>, preedit: &mut Option<String>| {
            let Some(im) = &app.im else { return };
            if commit.is_empty() && delete.is_none() && preedit.as_ref().map(|p| *p == app.last_preedit).unwrap_or(true)
            {
                *preedit = None;
                return;
            }
            if let Some(d) = delete.take() {
                im.delete_surrounding_text(d as u32, 0);
            }
            if !commit.is_empty() {
                im.commit_string(std::mem::take(commit));
            }
            let p = preedit.take().unwrap_or_default();
            if !p.is_empty() {
                let len = p.len() as i32;
                im.set_preedit_string(p.clone(), len, len);
            }
            dlog!("im commit serial {} (preedit {} bytes)", app.im_serial, p.len());
            app.last_preedit = p;
            im.commit(app.im_serial);
            app.note_im_commit();
            app.last_edit_sent = Some(std::time::Instant::now());
        };
        for op in ops {
            match op {
                Op::Commit(s) => {
                    if preedit.is_some() {
                        flush(self, &mut commit, &mut delete, &mut preedit);
                    }
                    commit.push_str(&s);
                }
                Op::DeleteBefore { chars, bytes } => {
                    if !commit.is_empty() || delete.is_some() || preedit.is_some() {
                        flush(self, &mut commit, &mut delete, &mut preedit);
                    }
                    if self.im_current.surrounding.is_some() {
                        delete = Some(bytes);
                    } else {
                        for _ in 0..chars {
                            self.send_vk_key(VkKey::BackSpace, 0);
                        }
                    }
                }
                Op::Preedit(p) => preedit = Some(p),
                Op::Key(k) => {
                    // Clear any visible preedit before raw key events.
                    if !self.last_preedit.is_empty() && preedit.is_none() {
                        preedit = Some(String::new());
                    }
                    flush(self, &mut commit, &mut delete, &mut preedit);
                    match k {
                        Key::Backspace => self.send_vk_key(VkKey::BackSpace, 0),
                        Key::BackspaceWord => self.send_vk_key(VkKey::BackSpace, MOD_CTRL),
                        Key::Enter => self.send_vk_key(VkKey::Return, 0),
                    }
                }
            }
        }
        flush(self, &mut commit, &mut delete, &mut preedit);
    }

    /// Process keyboard actions and schedule timers/redraws after any input.
    pub fn after_input(&mut self) {
        for a in self.kb.take_actions() {
            match a {
                Action::Ops(ops) => self.apply_ops(ops),
                Action::Nav(k) => {
                    dlog!("nav {k:?}");
                    self.send_vk_key(k.into(), 0)
                }
                Action::Chord(k, m) => {
                    // The key stays out of the log: it can be a typed letter.
                    dlog!("chord {m:?}");
                    self.send_chord(k, m)
                }
                Action::Haptic(h) => self.haptics.vibrate(match h {
                    Haptic::Key => 1.0,
                    Haptic::LongPress => 1.4,
                    Haptic::Tick => 0.5,
                }),
                Action::Hide => {
                    self.user_hidden = true;
                    self.forced_visible = false;
                    self.update_visibility();
                }
                Action::OpenSettings => {
                    let exe =
                        std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("glissando-settings")));
                    let cmd = exe.filter(|p| p.exists()).unwrap_or_else(|| "glissando-settings".into());
                    if let Err(e) = std::process::Command::new(cmd).env_remove("DESKTOP_AUTOSTART_ID").spawn() {
                        eprintln!("glissando: cannot start settings: {e}");
                    }
                    self.user_hidden = true;
                    self.update_visibility();
                }
                Action::DeleteUserFiles => {
                    let dir = glissando_config::data_dir().join("user");
                    if let Err(e) = std::fs::remove_dir_all(dir)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        eprintln!("glissando: deleting learned words failed: {e}");
                    }
                }
                Action::Resize => self.update_height(),
                Action::SaveConfig => {
                    self.save_config_changes();
                    self.theme = Self::theme_for(&self.kb.config);
                    self.update_height();
                }
                Action::Paste(text) => {
                    let ops = vec![Op::Commit(text)];
                    self.apply_ops(ops);
                }
                Action::VoiceStart(lang) => self.voice_start(&lang),
                Action::VoiceStop => self.voice_send("stop"),
                Action::VoiceCancel => {
                    self.voice_send("cancel");
                    if let Some((mut c, _)) = self.voice.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
            }
        }
        // Text reaches the application before we spend time drawing; a late
        // commit can carry a stale serial and be dropped by the compositor.
        self.flush();
        self.write_geometry();
        self.schedule_timer();
        self.schedule_save();
        self.request_redraw();
        if self.kb.animating(self.now()) {
            self.schedule_animation();
        }
        self.flush();
    }

    fn voice_send(&mut self, msg: &str) {
        if let Some((_, stdin)) = &mut self.voice {
            use std::io::Write;
            let _ = writeln!(stdin, "{msg}");
        }
    }

    fn voice_start(&mut self, lang: &str) {
        if let Some((mut c, _)) = self.voice.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let child = std::process::Command::new(helper("glissando-voice"))
            .env_remove("DESKTOP_AUTOSTART_ID")
            .args(["--lang", lang])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                self.kb.voice_event(&format!("error {e}"));
                return;
            }
        };
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let fd = stdout.as_raw_fd();
        let _ = rustix::fs::fcntl_setfl(&stdout, rustix::fs::OFlags::NONBLOCK);
        let mut file = std::fs::File::from(OwnedFd::from(stdout));
        let mut buf = String::new();
        let me = self.me.clone();
        glib_unix::unix_fd_add_local(fd, glib::IOCondition::IN | glib::IOCondition::HUP, move |_, _| {
            let mut chunk = [0u8; 4096];
            let mut eof = false;
            loop {
                match file.read(&mut chunk) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => buf.push_str(&String::from_utf8_lossy(&chunk[..n])),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
            let Some(app) = me.upgrade() else { return glib::ControlFlow::Break };
            let Ok(mut app) = app.try_borrow_mut() else { return glib::ControlFlow::Continue };
            while let Some(i) = buf.find('\n') {
                let line: String = buf.drain(..=i).collect();
                app.kb.voice_event(line.trim_end());
            }
            if eof {
                app.kb.voice_event("end");
                if let Some((mut c, _)) = app.voice.take() {
                    let _ = c.wait();
                }
            }
            app.after_input();
            if eof { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
        });
        self.voice = Some((child, stdin));
    }

    fn schedule_animation(&mut self) {
        if self.anim.is_some() {
            return;
        }
        let me = self.me.clone();
        self.anim = Some(glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
            let Some(app) = me.upgrade() else { return glib::ControlFlow::Break };
            let mut app = app.borrow_mut();
            let now = app.now();
            app.kb.timer(now);
            app.request_redraw();
            app.flush();
            if app.kb.animating(now) {
                glib::ControlFlow::Continue
            } else {
                app.anim = None;
                glib::ControlFlow::Break
            }
        }));
    }

    fn schedule_timer(&mut self) {
        if let Some(t) = self.timer.take() {
            t.remove();
        }
        let Some(deadline) = self.kb.next_deadline() else { return };
        let now = self.now();
        let delay = deadline.saturating_sub(now) as u64;
        let me = self.me.clone();
        self.timer = Some(glib::timeout_add_local_once(std::time::Duration::from_millis(delay), move || {
            if let Some(app) = me.upgrade() {
                let mut app = app.borrow_mut();
                app.timer = None;
                let now = app.now();
                app.kb.timer(now);
                app.after_input();
            }
        }));
    }

    fn schedule_save(&mut self) {
        if self.save_timer.is_some() || !self.kb.engine.user_data_dirty() {
            return;
        }
        let me = self.me.clone();
        self.save_timer = Some(glib::timeout_add_local_once(std::time::Duration::from_secs(20), move || {
            if let Some(app) = me.upgrade() {
                let mut app = app.borrow_mut();
                app.save_timer = None;
                app.kb.engine.save_user_data();
            }
        }));
    }

    pub fn flush(&self) {
        if let Err(e) = self.conn.flush() {
            dlog!("flush: {e}");
        }
    }

    pub fn shutdown(&mut self) {
        self.kb.engine.save_user_data();
        self.destroy_surface();
        self.flush();
    }

    fn read_clipboard(&mut self, offer: zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, mimes: Vec<String>) {
        let enabled = clipboard::HISTORY.with(|h| h.borrow().enabled);
        if !enabled {
            offer.destroy();
            return;
        }
        let sensitive =
            mimes.iter().any(|m| m.contains("passwordManagerHint") || m.contains("x-kde-passwordManagerHint"));
        let mime = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"]
            .iter()
            .find(|m| mimes.iter().any(|x| x == *m))
            .map(|m| m.to_string());
        let Some(mime) = mime else {
            offer.destroy();
            return;
        };
        if sensitive {
            offer.destroy();
            return;
        }
        let Ok((r, w)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
            offer.destroy();
            return;
        };
        offer.receive(mime, w.as_fd());
        drop(w);
        self.flush();
        offer.destroy();
        let _ = rustix::fs::fcntl_setfl(&r, rustix::fs::OFlags::NONBLOCK);
        let mut buf: Vec<u8> = Vec::new();
        let raw = r.as_raw_fd();
        let mut file = std::fs::File::from(r);
        glib_unix::unix_fd_add_local(raw, glib::IOCondition::IN | glib::IOCondition::HUP, move |_, cond| {
            let mut chunk = [0u8; 8192];
            loop {
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > 64 * 1024 {
                            return glib::ControlFlow::Break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if cond.contains(glib::IOCondition::HUP) {
                            break;
                        }
                        return glib::ControlFlow::Continue;
                    }
                    Err(_) => return glib::ControlFlow::Break,
                }
            }
            if let Ok(s) = String::from_utf8(std::mem::take(&mut buf)) {
                clipboard::HISTORY.with(|h| h.borrow_mut().add(&s, false));
            }
            glib::ControlFlow::Break
        });
    }
}

/// Connect, bind globals and start dispatching on the glib main loop.
pub fn run(opts: Options, config: Config, kb: Keyboard) -> Result<Rc<RefCell<App>>, String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect to Wayland: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor =
        globals.bind(&qh, 4..=6, ()).map_err(|e| format!("wl_compositor: {e}"))?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(|e| format!("wl_shm: {e}"))?;
    let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
        globals.bind(&qh, 1..=4, ()).map_err(|_| "compositor lacks wlr-layer-shell".to_string())?;
    let seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=7, ()).ok();
    let im_mgr: Option<zwp_input_method_manager_v2::ZwpInputMethodManagerV2> = globals.bind(&qh, 1..=1, ()).ok();
    let vk_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();
    let viewporter: Option<wp_viewporter::WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let fractional: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();
    let data_control: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1> =
        globals.bind(&qh, 1..=2, ()).ok();
    let toplevel_manager: Option<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1> =
        globals.bind(&qh, 1..=3, ()).ok();
    if toplevel_manager.is_none() {
        dlog!("no wlr-foreign-toplevel: apps are not told apart for automatic showing");
    }
    let mut outputs = Vec::new();
    for g in globals.contents().clone_list() {
        if g.interface == wl_output::WlOutput::interface().name {
            let o: wl_output::WlOutput = globals.registry().bind(g.name, g.version.min(4), &qh, ());
            outputs.push((o, 1));
        }
    }
    let Some(seat) = seat else { return Err("no wl_seat".into()) };
    let im = im_mgr.as_ref().map(|m| m.get_input_method(&seat, &qh, ()));
    if im.is_none() {
        eprintln!("glissando: compositor lacks input-method-v2; typing falls back to the virtual keyboard");
    }
    let vk = vk_mgr.as_ref().map(|m| m.create_virtual_keyboard(&seat, &qh, ()));
    let data_device = data_control.as_ref().map(|m| m.get_data_device(&seat, &qh, ()));
    let theme = App::theme_for(&config);
    let mut haptics = Haptics::new();
    haptics.enabled = config.haptics;
    haptics.strength = config.haptic_strength as f64;
    haptics.ms = config.haptic_ms;
    clipboard::HISTORY.with(|h| {
        h.borrow_mut().configure(
            config.clipboard_history,
            config.clipboard_hours,
            Some(glissando_config::state_dir().join("pinned-clips")),
        )
    });
    let app = Rc::new(RefCell::new(App {
        conn: conn.clone(),
        qh: qh.clone(),
        me: Weak::new(),
        compositor,
        shm,
        layer_shell,
        viewporter,
        fractional,
        _seat: Some(seat),
        touch: None,
        pointer: None,
        pointer_pos: (0.0, 0.0),
        pointer_down: false,
        touch_pos: Vec::new(),
        im,
        im_pending: ImState::default(),
        im_current: ImState::default(),
        im_serial: 0,
        last_preedit: String::new(),
        im_commit_serial: 0,
        im_commits_at_serial: 0,
        last_edit_sent: None,
        keys_sent: KeysSent::default(),
        vk,
        keymap: Keymap::default(),
        keymap_sent: 0,
        data_device,
        _data_control: data_control,
        outputs,
        _toplevel_manager: toplevel_manager,
        toplevels: Vec::new(),
        active_app: None,
        surface: None,
        renderer: Renderer::new(&config.font),
        kb,
        theme,
        start: Instant::now(),
        dirty: true,
        settle: Settle::default(),
        timer: None,
        anim: None,
        prewarm: None,
        user_hidden: false,
        forced_visible: opts.show,
        osk: None,
        haptics,
        auto_show: auto_show_wanted(),
        saved_config: config.clone(),
        _desktop_settings: Vec::new(),
        dump_geometry: opts.dump_geometry.clone(),
        last_geometry: String::new(),
        save_timer: None,
        quit: false,
        frames: 0,
        cairo_failed: None,
        voice: None,
    }));
    app.borrow_mut().me = Rc::downgrade(&app);
    queue.roundtrip(&mut app.borrow_mut()).map_err(|e| e.to_string())?;
    if !opts.no_dbus {
        let w1 = Rc::downgrade(&app);
        let w2 = Rc::downgrade(&app);
        let w3 = Rc::downgrade(&app);
        let osk = OskService::start(
            opts.replace,
            move |v| {
                if let Some(a) = w1.upgrade()
                    && let Ok(mut a) = a.try_borrow_mut()
                {
                    a.set_visible_request(v);
                }
            },
            move || {
                eprintln!("glissando: lost sm.puri.OSK0 (replaced by another keyboard or no session bus)");
                if let Some(a) = w2.upgrade()
                    && let Ok(mut a) = a.try_borrow_mut()
                {
                    a.quit = true;
                }
            },
            // gnome-session's Stop goes through the same exit as a signal, so
            // the words learned since the last timed save are kept.
            move || {
                if let Some(a) = w3.upgrade()
                    && let Ok(mut a) = a.try_borrow_mut()
                {
                    a.quit = true;
                }
            },
        );
        app.borrow_mut().osk = Some(osk);
    }
    {
        let w = Rc::downgrade(&app);
        let watched = dbus::watch_osk_enabled(move || {
            if let Some(a) = w.upgrade()
                && let Ok(mut a) = a.try_borrow_mut()
            {
                a.osk_enabled_changed();
            }
        });
        app.borrow_mut()._desktop_settings.extend(watched);
        let w = Rc::downgrade(&app);
        let watched = dbus::watch_color_scheme(move || {
            if let Some(a) = w.upgrade()
                && let Ok(mut a) = a.try_borrow_mut()
            {
                a.color_scheme_changed();
            }
        });
        app.borrow_mut()._desktop_settings.extend(watched);
    }
    {
        let mut a = app.borrow_mut();
        if a.forced_visible {
            a.kb.set_fallback_mode();
        }
        a.update_visibility();
        a.flush();
    }
    {
        let w = Rc::downgrade(&app);
        glib::idle_add_local_full(glib::Priority::LOW, move || {
            if let Some(a) = w.upgrade()
                && let Ok(a) = a.try_borrow()
            {
                a.renderer.warm_fonts();
            }
            glib::ControlFlow::Break
        });
    }
    let queue = Rc::new(RefCell::new(queue));
    let fd = conn.backend().poll_fd().as_raw_fd();
    let app2 = app.clone();
    let conn2 = conn.clone();
    glib_unix::unix_fd_add_local(
        fd,
        glib::IOCondition::IN | glib::IOCondition::ERR | glib::IOCondition::HUP,
        move |_, cond| {
            let mut q = queue.borrow_mut();
            if let Some(guard) = q.prepare_read()
                && let Err(e) = guard.read()
                && !matches!(&e, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
            {
                eprintln!("glissando: Wayland connection error: {e}");
                app2.borrow_mut().quit = true;
                return glib::ControlFlow::Break;
            }
            let mut a = app2.borrow_mut();
            if let Err(e) = q.dispatch_pending(&mut a) {
                eprintln!("glissando: protocol error: {e}");
                a.quit = true;
                return glib::ControlFlow::Break;
            }
            let _ = conn2.flush();
            if cond.contains(glib::IOCondition::HUP) || cond.contains(glib::IOCondition::ERR) {
                a.quit = true;
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        },
    );
    Ok(app)
}

// ---- dispatch implementations ------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

macro_rules! ignore_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for App {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(
    wl_compositor::WlCompositor,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    zwlr_layer_shell_v1::ZwlrLayerShellV1,
    wp_viewporter::WpViewporter,
    wp_viewport::WpViewport,
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1
);

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for App {
    fn event(
        app: &mut Self,
        _: &wl_buffer::WlBuffer,
        e: wl_buffer::Event,
        busy: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = e {
            busy.store(false, Ordering::Release);
            if app.dirty {
                app.request_redraw();
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        app: &mut Self,
        cb: &wl_callback::WlCallback,
        e: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = e {
            app.frame_done(cb);
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(
        app: &mut Self,
        o: &wl_output::WlOutput,
        e: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = e
            && let Some(entry) = app.outputs.iter_mut().find(|x| &x.0 == o)
        {
            entry.1 = factor;
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_surface::WlSurface,
        e: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut changed = false;
        match e {
            wl_surface::Event::PreferredBufferScale { factor } => {
                if let Some(s) = &mut app.surface {
                    changed = s.int_scale != factor;
                    s.int_scale = factor;
                }
            }
            wl_surface::Event::Enter { output } => {
                let f = app.outputs.iter().find(|x| x.0 == output).map(|x| x.1).unwrap_or(1);
                if let Some(s) = &mut app.surface
                    && f > s.int_scale
                {
                    s.int_scale = f;
                    changed = true;
                }
            }
            _ => {}
        }
        if changed {
            app.request_redraw();
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        e: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = e {
            if let Some(s) = &mut app.surface {
                s.scale120 = scale;
            }
            app.request_redraw();
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for App {
    fn event(
        app: &mut Self,
        l: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        e: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                l.ack_configure(serial);
                let landscape = width > 540;
                app.kb.resize(width as f32, landscape);
                let want_h = app.kb.desired_height() as u32;
                if let Some(s) = &mut app.surface {
                    s.configured = true;
                    s.width = width;
                    s.height = if height > 0 { height } else { want_h };
                }
                dlog!("configure {width}x{height}");
                app.update_height();
                app.dirty = true;
                app.start_settle();
                // Draw the new size now rather than after the pending frame.
                // That frame's callback is then ignored, so it cannot start
                // a second chain of frames.
                if let Some(s) = &mut app.surface {
                    s.frame_cb = None;
                }
                app.request_redraw();
            }
            zwlr_layer_surface_v1::Event::Closed => {
                // Hidden as if by the user, so Phosh sees `Visible` false.
                // `forced_visible` is cleared too: keeping it would create a
                // new surface at once, possibly on the output that just went
                // away. A keyboard started with `--show --no-dbus` therefore
                // comes back only when a text field is activated.
                app.destroy_surface();
                app.user_hidden = true;
                app.forced_visible = false;
                app.update_visibility();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(
        app: &mut Self,
        seat: &wl_seat::WlSeat,
        e: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = e {
            dlog!("seat capabilities {caps:?}");
            if caps.contains(wl_seat::Capability::Touch) {
                if app.touch.is_none() {
                    app.touch = Some(seat.get_touch(qh, ()));
                }
            } else if let Some(t) = app.touch.take() {
                if t.version() >= 3 {
                    t.release();
                }
                app.touch_pos.clear();
                app.kb.cancel_touches();
            }
            if caps.contains(wl_seat::Capability::Pointer) {
                if app.pointer.is_none() {
                    app.pointer = Some(seat.get_pointer(qh, ()));
                }
            } else if let Some(p) = app.pointer.take() {
                if p.version() >= 3 {
                    p.release();
                }
                if app.pointer_down {
                    app.pointer_down = false;
                    app.kb.touch_cancel(POINTER_ID);
                }
            }
        }
    }
}

const POINTER_ID: u32 = 0x7fff_0000;
const BTN_LEFT: u32 = 0x110;

impl Dispatch<wl_touch::WlTouch, ()> for App {
    fn event(app: &mut Self, _: &wl_touch::WlTouch, e: wl_touch::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let now = app.now();
        match e {
            wl_touch::Event::Down { surface, id, x, y, .. } => {
                if app.surface.as_ref().map(|s| s.surface == surface).unwrap_or(false) {
                    app.touch_pos.retain(|t| t.0 != id as u32);
                    app.touch_pos.push((id as u32, x as f32, y as f32));
                    app.kb.touch_down(id as u32, x as f32, y as f32, now);
                }
            }
            wl_touch::Event::Motion { id, x, y, .. } => {
                if let Some(t) = app.touch_pos.iter_mut().find(|t| t.0 == id as u32) {
                    t.1 = x as f32;
                    t.2 = y as f32;
                }
                app.kb.touch_motion(id as u32, x as f32, y as f32, now)
            }
            wl_touch::Event::Up { id, .. } => {
                let (x, y) =
                    app.touch_pos.iter().find(|t| t.0 == id as u32).map(|t| (t.1, t.2)).unwrap_or((-1.0, -1.0));
                app.touch_pos.retain(|t| t.0 != id as u32);
                app.kb.touch_up(id as u32, x, y, now);
            }
            wl_touch::Event::Cancel => {
                app.touch_pos.clear();
                app.kb.cancel_touches()
            }
            wl_touch::Event::Frame => {}
            _ => return,
        }
        app.after_input();
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_pointer::WlPointer,
        e: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let now = app.now();
        match e {
            wl_pointer::Event::Enter { surface_x, surface_y, .. } => {
                dlog!("pointer enter");
                app.pointer_pos = (surface_x as f32, surface_y as f32);
                return;
            }
            wl_pointer::Event::Leave { .. } => {
                if app.pointer_down {
                    app.pointer_down = false;
                    app.kb.touch_cancel(POINTER_ID);
                }
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                if app.kb.log_input() {
                    eprintln!("motion down={} {surface_x:.0},{surface_y:.0}", app.pointer_down);
                }
                app.pointer_pos = (surface_x as f32, surface_y as f32);
                if !app.pointer_down {
                    return;
                }
                app.kb.touch_motion(POINTER_ID, surface_x as f32, surface_y as f32, now);
            }
            wl_pointer::Event::Button { button, state: WEnum::Value(st), .. } if button == BTN_LEFT => {
                if app.kb.log_input() {
                    eprintln!("button {st:?} at {:?}", app.pointer_pos);
                }
                let (x, y) = app.pointer_pos;
                match st {
                    wl_pointer::ButtonState::Pressed => {
                        app.pointer_down = true;
                        app.kb.touch_down(POINTER_ID, x, y, now);
                    }
                    _ => {
                        if app.pointer_down {
                            app.pointer_down = false;
                            app.kb.touch_up(POINTER_ID, x, y, now);
                        }
                    }
                }
            }
            _ => return,
        }
        app.after_input();
    }
}

impl Dispatch<zwp_input_method_v2::ZwpInputMethodV2, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwp_input_method_v2::ZwpInputMethodV2,
        e: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_input_method_v2::Event;
        match e {
            Event::Activate => app.im_pending.activate(),
            Event::Deactivate => app.im_pending.active = false,
            Event::SurroundingText { text, cursor, anchor } => {
                app.im_pending.surrounding = Some((text, cursor, anchor))
            }
            // Not reliable across toolkits (Qt never sets it); the engine
            // compares the text instead.
            Event::TextChangeCause { .. } => {}
            Event::ContentType { hint, purpose } => {
                let (known, unknown) = split_hints(hint);
                if unknown != 0 {
                    dlog!("unknown content hint bits {unknown:#x}");
                }
                app.im_pending.hint = known;
                // An unknown purpose counts as normal: privacy comes from the
                // hints, and password and PIN are known.
                if let WEnum::Unknown(raw) = purpose {
                    dlog!("unknown content purpose {raw}");
                }
                app.im_pending.purpose = purpose.into_result().ok();
            }
            Event::Done => app.im_done(),
            Event::Unavailable => {
                eprintln!("glissando: another input method is already running on this seat");
                app.im = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        e: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            zwlr_data_control_device_v1::Event::Selection { id: Some(offer) } => {
                let mimes = offer.data::<Mutex<Vec<String>>>().map(|m| m.lock().unwrap().clone()).unwrap_or_default();
                app.read_clipboard(offer, mimes);
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            zwlr_data_control_device_v1::Event::Finished => {
                app.data_device = None;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, Mutex::new(Vec::new())),
    ]);
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, Mutex<Vec<String>>> for App {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        e: zwlr_data_control_offer_v1::Event,
        mimes: &Mutex<Vec<String>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = e {
            mimes.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        e: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => app.toplevels.push(Toplevel {
                handle: toplevel,
                app_id: String::new(),
                activated: false,
                pending_app_id: None,
                pending_activated: None,
            }),
            zwlr_foreign_toplevel_manager_v1::Event::Finished => {
                app.toplevels.clear();
                app.toplevels_changed();
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()> for App {
    fn event(
        app: &mut Self,
        h: &zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
        e: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::{Event, State};
        let Some(i) = app.toplevels.iter().position(|t| &t.handle == h) else { return };
        match e {
            Event::AppId { app_id } => app.toplevels[i].pending_app_id = Some(app_id),
            Event::State { state } => {
                let activated = state
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]) == State::Activated as u32);
                app.toplevels[i].pending_activated = Some(activated);
            }
            Event::Done => {
                let t = &mut app.toplevels[i];
                if let Some(a) = t.pending_app_id.take() {
                    t.app_id = a;
                }
                if let Some(a) = t.pending_activated.take() {
                    t.activated = a;
                }
                app.toplevels_changed();
            }
            Event::Closed => {
                app.toplevels.remove(i).handle.destroy();
                app.toplevels_changed();
            }
            _ => {}
        }
    }
}

#[allow(dead_code)]
fn owned_fd_from_raw(fd: i32) -> OwnedFd {
    // SAFETY: only used with descriptors we just created.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

#[cfg(test)]
mod tests {
    use super::{ContentHint, ContentPurpose, ImState, KeysSent, MOD_ALT, MOD_CTRL, REPLY_WINDOW, VkKey};
    use super::{SETTLE_INTERVAL, SETTLE_REPAINTS, SETTLE_TRIES, Settle, WEnum, debug_flag, split_hints};
    use std::cell::Cell;
    use std::ffi::OsStr;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    /// Run `f`, then dispatch the default main context for `time`. The
    /// keyboard's timers use the default context, which one thread at a time
    /// may own, so the tests take turns.
    fn with_loop(time: Duration, f: impl FnOnce() -> Settle) -> Settle {
        static LOOP: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = LOOP.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = glib::MainContext::default();
        let _owner = ctx.acquire().unwrap();
        let settle = f();
        let end = Instant::now() + time;
        while Instant::now() < end {
            ctx.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        settle
    }

    fn counting(count: &Rc<Cell<u32>>) -> impl FnMut() -> bool + 'static {
        let count = count.clone();
        move || {
            count.set(count.get() + 1);
            true
        }
    }

    #[test]
    fn a_request_to_show_the_keyboard_is_not_a_new_field() {
        let field = |text: &str| ImState {
            active: true,
            surrounding: Some((text.into(), text.len() as u32, text.len() as u32)),
            purpose: Some(ContentPurpose::Normal),
            ..Default::default()
        };
        let again = |text: &str| ImState { activated: true, reactivated: true, ..field(text) };
        let current = field("we go");
        assert!(!again("we go").starts_field(&current, true));
        // Not after a key: GTK does this when a touch moved the cursor.
        assert!(again("we go").starts_field(&current, false));

        // The focus moved: the old field was deactivated first.
        assert!(ImState { reactivated: false, ..again("we go") }.starts_field(&current, true));
        assert!(again("we go").starts_field(&ImState { active: false, ..field("we go") }, true));
        // Another text, cursor or kind of field.
        assert!(again("").starts_field(&current, true));
        assert!(ImState { surrounding: Some(("we go".into(), 0, 0)), ..again("we go") }.starts_field(&current, true));
        assert!(ImState { hint: ContentHint::HiddenText, ..again("we go") }.starts_field(&current, true));
        assert!(ImState { purpose: Some(ContentPurpose::Url), ..again("we go") }.starts_field(&current, true));
        // Neither an ordinary report nor a deactivation starts a field.
        assert!(!field("we go").starts_field(&current, false));
        assert!(!ImState { active: false, ..again("we go") }.starts_field(&current, false));
    }

    /// Apply the events up to a `done`. Does it start a field?
    fn done(pending: &mut ImState, current: &mut ImState, answers_key: bool, events: &[&str]) -> bool {
        for e in events {
            match *e {
                "activate" => pending.activate(),
                "deactivate" => pending.active = false,
                text => pending.surrounding = Some((text.into(), text.len() as u32, text.len() as u32)),
            }
        }
        let p = pending.apply();
        let starts = p.starts_field(current, answers_key);
        *current = p;
        starts
    }

    #[test]
    fn an_activate_after_a_deactivate_is_a_new_field() {
        let (mut p, mut c) = (ImState::default(), ImState::default());
        assert!(done(&mut p, &mut c, true, &["activate", "we go"]));
        assert!(!done(&mut p, &mut c, true, &["we g"]));
        assert!(!done(&mut p, &mut c, true, &["activate", "we g"]));
        assert!(!done(&mut p, &mut c, true, &["activate", "activate", "we g"]));
        assert!(done(&mut p, &mut c, false, &["activate", "we g"]));
        // Both in one batch, also when the new field asks for the keyboard.
        assert!(done(&mut p, &mut c, true, &["deactivate", "activate", "we g"]));
        assert!(done(&mut p, &mut c, true, &["deactivate", "activate", "activate", "we g"]));
        assert!(!done(&mut p, &mut c, true, &["deactivate"]));
        assert!(done(&mut p, &mut c, true, &["activate", "we g"]));
    }

    #[test]
    fn only_a_key_that_stays_in_its_field_is_answered_there() {
        let start = std::time::Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        let mut keys = KeysSent::default();
        assert!(!keys.answered_in_field(start));
        keys.sent(Some(VkKey::BackSpace), 0, start);
        assert!(keys.answered_in_field(at(20)));
        assert!(!keys.answered_in_field(start + REPLY_WINDOW));

        // Enter while Backspace is held and goes on repeating.
        keys.sent(Some(VkKey::Return), 0, at(210));
        keys.sent(Some(VkKey::BackSpace), 0, at(250));
        assert!(!keys.answered_in_field(at(260)));
        keys.sent(Some(VkKey::BackSpace), 0, at(350));
        assert!(keys.answered_in_field(at(370)));

        for (key, mods, stays) in [
            (Some(VkKey::Left), 0, true),
            (Some(VkKey::BackSpace), MOD_CTRL, true),
            (Some(VkKey::Tab), 0, false),
            (Some(VkKey::Return), MOD_CTRL, false),
            (Some(VkKey::Left), MOD_ALT, false),
            (None, MOD_CTRL, false),
        ] {
            let mut keys = KeysSent::default();
            keys.sent(key, mods, start);
            assert_eq!(keys.answered_in_field(at(20)), stays, "{mods}");
        }
    }

    #[test]
    fn a_busy_repaint_is_tried_again() {
        let count = Rc::new(Cell::new(0));
        let mut busy = 1;
        let settle = with_loop(SETTLE_INTERVAL * (SETTLE_REPAINTS + 3), || {
            let mut s = Settle::default();
            let mut repaint = counting(&count);
            s.start(move || {
                if busy > 0 {
                    busy -= 1;
                    return false;
                }
                repaint()
            });
            s
        });
        assert_eq!(count.get(), SETTLE_REPAINTS);
        assert!(!settle.running());
    }

    #[test]
    fn a_keyboard_that_stays_busy_gives_up() {
        let tries = Rc::new(Cell::new(0));
        let t = tries.clone();
        let settle = with_loop(SETTLE_INTERVAL * (SETTLE_TRIES + 2), || {
            let mut s = Settle::default();
            s.start(move || {
                t.set(t.get() + 1);
                false
            });
            s
        });
        assert_eq!(tries.get(), SETTLE_TRIES);
        assert!(!settle.running());
    }

    #[test]
    fn settle_repaints_a_fixed_number_of_times_then_stops() {
        let count = Rc::new(Cell::new(0));
        let settle = with_loop(SETTLE_INTERVAL * (SETTLE_REPAINTS + 2), || {
            let mut s = Settle::default();
            s.start(counting(&count));
            assert!(s.running());
            s
        });
        assert_eq!(count.get(), SETTLE_REPAINTS);
        assert!(!settle.running());
    }

    #[test]
    fn hiding_cancels_the_settle_repaints() {
        let count = Rc::new(Cell::new(0));
        let settle = with_loop(SETTLE_INTERVAL * (SETTLE_REPAINTS + 2), || {
            let mut s = Settle::default();
            s.start(counting(&count));
            s.cancel();
            s
        });
        assert_eq!(count.get(), 0);
        assert!(!settle.running());
    }

    #[test]
    fn a_new_configure_restarts_the_settle_repaints() {
        let count = Rc::new(Cell::new(0));
        with_loop(SETTLE_INTERVAL * (SETTLE_REPAINTS + 2), || {
            let mut s = Settle::default();
            s.start(counting(&count));
            s.start(counting(&count));
            s
        });
        assert_eq!(count.get(), SETTLE_REPAINTS);
    }

    #[test]
    fn unknown_hint_bits_leave_the_known_ones() {
        // As the bindings decode the value of a `content_type` event.
        let split = |raw: u32| split_hints(WEnum::from(raw));
        let new = 1 << 31;
        for private in [ContentHint::HiddenText, ContentHint::SensitiveData] {
            assert_eq!(split(private.bits()), (private, 0));
            assert_eq!(split(private.bits() | new), (private, new));
        }
        assert_eq!(split(new), (ContentHint::empty(), new));
        assert_eq!(split(0), (ContentHint::empty(), 0));
        // Version 2 of text-input-v3, which phoc 0.58 offers, adds these.
        let v2 = ContentHint::OnScreenInputProvided | ContentHint::NoEmoji | ContentHint::PreeditShown;
        assert_eq!(v2.bits(), 0x1c00);
        assert_eq!(split(v2.bits()), (v2, 0));
    }

    #[test]
    fn empty_debug_variable_is_off() {
        assert!(!debug_flag(None));
        assert!(!debug_flag(Some(OsStr::new(""))));
        assert!(debug_flag(Some(OsStr::new("1"))));
    }
}
