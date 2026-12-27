//! PEJVAK RVB – Editor Root Module

pub mod header;
pub mod overlay;
pub mod pages;
pub mod param_ext;
pub mod presets_ui;
pub mod theme;
pub mod widgets;
pub mod xml;

pub use param_ext::ParamSetter;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

use nice_plug::context::gui::GuiContext;
use nice_plug::editor::SpawnedEditor;
use nice_plug::editor::dpi::NativeSize;
use nice_plug::prelude::{Editor, ParentWindowHandle};
use nice_plug::editor::HostMethods;
use nice_plug_egui::{
    create_egui_editor, EguiEditor, EguiNiceSettings, NiceEguiApp, RepaintNotifier,
};

use egui::{self, Color32, Pos2, Stroke, Ui, Vec2};

use crate::PejvakRvbParams;

pub use theme::Theme;
pub use xml::*;

// ============================================================================
// Host resize plumbing
// ============================================================================

/// Owns the host's editor callbacks so the Size menu can ask the host to
/// resize the plugin frame.
///
/// `nice_plug`'s `HostCallbacks` trait has no `Send` bound, but our params
/// struct (and therefore everything reachable from it) has to be `Send + Sync`
/// because the plugin is shared between the audio and GUI threads. Access to
/// the boxed callbacks is always serialized through a mutex.
///
/// The concrete backends are thread-safe under that discipline:
///   * `Vst3HostCallbacks::request_resize` only weak-upgrades `WrapperInner`
///     and schedules a `Task::RequestResize` for the host GUI thread; it makes
///     no COM call from the calling thread.
///   * `ClapHostCallbacks::request_resize` calls `clap_host_gui.request_resize`
///     directly and must run on the plugin GUI thread. `request_host_resize`
///     therefore invokes it synchronously (never from the worker thread) when
///     `plugin_api == 1`.
pub struct HostCallbacksHandle(Box<dyn nice_plug::editor::HostCallbacks>);

// SAFETY: see the type level comment above. The value is only reached through
// the mutex that guards this handle, and the only call that may run off the
// GUI thread (VST3) merely posts a task to the host's event loop.
unsafe impl Send for HostCallbacksHandle {}
unsafe impl Sync for HostCallbacksHandle {}

impl HostCallbacksHandle {
    /// Ask the host to resize the plugin frame. Returns `false` when no host
    /// callbacks are available (e.g. the standalone wrapper).
    pub fn request_resize(&mut self, width: u32, height: u32) -> bool {
        use nice_plug::editor::dpi::{PhysicalSize, Size};

        self.0
            .request_resize(
                Size::Physical(PhysicalSize { width, height }),
                1.0,
            )
            .is_ok()
    }
}

/// Queue a host resize request to `width`×`height` physical pixels.
///
/// IMPORTANT: this must never call the callbacks synchronously from
/// `NiceEguiApp::ui()`. While our GUI thread is inside an egui frame, FL is
/// free to resize the frame and baseview then re-enters the very same callbacks
/// from its WM_SIZE handler on that thread. Calling from here therefore
/// self-deadlocks on the callbacks mutex (the symptom was FL freezing right
/// after `RESIZE_MENU` with no `RESIZE_HOST` line in the log).
///
/// A short-lived worker makes the call instead. nice-plug's VST3 wrapper
/// forwards `request_resize` through the host's event loop to FL's main
/// thread anyway, so no COM call happens on the worker.
pub fn request_host_resize(p: &Arc<PejvakRvbParams>, width: u32, height: u32) -> bool {
    let handle = {
        // `try_lock`: never block the GUI thread on this mutex.
        let Ok(slot) = p.host_callbacks.try_lock() else {
            #[cfg(feature = "diag-log")]
            crate::diag::log("RESIZE_QUEUE slot busy");
            return false;
        };
        match slot.as_ref() {
            Some(handle) => handle.clone(),
            None => return false,
        }
    };

    #[cfg(feature = "diag-log")]
    crate::diag::log(&format!("RESIZE_QUEUE {width}x{height}"));

    // CLAP's `gui.request_resize()` is a direct host callback that must run on
    // the plugin's GUI thread. Calling it from a worker returns `true` in FL
    // but the window never changes (confirmed in the diagnostics log). All our
    // resize callers run on that GUI thread, so make this one synchronous.
    // `HostCallbacksHandle` is try_lock'ed and baseview's re-entrant callbacks
    // also use try_lock, so this cannot deadlock.
    if p.plugin_api.load(Ordering::Relaxed) == 1 {
        return match handle.try_lock() {
            Ok(mut callbacks) => {
                let ok = callbacks.request_resize(width, height);
                #[cfg(feature = "diag-log")]
                crate::diag::log(&format!("RESIZE_CLAP_DIRECT ok={ok}"));
                ok
            }
            Err(_) => {
                #[cfg(feature = "diag-log")]
                crate::diag::log("RESIZE_CLAP_DIRECT busy, skipped");
                false
            }
        };
    }

    if std::thread::Builder::new()
        .name("pejvak-resize".to_string())
        .spawn(move || {
            // Let the current egui frame and any in-flight host resize finish.
            std::thread::sleep(std::time::Duration::from_millis(20));

            let Ok(mut callbacks) = handle.try_lock() else {
                #[cfg(feature = "diag-log")]
                crate::diag::log("RESIZE_THREAD busy, skipped");
                return;
            };

            #[cfg(feature = "diag-log")]
            crate::diag::log("RESIZE_THREAD calling host");
            let ok = callbacks.request_resize(width, height);
            #[cfg(feature = "diag-log")]
            crate::diag::log(&format!("RESIZE_THREAD done ok={ok}"));
            #[cfg(not(feature = "diag-log"))]
            let _ = ok;
        })
        .is_err()
    {
        return false;
    }

    true
}

/// Resize our own window as a fallback for hosts without editor callbacks
/// (standalone, some wrappers). `ViewportCommand::InnerSize` takes logical
/// points, so divide by the current pixel density.
pub fn request_local_resize(ctx: &egui::Context, width: u32, height: u32) {
    let ppp = ctx.pixels_per_point().max(0.1);
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(
        width as f32 / ppp,
        height as f32 / ppp,
    )));
}

/// Opens a new temporary resize window for `target` (physical pixels) and
/// returns its generation token.
///
/// The Size menu cannot keep `can_resize = true` forever (hosts would draw
/// grab handles again), so the window closes after a short timeout. The
/// generation token lets a timeout thread check that no newer resize request
/// has been issued in the meantime. All state transitions are serialized
/// through `pending_size` so a stale timeout can never race with a new click.
pub fn begin_resize_request(p: &PejvakRvbParams, target: (u32, u32)) -> u64 {
    if let Ok(mut fixed) = p.fixed_size.lock() {
        *fixed = Some(target);
    }
    let mut pending = p.pending_size.lock().unwrap_or_else(|e| e.into_inner());
    *pending = Some(target);
    let generation = p.resize_generation.fetch_add(1, Ordering::Relaxed) + 1;
    p.resize_active.store(true, Ordering::Relaxed);
    generation
}

/// Expires the temporary resize window opened by `begin_resize_request`.
///
/// Returns `false` and changes nothing if `generation` is stale (a newer
/// request replaced it). Returns `true` when the window was still current and
/// the resize state was cleared.
pub fn expire_resize_request(p: &PejvakRvbParams, generation: u64, target: (u32, u32)) -> bool {
    let mut pending = p.pending_size.lock().unwrap_or_else(|e| e.into_inner());
    if p.resize_generation.load(Ordering::Relaxed) != generation {
        return false;
    }
    p.resize_active.store(false, Ordering::Relaxed);
    if *pending == Some(target) {
        *pending = None;
    }
    true
}

/// The callbacks object handed to `baseview`. It forwards to the same shared
/// handle the editor keeps, so the host still gets `destroyed()` notifications.
struct SharedHostCallbacks(Arc<Mutex<HostCallbacksHandle>>);

impl nice_plug::editor::HostCallbacks for SharedHostCallbacks {
    fn request_resize(
        &mut self,
        new_size: nice_plug::editor::dpi::Size,
        scale_factor: f64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // This is called again from baseview's WM_SIZE handler on the plugin's
        // GUI thread while a resize task may still hold the lock. Never block
        // here: reporting success simply skips a redundant host request.
        match self.0.try_lock() {
            Ok(mut callbacks) => callbacks.0.request_resize(new_size, scale_factor),
            Err(_) => {
                #[cfg(feature = "diag-log")]
                crate::diag::log("HOST_CB busy, skipped");
                Ok(())
            }
        }
    }

    fn destroyed(&mut self) {
        if let Ok(mut callbacks) = self.0.try_lock() {
            callbacks.0.destroyed();
        }
    }
}

// ============================================================================
// Constants
// ============================================================================

pub const WINDOW_W: u32 = 1100;
pub const WINDOW_H: u32 = 570;

/// Normalise a physical window size. Zero or absurd values (corrupt persisted
/// state, hand-edited config) fall back to sane bounds; legitimate sizes are
/// preserved verbatim so a user's 4K/HiDPI size is never silently reset.
pub fn sanitize_size((w, h): (u32, u32)) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (WINDOW_W, WINDOW_H);
    }
    (w.clamp(550, 7680), h.clamp(285, 4320))
}

/// Decide whether the baseview window must be resized to match the restored
/// editor size. Zero-sized windows (minimized, or not laid out yet) are left
/// alone, and an exact match needs no work.
pub fn needs_size_sync(window: (u32, u32), target: (u32, u32)) -> bool {
    if window.0 == 0 || window.1 == 0 {
        return false;
    }
    if target.0 == 0 || target.1 == 0 {
        return false;
    }
    window != target
}

/// Physical target size for a Size-menu percentage at the display scale.
/// The design constants are physical at 100 % on a 1x display; the same visual
/// size needs `pixels_per_point` more physical pixels on HiDPI.
pub fn scaled_window_size(pct: u32, pixels_per_point: f32) -> (u32, u32) {
    let ppp = pixels_per_point.max(0.1) as f64;
    let w = (WINDOW_W as f64 * pct as f64 / 100.0 * ppp).round() as u32;
    let h = (WINDOW_H as f64 * pct as f64 / 100.0 * ppp).round() as u32;
    sanitize_size((w, h))
}

/// Initial window size in physical pixels for the current display.
///
/// `WINDOW_W`x`WINDOW_H` are physical at 1x, and baseview uses a `Physical`
/// size verbatim on Windows/Linux. A HiDPI first run therefore has to
/// pre-multiply the design size, otherwise the window opens at half its visual
/// size until the user picks 100 % in the Size menu. Persisted sizes are
/// already physical and bypass this.
pub fn default_window_size() -> (u32, u32) {
    #[cfg(target_os = "windows")]
    let scale = unsafe {
        use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
        (GetDpiForSystem() as f64 / 96.0).clamp(1.0, 4.0)
    };
    #[cfg(not(target_os = "windows"))]
    let scale = 1.0;

    sanitize_size((
        (WINDOW_W as f64 * scale).round() as u32,
        (WINDOW_H as f64 * scale).round() as u32,
    ))
}

pub const PAGE_GAP: f32 = 6.0;
pub const OUTER_MARGIN_H: f32 = 16.0;
pub const OUTER_MARGIN_V: f32 = 8.0;
pub const CARD_PAD: f32 = 8.0;
pub const CARD_TITLE_H: f32 = 24.0;

pub const KNOB_SLOT_W: f32 = 60.0;
pub const KNOB_SLOT_H: f32 = 76.0;
pub const KNOB_D: f32 = 42.0;

pub const KNOB_SMALL_SLOT_W: f32 = 52.0;
pub const KNOB_SMALL_SLOT_H: f32 = 66.0;
pub const KNOB_SMALL_D: f32 = 34.0;

pub const FADER_SLOT_W: f32 = 46.0;
pub const FADER_SLOT_H: f32 = 112.0;
pub const FADER_H: f32 = 72.0;

pub const NB_SLOT_W: f32 = 74.0;
pub const NB_SLOT_H: f32 = 34.0;

pub const ROW_INNER_GAP: f32 = 6.0;
pub const ROW_OUTER_GAP: f32 = 4.0;

pub const TEX_COLUMN_GAP: f32 = 10.0;

pub const PAGE_FADE_SECS: f32 = 0.15;
pub const ENGINE_FADE_SECS: f32 = 0.25;

pub const HEADER_GAP: f32 = 7.0;
pub const HEADER_TIGHT_GAP: f32 = 3.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EditorPage {
    Main,
    Texture,
}

#[derive(Clone, Copy)]
pub enum HistoryAction {
    Undo,
    Redo,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ModalPanel {
    About,
    Update,
}

#[inline]
pub fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(target_os = "windows")]
static LAST_FORWARDED_KEY: std::sync::Mutex<Option<(egui::Key, std::time::Instant)>> =
    std::sync::Mutex::new(None);

    #[cfg(target_os = "windows")]
    fn post_vk_to_host(vk: u16, scancode: u16, extended: bool, pressed: bool) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetParent, PostMessageW, WM_KEYDOWN, WM_KEYUP,
        };
    
        unsafe {
            // Get the currently focused window (which is the plugin's window).
            let focus = GetFocus();
            if focus.is_null() { return; }
            
            // Get the parent window (which is the DAW's window).
            let host = GetParent(focus);
            if host.is_null() { return; }
    
            // Construct the lParam exactly as the OS would for a physical key press.
            let mut lparam: isize = 1 | ((scancode as isize) << 16);
            if extended {
                lparam |= 1 << 24;
            }
    
            let msg = if pressed {
                WM_KEYDOWN
            } else {
                // For KEYUP, set the previous state (bit 30) and transition state (bit 31).
                lparam |= (1 << 30) | (1 << 31);
                WM_KEYUP
            };
    
            PostMessageW(host, msg, vk as usize, lparam);
        }
    }
    
    #[cfg(target_os = "windows")]
    fn forward_key_to_daw(key: egui::Key, pressed: bool) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    
        // (VK, Scancode, Extended flag)
        let (vk, scancode, extended): (u16, u16, bool) = match key {
            // --- Standard Keys ---
            egui::Key::Space => (VK_SPACE, 0x39, false),
            egui::Key::Enter => (VK_RETURN, 0x1C, false),
            egui::Key::Escape => (VK_ESCAPE, 0x01, false),
            egui::Key::Tab => (VK_TAB, 0x0F, false),
            egui::Key::Backspace => (VK_BACK, 0x0E, false),
            
            // --- Navigation / Arrows (Extended = True) ---
            egui::Key::Delete => (VK_DELETE, 0x53, true),
            egui::Key::Home => (VK_HOME, 0x47, true),
            egui::Key::End => (VK_END, 0x4F, true),
            egui::Key::ArrowUp => (VK_UP, 0x48, true),
            egui::Key::ArrowDown => (VK_DOWN, 0x50, true),
            egui::Key::ArrowLeft => (VK_LEFT, 0x4B, true),
            egui::Key::ArrowRight => (VK_RIGHT, 0x4D, true),
    
            // --- Numpad Keys (Extended = False for host compatibility) ---
            egui::Key::Num0 => (VK_NUMPAD0, 0x52, false),
            egui::Key::Num1 => (VK_NUMPAD1, 0x4F, false),
            egui::Key::Num2 => (VK_NUMPAD2, 0x50, false),
            egui::Key::Num3 => (VK_NUMPAD3, 0x51, false),
            egui::Key::Num4 => (VK_NUMPAD4, 0x4B, false),
            egui::Key::Num5 => (VK_NUMPAD5, 0x4C, false),
            egui::Key::Num6 => (VK_NUMPAD6, 0x4D, false),
            egui::Key::Num7 => (VK_NUMPAD7, 0x47, false),
            egui::Key::Num8 => (VK_NUMPAD8, 0x48, false),
            egui::Key::Num9 => (VK_NUMPAD9, 0x49, false),
            egui::Key::Plus => (VK_ADD, 0x4E, false),
            egui::Key::Minus => (VK_SUBTRACT, 0x4A, false),
            egui::Key::Slash => (VK_DIVIDE, 0x35, false),
            egui::Key::Period => (VK_DECIMAL, 0x53, false),
            egui::Key::Comma => (0x6C, 0x7C, false), // VK_SEPARATOR
    
            // --- Letters ---
            egui::Key::A => (0x41, 0x1E, false),
            egui::Key::B => (0x42, 0x30, false),
            egui::Key::C => (0x43, 0x2E, false),
            egui::Key::D => (0x44, 0x20, false),
            egui::Key::E => (0x45, 0x12, false),
            egui::Key::F => (0x46, 0x21, false),
            egui::Key::G => (0x47, 0x22, false),
            egui::Key::H => (0x48, 0x23, false),
            egui::Key::I => (0x49, 0x17, false),
            egui::Key::J => (0x4A, 0x24, false),
            egui::Key::K => (0x4B, 0x25, false),
            egui::Key::L => (0x4C, 0x26, false),
            egui::Key::M => (0x4D, 0x32, false),
            egui::Key::N => (0x4E, 0x31, false),
            egui::Key::O => (0x4F, 0x18, false),
            egui::Key::P => (0x50, 0x19, false),
            egui::Key::Q => (0x51, 0x10, false),
            egui::Key::R => (0x52, 0x13, false),
            egui::Key::S => (0x53, 0x1F, false),
            egui::Key::T => (0x54, 0x14, false),
            egui::Key::U => (0x55, 0x16, false),
            egui::Key::V => (0x56, 0x2F, false),
            egui::Key::W => (0x57, 0x11, false),
            egui::Key::X => (0x58, 0x2D, false),
            egui::Key::Y => (0x59, 0x15, false),
            egui::Key::Z => (0x5A, 0x2C, false),
            _ => return,
        };
    
        if let Ok(mut last) = LAST_FORWARDED_KEY.lock() {
            *last = Some((key, std::time::Instant::now()));
        }
    
        post_vk_to_host(vk, scancode, extended, pressed);
    }
    
    #[cfg(target_os = "windows")]
    fn forward_key_to_daw_star() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_MULTIPLY;
        
        // Store Num8 as a proxy for '*' to prevent host echoing.
        if let Ok(mut last) = LAST_FORWARDED_KEY.lock() {
            *last = Some((egui::Key::Num8, std::time::Instant::now()));
        }
        
        post_vk_to_host(VK_MULTIPLY, 0x37, false, true);
        post_vk_to_host(VK_MULTIPLY, 0x37, false, false);
    }

// ============================================================================
// App struct & Editor wrapper
// ============================================================================

pub struct PejvakEguiApp {
    pub params: Arc<PejvakRvbParams>,
    pub gui_context: Option<GuiContext>,
    pub current_preset: String,
    pub user_presets: Vec<String>,
    pub user_presets_last_refresh: f64,
    pub current_page: EditorPage,
    pub pending_page: Option<EditorPage>,
    pub page_fade: f32,
    pub initial_size_applied: bool,
    /// Last restored size we already asked egui to sync to (safety net in `ui`).
    pub size_sync_attempted: Option<(u32, u32)>,
    pub text_edit_active: bool,
    pub engine_fade: f32,
    pub current_engine_ffdn: bool,
    pub pending_engine: Option<bool>,
    pub undo_stack: std::collections::VecDeque<xml::UndoSnapshot>,
    pub redo_stack: Vec<xml::UndoSnapshot>,
    pub last_snapshot: Option<xml::UndoSnapshot>,
    pub suppress_until: f64,
    pub was_focused: Option<bool>,
    pub last_history_apply: f64,
    pub update_phase: Arc<Mutex<crate::updater::UpdatePhase>>,
    pub update_busy: Arc<std::sync::atomic::AtomicBool>,
}

pub struct PejvakEditor {
    inner: EguiEditor<PejvakEguiApp>,
    params: Arc<PejvakRvbParams>, // Added to access persisted size
}

impl Editor for PejvakEditor {
    type Handle = <EguiEditor<PejvakEguiApp> as Editor>::Handle;

    fn spawn(
        &self,
        parent: Option<ParentWindowHandle>,
        wait_for_parent: bool,
        fallback_scale_factor: Option<f64>,
        context: GuiContext,
        host: Option<HostMethods>,
    ) -> Result<SpawnedEditor<Self::Handle>, Box<dyn std::error::Error>> {
        // Keep a handle to the host callbacks so the Size menu can request a
        // frame resize. The same boxed callbacks are forwarded to baseview
        // through `SharedHostCallbacks`, so nothing is duplicated.
        let host = host.map(|host| {
            let HostMethods {
                callbacks,
                main_thread_caller,
            } = host;
            let handle = Arc::new(Mutex::new(HostCallbacksHandle(callbacks)));

            if let Ok(mut slot) = self.params.host_callbacks.lock() {
                *slot = Some(handle.clone());
            }

            HostMethods {
                callbacks: Box::new(SharedHostCallbacks(handle)),
                main_thread_caller,
            }
        });

        // The `EguiEditor` (and its `EguiEditorState`) is created when the
        // plugin instance is constructed, before the host restores preset or
        // project state (e.g. FL Studio's `.fst` drag-and-drop), so its initial
        // size may still be the global default. The restored size is applied
        // when baseview actually creates the window, in `PejvakEguiApp::build`:
        // at spawn time a CLAP instance has no HWND yet, and any resize done
        // here would be overwritten by `WindowSharedState::init` once the host
        // attaches the parent.
        self.inner
            .spawn(parent, wait_for_parent, fallback_scale_factor, context, host)
    }

    fn resize_hint(&self) -> nice_plug::editor::ResizeHint {
        use nice_plug::editor::dpi::PhysicalSize;
        use nice_plug::editor::SizeConstraints;

        // `can_resize` is only true for a short window after a Size-menu click
        // (FL refuses `resizeView` when it is false, so we cannot keep it false
        // forever). While idle it is false, so the host draws no grab handles
        // on any edge or corner.
        //
        // min == max == `fixed_size` makes every host clamp edge/corner drags
        // back to the size chosen in the menu. Crucially, `fixed_size` only
        // changes when the menu is used; it does NOT follow `editor_size`.
        // The earlier version followed the live window size, so every host
        // resize moved the constraint and the host chased a moving target
        // forever (the hang in Cubase/Studio One/FL).
        let mut hint = self.inner.resize_hint();
        // Windows: hide every grab handle except during a Size-menu resize
        // (the menu is served by the Win32 parent/child resize fallback).
        // Other platforms: standard resizable behaviour.
        let resize_active =
            !cfg!(target_os = "windows") || self.params.resize_active.load(Ordering::Relaxed);
        hint.can_resize = resize_active;
        hint.can_resize_horizontally = resize_active;
        hint.can_resize_vertically = resize_active;

        let target = self
            .params
            .fixed_size
            .lock()
            .ok()
            .and_then(|s| *s)
            .or_else(|| self.params.editor_size.lock().ok().map(|s| *s))
            .unwrap_or((WINDOW_W, WINDOW_H));
        let target = sanitize_size(target);

        hint.size_constraints = SizeConstraints::Physical {
            min_size: Some(PhysicalSize {
                width: target.0,
                height: target.1,
            }),
            max_size: Some(PhysicalSize {
                width: target.0,
                height: target.1,
            }),
        };

        #[cfg(feature = "diag-log")]
        {
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let packed = ((target.0 as u64) << 32) | target.1 as u64;
            if LAST.swap(packed, Ordering::Relaxed) != packed {
                crate::diag::log(&format!(
                    "RESIZE_HINT can_resize={} fixed={}x{}",
                    hint.can_resize, target.0, target.1
                ));
            }
        }
        hint
    }

    fn size(&self) -> NativeSize<u32> {
        // Read the persisted size so the DAW opens the window correctly
        // before the first `ui()` frame is ever rendered. This is kept up to
        // date in physical pixels by `PejvakEguiApp::resized()`.
        let (w, h) = sanitize_size(if let Ok(size) = self.params.editor_size.lock() {
            *size
        } else {
            (WINDOW_W, WINDOW_H)
        });

        NativeSize {
            width: w,
            height: h,
        }
    }
}

pub fn create_editor(params: Arc<PejvakRvbParams>) -> Option<PejvakEditor> {
    let initial_engine = params.ffdn.use_ffdn.value();
    let initial_preset = params
        .current_preset
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    let app = PejvakEguiApp {
        params: params.clone(),
        gui_context: None,
        current_preset: initial_preset,
        user_presets: Vec::new(),
        user_presets_last_refresh: f64::NEG_INFINITY,
        current_page: EditorPage::Main,
        pending_page: None,
        page_fade: 1.0,
        initial_size_applied: false,
        size_sync_attempted: None,
        text_edit_active: false,
        engine_fade: 1.0,
        current_engine_ffdn: initial_engine,
        pending_engine: None,
        undo_stack: std::collections::VecDeque::with_capacity(xml::UNDO_DEPTH),
        redo_stack: Vec::with_capacity(xml::UNDO_DEPTH),
        last_snapshot: None,
        suppress_until: 0.0,
        was_focused: None,
        last_history_apply: 0.0,
        update_phase: Arc::new(Mutex::new(crate::updater::UpdatePhase::Idle)),
        update_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    let mut settings = EguiNiceSettings::default();
    // Keep the baseview window itself resizable on every platform. When a
    // host honours `request_resize()` it applies the new size through
    // `EditorHandle::set_size()` (VST3 `onSize`, CLAP `gui.set_size`), which
    // ends in `baseview::Window::resize()`; that call is a no-op unless the
    // baseview window's sizing strategy is resizable. (`ViewportCommand::
    // InnerSize` and the spawn-time sync in `build()` use the `WindowContext`
    // path and work either way.) The host-facing grip policy lives in
    // `PejvakEditor::resize_hint()`: it reports `can_resize = false` while
    // idle, so no host draws edge/corner handles, and only the Size menu
    // changes the window size.
    settings.resize_hint.can_resize = true;
    settings.resize_hint.can_resize_horizontally = true;
    settings.resize_hint.can_resize_vertically = true;
    settings.resize_hint.size_constraints = nice_plug::editor::SizeConstraints::default();
    settings.resize_hint.preserve_aspect_ratio = false;


    // Size for the editor window. Built in `create_editor` from the current
    // (possibly host-restored) `editor_size`, so loading a preset/project
    // reopens the UI at the saved size instead of the global default.
    let editor_state = {
        let size = sanitize_size(
            params
                .editor_size
                .lock()
                .map(|s| *s)
                .unwrap_or((WINDOW_W, WINDOW_H)),
        );
        #[cfg(feature = "diag-log")]
        crate::diag::log(&format!("EDITOR_CREATE_SIZE {}x{}", size.0, size.1));
        nice_plug_egui::EguiEditorState::from_size(
            nice_plug::editor::dpi::Size::Physical(nice_plug::editor::dpi::PhysicalSize::new(
                size.0, size.1,
            )),
            1.0,
        )
    };

    let inner = create_egui_editor(
        editor_state,
        RepaintNotifier::default(),
        settings,
        app,
    )?;

    Some(PejvakEditor {
        inner,
        params: params.clone(), // Pass params to the editor
    })
}

impl NiceEguiApp for PejvakEguiApp {
    fn build(
        &mut self,
        egui_ctx: egui::Context,
        nice_gui_ctx: GuiContext,
        frame: &mut nice_plug_egui::Frame,
    ) -> Result<(), nice_plug_egui::baseview::HandlerError> {
        self.gui_context = Some(nice_gui_ctx.clone());

        // The host may have restored a per-project editor size. Make the
        // clamped window size match what is actually open so the first resize
        // check doesn't force the window to the global default.
        let opened_size = self
            .params
            .editor_size
            .lock()
            .ok()
            .map(|s| sanitize_size(*s));
        if let Some((w, h)) = opened_size {
            if let Ok(mut stored) = self.params.editor_size.lock() {
                *stored = (w, h);
            }
            if let Ok(mut fixed) = self.params.fixed_size.lock() {
                *fixed = Some((w, h));
            }

            // `build()` runs exactly when baseview has created the window and
            // its HWND exists, but before the handler is installed and before
            // the first frame. `EguiEditorState` was created with the size
            // known at instance construction time (the global default before
            // the host restored state), so the newly created window may carry
            // that stale size while `Editor::size()` already reports the
            // restored one. Snap the window now so the real client area equals
            // what the host lays out for us (egui derives its `screen_rect`
            // from `WindowContext::size()` every frame).
            let cur = frame.baseview_window().size();
            let current = (cur.physical.width, cur.physical.height);
            #[cfg(feature = "diag-log")]
            crate::diag::log(&format!(
                "EDITOR_BUILD_SIZE current={}x{} target={}x{}",
                current.0, current.1, w, h
            ));
            if needs_size_sync(current, (w, h)) {
                let res = frame.baseview_window().resize(
                    nice_plug_egui::baseview::dpi::Size::Physical(
                        nice_plug_egui::baseview::dpi::PhysicalSize::new(w, h),
                    ),
                );
                let after = frame.baseview_window().size();
                #[cfg(feature = "diag-log")]
                match &res {
                    Ok(()) => crate::diag::log(&format!(
                        "EDITOR_BUILD_RESIZE from={}x{} to={}x{} now={}x{}",
                        current.0,
                        current.1,
                        w,
                        h,
                        after.physical.width,
                        after.physical.height
                    )),
                    Err(e) => crate::diag::log(&format!(
                        "EDITOR_BUILD_RESIZE from={}x{} to={}x{} failed: {e}",
                        current.0, current.1, w, h
                    )),
                }
                #[cfg(not(feature = "diag-log"))]
                let _ = (res, after);
            }
        }

        self.params.plugin_api.store(
            match nice_gui_ctx.plugin_api() {
                nice_plug::context::PluginApi::Clap => 1,
                nice_plug::context::PluginApi::Vst3 => 2,
                nice_plug::context::PluginApi::Standalone => 0,
            },
            Ordering::Relaxed,
        );
        #[cfg(feature = "diag-log")]
        crate::diag::log(&format!("PLUGIN_API {}", self.params.plugin_api.load(Ordering::Relaxed)));

        egui_ctx.tessellation_options_mut(|opts| {
            opts.feathering = true;
            opts.feathering_size_in_pixels = 1.0;
        });

        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "Monoton".to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../../fonts/Monoton-Regular.ttf"
            ))),
        );
        fonts.families.insert(
            egui::FontFamily::Name("Monoton".into()),
            vec!["Monoton".to_owned()],
        );
        egui_ctx.set_fonts(fonts);
        crate::manual::init();
        Ok(())
    }

    fn resized(&mut self, new_size: nice_plug_egui::baseview::WindowSize) {
        // Keep the persisted size in sync with the real window so the host
        // always gets an accurate `getSize()` (and reopens at the right size).
        let (w, h) = (new_size.physical.width, new_size.physical.height);
        if w == 0 || h == 0 {
            return;
        }
        let (w, h) = sanitize_size((w, h));
        if let Ok(mut size) = self.params.editor_size.lock() {
            if *size != (w, h) {
                *size = (w, h);
            }
        }
        // Once the requested size has landed, the temporary `can_resize`
        // window closes again (no grips). Bumping the generation invalidates
        // the timeout thread that was waiting for this request.
        if let Ok(mut pending) = self.params.pending_size.lock() {
            if *pending == Some((w, h)) {
                *pending = None;
                self.params
                    .resize_active
                    .store(false, Ordering::Relaxed);
                self.params.resize_generation.fetch_add(1, Ordering::Relaxed);
            }
        }
        #[cfg(feature = "diag-log")]
        crate::diag::log(&format!(
            "RESIZED {}x{} dpi={}",
            w, h, new_size.scale_factor
        ));
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut nice_plug_egui::Frame) {
        #[cfg(feature = "diag-log")]
        {
            let (pressed, origin) = ui.input(|i| (i.pointer.any_pressed(), i.pointer.press_origin()));
            if pressed {
                crate::diag::log(&format!("UI_PRESS {:?}", origin));
            }
            let (released, origin) =
                ui.input(|i| (i.pointer.any_released(), i.pointer.press_origin()));
            if released {
                crate::diag::log(&format!("UI_RELEASE {:?}", origin));
            }
        }

        let gui_ctx = match self.gui_context.clone() {
            Some(c) => c,
            None => return,
        };
        let setter = ParamSetter::new(gui_ctx.param_setter());

        let want_update_check = ui.memory(|m| {
            m.data
                .get_temp::<bool>(egui::Id::unique("pejvak_check_updates_requested"))
        }).unwrap_or(false);
        if want_update_check {
            ui.memory_mut(|m| {
                m.data
                    .remove::<bool>(egui::Id::unique("pejvak_check_updates_requested"))
            });
            self.start_update_check(ui.ctx().clone());
        }

        let want_download = ui.memory(|m| {
            m.data
                .get_temp::<(String, String, String, Option<String>, String)>(egui::Id::unique(
                    "pejvak_update_download_request",
                ))
        });
        if let Some((version, url, name, digest, signature_url)) = want_download {
            ui.memory_mut(|m| {
                m.data
                    .remove::<(String, String, String, Option<String>, String)>(egui::Id::unique(
                        "pejvak_update_download_request",
                    ))
            });
            self.start_update_download(
                ui.ctx().clone(),
                version,
                url,
                name,
                digest,
                signature_url,
            );
        }

        let manual_pending = ui.memory(|m| {
            m.data
                .get_temp::<bool>(egui::Id::unique("pejvak_manual_open_pending"))
        }).unwrap_or(false);
        if manual_pending {
            ui.memory_mut(|m| {
                m.data
                    .remove::<bool>(egui::Id::unique("pejvak_manual_open_pending"))
            });
            crate::manual::open_in_browser();
        }

        // Poll at a modest, constant rate. Requiring a frame every 33 ms even
        // while the transport is stopped needlessly re-renders the whole
        // wgpu canvas; at larger UI scales that makes dragging the plugin
        // window visibly laggy in FL Studio. Input events and the short fade
        // animations request their own repaints, so interaction stays snappy.
        let plugin_active = self.params.plugin_active.load(std::sync::atomic::Ordering::Relaxed);
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));

        if let Ok(p) = self.params.current_preset.try_lock() {
            if *p != self.current_preset {
                self.current_preset = p.clone();
            }
        }

        let show_popups = self.params.show_popups.load(Ordering::Relaxed);
        ui.memory_mut(|m| {
            m.data
                .insert_temp(egui::Id::unique("pejvak_show_popups"), show_popups)
        });

        ui.ctx().all_styles_mut(|s| s.interaction.selectable_labels = false);

        let focused = ui.ctx().input(|i| i.focused);
        if self.was_focused == Some(false) && focused {
            ui.ctx().request_repaint();
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
        }
        self.was_focused = Some(focused);

        let now = ui.input(|i| i.time);
        let user_active = ui.input(|i| {
            i.pointer.any_down()
                || i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Key { .. }
                            | egui::Event::MouseWheel { .. }
                            | egui::Event::Text(_)
                            | egui::Event::Paste(_)
                    )
                })
        });
        if user_active {
            self.suppress_until = now + xml::UNDO_SUPPRESS_S;
        }

        let current = xml::capture_undo_snapshot(&self.params, &self.current_preset, self.current_page);
        let has_change = self
            .last_snapshot
            .as_ref()
            .is_some_and(|prev| xml::snapshots_differ(prev, &current, 1.0e-4));

        let history_grace = (now - self.last_history_apply) < 0.8;
        let should_absorb = !has_change || (history_grace && !user_active);

        if self.last_snapshot.is_none() {
            self.last_snapshot = Some(current);
        } else if has_change && now >= self.suppress_until && !should_absorb {
            let prev_owned = self.last_snapshot.take().unwrap();
            self.undo_stack.push_back(prev_owned);
            while self.undo_stack.len() > xml::UNDO_DEPTH {
                self.undo_stack.pop_front();
            }
            self.redo_stack.clear();
            self.suppress_until = now + xml::UNDO_SUPPRESS_S;
            self.last_snapshot = Some(current);
        } else if should_absorb {
            self.last_snapshot = Some(current);
        }

        if !self.initial_size_applied {
            // The host already sized the window from `Editor::size()`, and
            // baseview notifies it again after `show()` if the sizes differ.
            // `PejvakEguiApp::build()` has already snapped the freshly created
            // window to the restored size, so do NOT also poke
            // `ViewportCommand::InnerSize` here: in embedded hosts it only
            // resizes our child window, which leaves the host frame out of sync
            // (and on FL Studio that mismatch ended in a hung GUI).
            self.initial_size_applied = true;
        }

        // Safety net for hosts that restore the persisted `editor_size` after
        // the baseview window already exists: if the live window still
        // disagrees with the restored size, ask egui for a local resize once
        // per target. `ViewportCommand::InnerSize` is applied by egui-baseview
        // after the frame ends, so it cannot re-enter baseview's `WM_SIZE`
        // while this app mutex is held (a direct `SetWindowPos` would).
        {
            let target = self
                .params
                .editor_size
                .lock()
                .ok()
                .map(|s| sanitize_size(*s));
            if let Some(target) = target {
                let ppp = ui.ctx().pixels_per_point().max(0.1) as f64;
                let rect = ui.max_rect().size();
                let window_size = (
                    (rect.x as f64 * ppp).round().max(0.0) as u32,
                    (rect.y as f64 * ppp).round().max(0.0) as u32,
                );
                if needs_size_sync(window_size, target)
                    && self.size_sync_attempted != Some(target)
                {
                    self.size_sync_attempted = Some(target);
                    #[cfg(feature = "diag-log")]
                    crate::diag::log(&format!(
                        "EDITOR_SYNC_SIZE current={}x{} target={}x{}",
                        window_size.0, window_size.1, target.0, target.1
                    ));
                    request_local_resize(ui.ctx(), target.0, target.1);
                }
            }
        }

        self.text_edit_active = Self::read_text_edit_active(ui);
        self.poll_preset_dialog(&setter);

        let now_for_presets = ui.input(|i| i.time);
        if now_for_presets - self.user_presets_last_refresh > 0.5 {
            self.user_presets = xml::user_preset_names();
            self.user_presets_last_refresh = now_for_presets;
        }

        let is_light = self.params.is_light_theme.load(std::sync::atomic::Ordering::Relaxed);
        let current_size = ui.max_rect().size();

        // Removed the forced aspect ratio resizing. The host DAW controls the 
        // outer window size. The draw_editor function will automatically scale 
        // and center the UI to fit whatever size the DAW provides.
        let last_size_id = egui::Id::unique("pejvak_last_window_size");
        let last_size: Option<Vec2> = ui.memory(|m| m.data.get_temp(last_size_id));
        if last_size != Some(current_size) {
            ui.memory_mut(|m| m.data.insert_temp(last_size_id, current_size));
            ui.ctx().request_repaint();
        }

        if ui.input(|i| i.pointer.any_down()) {
            ui.ctx().request_repaint();
        }

        let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.1);
        let step = dt / PAGE_FADE_SECS;
        let engine_step = dt / ENGINE_FADE_SECS;

        if let Some(target) = self.pending_page {
            self.page_fade = (self.page_fade - step).max(0.0);
            if self.page_fade <= 0.0 {
                self.current_page = target;
                self.pending_page = None;
            }
            ui.ctx().request_repaint();
        } else if self.page_fade < 1.0 {
            self.page_fade = (self.page_fade + step).min(1.0);
            ui.ctx().request_repaint();
        }

        let param_engine = self.params.ffdn.use_ffdn.value();
        let visual_target = self.pending_engine.unwrap_or(self.current_engine_ffdn);
        if param_engine != visual_target {
            if param_engine == self.current_engine_ffdn {
                self.pending_engine = None;
            } else {
                self.pending_engine = Some(param_engine);
            }
        }

        if let Some(target) = self.pending_engine {
            self.engine_fade = (self.engine_fade - engine_step).max(0.0);
            if self.engine_fade <= 0.0 {
                self.current_engine_ffdn = target;
                self.pending_engine = None;
            }
            ui.ctx().request_repaint();
        } else if self.engine_fade < 1.0 {
            self.engine_fade = (self.engine_fade + engine_step).min(1.0);
            ui.ctx().request_repaint();
        }

        let params = self.params.clone();
        let user_presets = self.user_presets.clone();
        let mut current_preset = std::mem::take(&mut self.current_preset);
        let mut current_page = self.current_page;
        let mut pending_page = self.pending_page;
        let fade = self.page_fade;
        let engine_fade = self.engine_fade;
        let use_ffdn_visual = self.current_engine_ffdn;

        let undo_available_pre = !self.undo_stack.is_empty();
        let redo_available_pre = !self.redo_stack.is_empty();

        let undo_label = self
            .undo_stack
            .back()
            .and_then(|target| {
                self.last_snapshot
                    .as_ref()
                    .map(|cur| xml::summarize_diff(cur, target))
            })
            .unwrap_or_default();
        let redo_label = self
            .redo_stack
            .last()
            .and_then(|target| {
                self.last_snapshot
                    .as_ref()
                    .map(|cur| xml::summarize_diff(cur, target))
            })
            .unwrap_or_default();

        let mut pending_action: Option<HistoryAction> = None;
        let update_phase = self.update_phase.clone();
        let update_busy = self.update_busy.clone();

        let handle_color = if is_light {
            egui::Color32::from_rgb(0x40, 0x40, 0x40)
        } else {
            egui::Color32::from_rgb(0xC0, 0xC0, 0xC0)
        };
        let mut temp_style = ui.style().as_ref().clone();
        temp_style.visuals.widgets.noninteractive.fg_stroke.color = handle_color;
        temp_style.visuals.widgets.active.fg_stroke.color = handle_color;
        temp_style.visuals.widgets.inactive.fg_stroke.color = handle_color;
        temp_style.visuals.widgets.hovered.fg_stroke.color = handle_color;
        ui.set_style(temp_style);

        // Ensure the window fills the entire available space provided by the host,
        // so there are no mismatched borders or empty gaps on the edges.
        let screen = ui.max_rect();

        let theme = {
            let t = ui.ctx().animate_bool_with_time(
                egui::Id::unique("pejvak_theme_fade"),
                is_light,
                0.28,
            );
            Theme::dark().lerp(&Theme::light(), t)
        };

        let scale = (screen.width() / WINDOW_W as f32)
            .min(screen.height() / WINDOW_H as f32)
            .clamp(0.25, 2.6);

        let mut style: egui::Style = (**ui.style()).clone();
        style.visuals.dark_mode = !is_light;
        style.visuals.panel_fill = Color32::TRANSPARENT;
        style.visuals.window_fill = theme.bg_top;
        style.visuals.override_text_color = Some(theme.txt);
        style.spacing.item_spacing = Vec2::new(PAGE_GAP * scale, PAGE_GAP * scale);
        ui.set_style(style);

        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(screen.left_top(), theme.bg_top);
        mesh.colored_vertex(screen.right_top(), theme.bg_top);
        mesh.colored_vertex(screen.right_bottom(), theme.bg_bottom);
        mesh.colored_vertex(screen.left_bottom(), theme.bg_bottom);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(egui::Shape::mesh(mesh));

        draw_editor(
            ui,
            &params,
            &setter,
            &theme,
            scale,
            is_light,
            &mut current_preset,
            &user_presets,
            &mut current_page,
            &mut pending_page,
            fade,
            engine_fade,
            use_ffdn_visual,
            undo_available_pre,
            redo_available_pre,
            &undo_label,
            &redo_label,
            &mut pending_action,
        );

        overlay::draw_modal_panel(ui, &theme, scale, &update_phase, &update_busy);

        if !plugin_active {
            overlay::draw_plugin_disabled_overlay(ui, &theme, scale);
        }

        {
            let force_id = egui::Id::unique("pejvak_force_undo_commit_at");
            let commit_at: f64 = ui.memory(|m| m.data.get_temp(force_id).unwrap_or(0.0));
            let now = ui.input(|i| i.time);

            if commit_at > 0.0 {
                if now >= commit_at {
                    ui.memory_mut(|m| m.data.remove::<f64>(force_id));
                    let current = xml::capture_undo_snapshot(
                        &self.params,
                        &current_preset,
                        self.current_page,
                    );
                    if let Some(prev) = self.last_snapshot.take() {
                        if xml::snapshots_differ(&prev, &current, 1.0e-4) {
                            self.undo_stack.push_back(prev);
                            while self.undo_stack.len() > xml::UNDO_DEPTH {
                                self.undo_stack.pop_front();
                            }
                            self.redo_stack.clear();
                            self.suppress_until = now + xml::UNDO_SUPPRESS_S;
                            self.last_snapshot = Some(current);
                        } else {
                            self.last_snapshot = Some(prev);
                        }
                    } else {
                        self.last_snapshot = Some(current);
                    }
                } else {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(20));
                }
            }
        }

        if let Some(act) = pending_action {
            let now = ui.input(|i| i.time);
            let result = match act {
                HistoryAction::Undo => self.do_undo(&setter, now),
                HistoryAction::Redo => self.do_redo(&setter, now),
            };
            if let Some((name, target_page)) = result {
                current_preset = name;
                if target_page != current_page && pending_page.is_none() {
                    pending_page = Some(target_page);
                }
            }
            ui.ctx().request_repaint();
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
        }

        let mut has_star = false;
        ui.input(|i| {
            for ev in &i.events {
                if let egui::Event::Text(t) = ev {
                    if t == "*" { has_star = true; }
                }
            }
        });

        if !self.text_edit_active {
            #[cfg(target_os = "windows")]
            {
                // Loop prevention: Check if this key was just forwarded to the host.
                // If so, ignore it because the host is probably echoing it back.
                let ignore_key = {
                    if let Ok(last) = LAST_FORWARDED_KEY.lock() {
                        if let Some((k, t)) = *last {
                            if t.elapsed().as_millis() < 50 {
                                Some(k)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                let key_events: Vec<(egui::Key, bool)> = ui.input(|i| {
                    i.events
                        .iter()
                        .filter_map(|ev| {
                            if let egui::Event::Key {
                                key,
                                pressed,
                                repeat,
                                ..
                            } = ev
                            {
                                if *repeat {
                                    None
                                } else if has_star && (*key == egui::Key::Num8) {
                                    // Skip Num8 because it's part of the '*' key
                                    None
                                } else if Some(*key) == ignore_key {
                                    // Ignore echoed keys from the DAW
                                    None
                                } else {
                                    Some((*key, *pressed))
                                }
                            } else {
                                None
                            }
                        })
                        .collect()
                });
                for (key, pressed) in key_events {
                    forward_key_to_daw(key, pressed);
                }
                if has_star {
                    forward_key_to_daw_star();
                }
            }
        }
        self.current_preset = current_preset;

        if let Ok(mut p) = self.params.current_preset.try_lock() {
            if *p != self.current_preset {
                *p = self.current_preset.clone();
            }
        }
        self.current_page = current_page;
        self.pending_page = pending_page;
    }
}

impl PejvakEguiApp {
    fn poll_preset_dialog(&mut self, setter: &ParamSetter) {
        // Take the paths out and release the dialog lock before touching disk:
        // parsing or writing a preset must not block the dialog gate.
        let (save_path, load_path) = {
            let mut st = self
                .params
                .preset_dialog
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (st.save_path.take(), st.load_path.take())
        };
        let mut touched_disk = false;

        if let Some(path) = save_path {
            let xml_content = xml::params_to_xml(&self.params);
            // Small preset (a few KiB): write atomically on the GUI thread so
            // failure is known immediately and the preset name only changes
            // after the file is safely on disk.
            if xml::save_preset_atomic(&path, &xml_content).is_ok() {
                if let Some(name) = path.file_stem().and_then(|x| x.to_str()) {
                    self.current_preset = name.to_string();
                }
            } else {
                #[cfg(feature = "diag-log")]
                crate::diag::log("PRESET_SAVE_FAILED");
            }
            touched_disk = true;
        }

        if let Some(path) = load_path {
            if let Some(parsed) = xml::xml_to_params(&path) {
                xml::apply_cloudseed_partial(&self.params, setter, &parsed.cloudseed);
                xml::apply_texture_params(&self.params, setter, &parsed.texture, &parsed.enabled);
                if let Some(order) = parsed.texture_order {
                    xml::apply_texture_order(&self.params, order);
                }
                if let Some(eq) = parsed.eq_enabled {
                    xml::apply_eq_master(&self.params, setter, eq);
                }
                xml::apply_ffdn_params(&self.params, setter, &parsed.ffdn);
                xml::apply_illusion_params(
                    &self.params,
                    setter,
                    &parsed.illusion,
                    parsed.illusion_enabled,
                    parsed.illusion_seen,
                );
                if let Some(stem) = path.file_stem().and_then(|x| x.to_str()) {
                    self.current_preset = stem.to_string();
                }
            }
            touched_disk = true;
        }

        if touched_disk {
            self.user_presets_last_refresh = f64::NEG_INFINITY;
        }
    }

    fn do_undo(&mut self, setter: &ParamSetter, now: f64) -> Option<(String, EditorPage)> {
        let target = self.undo_stack.pop_back()?;
        let target_name = target.preset_name.clone();
        let target_page = target.page;

        if let Some(cur) = self.last_snapshot.take() {
            self.redo_stack.push(cur);
        }

        xml::apply_undo_snapshot(&self.params, setter, &target);
        self.last_snapshot = Some(target);
        self.suppress_until = now + xml::UNDO_SUPPRESS_S;
        self.last_history_apply = now;

        Some((target_name, target_page))
    }

    fn do_redo(&mut self, setter: &ParamSetter, now: f64) -> Option<(String, EditorPage)> {
        let target = self.redo_stack.pop()?;
        let target_name = target.preset_name.clone();
        let target_page = target.page;

        if let Some(cur) = self.last_snapshot.take() {
            self.undo_stack.push_back(cur);
            while self.undo_stack.len() > xml::UNDO_DEPTH {
                self.undo_stack.pop_front();
            }
        }

        xml::apply_undo_snapshot(&self.params, setter, &target);
        self.last_snapshot = Some(target);
        self.suppress_until = now + xml::UNDO_SUPPRESS_S;
        self.last_history_apply = now;

        Some((target_name, target_page))
    }

    fn start_update_check(&self, ctx: egui::Context) {
        use std::sync::atomic::Ordering;
        if self.update_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let phase = self.update_phase.clone();
        let busy = self.update_busy.clone();
        if let Ok(mut p) = phase.lock() {
            *p = crate::updater::UpdatePhase::Checking;
        }
        ctx.request_repaint();

        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::updater::check_now()
            }))
            .unwrap_or_else(|_| {
                crate::updater::UpdatePhase::Error(
                    "Update check crashed unexpectedly. Please try again.".to_string(),
                )
            });

            if let Ok(mut p) = phase.lock() {
                *p = result;
            }
            busy.store(false, Ordering::SeqCst);
            ctx.request_repaint();
        });
    }

    fn start_update_download(
        &self,
        ctx: egui::Context,
        version: String,
        url: String,
        name: String,
        digest: Option<String>,
        signature_url: String,
    ) {
        use std::sync::atomic::Ordering;
        if self.update_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let phase = self.update_phase.clone();
        let busy = self.update_busy.clone();
        if let Ok(mut p) = phase.lock() {
            *p = crate::updater::UpdatePhase::Downloading {
                version: version.clone(),
            };
        }
        ctx.request_repaint();

        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::updater::download_installer(&url, &signature_url, &name, digest.as_deref())
            }))
            .unwrap_or_else(|_| {
                Err("Download crashed unexpectedly. Please try again.".to_string())
            });

            let phase_result = match result {
                Ok(path) => crate::updater::UpdatePhase::Downloaded { version, path },
                Err(e) => crate::updater::UpdatePhase::Error(e),
            };

            if let Ok(mut p) = phase.lock() {
                *p = phase_result;
            }
            busy.store(false, Ordering::SeqCst);
            ctx.request_repaint();
        });
    }

    fn read_text_edit_active(ui: &Ui) -> bool {
        ui.memory(|m| {
            // If nothing is focused in egui, we are definitely not typing.
            // This prevents the flag from getting stuck if a text box is destroyed.
            if m.focused().is_none() {
                return false;
            }
            let slot_active = m
                .data
                .get_temp::<egui::Id>(egui::Id::unique("pejvak_current_editing"))
                .is_some();
            let flag_active = m
                .data
                .get_temp::<bool>(egui::Id::unique("pejvak_text_edit_active"))
                .unwrap_or(false);
            slot_active || flag_active
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_editor(
    ui: &mut Ui,
    p: &Arc<PejvakRvbParams>,
    s: &ParamSetter,
    t: &Theme,
    scale: f32,
    is_light: bool,
    current_preset: &mut String,
    user_presets: &[String],
    current_page: &mut EditorPage,
    pending_page: &mut Option<EditorPage>,
    fade: f32,
    engine_fade: f32,
    use_ffdn_visual: bool,
    undo_available: bool,
    redo_available: bool,
    undo_label: &str,
    redo_label: &str,
    pending_action: &mut Option<HistoryAction>,
) {
    egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: (OUTER_MARGIN_H * scale).round() as i8,
            right: (OUTER_MARGIN_H * scale).round() as i8,
            top: (OUTER_MARGIN_V * scale).round() as i8,
            bottom: (OUTER_MARGIN_V * scale).round() as i8,
        })
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = -6.0 * scale;
                    ui.label(
                        egui::RichText::new("PEJVAK   RVB")
                            .font(egui::FontId::new(
                                24.0 * scale,
                                egui::FontFamily::Name("Monoton".into()),
                            ))
                            .color(t.logo),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "HYBRID ALGORITHMIC REVERB  ·  v{}",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .size(10.0 * scale)
                        .color(t.dim2),
                    );
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let gap = HEADER_GAP * scale;
                    let tight = HEADER_TIGHT_GAP * scale;

                    header::theme_toggle_button(ui, t, is_light, p, scale);
                    ui.add_space(tight);
                    header::menu_button(ui, t, scale, p);
                    ui.add_space(gap);

                    presets_ui::preset_menu(ui, t, p, s, scale, current_preset, user_presets);
                    ui.add_space(gap);

                    let (undo_clicked, redo_clicked) = header::history_switch(
                        ui,
                        t,
                        undo_available,
                        redo_available,
                        undo_label,
                        redo_label,
                        scale,
                    );
                    if undo_clicked {
                        *pending_action = Some(HistoryAction::Undo);
                    }
                    if redo_clicked {
                        *pending_action = Some(HistoryAction::Redo);
                    }
                    ui.add_space(gap);

                    const BYPASS_ORANGE: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x8C, 0x42);
                    const FREEZE_ICE: egui::Color32 = egui::Color32::from_rgb(0x7D, 0xD3, 0xFC);
                    const INTERP_GREEN: egui::Color32 = egui::Color32::from_rgb(0x7D, 0xDB, 0x88);

                    header::header_toggle_group(
                        ui,
                        t,
                        &[
                            ("Bypass", &p.global.bypass, BYPASS_ORANGE),
                            ("Freeze", &p.global.freeze, FREEZE_ICE),
                            ("Interp", &p.switches.interpolation, INTERP_GREEN),
                        ],
                        s,
                        scale,
                    );
                    ui.add_space(gap);

                    header::engine_switch_header(ui, t, p.ffdn.use_ffdn.value(), p, s, scale);
                    ui.add_space(gap);

                    header::texture_kill_button(ui, t, p, s, scale);
                    ui.add_space(gap);

                    let active_page = pending_page.unwrap_or(*current_page);
                    if let Some(target) = header::header_tabs(ui, t, active_page, scale) {
                        if pending_page.is_none() && fade >= 1.0 && target != *current_page {
                            *pending_page = Some(target);
                        }
                    }
                });
            });

            let sep_y = ui.cursor().top() + PAGE_GAP * 0.5 * scale;
            ui.painter().line_segment(
                [
                    Pos2::new(ui.max_rect().left(), sep_y),
                    Pos2::new(ui.max_rect().right(), sep_y),
                ],
                Stroke::new(1.0, t.line),
            );
            ui.add_space(PAGE_GAP * 2.0 * scale);

            let body_w = ui.available_width();
            let body_alpha = (fade * smoothstep(engine_fade)).max(0.05);

            ui.vertical(|ui| {
                ui.set_min_width(body_w);
                ui.set_max_width(body_w);
                ui.multiply_opacity(body_alpha);
                match *current_page {
                    EditorPage::Main => {
                        pages::draw_main_page(ui, p, s, t, scale, is_light, use_ffdn_visual);
                    }
                    EditorPage::Texture => {
                        pages::draw_texture_page(ui, p, s, t, scale);
                    }
                }
                ui.multiply_opacity(1.0);
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn sanitize_size_maps_zero_to_default() {
        assert_eq!(sanitize_size((0, 0)), (WINDOW_W, WINDOW_H));
        assert_eq!(sanitize_size((1100, 0)), (WINDOW_W, WINDOW_H));
    }

    #[test]
    fn sanitize_size_preserves_legitimate_sizes() {
        assert_eq!(sanitize_size((1100, 570)), (1100, 570));
        assert_eq!(sanitize_size((2200, 1140)), (2200, 1140));
        assert_eq!(sanitize_size((4400, 2280)), (4400, 2280));
    }

    #[test]
    fn sanitize_size_clamps_absurd_values() {
        assert_eq!(sanitize_size((u32::MAX, u32::MAX)), (7680, 4320));
        assert_eq!(sanitize_size((1, 1)), (550, 285));
    }

    #[test]
    fn needs_size_sync_detects_mismatch() {
        assert!(needs_size_sync((1320, 684), (1210, 627)));
        assert!(needs_size_sync((1210, 627), (1320, 684)));
    }

    #[test]
    fn needs_size_sync_ignores_match() {
        assert!(!needs_size_sync((1210, 627), (1210, 627)));
        assert!(!needs_size_sync((WINDOW_W, WINDOW_H), (WINDOW_W, WINDOW_H)));
    }

    #[test]
    fn needs_size_sync_ignores_zero_window() {
        assert!(!needs_size_sync((0, 0), (1210, 627)));
        assert!(!needs_size_sync((0, 627), (1210, 627)));
        assert!(!needs_size_sync((1210, 0), (1210, 627)));
    }

    #[test]
    fn needs_size_sync_ignores_zero_target() {
        assert!(!needs_size_sync((1320, 684), (0, 0)));
        assert!(!needs_size_sync((1320, 684), (0, 627)));
        assert!(!needs_size_sync((1320, 684), (1210, 0)));
    }

    #[test]
    fn scaled_window_size_is_physical() {
        assert_eq!(scaled_window_size(100, 1.0), (1100, 570));
        assert_eq!(scaled_window_size(100, 2.0), (2200, 1140));
        assert_eq!(scaled_window_size(50, 2.0), (1100, 570));
    }

    #[test]
    fn default_window_size_is_never_below_the_design_size() {
        let (w, h) = default_window_size();
        assert!(w >= WINDOW_W, "default width {w} below design width");
        assert!(h >= WINDOW_H, "default height {h} below design height");
        assert_eq!((w, h), sanitize_size((w, h)));
    }

    #[test]
    fn resize_timeout_only_expires_latest_request() {
        let params = Arc::new(PejvakRvbParams::default());
        let first = begin_resize_request(&params, (1210, 627));
        assert!(params.resize_active.load(Ordering::Relaxed));
        assert_eq!(*params.pending_size.lock().unwrap(), Some((1210, 627)));
        assert_eq!(*params.fixed_size.lock().unwrap(), Some((1210, 627)));

        let second = begin_resize_request(&params, (1320, 684));
        assert!(second > first, "generation token must advance");
        assert!(params.resize_active.load(Ordering::Relaxed));

        // A stale timeout from the first click must not touch the new request.
        assert!(!expire_resize_request(&params, first, (1210, 627)));
        assert!(params.resize_active.load(Ordering::Relaxed));
        assert_eq!(*params.pending_size.lock().unwrap(), Some((1320, 684)));

        // The current timeout expires the window and clears the target.
        assert!(expire_resize_request(&params, second, (1320, 684)));
        assert!(!params.resize_active.load(Ordering::Relaxed));
        assert_eq!(*params.pending_size.lock().unwrap(), None);
        assert_eq!(*params.fixed_size.lock().unwrap(), Some((1320, 684)));
    }

    #[test]
    fn resize_timeout_is_stale_even_for_repeated_target() {
        let params = Arc::new(PejvakRvbParams::default());
        let first = begin_resize_request(&params, (1210, 627));
        let second = begin_resize_request(&params, (1210, 627));
        assert!(!expire_resize_request(&params, first, (1210, 627)));
        assert!(params.resize_active.load(Ordering::Relaxed));
        assert_eq!(*params.pending_size.lock().unwrap(), Some((1210, 627)));
        assert!(expire_resize_request(&params, second, (1210, 627)));
        assert_eq!(*params.pending_size.lock().unwrap(), None);
    }
}
