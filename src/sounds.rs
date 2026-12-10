//! The Sounds window: choose No sound, Default (built-in), or a custom .wav
//! file for each sound category (wrong layout, auto-fix layout, typo,
//! auto-corrected typo, password/number fields), and preview each sound.
//!
//! Drawn like the TypeFlow window (panel.rs) and Custom words window (words.rs),
//! following Windows light/dark mode, accent color, and per-monitor DPI.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FILEMUSTEXIST,
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::panel::{self, palette, text, Canvas, Palette};
use crate::settings::{self, SoundChoice, SoundKind};
use crate::theme::Theme;
use crate::tray;
use crate::ui::{px, handle, inside, client_size};

// Sizes are at 96 DPI.
const WIDTH: i32 = 420;
const HEIGHT: i32 = 644;
const PAD: i32 = 16;
const TOP_PAD: i32 = 14;
const CARD_H: i32 = 110;
const CARD_GAP: i32 = 8;
const CARD_PAD: i32 = 12;
const PLAY_W: i32 = 34;
const PLAY_H: i32 = 24;
const SEG_H: i32 = 30;
const STATUS_H: i32 = 22;

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    None,
    Default,
    Custom,
}

impl Mode {
    const ALL: [Mode; 3] = [Mode::None, Mode::Default, Mode::Custom];

    fn from_choice(c: &SoundChoice) -> Mode {
        match c {
            SoundChoice::None => Mode::None,
            SoundChoice::Default => Mode::Default,
            SoundChoice::Custom(_) => Mode::Custom,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Mode::None => "No sound",
            Mode::Default => "Default",
            Mode::Custom => "Custom file",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Choice(usize, Mode),
    Play(usize),
}

struct Category {
    kind: SoundKind,
    title: &'static str,
    detail: &'static str,
}

const CATEGORIES: [Category; 5] = [
    Category {
        kind: SoundKind::Layout,
        title: "Wrong layout",
        detail: "When a word looks like the wrong keyboard",
    },
    Category {
        kind: SoundKind::AutoFix,
        title: "Auto-fix layout",
        detail: "When the wrong layout is converted automatically",
    },
    Category {
        kind: SoundKind::Typo,
        title: "Typo",
        detail: "When spelling suggestions appear",
    },
    Category {
        kind: SoundKind::AutoCorrect,
        title: "Auto-correct typo",
        detail: "When a typo is fixed automatically",
    },
    Category {
        kind: SoundKind::Field,
        title: "Password and number fields",
        detail: "When entering with a non-English keyboard",
    },
];

struct View {
    hwnd: isize,
    dpi: i32,
    theme: Theme,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    focus: Option<Hit>,
    tracking: bool,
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
    /// `show` is moving the window: the DPI change it may cause is already handled.
    static POSITIONING: Cell<bool> = const { Cell::new(false) };
    static VIEW: RefCell<View> = const { RefCell::new(View {
        hwnd: 0,
        dpi: 96,
        theme: Theme::DEFAULT,
        hover: None,
        pressed: None,
        focus: None,
        tracking: false,
        status: String::new(),
        status_error: false,
    }) };
    static FONTS: RefCell<Option<Fonts>> = const { RefCell::new(None) };
}

fn view<R>(f: impl FnOnce(&mut View) -> R) -> R {
    VIEW.with(|v| f(&mut v.borrow_mut()))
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
            Fonts { dpi, section: make(14, 600), body: make(13, 400), small: make(12, 400) }
        }))
    })
}

// -------------------------------------------------------------------- layout ---
struct CardLayout {
    card: RECT,
    title: RECT,
    detail: RECT,
    play: RECT,
    segment: RECT,
    thirds: [RECT; 3],
    subtitle: RECT,
}

struct Layout {
    cards: [CardLayout; CATEGORIES.len()],
    status: RECT,
}

fn layout(w: i32, dpi: i32) -> Layout {
    let v = |n: i32| px(n, dpi);
    let left = v(PAD);
    let right = w - v(PAD);
    let cards = std::array::from_fn(|i| {
        let top = v(TOP_PAD + i as i32 * (CARD_H + CARD_GAP));
        let card = RECT { left, top, right, bottom: top + v(CARD_H) };
        let inner_l = card.left + v(CARD_PAD);
        let inner_r = card.right - v(CARD_PAD);
        let play = RECT {
            left: inner_r - v(PLAY_W),
            top: card.top + v(10),
            right: inner_r,
            bottom: card.top + v(10 + PLAY_H),
        };
        let title = RECT { left: inner_l, top: card.top + v(8), right: play.left - v(8), bottom: card.top + v(28) };
        let detail = RECT { left: inner_l, top: card.top + v(28), right: play.left - v(8), bottom: card.top + v(46) };
        let segment = RECT { left: inner_l, top: card.top + v(52), right: inner_r, bottom: card.top + v(52 + SEG_H) };
        let seg_w = segment.right - segment.left;
        let x1 = segment.left + seg_w / 3;
        let x2 = segment.left + (seg_w * 2) / 3;
        let thirds = [
            RECT { left: segment.left, top: segment.top, right: x1, bottom: segment.bottom },
            RECT { left: x1, top: segment.top, right: x2, bottom: segment.bottom },
            RECT { left: x2, top: segment.top, right: segment.right, bottom: segment.bottom },
        ];
        let subtitle = RECT { left: inner_l, top: segment.bottom + v(6), right: inner_r, bottom: card.bottom - v(6) };
        CardLayout { card, title, detail, play, segment, thirds, subtitle }
    });
    let status_top = cards[CATEGORIES.len() - 1].card.bottom + v(10);
    let status = RECT { left, top: status_top, right, bottom: status_top + v(STATUS_H) };
    Layout { cards, status }
}

fn hit_at(x: i32, y: i32, w: i32, dpi: i32) -> Option<Hit> {
    let l = layout(w, dpi);
    for (i, card) in l.cards.iter().enumerate() {
        if inside(&card.play, x, y) {
            return Some(Hit::Play(i));
        }
        for (m, rect) in card.thirds.iter().enumerate() {
            if inside(rect, x, y) {
                return Some(Hit::Choice(i, Mode::ALL[m]));
            }
        }
    }
    None
}

fn focus_order() -> [Hit; CATEGORIES.len() * 4] {
    std::array::from_fn(|i| match i % 4 {
        3 => Hit::Play(i / 4),
        m => Hit::Choice(i / 4, Mode::ALL[m]),
    })
}

fn next_focus(current: Option<Hit>, forward: bool) -> Hit {
    let order = focus_order();
    let n = order.len();
    match current.and_then(|c| order.iter().position(|h| *h == c)) {
        None => order[if forward { 0 } else { n - 1 }],
        Some(i) => order[if forward { (i + 1) % n } else { (i + n - 1) % n }],
    }
}

// ---------------------------------------------------------------- public API ---

/// True if `window` is this window, so the keyboard hook leaves it alone.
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
        let work = info.rcWork;
        let framed_height = |dpi: i32| {
            let mut frame = RECT { left: 0, top: 0, right: px(WIDTH, dpi), bottom: px(HEIGHT, dpi) };
            let _ = AdjustWindowRectExForDpi(&mut frame, STYLE, false, WINDOW_EX_STYLE(0), dpi as u32);
            frame.bottom - frame.top
        };
        // a small screen at a high scale: draw a little smaller rather than cut off a card
        let dpi = crate::ui::fit_dpi(dpi_x as i32, |d| framed_height(d) <= work.bottom - work.top);
        let theme = Theme::current();
        crate::theme::apply(window, &theme);
        view(|v| {
            v.dpi = dpi;
            v.theme = theme;
            v.hover = None;
            v.pressed = None;
            v.focus = None;
            v.tracking = false;
            v.status.clear();
            v.status_error = false;
        });
        let mut frame = RECT { left: 0, top: 0, right: px(WIDTH, dpi), bottom: px(HEIGHT, dpi) };
        let _ = AdjustWindowRectExForDpi(&mut frame, STYLE, false, WINDOW_EX_STYLE(0), dpi as u32);
        let width = (frame.right - frame.left).min(work.right - work.left);
        let height = (frame.bottom - frame.top).min(work.bottom - work.top);
        let x = work.left + (work.right - work.left - width) / 2;
        let y = work.top + (work.bottom - work.top - height) / 2;
        POSITIONING.with(|p| p.set(true));
        let _ = SetWindowPos(window, HWND_TOP, x, y, width, height, SWP_SHOWWINDOW);
        POSITIONING.with(|p| p.set(false));
        let _ = InvalidateRect(window, None, false);
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(window);
    }
}

pub fn hide() {
    if is_open() {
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
            lpfnWndProc: Some(sounds_proc),
            hInstance: instance.into(),
            lpszClassName: w!("TypeFlowSounds"),
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("TypeFlowSounds"),
            w!("TypeFlow: Sounds"),
            STYLE,
            0, 0, 10, 10,
            None, None, instance, None,
        )
        .ok()?;
        crate::ui::set_window_icons(window);
        view(|v| v.hwnd = window.0 as isize);
        Some(window)
    }
}

// ------------------------------------------------------------------ actions ---

/// Validates that `path` is a readable RIFF WAVE audio file.
pub fn validate_wav(path: &Path) -> Result<(), &'static str> {
    let mut file = File::open(path).map_err(|_| "Could not open that file.")?;
    let mut header = [0u8; 12];
    file.read_exact(&mut header).map_err(|_| "Choose a valid .wav audio file.")?;
    if &header[..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return Err("Choose a valid .wav audio file.");
    }
    Ok(())
}

unsafe fn pick_wav(owner: HWND, current: &SoundChoice) -> Option<String> {
    let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
    let options = dialog.GetOptions().ok()?;
    let _ = dialog.SetOptions(options | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
    let _ = dialog.SetTitle(w!("Choose a sound file"));
    let filter = [COMDLG_FILTERSPEC { pszName: w!("WAV audio (*.wav)"), pszSpec: w!("*.wav") }];
    let _ = dialog.SetFileTypes(&filter);
    let _ = dialog.SetDefaultExtension(w!("wav"));
    if let SoundChoice::Custom(existing) = current {
        if let Some(dir) = Path::new(existing).parent().filter(|p| p.is_dir()) {
            if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dir.as_os_str()), None) {
                let _ = dialog.SetFolder(&folder);
            }
        }
    }
    dialog.Show(owner).ok()?;
    let item = dialog.GetResult().ok()?;
    let raw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let path = raw.to_string().ok();
    CoTaskMemFree(Some(raw.0 as *const c_void));
    path
}

fn set_status(status: String, error: bool) {
    view(|v| {
        v.status = status;
        v.status_error = error;
    });
    redraw();
}

fn redraw() {
    let raw = view(|v| v.hwnd);
    if raw != 0 {
        unsafe {
            let _ = InvalidateRect(handle(raw), None, false);
        }
    }
}

fn activate(window: HWND, hit: Hit) {
    match hit {
        Hit::Play(i) => {
            let kind = CATEGORIES[i].kind;
            match tray::sound(kind) {
                SoundChoice::None => set_status("This category is muted.".into(), false),
                SoundChoice::Default => {
                    crate::win::play_sound(kind);
                    set_status(format!("Playing default sound for {}.", CATEGORIES[i].title), false);
                }
                SoundChoice::Custom(path) => {
                    if let Err(err) = validate_wav(Path::new(&path)) {
                        set_status(format!("{err} Using built-in sound."), true);
                    } else {
                        set_status(String::new(), false);
                    }
                    crate::win::play_sound(kind);
                }
            }
        }
        Hit::Choice(i, mode) => {
            let kind = CATEGORIES[i].kind;
            let next = match mode {
                Mode::None => SoundChoice::None,
                Mode::Default => SoundChoice::Default,
                Mode::Custom => {
                    let current = tray::sound(kind);
                    let Some(path) = (unsafe { pick_wav(window, &current) }) else {
                        return;
                    };
                    if let Err(err) = validate_wav(Path::new(&path)) {
                        set_status(err.to_string(), true);
                        return;
                    }
                    SoundChoice::Custom(path)
                }
            };
            let label = match &next {
                SoundChoice::None => format!("{}: muted.", CATEGORIES[i].title),
                SoundChoice::Default => format!("{}: built-in sound.", CATEGORIES[i].title),
                SoundChoice::Custom(_) => format!("{}: “{}”.", CATEGORIES[i].title, next.file_name().unwrap_or("")),
            };
            tray::set_sound(kind, next);
            settings::save(&tray::current());
            panel::refresh();
            if mode != Mode::None {
                crate::win::play_sound(kind);
            }
            set_status(label, false);
        }
    }
}

// -------------------------------------------------------------- window proc ---
unsafe extern "system" fn sounds_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let mouse = || ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
    let hit = || {
        let (x, y) = mouse();
        let (w, _) = client_size(window);
        hit_at(x, y, w, view(|v| v.dpi))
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
            view(|v| {
                v.pressed = now;
                v.focus = None;
            });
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
        WM_KEYDOWN => match VIRTUAL_KEY(wparam.0 as u16) {
            VK_ESCAPE => hide(),
            VK_TAB | VK_RIGHT | VK_LEFT => {
                let back = VIRTUAL_KEY(wparam.0 as u16) == VK_LEFT
                    || (VIRTUAL_KEY(wparam.0 as u16) == VK_TAB && GetKeyState(VK_SHIFT.0 as i32) < 0);
                view(|v| v.focus = Some(next_focus(v.focus, !back)));
                redraw();
            }
            VK_UP | VK_DOWN => {
                let down = VIRTUAL_KEY(wparam.0 as u16) == VK_DOWN;
                let n = CATEGORIES.len();
                view(|v| {
                    v.focus = Some(match v.focus {
                        None => Hit::Choice(if down { 0 } else { n - 1 }, Mode::None),
                        Some(Hit::Choice(i, m)) => Hit::Choice((i + if down { 1 } else { n - 1 }) % n, m),
                        Some(Hit::Play(i)) => Hit::Play((i + if down { 1 } else { n - 1 }) % n),
                    });
                });
                redraw();
            }
            VK_SPACE | VK_RETURN => {
                if let Some(h) = view(|v| v.focus) {
                    activate(window, h);
                }
            }
            _ => {}
        },
        WM_DPICHANGED => {
            crate::ui::set_window_icons(window);
            if POSITIONING.with(Cell::get) {
                return LRESULT(0); // `show` already sized it for this monitor
            }
            view(|v| v.dpi = (wparam.0 & 0xFFFF) as i32);
            let r = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(window, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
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

    for (i, card) in l.cards.iter().enumerate() {
        let choice = tray::sound(CATEGORIES[i].kind);
        let active_mode = Mode::from_choice(&choice);

        // Card container
        let (x, y, w, h) = shape(&card.card);
        canvas.round_rect(x, y, w, h, f(8), c.hover, None);
        canvas.round_rect(x, y, w, h, f(8), c.line, Some(f(1).max(1.0)));

        // Preview play button
        let (px0, py0, pw, ph) = shape(&card.play);
        let play_hit = Hit::Play(i);
        if active_mode != Mode::None {
            if v.pressed == Some(play_hit) {
                canvas.round_rect(px0, py0, pw, ph, f(5), c.pressed, None);
            } else if v.hover == Some(play_hit) {
                canvas.round_rect(px0, py0, pw, ph, f(5), c.bg, None);
            }
            canvas.round_rect(px0, py0, pw, ph, f(5), c.line, Some(f(1).max(1.0)));
        }
        if v.focus == Some(play_hit) {
            canvas.round_rect(px0, py0, pw, ph, f(5), c.text, Some(f(2).max(1.5)));
        }

        // Segmented track
        let (sx, sy, sw, sh) = shape(&card.segment);
        canvas.round_rect(sx, sy, sw, sh, f(6), c.bg, None);
        canvas.round_rect(sx, sy, sw, sh, f(6), c.line, Some(f(1).max(1.0)));

        for (m, rect) in card.thirds.iter().enumerate() {
            let mode = Mode::ALL[m];
            let hit = Hit::Choice(i, mode);
            let (rx, ry, rw, rh) = shape(rect);
            if active_mode == mode {
                canvas.round_rect(rx + f(2), ry + f(2), rw - f(4), rh - f(4), f(5), c.accent, None);
            } else if v.pressed == Some(hit) {
                canvas.round_rect(rx + f(2), ry + f(2), rw - f(4), rh - f(4), f(5), c.pressed, None);
            } else if v.hover == Some(hit) {
                canvas.round_rect(rx + f(2), ry + f(2), rw - f(4), rh - f(4), f(5), c.hover, None);
            }
            if v.focus == Some(hit) {
                canvas.round_rect(rx + f(1), ry + f(1), rw - f(2), rh - f(2), f(5), c.text, Some(f(2).max(1.5)));
            }
        }
    }
}

unsafe fn draw_text(dc: HDC, v: &View, c: &Palette, l: &Layout) {
    SetBkMode(dc, TRANSPARENT);
    let error_color = if v.theme.light { (0xC4, 0x2B, 0x1C) } else { (0xFF, 0x99, 0xA4) };
    with_fonts(v.dpi, |fonts| {
        for (i, card) in l.cards.iter().enumerate() {
            let choice = tray::sound(CATEGORIES[i].kind);
            let active_mode = Mode::from_choice(&choice);

            text(dc, fonts.section, CATEGORIES[i].title, card.title, c.text, DT_LEFT);
            text(dc, fonts.small, CATEGORIES[i].detail, card.detail, c.muted, DT_LEFT);
            text(dc, fonts.small, "▶", card.play, if active_mode == Mode::None { c.line } else { c.text }, DT_CENTER);

            for (m, rect) in card.thirds.iter().enumerate() {
                let mode = Mode::ALL[m];
                let color = if active_mode == mode { c.on_accent } else { c.text };
                text(dc, fonts.body, mode.label(), *rect, color, DT_CENTER);
            }

            let (subtitle, sub_color) = match &choice {
                SoundChoice::None => ("Muted".to_string(), c.muted),
                SoundChoice::Default => ("Built-in sound".to_string(), c.muted),
                SoundChoice::Custom(path) => {
                    let name = choice.file_name().unwrap_or(path);
                    if Path::new(path).is_file() {
                        (format!("{name}  (click Custom file to change)"), c.muted)
                    } else {
                        (format!("{name}  (file missing — using default)"), error_color)
                    }
                }
            };
            text(dc, fonts.small, &subtitle, card.subtitle, sub_color, DT_LEFT);
        }

        if !v.status.is_empty() {
            text(dc, fonts.small, &v.status, l.status, if v.status_error { error_color } else { c.muted }, DT_LEFT);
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
            let l = layout(w, v.dpi);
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
            let l = layout(px(WIDTH, dpi), dpi);
            for i in 0..CATEGORIES.len() {
                let c = &l.cards[i];
                assert!(c.title.right < c.play.left);
                assert!(c.detail.bottom <= c.segment.top);
                assert!(c.segment.bottom < c.subtitle.top);
                assert!(c.subtitle.bottom <= c.card.bottom);
                assert!(c.thirds[0].right == c.thirds[1].left && c.thirds[1].right == c.thirds[2].left);
                if i > 0 {
                    assert!(l.cards[i - 1].card.bottom < c.card.top);
                }
            }
            assert!(l.cards[CATEGORIES.len() - 1].card.bottom < l.status.top);
            assert!(l.status.bottom <= px(HEIGHT, dpi));
        }
    }

    #[test]
    fn keyboard_focus_wraps_all_controls() {
        assert_eq!(next_focus(None, true), Hit::Choice(0, Mode::None));
        let last = Hit::Play(CATEGORIES.len() - 1);
        assert_eq!(next_focus(None, false), last);
        assert_eq!(next_focus(Some(last), true), Hit::Choice(0, Mode::None));
        assert_eq!(next_focus(Some(Hit::Choice(0, Mode::None)), false), last);
    }

    #[test]
    fn validates_wav_headers() {
        let dir = std::env::temp_dir().join(format!("typeflow-wav-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.wav");
        let bad = dir.join("bad.wav");
        std::fs::write(&good, b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
        std::fs::write(&bad, b"ID3\x03\x00\x00\x00not a wav").unwrap();
        assert!(validate_wav(&good).is_ok());
        assert!(validate_wav(&bad).is_err());
        assert!(validate_wav(&dir.join("missing.wav")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
