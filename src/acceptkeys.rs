//! The Accept key settings window: add any number of keys or key
//! combinations that insert a suggestion, remove them, or reset to defaults.
//!
//! Drawn like the Custom words (words.rs) and Sounds (sounds.rs) windows,
//! following Windows light/dark mode, accent color, and per-monitor DPI.

use std::cell::RefCell;
use std::ffi::c_void;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::panel::{self, palette, text, Canvas, Palette};
use crate::settings::{self, AcceptKey};
use crate::theme::Theme;
use crate::tray;

// Sizes are at 96 DPI.
const WIDTH: i32 = 380;
const HEIGHT: i32 = 440;
const PAD: i32 = 16;
const TOP_PAD: i32 = 14;
const BAR_H: i32 = 36;
const RESET_W: i32 = 74;
const STATUS_TOP: i32 = 56;
const STATUS_H: i32 = 24;
const HEADER_TOP: i32 = 84;
const HEADER_H: i32 = 22;
const LIST_TOP: i32 = 108;
const ROW: i32 = 34;
const REMOVE_W: i32 = 30;

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

fn px(v: i32, dpi: i32) -> i32 {
    v * dpi / 96
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Add,
    Reset,
    Row(usize),
    Remove(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
struct Modifiers {
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
}

impl Modifiers {
    fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }

    fn label(self) -> String {
        let mut parts = Vec::with_capacity(4);
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.win {
            parts.push("Win");
        }
        parts.join("+")
    }
}

#[derive(Clone, Copy, Default, Debug)]
struct RecorderState {
    recording: bool,
    pending_mod: Option<u32>,
    held: Modifiers,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RecordOutcome {
    None,
    Redraw,
    Cancelled,
    Added(AcceptKey),
    Error(&'static str),
}

impl RecorderState {
    fn start(&mut self) {
        self.recording = true;
        self.pending_mod = None;
        self.held = Modifiers::default();
    }

    fn cancel(&mut self) {
        self.recording = false;
        self.pending_mod = None;
        self.held = Modifiers::default();
    }

    fn key_down(&mut self, vk: u32, mods: Modifiers, existing: &[AcceptKey]) -> RecordOutcome {
        if !self.recording {
            return RecordOutcome::None;
        }
        self.held = mods;
        if is_any_modifier_vk(vk) {
            let other_held = match vk {
                0xA2 | 0xA3 => mods.alt || mods.shift || mods.win,
                0xA4 | 0xA5 => mods.ctrl || mods.shift || mods.win,
                0xA0 | 0xA1 => mods.ctrl || mods.alt || mods.win,
                _ => true,
            };
            self.pending_mod = if !other_held && AcceptKey::is_modifier_vk(vk) {
                Some(vk)
            } else {
                None
            };
            return RecordOutcome::Redraw;
        }
        self.pending_mod = None;
        if vk == 0x1B && !mods.any() {
            self.cancel();
            return RecordOutcome::Cancelled;
        }
        let candidate = AcceptKey {
            ctrl: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
            win: mods.win,
            vk,
        };
        if let Err(msg) = candidate.validate() {
            return RecordOutcome::Error(msg);
        }
        if existing.contains(&candidate) {
            return RecordOutcome::Error("That shortcut is already in the list.");
        }
        self.cancel();
        RecordOutcome::Added(candidate)
    }

    fn key_up(&mut self, vk: u32, mods: Modifiers, existing: &[AcceptKey]) -> RecordOutcome {
        if !self.recording {
            return RecordOutcome::None;
        }
        self.held = mods;
        if self.pending_mod == Some(vk) {
            self.pending_mod = None;
            let candidate = AcceptKey::key(vk);
            if existing.contains(&candidate) {
                return RecordOutcome::Error("That shortcut is already in the list.");
            }
            self.cancel();
            return RecordOutcome::Added(candidate);
        }
        RecordOutcome::Redraw
    }
}

fn is_any_modifier_vk(vk: u32) -> bool {
    AcceptKey::is_modifier_vk(vk) || matches!(vk, 0x10..=0x12 | 0x5B | 0x5C)
}

struct View {
    hwnd: isize,
    dpi: i32,
    theme: Theme,
    items: Vec<AcceptKey>,
    top: usize,
    selected: Option<usize>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    tracking: bool,
    recorder: RecorderState,
    status: String,
    status_error: bool,
}

struct Fonts {
    dpi: i32,
    section: HFONT,
    body: HFONT,
    small: HFONT,
}

thread_local! {
    // Never borrowed across a Win32 call: those can re-enter the window procedure.
    static VIEW: RefCell<View> = const { RefCell::new(View {
        hwnd: 0,
        dpi: 96,
        theme: Theme::DEFAULT,
        items: Vec::new(),
        top: 0,
        selected: None,
        hover: None,
        pressed: None,
        tracking: false,
        recorder: RecorderState {
            recording: false,
            pending_mod: None,
            held: Modifiers { ctrl: false, alt: false, shift: false, win: false },
        },
        status: String::new(),
        status_error: false,
    }) };
    static FONTS: RefCell<Option<Fonts>> = const { RefCell::new(None) };
}

fn view<R>(f: impl FnOnce(&mut View) -> R) -> R {
    VIEW.with(|v| f(&mut v.borrow_mut()))
}

fn handle(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

fn with_fonts<R>(dpi: i32, f: impl FnOnce(&Fonts) -> R) -> R {
    FONTS.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().is_some_and(|fonts| fonts.dpi != dpi) {
            if let Some(old) = slot.take() {
                unsafe {
                    for font in [old.section, old.body, old.small] {
                        let _ = DeleteObject(font);
                    }
                }
            }
        }
        f(slot.get_or_insert_with(|| unsafe {
            crate::win::load_fonts();
            let make = |size: i32, weight: i32| {
                CreateFontW(
                    -px(size, dpi),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    0,
                    w!("Segoe UI"),
                )
            };
            Fonts { dpi, section: make(12, 600), body: make(14, 400), small: make(12, 400) }
        }))
    })
}

// -------------------------------------------------------------------- layout ---
struct Layout {
    add: RECT,
    reset: RECT,
    status: RECT,
    header: RECT,
    list: RECT,
}

fn layout(w: i32, h: i32, dpi: i32) -> Layout {
    let v = |n: i32| px(n, dpi);
    let (left, right) = (v(PAD), w - v(PAD));
    let band = |top: i32, height: i32| RECT { left, top: v(top), right, bottom: v(top + height) };
    let reset = RECT { left: right - v(RESET_W), top: v(TOP_PAD), right, bottom: v(TOP_PAD + BAR_H) };
    let add = RECT { left, top: v(TOP_PAD), right: reset.left - v(8), bottom: v(TOP_PAD + BAR_H) };
    Layout {
        add,
        reset,
        status: band(STATUS_TOP, STATUS_H),
        header: band(HEADER_TOP, HEADER_H),
        list: RECT { left, top: v(LIST_TOP), right, bottom: (h - v(12)).max(v(LIST_TOP + ROW)) },
    }
}

fn visible_rows(list: &RECT, dpi: i32) -> usize {
    ((list.bottom - list.top) / px(ROW, dpi).max(1)).max(1) as usize
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn hit_at(x: i32, y: i32, w: i32, h: i32) -> Option<Hit> {
    let (dpi, top, count) = view(|v| (v.dpi, v.top, v.items.len()));
    let l = layout(w, h, dpi);
    if inside(&l.add, x, y) {
        return Some(Hit::Add);
    }
    if inside(&l.reset, x, y) {
        return Some(Hit::Reset);
    }
    if inside(&l.list, x, y) {
        let row = ((y - l.list.top) / px(ROW, dpi).max(1)) as usize;
        let index = top + row;
        if row < visible_rows(&l.list, dpi) && index < count {
            return Some(if x >= l.list.right - px(REMOVE_W, dpi) {
                Hit::Remove(index)
            } else {
                Hit::Row(index)
            });
        }
    }
    None
}

fn client_size(window: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut r) };
    (r.right, r.bottom)
}

// ---------------------------------------------------------------- public API ---

/// True if `window` is this window, so the keyboard hook leaves it alone.
pub fn owns(window: HWND) -> bool {
    let raw = view(|v| v.hwnd);
    raw != 0 && raw == window.0 as isize
}

fn is_open() -> bool {
    let raw = view(|v| v.hwnd);
    raw != 0 && unsafe { IsWindowVisible(handle(raw)) }.as_bool()
}

pub fn show() {
    let Some(window) = ensure_window() else { return };
    unsafe {
        if is_open() {
            let _ = SetForegroundWindow(window);
            return;
        }
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let dpi = dpi_x as i32;
        let theme = Theme::current();
        crate::theme::apply(window, &theme);
        let keys = tray::accept_keys();
        view(|v| {
            v.dpi = dpi;
            v.theme = theme;
            v.items = keys;
            v.top = 0;
            v.selected = None;
            v.hover = None;
            v.pressed = None;
            v.tracking = false;
            v.recorder.cancel();
            v.status.clear();
            v.status_error = false;
        });
        let mut frame = RECT { left: 0, top: 0, right: px(WIDTH, dpi), bottom: px(HEIGHT, dpi) };
        let _ = AdjustWindowRectExForDpi(&mut frame, STYLE, false, WINDOW_EX_STYLE(0), dpi as u32);
        let work = info.rcWork;
        let width = (frame.right - frame.left).min(work.right - work.left);
        let height = (frame.bottom - frame.top).min(work.bottom - work.top);
        let x = work.left + (work.right - work.left - width) / 2;
        let y = work.top + (work.bottom - work.top - height) / 2;
        let _ = SetWindowPos(window, HWND_TOP, x, y, width, height, SWP_SHOWWINDOW);
        let _ = InvalidateRect(window, None, false);
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(window);
    }
}

pub fn hide() {
    if is_open() {
        view(|v| v.recorder.cancel());
        unsafe {
            let _ = ShowWindow(handle(view(|v| v.hwnd)), SW_HIDE);
        }
    }
}

fn ensure_window() -> Option<HWND> {
    let raw = view(|v| v.hwnd);
    if raw != 0 {
        return Some(handle(raw));
    }
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(acceptkeys_proc),
            hInstance: instance.into(),
            lpszClassName: w!("TypeFlowAcceptKeys"),
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("TypeFlowAcceptKeys"),
            w!("TypeFlow — Accept key"),
            STYLE,
            0,
            0,
            WIDTH,
            HEIGHT,
            None,
            None,
            instance,
            None,
        )
        .ok()?;
        view(|v| v.hwnd = window.0 as isize);
        Some(window)
    }
}

fn redraw() {
    let raw = view(|v| v.hwnd);
    if raw != 0 {
        unsafe {
            let _ = InvalidateRect(handle(raw), None, false);
        }
    }
}

fn set_status(text: String, error: bool) {
    view(|v| {
        v.status = text;
        v.status_error = error;
    });
    redraw();
}

fn settle_list(window: HWND) {
    let (w, h) = client_size(window);
    view(|v| {
        let rows = visible_rows(&layout(w, h, v.dpi).list, v.dpi);
        let last = v.items.len().saturating_sub(rows);
        v.top = v.top.min(last);
        if let Some(sel) = v.selected {
            if sel >= v.items.len() {
                v.selected = v.items.len().checked_sub(1);
            }
            if let Some(sel) = v.selected {
                if sel < v.top {
                    v.top = sel;
                } else if sel >= v.top + rows {
                    v.top = sel + 1 - rows;
                }
            }
        }
    });
}

fn save_items(items: Vec<AcceptKey>) {
    tray::set_accept_keys(items);
    settings::save(&tray::current());
    panel::refresh();
}

fn remove_item(window: HWND, index: usize) {
    let removed = view(|v| {
        if index < v.items.len() {
            let key = v.items.remove(index);
            if v.items.is_empty() {
                v.selected = None;
            } else {
                v.selected = Some(index.min(v.items.len() - 1));
            }
            Some((key, v.items.clone()))
        } else {
            None
        }
    });
    if let Some((key, items)) = removed {
        save_items(items);
        settle_list(window);
        set_status(format!("Removed {}", key.label()), false);
    }
}

fn reset_defaults(window: HWND) {
    let defaults = settings::default_accept_keys();
    view(|v| {
        v.items = defaults.clone();
        v.selected = None;
        v.top = 0;
        v.recorder.cancel();
    });
    save_items(defaults);
    settle_list(window);
    set_status("Reset to Tab and Right Ctrl".to_string(), false);
}

fn activate(window: HWND, hit: Hit) {
    match hit {
        Hit::Add => {
            view(|v| {
                if v.recorder.recording {
                    v.recorder.cancel();
                } else {
                    v.recorder.start();
                    v.status.clear();
                    v.status_error = false;
                }
            });
            redraw();
        }
        Hit::Reset => reset_defaults(window),
        Hit::Row(i) => {
            view(|v| v.selected = Some(i));
            redraw();
        }
        Hit::Remove(i) => remove_item(window, i),
    }
}

unsafe fn key_down_bit(vk: VIRTUAL_KEY) -> bool {
    GetKeyState(vk.0 as i32) < 0
}

unsafe fn current_modifiers() -> Modifiers {
    Modifiers {
        ctrl: key_down_bit(VK_CONTROL),
        alt: key_down_bit(VK_MENU),
        shift: key_down_bit(VK_SHIFT),
        win: key_down_bit(VK_LWIN) || key_down_bit(VK_RWIN),
    }
}

unsafe fn resolve_vk(wparam: WPARAM, lparam: LPARAM) -> u32 {
    let vk = (wparam.0 & 0xFFFF) as u32;
    match vk {
        0x10 => {
            let scan = ((lparam.0 >> 16) & 0xFF) as u32;
            let mapped = MapVirtualKeyW(scan, MAPVK_VSC_TO_VK_EX);
            if mapped == 0xA1 { 0xA1 } else { 0xA0 }
        }
        0x11 => {
            if (lparam.0 & (1 << 24)) != 0 { 0xA3 } else { 0xA2 }
        }
        0x12 => {
            if (lparam.0 & (1 << 24)) != 0 { 0xA5 } else { 0xA4 }
        }
        _ => vk,
    }
}

fn apply_record_outcome(window: HWND, outcome: RecordOutcome) {
    match outcome {
        RecordOutcome::None => {}
        RecordOutcome::Redraw => redraw(),
        RecordOutcome::Cancelled => set_status(String::new(), false),
        RecordOutcome::Error(msg) => set_status(msg.to_string(), true),
        RecordOutcome::Added(key) => {
            let items = view(|v| {
                v.items.push(key);
                v.selected = Some(v.items.len() - 1);
                v.items.clone()
            });
            save_items(items);
            settle_list(window);
            set_status(format!("Added {}", key.label()), false);
        }
    }
}

// -------------------------------------------------------------- window proc ---
unsafe extern "system" fn acceptkeys_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let mouse = || ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
    let hit = || {
        let (x, y) = mouse();
        let (w, h) = client_size(window);
        hit_at(x, y, w, h)
    };
    match msg {
        WM_PAINT => paint(window),
        WM_ERASEBKGND => return LRESULT(1),
        WM_MOUSEMOVE => {
            if !view(|v| v.tracking) {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
                view(|v| v.tracking = true);
            }
            let now = hit();
            if view(|v| v.hover != now) {
                view(|v| v.hover = now);
                redraw();
            }
        }
        WM_MOUSELEAVE_MSG => {
            view(|v| {
                v.tracking = false;
                v.hover = None;
                v.pressed = None;
            });
            redraw();
        }
        WM_LBUTTONDOWN => {
            let now = hit();
            view(|v| v.pressed = now);
            redraw();
        }
        WM_LBUTTONUP => {
            let now = hit();
            let pressed = view(|v| v.pressed.take());
            redraw();
            if let Some(h) = now.filter(|_| now == pressed) {
                activate(window, h);
            }
        }
        WM_MOUSEWHEEL => {
            let delta = (wparam.0 >> 16) as u16 as i16;
            let (w, h) = client_size(window);
            view(|v| {
                let rows = visible_rows(&layout(w, h, v.dpi).list, v.dpi);
                let last = v.items.len().saturating_sub(rows);
                v.top = if delta < 0 { (v.top + 2).min(last) } else { v.top.saturating_sub(2) };
            });
            redraw();
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let repeat = (lparam.0 & (1 << 30)) != 0;
            if view(|v| v.recorder.recording) {
                if !repeat {
                    let vk = resolve_vk(wparam, lparam);
                    let mods = current_modifiers();
                    let outcome = view(|v| v.recorder.key_down(vk, mods, &v.items));
                    apply_record_outcome(window, outcome);
                }
                return LRESULT(0);
            }
            match VIRTUAL_KEY(wparam.0 as u16) {
                VK_ESCAPE => hide(),
                VK_UP | VK_DOWN => {
                    let up = VIRTUAL_KEY(wparam.0 as u16) == VK_UP;
                    view(|v| {
                        let n = v.items.len();
                        if n > 0 {
                            let at = v.selected.unwrap_or(0);
                            v.selected = Some(if up { at.saturating_sub(1) } else { (at + 1).min(n - 1) });
                        }
                    });
                    settle_list(window);
                    redraw();
                }
                VK_DELETE | VK_BACK => {
                    if let Some(i) = view(|v| v.selected) {
                        remove_item(window, i);
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_KEYUP | WM_SYSKEYUP => {
            if view(|v| v.recorder.recording) {
                let vk = resolve_vk(wparam, lparam);
                let mods = current_modifiers();
                let outcome = view(|v| v.recorder.key_up(vk, mods, &v.items));
                apply_record_outcome(window, outcome);
                return LRESULT(0);
            }
        }
        WM_KILLFOCUS => {
            if view(|v| v.recorder.recording) {
                view(|v| v.recorder.cancel());
                redraw();
            }
        }
        WM_ACTIVATE if (wparam.0 & 0xFFFF) == 0 => {
            if view(|v| v.recorder.recording) {
                view(|v| v.recorder.cancel());
                redraw();
            }
        }
        WM_DPICHANGED => {
            view(|v| v.dpi = (wparam.0 & 0xFFFF) as i32);
            let r = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(window, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            settle_list(window);
            redraw();
        }
        WM_CLOSE => hide(),
        _ => return DefWindowProcW(window, msg, wparam, lparam),
    }
    LRESULT(0)
}

// ------------------------------------------------------------------- drawing ---
fn draw_shapes(canvas: &mut Canvas, v: &View, c: &Palette, l: &Layout) {
    let f = |n: i32| px(n, v.dpi) as f32;
    let shape = |r: &RECT| (r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32);
    canvas.clear(c.bg);

    let (ax, ay, aw, ah) = shape(&l.add);
    if v.recorder.recording {
        canvas.round_rect(ax, ay, aw, ah, f(6), c.accent, None);
    } else if v.pressed == Some(Hit::Add) {
        canvas.round_rect(ax, ay, aw, ah, f(6), c.pressed, None);
        canvas.round_rect(ax, ay, aw, ah, f(6), c.line, Some(f(1).max(1.0)));
    } else if v.hover == Some(Hit::Add) {
        canvas.round_rect(ax, ay, aw, ah, f(6), c.hover, None);
        canvas.round_rect(ax, ay, aw, ah, f(6), c.line, Some(f(1).max(1.0)));
    } else {
        canvas.round_rect(ax, ay, aw, ah, f(6), c.hover, None);
        canvas.round_rect(ax, ay, aw, ah, f(6), c.line, Some(f(1).max(1.0)));
    }

    let (rx, ry, rw, rh) = shape(&l.reset);
    if v.pressed == Some(Hit::Reset) {
        canvas.round_rect(rx, ry, rw, rh, f(6), c.pressed, None);
    } else if v.hover == Some(Hit::Reset) {
        canvas.round_rect(rx, ry, rw, rh, f(6), c.hover, None);
    }
    canvas.round_rect(rx, ry, rw, rh, f(6), c.line, Some(f(1).max(1.0)));

    let rows = visible_rows(&l.list, v.dpi);
    let row_h = px(ROW, v.dpi);
    for (slot, index) in (v.top..v.items.len().min(v.top + rows)).enumerate() {
        let top = l.list.top + row_h * slot as i32;
        let (x, w) = (l.list.left as f32, (l.list.right - l.list.left) as f32);
        let (y, h) = ((top + px(1, v.dpi)) as f32, (row_h - px(2, v.dpi)) as f32);
        let hovered = matches!(v.hover, Some(Hit::Row(i) | Hit::Remove(i)) if i == index);
        if hovered || v.selected == Some(index) {
            canvas.round_rect(x, y, w, h, f(5), c.hover, None);
        }
        if v.hover == Some(Hit::Remove(index)) {
            let size = f(REMOVE_W - 6);
            canvas.round_rect(l.list.right as f32 - f(REMOVE_W) + f(3), y + (h - size) / 2.0, size, size, f(4), c.pressed, None);
        }
    }

    let n = v.items.len();
    if n > rows {
        let track = (l.list.bottom - l.list.top) as f32;
        let thumb = (track * rows as f32 / n as f32).max(f(20));
        let offset = (track - thumb) * v.top as f32 / (n - rows) as f32;
        canvas.round_rect(l.list.right as f32 + f(5), l.list.top as f32 + offset, f(3), thumb, f(1), c.muted, None);
    }
}

unsafe fn draw_text(dc: HDC, v: &View, c: &Palette, l: &Layout) {
    let n = |value: i32| px(value, v.dpi);
    SetBkMode(dc, TRANSPARENT);
    with_fonts(v.dpi, |fonts| {
        let add_label = if v.recorder.recording {
            if v.recorder.held.any() {
                format!("{} + …  (Esc to cancel)", v.recorder.held.label())
            } else {
                "Press key or combo… (Esc to cancel)".to_string()
            }
        } else {
            "Add shortcut".to_string()
        };
        let add_color = if v.recorder.recording { c.on_accent } else { c.text };
        text(dc, fonts.body, &add_label, l.add, add_color, DT_CENTER);
        text(dc, fonts.body, "Reset", l.reset, c.text, DT_CENTER);

        if !v.status.is_empty() {
            let error = if v.theme.light { (0xC4, 0x2B, 0x1C) } else { (0xFF, 0x99, 0xA4) };
            text(dc, fonts.small, &v.status, l.status, if v.status_error { error } else { c.muted }, DT_LEFT);
        }

        let header = format!("ACCEPT KEYS ({})", v.items.len());
        text(dc, fonts.section, &header, l.header, c.muted, DT_LEFT);

        if v.items.is_empty() {
            let r = RECT { bottom: l.list.top + n(ROW), ..l.list };
            text(dc, fonts.small, "No accept keys — click the hint popup to accept.", r, c.muted, DT_LEFT);
            return;
        }
        let rows = visible_rows(&l.list, v.dpi);
        for (slot, key) in v.items.iter().skip(v.top).take(rows).enumerate() {
            let top = l.list.top + n(ROW) * slot as i32;
            let bottom = top + n(ROW);
            let label_rect = RECT { left: l.list.left + n(8), top, right: l.list.right - n(REMOVE_W) - n(4), bottom };
            text(dc, fonts.body, &key.label(), label_rect, c.text, DT_LEFT);
            let remove = RECT { left: l.list.right - n(REMOVE_W), top, right: l.list.right, bottom };
            text(dc, fonts.body, "×", remove, c.muted, DT_CENTER);
        }
    });
}

unsafe fn paint(window: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(window, &mut ps);
    let (w, h) = client_size(window);
    let dc = CreateCompatibleDC(hdc);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    if let Ok(bitmap) = CreateDIBSection(hdc, &info, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0) {
        let old = SelectObject(dc, bitmap);
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
        VIEW.with(|cell| {
            let v = cell.borrow();
            let colors = palette(&v.theme);
            let l = layout(w, h, v.dpi);
            draw_shapes(&mut Canvas { px: pixels, w, h }, &v, &colors, &l);
            let _ = GdiFlush();
            draw_text(dc, &v, &colors, &l);
        });
        let _ = BitBlt(hdc, 0, 0, w, h, dc, 0, 0, SRCCOPY);
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap);
    }
    let _ = DeleteDC(dc);
    let _ = EndPaint(window, &ps);
}

// -------------------------------------------------------------------- tests ---
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_do_not_overlap_at_any_scale() {
        for dpi in [96, 120, 144, 192] {
            let l = layout(px(WIDTH, dpi), px(HEIGHT, dpi), dpi);
            assert!(l.add.right < l.reset.left);
            assert!(l.add.bottom <= l.status.top);
            assert!(l.status.bottom <= l.header.top);
            assert!(l.header.bottom <= l.list.top);
            assert!(l.list.bottom <= px(HEIGHT, dpi));
        }
    }

    #[test]
    fn recorder_accepts_combos_and_modifier_taps_and_rejects_invalid() {
        let mut items = Vec::new();
        let mut rec = RecorderState::default();
        let none = Modifiers::default();
        let ctrl = Modifiers { ctrl: true, ..none };
        let ctrl_shift = Modifiers { ctrl: true, shift: true, ..none };

        // Tab
        rec.start();
        assert_eq!(rec.key_down(0x09, none, &items), RecordOutcome::Added(AcceptKey::key(0x09)));
        items.push(AcceptKey::key(0x09));

        // Ctrl+Space
        rec.start();
        assert_eq!(rec.key_down(0xA2, ctrl, &items), RecordOutcome::Redraw);
        assert_eq!(
            rec.key_down(0x20, ctrl, &items),
            RecordOutcome::Added(AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 })
        );
        items.push(AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 });

        // Standalone Right Ctrl tap
        rec.start();
        assert_eq!(rec.key_down(0xA3, ctrl, &items), RecordOutcome::Redraw);
        assert_eq!(rec.key_up(0xA3, none, &items), RecordOutcome::Added(AcceptKey::key(0xA3)));
        items.push(AcceptKey::key(0xA3));

        // Ctrl+Shift+Space
        rec.start();
        assert_eq!(rec.key_down(0xA2, ctrl, &items), RecordOutcome::Redraw);
        assert_eq!(rec.key_down(0xA0, ctrl_shift, &items), RecordOutcome::Redraw);
        assert_eq!(
            rec.key_down(0x20, ctrl_shift, &items),
            RecordOutcome::Added(AcceptKey { ctrl: true, alt: false, shift: true, win: false, vk: 0x20 })
        );

        // Duplicate rejection
        rec.start();
        assert!(matches!(rec.key_down(0x09, none, &items), RecordOutcome::Error(_)));

        // Bare typing key rejection
        rec.start();
        assert!(matches!(rec.key_down(0x41, none, &items), RecordOutcome::Error(_)));

        // Esc cancels recording
        rec.start();
        assert_eq!(rec.key_down(0x1B, none, &items), RecordOutcome::Cancelled);
        assert!(!rec.recording);
    }
}
