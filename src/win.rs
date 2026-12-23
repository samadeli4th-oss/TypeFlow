//! Windows side: low-level keyboard/mouse hooks, key -> character mapping via
//! the user's own installed layouts (`ToUnicodeEx`), the hint bubble, and text
//! replacement via `SendInput`.
//!
//! The overall design (key tracker, "run" of keys with both readings, convert
//! by backspacing and retyping, layout switch with WM_INPUTLANGCHANGEREQUEST,
//! idle check for search boxes) follows ZabanYar's `app.py`
//! (https://github.com/shyguy2018/ZabanYar, MIT, (c) 2026 Behrooz Shayestepoor).
//!
//! Threading: everything runs on the main thread. The hooks only record keys
//! and post messages to our hidden window; all decisions and UI happen in the
//! window procedure. State is never borrowed across a Win32 call that could
//! re-enter the window procedure.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::core::{Interface, VARIANT};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Accessibility::{AccessibleObjectFromWindow, IAccessible};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use windows::Win32::System::Threading::CreateMutexW;

use crate::acceptkeys;
use crate::detect::{self, Confidence, Lang};
use crate::fields;
use crate::mapping;
use crate::panel;
use crate::settings::{self, AcceptKey, FieldAction, SoundChoice, SoundKind};
use crate::sounds;
use crate::spell::{self, Suggestion};
use crate::suggest;
use crate::theme;
use crate::tray;
use crate::userwords;
use crate::words;

// ------------------------------------------------------------------ settings ---
// On/off, auto-fix and sound are runtime settings in the tray menu (tray.rs).

/// Also switch the keyboard layout after converting.
const SWITCH_LAYOUT: bool = true;
/// Pause/Break: accept the hint, or convert the last word manually.
const HOTKEY_VK: u32 = 0x13;
/// Maximum duration for a standalone modifier tap (e.g. Right Ctrl) to count.
const MODIFIER_TAP_MAX: Duration = Duration::from_millis(400);
/// Check an unfinished word after this pause (search boxes have no Space).
const IDLE_MS: u32 = 1100;
const BUBBLE_MS: u32 = 5000;
/// How long after an auto-fix Ctrl+Z, Backspace, Pause or Right Ctrl still undoes it.
const UNDO_WINDOW: Duration = Duration::from_secs(20);
/// "Auto-correct when sure" applies the top typo suggestion only above this
/// confidence (the percentage shown in the suggestion list).
const AUTO_CORRECT_CONFIDENCE: f32 = 0.95;

const VK_BACK_CODE: u32 = 0x08;
const VK_TAB_CODE: u32 = 0x09;
const VK_Z_CODE: u32 = 0x5A;
const VK_RCTRL_CODE: u32 = 0xA3;

// ---------------------------------------------------------- private messages ---
const WM_APP_WORD: u32 = WM_APP + 1; // Space pressed
const WM_APP_TYPED: u32 = WM_APP + 2; // a letter was typed
const WM_APP_HOTKEY: u32 = WM_APP + 3;
const WM_APP_RESET: u32 = WM_APP + 4; // click / focus change / arrows...
const WM_APP_ESCAPE: u32 = WM_APP + 5;
const WM_APP_SPELL: u32 = WM_APP + 6; // the spelling thread has a reply
pub(crate) const WM_APP_SPELL_PICK: u32 = WM_APP + 7; // a row was clicked (wparam)
pub(crate) const WM_APP_SPELL_HOVER: u32 = WM_APP + 8; // the mouse is on a row (wparam)
const WM_APP_SPELL_ACCEPT: u32 = WM_APP + 9; // Tab, or Space after arrows (wparam 1)
const WM_APP_SPELL_MOVE: u32 = WM_APP + 10; // Up (wparam 1) / Down (wparam 0)
const WM_APP_FIELD: u32 = WM_APP + 11; // focus moved (wparam = fields::FLAG_*)
const WM_APP_UNDO: u32 = WM_APP + 12; // Ctrl+Z or Backspace right after an auto-fix
const WM_APP_IGNORED: u32 = WM_APP + 13; // Enter: the text went out with its suggestion unused
const TIMER_IDLE: usize = 1;
const TIMER_HIDE: usize = 2;
const TIMER_SPELL: usize = 3;
const TIMER_TRAY: usize = 4;
/// Checks that Windows hasn't quietly removed the hooks.
const TIMER_HOOKS: usize = 5;
const HOOK_CHECK_MS: u32 = 5000;
/// Input this much newer than anything the hooks saw means they are gone.
const HOOK_QUIET_MS: i32 = 2000;
/// Posted to the hook thread: remove the hooks and put them back.
const WM_HOOK_REINSTALL: u32 = WM_APP + 50;

// --------------------------------------------------------------------- state ---
struct Key {
    en: String,
    fa: String,
    lang: Lang,
    sep: bool,
    /// The user rejected converting this word: later hints leave it out.
    kept: bool,
}

impl Key {
    fn text(&self, lang: Lang) -> &str {
        match lang {
            Lang::En => &self.en,
            Lang::Fa => &self.fa,
        }
    }
    fn new(en: String, fa: String, lang: Lang) -> Key {
        // Punctuation and spaces separate words. Keys that are a letter in
        // either layout (like `,` -> و or `;` -> ک) belong to the word.
        // (the half-space U+200C and combining marks belong to Persian words too)
        let sep = !en.chars().chain(fa.chars()).any(|c| {
            c.is_alphanumeric() || matches!(c, '\u{200c}' | '\u{200d}' | '\u{0300}'..='\u{036f}' | '\u{064b}'..='\u{065f}')
        });
        Key { en, fa, lang, sep, kept: false }
    }
    fn is_space(&self) -> bool {
        self.en == " "
    }
    fn is_sep(&self) -> bool {
        self.sep
    }
}

struct Bubble {
    start: usize,
    target: Lang,
    /// Where the bubble is on screen.
    rect: RECT,
    /// The caret it was placed for.
    caret: RECT,
    /// The word this hint is about, when it covers exactly one.
    candidate: Option<Candidate>,
}

/// A single word that a hint, a suggestion list or an auto-fix wanted to
/// change: `run[start..end]`, as typed. Ignoring the suggestion enough times,
/// or undoing the auto-fix once, makes it a valid word.
#[derive(Clone)]
struct Candidate {
    start: usize,
    end: usize,
    generation: usize,
    lang: Lang,
    word: String,
}

/// The newest auto-fix, until something is typed after it.
struct AutoFix {
    start: usize,
    seq: u64,
    generation: usize,
    at: Instant,
    /// The layout the text was typed in.
    typed: Lang,
    /// The words it changed, as typed: undoing it makes them valid.
    candidates: Vec<Candidate>,
    /// Set for a typo fix rather than a layout conversion.
    spelling: Option<SpellUndo>,
}

/// How to put back the word a typo fix replaced: `run[start..end]` is the fix.
struct SpellUndo {
    end: usize,
    word: String,
}

/// A finished word being spell-checked: `run[start..end]` reads `word`.
struct SpellTarget {
    start: usize,
    end: usize,
    generation: usize,
    lang: Lang,
    word: String,
}

/// The suggestion list on screen.
struct SpellChoice {
    target: SpellTarget,
    items: Vec<Suggestion>,
    selected: usize,
    rect: RECT,
    /// The arrow keys were used, and nothing else typed since: Space accepts.
    navigated: bool,
}

struct State {
    window: HWND,
    /// Keys typed since the last reset; spaces are `Key { en: " ", .. }`.
    run: Vec<Key>,
    foreground: HWND,
    en_hkl: Option<HKL>,
    fa_hkl: Option<HKL>,
    /// Increases with every recorded key.
    seq: u64,
    /// Increases whenever `run` is cleared or shifted, so indices into it
    /// carried by posted messages can be checked.
    generation: usize,
    accept_keys: Vec<AcceptKey>,
    accept_keys_ver: u64,
    /// Modifier VK currently held, to ignore key auto-repeat.
    tap_down: Option<u32>,
    /// Standalone modifier press waiting for release with no other activity.
    tap_mod: Option<(u32, Instant)>,
    /// Virtual keys swallowed on key-down whose matching key-up must also be swallowed.
    swallowed_vks: Vec<u32>,
    /// Layout we just switched to; the target app may not have applied it yet.
    pending: Option<(Lang, HWND, Instant)>,
    bubble: Option<Bubble>,
    /// Language the previous word was corrected to, and when.
    last_fix: Option<(Lang, Instant)>,
    /// The focused control, to notice focus moving inside a window.
    control: isize,
    /// Keys of the current word went unrecorded: leave it alone until Space.
    skip_word: bool,
    /// The suggestion list, while it is showing.
    spell: Option<SpellChoice>,
    /// The newest word sent to the spelling thread.
    spell_pending: Option<(u64, SpellTarget)>,
    spell_service: Option<spell::Service>,
    spell_next: u64,
    /// End of the last Shift+Space. It may have typed a half-space, which the
    /// run records as a space, so text up to here can't be safely retyped.
    spell_barrier: usize,
    auto_fix: Option<AutoFix>,
    /// Words whose suggestion went unused, for the window procedure to count.
    /// Only filled behind the secure-field gate.
    ignored: Vec<Candidate>,
    /// Words put back by undoing an auto-fix. They count as one unused
    /// suggestion only once the user types on past them unchanged, or sends
    /// the text with Enter, so a Backspace meant for something else teaches
    /// nothing. A Backspace that deletes any of a word drops it, even if the
    /// same letters are typed again. Only filled behind the secure-field gate.
    undone: Vec<Candidate>,
}

/// What the window procedure must do once the state borrow is released.
enum Action {
    None,
    Show { text: String, target: Lang, start: usize, candidate: Option<Candidate> },
    Convert { backspaces: usize, text: String, switch_to: Option<(HKL, HWND)>, auto: bool },
    ShowSpell { items: Vec<Suggestion>, rtl: bool },
    SelectSpell(usize),
    HideSpell,
    /// Apply a spelling fix: no layout switch. `auto` = made without asking.
    Replace { backspaces: usize, text: String, auto: bool },
    /// Add the flagged word to the user's custom dictionary.
    AddWord { lang: Lang, word: String },
}

/// Shared by the hook thread (keys and clicks) and the window thread
/// (decisions, popups). Each holds it only briefly and never waits on the
/// other while holding it.
static STATE: Mutex<Option<State>> = Mutex::new(None);
// SAFETY: the only non-Send fields are HWND and HKL, plain handle values
// that any thread may use.
unsafe impl Send for State {}

/// Thread id of the hook thread, for `WM_HOOK_REINSTALL`.
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
/// Time (input clock) of the newest event the hooks saw.
static LAST_HOOK_TICK: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// This thread holds `STATE`: a nested `with_state` gets `None`, not a deadlock.
    static HOLDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// What the bubble paints: (suggestion, is_persian).
    static BUBBLE_TEXT: RefCell<(String, bool, theme::Theme)> = const { RefCell::new((String::new(), false, theme::Theme::DEFAULT)) };
    static FONTS: RefCell<Option<Fonts>> = const { RefCell::new(None) };
    /// DPI of the monitor the bubble is shown on.
    static BUBBLE_DPI: std::cell::Cell<i32> = const { std::cell::Cell::new(96) };
    /// The hidden window that owns the tray icon.
    static TRAY_WINDOW: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Sent by the installer to close a running copy before updating or removing it.
    static EXIT_REQUEST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static TRAY_RETRIES: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            HOLDING.with(|h| h.set(false));
        }
    }
    if HOLDING.with(|h| h.replace(true)) {
        return None;
    }
    let _release = Release;
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    state.as_mut().map(f)
}

/// A window of this process: the settings panel, its dialogs, the tray menu.
fn is_own_window(window: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid != 0 && pid == std::process::id()
}

fn post(window: HWND, msg: u32, wparam: usize, lparam: usize) {
    unsafe {
        let _ = PostMessageW(window, msg, WPARAM(wparam), LPARAM(lparam as isize));
    }
}

// ------------------------------------------------------------------- helpers ---
fn lang_of(hkl: HKL) -> Option<Lang> {
    match (hkl.0 as usize) & 0xFF {
        0x09 => Some(Lang::En),
        0x29 => Some(Lang::Fa),
        _ => None,
    }
}

fn installed_layouts() -> (Option<HKL>, Option<HKL>) {
    unsafe {
        let n = GetKeyboardLayoutList(None);
        let mut list = vec![HKL::default(); n.max(0) as usize];
        GetKeyboardLayoutList(Some(&mut list));
        let find = |lang| list.iter().copied().find(|h| lang_of(*h) == Some(lang));
        (find(Lang::En), find(Lang::Fa))
    }
}

fn foreground() -> (HWND, u32) {
    unsafe {
        let hwnd = GetForegroundWindow();
        (hwnd, GetWindowThreadProcessId(hwnd, None))
    }
}

/// Thread whose keyboard layout is in effect: the one owning the focused
/// control. Apps like Outlook host the editor on another thread than the
/// top-level window, which can report a stale layout.
fn layout_thread(fg_tid: u32) -> u32 {
    unsafe {
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(fg_tid, &mut gti).is_ok() && gti.hwndFocus.0 as usize != 0 {
            let t = GetWindowThreadProcessId(gti.hwndFocus, None);
            if t != 0 {
                return t;
            }
        }
        fg_tid
    }
}

fn char_for(vk: u32, scan: u32, shift: bool, caps: bool, hkl: HKL) -> String {
    let mut state = [0u8; 256];
    if shift {
        state[VK_SHIFT.0 as usize] = 0x80;
    }
    if caps {
        state[VK_CAPITAL.0 as usize] = 0x01;
    }
    let mut buf = [0u16; 8];
    // flag 0x4: don't change the keyboard state (no dead-key side effects)
    let n = unsafe { ToUnicodeEx(vk, scan, &state, &mut buf, 0x4, hkl) };
    if n > 0 {
        String::from_utf16_lossy(&buf[..n as usize])
    } else {
        String::new()
    }
}

fn is_typing_vk(vk: u32) -> bool {
    matches!(vk, 0x30..=0x39 | 0x41..=0x5A | 0xBA..=0xC0 | 0xDB..=0xDE)
}

fn is_modifier_vk(vk: u32) -> bool {
    matches!(vk, 0x10..=0x12 | 0xA0..=0xA5 | 0x14)
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000 != 0 }
}

#[derive(Clone, Copy, Default)]
struct Modifiers {
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
}

fn current_modifiers() -> Modifiers {
    Modifiers {
        ctrl: key_down(VK_CONTROL),
        alt: key_down(VK_MENU),
        shift: key_down(VK_SHIFT),
        win: key_down(VK_LWIN) || key_down(VK_RWIN),
    }
}

/// Returns false if Windows didn't take all of it: an app running as
/// administrator, or the secure desktop, blocks input from TypeFlow.
fn send_unicode(text: &str, backspaces: usize) -> bool {
    let key = |vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    };
    let modifier = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| key(vk, 0, flags | extended_flag(vk));
    let mut inputs = Vec::new();
    let held_mods: Vec<VIRTUAL_KEY> = [
        VK_LCONTROL, VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LSHIFT, VK_RSHIFT, VK_LWIN, VK_RWIN,
    ]
    .into_iter()
    .filter(|&vk| key_down(vk))
    .collect();
    if held_mods.iter().any(|&vk| vk == VK_LMENU || vk == VK_RMENU) {
        // An unassigned key prevents releasing Alt from activating menu bars.
        inputs.push(key(VIRTUAL_KEY(0xE8), 0, KEYBD_EVENT_FLAGS(0)));
        inputs.push(key(VIRTUAL_KEY(0xE8), 0, KEYEVENTF_KEYUP));
    }
    for &vk in &held_mods {
        inputs.push(modifier(vk, KEYEVENTF_KEYUP));
    }
    for _ in 0..backspaces {
        inputs.push(key(VK_BACK, 0, KEYBD_EVENT_FLAGS(0)));
        inputs.push(key(VK_BACK, 0, KEYEVENTF_KEYUP));
    }
    for unit in text.encode_utf16() {
        inputs.push(key(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE));
        inputs.push(key(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
    }
    // Ctrl is still held after Ctrl+Z: without this, pressing Z again would type a "z"
    let hold_again = ctrl_to_hold_again(&held_mods, hook_held_modifier());
    if let Some(vk) = hold_again {
        inputs.push(modifier(vk, KEYBD_EVENT_FLAGS(0)));
    }
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    // Let go while this was being sent: the press above may have come after the
    // real release, and would leave Ctrl stuck down.
    if let Some(vk) = hold_again.filter(|&vk| hook_held_modifier() != Some(vk)) {
        unsafe { SendInput(&[modifier(vk, KEYEVENTF_KEYUP)], std::mem::size_of::<INPUT>() as i32) };
    }
    sent as usize == inputs.len()
}

/// Without this flag, Windows can take a right-hand modifier for the left one.
fn extended_flag(vk: VIRTUAL_KEY) -> KEYBD_EVENT_FLAGS {
    if matches!(vk, VK_RCONTROL | VK_RMENU | VK_LWIN | VK_RWIN) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    }
}

/// The modifier the hook last saw go down and not yet come up.
fn hook_held_modifier() -> Option<VIRTUAL_KEY> {
    with_state(|s| s.tap_down).flatten().map(|vk| VIRTUAL_KEY(vk as u16))
}

/// The Ctrl key to press again after retyping. `held` alone isn't enough: a tap
/// of Ctrl is acted on from its key-up hook, before Windows counts it as
/// released, so the hook must also still have it as down (`hook_held`).
/// Not with Alt: AltGr shows up as Ctrl+Alt, and is released as a whole.
fn ctrl_to_hold_again(held: &[VIRTUAL_KEY], hook_held: Option<VIRTUAL_KEY>) -> Option<VIRTUAL_KEY> {
    if held.iter().any(|&vk| vk == VK_LMENU || vk == VK_RMENU) {
        return None;
    }
    hook_held.filter(|vk| (*vk == VK_LCONTROL || *vk == VK_RCONTROL) && held.contains(vk))
}

/// Retyping was blocked: what's in the field is no longer known, and the
/// layout stays as it is.
fn retype_failed() {
    with_state(|s| {
        s.pending = None;
        s.reset();
        s.skip_word = true;
    });
}

// ----------------------------------------------------------------- placement ---

/// Screen rectangle of the text caret (a thin vertical bar), from:
/// 1. the classic Win32 caret (Notepad, Word, most native apps),
/// 2. the accessibility caret, OBJID_CARET (Chrome, Edge, Electron apps such
///    as VS Code and Discord, Firefox),
/// 3. otherwise the mouse pointer, treated as a caret-sized box.
fn caret_rect() -> RECT {
    unsafe {
        let (fg, tid) = foreground();
        let mut gti = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let have_info = GetGUIThreadInfo(tid, &mut gti).is_ok();
        if have_info && !gti.hwndCaret.is_invalid() {
            let r = gti.rcCaret;
            let mut top_left = POINT { x: r.left, y: r.top };
            let mut bottom_right = POINT { x: r.right.max(r.left + 1), y: r.bottom };
            let _ = ClientToScreen(gti.hwndCaret, &mut top_left);
            let _ = ClientToScreen(gti.hwndCaret, &mut bottom_right);
            if top_left.x != 0 || top_left.y != 0 {
                return RECT { left: top_left.x, top: top_left.y, right: bottom_right.x, bottom: bottom_right.y };
            }
        }
        let focus = if have_info && !gti.hwndFocus.is_invalid() { gti.hwndFocus } else { fg };
        if let Some(r) = accessible_caret(focus) {
            return r;
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        RECT { left: pt.x, top: pt.y, right: pt.x + 16, bottom: pt.y + 22 }
    }
}

/// The caret as reported through Microsoft Active Accessibility.
unsafe fn accessible_caret(window: HWND) -> Option<RECT> {
    let mut acc: Option<IAccessible> = None;
    AccessibleObjectFromWindow(window, OBJID_CARET.0 as u32, &IAccessible::IID, &mut acc as *mut _ as *mut *mut _).ok()?;
    let acc = acc?;
    let (mut x, mut y, mut w, mut h) = (0, 0, 0, 0);
    acc.accLocation(&mut x, &mut y, &mut w, &mut h, &VARIANT::from(0i32)).ok()?; // CHILDID_SELF
    if h <= 0 || (x == 0 && y == 0) {
        return None;
    }
    Some(RECT { left: x, top: y, right: x + w.max(1), bottom: y + h })
}

/// Work area (screen minus taskbar) of the monitor showing `r`.
fn work_area(r: RECT) -> RECT {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: r.left, y: r.bottom }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
        }
    }
}

/// Gap between the caret and the bubble.
const CARET_GAP: i32 = 6;
/// Minimum distance between the bubble and the screen edges / taskbar.
const EDGE_MARGIN: i32 = 8;

/// Where to put a `w` x `h` bubble for a caret at `caret`.
///
/// Preferred: below the caret and "after" it in the direction the text runs
/// (to the right for English, to the left for Persian), so it covers neither
/// the line being typed nor the text already written. If that would put it
/// off-screen or under the taskbar, it flips above the caret and/or to the
/// other side; if neither fits it is pushed inside the edges.
pub(crate) fn place_bubble(caret: RECT, w: i32, h: i32, work: RECT, rtl_text: bool) -> (i32, i32) {
    let (min_x, max_x) = (work.left + EDGE_MARGIN, work.right - EDGE_MARGIN - w);
    let (min_y, max_y) = (work.top + EDGE_MARGIN, work.bottom - EDGE_MARGIN - h);
    let clamp = |v: i32, lo: i32, hi: i32| v.min(hi).max(lo);

    let below = caret.bottom + CARET_GAP;
    let above = caret.top - CARET_GAP - h;
    let y = if below <= max_y {
        below
    } else if above >= min_y {
        above
    } else {
        clamp(below, min_y, max_y)
    };

    let starts_at_caret = caret.left; // extends to the right
    let ends_at_caret = caret.right - w; // extends to the left
    let (first, second) = if rtl_text { (ends_at_caret, starts_at_caret) } else { (starts_at_caret, ends_at_caret) };
    let fits = |x: i32| x >= min_x && x <= max_x;
    let x = if fits(first) {
        first
    } else if fits(second) {
        second
    } else {
        clamp(first, min_x, max_x)
    };
    (x, y)
}

fn last_word_span(run: &[Key], skip_trailing_seps: bool) -> (usize, usize) {
    let mut end = run.len();
    if skip_trailing_seps {
        while end > 0 && run[end - 1].is_sep() {
            end -= 1;
        }
    }
    let mut start = end;
    while start > 0 && !run[start - 1].is_sep() {
        start -= 1;
    }
    (start, end)
}

/// Widen a word start to include punctuation glued to its front, e.g. the
/// `(` in `(word`, so it is converted along with the word.
fn with_leading_punct(run: &[Key], mut start: usize) -> usize {
    let lang = run.get(start).map(|k| k.lang);
    while start > 0 && run[start - 1].is_sep() && !run[start - 1].is_space() && Some(run[start - 1].lang) == lang {
        start -= 1;
    }
    start
}

// --------------------------------------------------------------------- hooks ---
impl State {
    fn reset(&mut self) {
        self.skip_word = false;
        self.forget_text();
    }

    /// Clears everything held from what was typed and closes the popups.
    fn forget_text(&mut self) {
        self.run.clear();
        self.spell_barrier = 0;
        self.spell_pending = None;
        self.auto_fix = None;
        self.undone.clear();
        self.seq += 1;
        self.generation += 1;
        post(self.window, WM_APP_RESET, 0, 0);
    }

    /// A key in a field not confirmed safe: it is not looked at, and text
    /// from before it is dropped because focus may have moved.
    fn drop_key(&mut self) {
        self.skip_word = true;
        self.ignored.clear();
        self.undone.clear();
        if !self.run.is_empty() || self.bubble.is_some() || self.spell.is_some() || self.auto_fix.is_some() {
            self.forget_text();
        }
    }

    fn sync_accept_keys(&mut self) {
        let ver = tray::accept_keys_version();
        if self.accept_keys_ver != ver {
            self.accept_keys = tray::accept_keys();
            self.accept_keys_ver = ver;
        }
    }

    fn mark_swallowed(&mut self, vk: u32) {
        if !self.swallowed_vks.contains(&vk) {
            self.swallowed_vks.push(vk);
        }
    }

    fn matches_accept_key(&self, vk: u32, mods: Modifiers) -> bool {
        self.accept_keys.iter().any(|k| {
            !k.is_modifier_tap()
                && k.vk == vk
                && k.ctrl == mods.ctrl
                && k.alt == mods.alt
                && k.shift == mods.shift
                && k.win == mods.win
        })
    }

    /// Returns true to swallow the key.
    fn on_key(&mut self, vk: u32, scan: u32) -> bool {
        self.on_key_with_mods(vk, scan, current_modifiers())
    }

    fn on_key_with_mods(&mut self, vk: u32, scan: u32, mods: Modifiers) -> bool {
        // The gate: nothing past it runs for a key unless the field is confirmed safe.
        let (hwnd, tid) = foreground();
        let control = fields::focused_control(tid);
        if hwnd != self.foreground || control != self.control {
            self.foreground = hwnd;
            self.control = control;
            // the watcher has usually confirmed the new control by now
            if !fields::is_safe_for(hwnd.0 as isize, control) {
                fields::poke();
            }
            self.reset();
        }
        if is_own_window(hwnd) {
            self.tap_mod = None;
            return false; // keys in TypeFlow's own windows are not typing
        }
        if !fields::is_safe_for(hwnd.0 as isize, control) {
            self.tap_mod = None;
            self.drop_key();
            return false;
        }

        self.sync_accept_keys();
        if AcceptKey::is_modifier_vk(vk) {
            if self.tap_down != Some(vk) {
                let other = self.tap_down.is_some()
                    || match vk {
                        0xA2 | 0xA3 => mods.alt || mods.shift || mods.win,
                        0xA4 | 0xA5 => mods.ctrl || mods.shift || mods.win,
                        0xA0 | 0xA1 => mods.ctrl || mods.alt || mods.win,
                        _ => true,
                    };
                let is_configured = self.accept_keys.iter().any(|k| k.is_modifier_tap() && k.vk == vk);
                self.tap_down = Some(vk);
                self.tap_mod = if !other && is_configured {
                    Some((vk, Instant::now()))
                } else {
                    None
                };
            }
            return false;
        }
        self.tap_mod = None;
        // one press undoes once: the app never sees the repeats of holding it
        if (vk == VK_BACK_CODE || vk == VK_Z_CODE) && self.swallowed_vks.contains(&vk) {
            return true;
        }
        if self.bubble.is_some() && tray::get(&tray::ENABLED) && self.matches_accept_key(vk, mods) {
            self.mark_swallowed(vk);
            post(self.window, WM_APP_HOTKEY, 0, 0);
            return true;
        }
        if self.spell.is_some() && self.matches_accept_key(vk, mods) {
            self.mark_swallowed(vk);
            post(self.window, WM_APP_SPELL_ACCEPT, 0, 0);
            return true;
        }
        if vk == HOTKEY_VK && (tray::get(&tray::ENABLED) || self.spell_fix_pending()) {
            self.mark_swallowed(vk);
            post(self.window, WM_APP_HOTKEY, 0, 0);
            return true;
        }
        let shortcut = mods.ctrl || mods.alt || mods.win;
        // the suggestion list: a layout hint always comes first (above)
        if self.spell.is_some() && !shortcut {
            if (vk == VK_UP.0 as u32 || vk == VK_DOWN.0 as u32) && !mods.shift {
                self.mark_swallowed(vk);
                post(self.window, WM_APP_SPELL_MOVE, (vk == VK_UP.0 as u32) as usize, 0);
                return true;
            }
            if vk == 0x20 && !mods.shift && self.spell.as_ref().is_some_and(|c| c.navigated) {
                self.mark_swallowed(vk);
                post(self.window, WM_APP_SPELL_ACCEPT, 1, 0);
                return true;
            }
        }
        if is_modifier_vk(vk) {
            return false;
        }
        // right after an auto-fix these put back what was typed. The app's own
        // undo may only take back part of the retyped text, so it isn't used.
        let ctrl_z = vk == VK_Z_CODE && mods.ctrl && !mods.shift && !mods.alt && !mods.win;
        if (ctrl_z || (vk == VK_BACK_CODE && !shortcut)) && self.auto_fix.as_ref().is_some_and(|f| self.is_fresh(f)) {
            self.mark_swallowed(vk);
            post(self.window, WM_APP_UNDO, 0, 0);
            return true;
        }
        // typing on after using the arrows: Space is an ordinary space again
        if let Some(c) = &mut self.spell {
            c.navigated = false;
        }
        if shortcut {
            if !ctrl_z {
                fields::poke(); // any other shortcut can move focus
            }
            self.reset(); // shortcuts (Ctrl+V, Alt+Tab...) make our copy of the text unreliable
            return false;
        }

        let mut lang = lang_of(unsafe { GetKeyboardLayout(layout_thread(tid)) });
        if let Some((pending, window, until)) = self.pending {
            if lang == Some(pending) || hwnd != window || Instant::now() > until {
                self.pending = None;
            } else {
                lang = Some(pending);
            }
        }

        // A PIN, one-time code or card number can sit in a plain text box.
        // Digits are never converted anyway, so they are never recorded.
        if (0x30..=0x39).contains(&vk) && !key_down(VK_SHIFT) {
            self.skip_word = true;
            if !self.run.is_empty() {
                self.forget_text();
            }
            return false;
        }
        // part of this word went unrecorded, so it can't be judged or retyped
        if self.skip_word {
            if vk == 0x20 {
                self.skip_word = false;
                return false;
            }
            if is_typing_vk(vk) {
                return false;
            }
        }

        match vk {
            VK_BACK_CODE => {
                self.run.pop();
                // deleting any of an undone word, even to type it again, means it wasn't kept
                let len = self.run.len();
                self.undone.retain(|c| c.end <= len);
                self.spell_barrier = self.spell_barrier.min(self.run.len());
                self.seq += 1;
                return false;
            }
            0x20 /* Space */ => {
                let lang = lang.unwrap_or(Lang::En);
                self.run.push(Key::new(" ".into(), " ".into(), lang));
                if key_down(VK_SHIFT) {
                    self.spell_barrier = self.run.len();
                }
                self.seq += 1;
                // pass where this word ends: by the time the message is handled,
                // a fast typist may already be in the middle of the next word
                post(self.window, WM_APP_WORD, self.run.len(), self.generation);
                return false;
            }
            0x1B /* Esc */ => {
                post(self.window, WM_APP_ESCAPE, 0, 0);
                return false;
            }
            _ => {}
        }
        let Some(lang) = lang.filter(|_| is_typing_vk(vk)) else {
            if vk == VK_RETURN.0 as u32 {
                // a message sent before the popup timed out: its text is about to be cleared
                let mut any = self.settle_undone(false);
                if let Some(c) = self.rejected_hint(true).or_else(|| self.rejected_spell(true)) {
                    self.ignored.push(c);
                    any = true;
                }
                if any {
                    post(self.window, WM_APP_IGNORED, 0, 0);
                }
            }
            if vk == VK_TAB_CODE || vk == VK_RETURN.0 as u32 {
                fields::poke(); // these often move focus to the next field
            }
            self.reset(); // arrows, Enter, Tab, Home, or a third layout
            return false;
        };

        let shift = key_down(VK_SHIFT);
        let caps = unsafe { GetKeyState(VK_CAPITAL.0 as i32) } & 1 != 0;
        if self.en_hkl.is_none() || self.fa_hkl.is_none() {
            (self.en_hkl, self.fa_hkl) = installed_layouts();
        }
        let mut en = self.en_hkl.map(|h| char_for(vk, scan, shift, caps, h)).unwrap_or_default();
        let mut fa = self.fa_hkl.map(|h| char_for(vk, scan, shift, caps, h)).unwrap_or_default();
        if en.is_empty() && !fa.is_empty() {
            en = mapping::fa_to_en(&fa);
        }
        if fa.is_empty() {
            fa = mapping::en_to_fa(&en);
        }
        if en.is_empty() || fa.is_empty() {
            self.reset();
            return false;
        }
        let is_sep = {
            let k = Key::new(en.clone(), fa.clone(), lang);
            let sep = k.is_sep();
            self.run.push(k);
            sep
        };
        // the first letter after an undo settles whether its words were kept
        if !is_sep && !self.undone.is_empty() && self.settle_undone(true) {
            post(self.window, WM_APP_IGNORED, 0, 0);
        }
        if self.run.len() > 400 {
            self.run.drain(..200);
            self.spell_barrier = self.spell_barrier.saturating_sub(200);
            self.generation += 1;
            self.bubble = None;
        }
        self.seq += 1;
        if is_sep {
            // punctuation ends a word just like Space does
            post(self.window, WM_APP_WORD, self.run.len(), self.generation);
        } else {
            post(self.window, WM_APP_TYPED, self.seq as usize, 0);
        }
        false
    }

    fn on_key_up(&mut self, vk: u32) -> bool {
        // The gate, as for key-down: a key-up in a field not confirmed safe is
        // passed on without being looked at. Anything still pending from the
        // field before is dropped, since focus has moved.
        let (hwnd, tid) = foreground();
        if !fields::is_safe_for(hwnd.0 as isize, fields::focused_control(tid)) {
            self.tap_down = None;
            self.tap_mod = None;
            self.swallowed_vks.clear();
            return false;
        }
        if let Some(pos) = self.swallowed_vks.iter().position(|&k| k == vk) {
            self.swallowed_vks.swap_remove(pos);
            return true;
        }
        if self.tap_down == Some(vk) {
            self.tap_down = None;
        }
        if let Some((tap_vk, at)) = self.tap_mod.take() {
            if tap_vk == vk && at.elapsed() <= MODIFIER_TAP_MAX {
                if self.bubble.is_some() && tray::get(&tray::ENABLED) {
                    post(self.window, WM_APP_HOTKEY, 0, 0);
                } else if self.spell.is_some() {
                    post(self.window, WM_APP_SPELL_ACCEPT, 0, 0);
                } else if vk == VK_RCTRL_CODE && (tray::get(&tray::ENABLED) || self.spell_fix_pending()) {
                    post(self.window, WM_APP_HOTKEY, 0, 0);
                }
            }
        }
        false
    }

    /// `pt` is on the hint or the suggestion list. They never take focus.
    fn on_own_popup(&self, pt: POINT) -> bool {
        let on = |r: RECT| (r.left..r.right).contains(&pt.x) && (r.top..r.bottom).contains(&pt.y);
        self.bubble.as_ref().is_some_and(|b| on(b.rect)) || self.spell.as_ref().is_some_and(|c| on(c.rect))
    }

    fn on_click(&mut self, pt: POINT) {
        self.tap_mod = None; // Ctrl+click is not a tap
        if !self.on_own_popup(pt) {
            self.reset();
        }
    }

    // -------------------------------------------------------------- decisions ---

    /// Checks the word ending at `run[..end]` together with up to
    /// PHRASE_WORDS - 1 words before it. Called on Space (`idle == false`,
    /// `end` just after the space) or after a typing pause (`idle == true`,
    /// `end` = everything typed so far).
    fn evaluate(&mut self, end: usize, idle: bool) -> Action {
        let end = end.min(self.run.len());

        // collect word spans, newest first, all typed with the same layout
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut typed: Option<Lang> = None;
        let mut pos = end;
        let mut skip_space = !idle;
        while spans.len() < detect::PHRASE_WORDS {
            let (s, e) = last_word_span(&self.run[..pos], skip_space);
            skip_space = true;
            if s == e {
                break;
            }
            let lang = self.run[s].lang;
            if self.run[s..e].iter().any(|k| k.lang != lang || k.kept) || typed.is_some_and(|t| t != lang) {
                break;
            }
            typed = Some(lang);
            spans.push((s, e));
            pos = s;
        }
        let Some(typed) = typed else { return Action::None };
        if idle && spans[0].1 - spans[0].0 < 2 {
            return Action::None;
        }
        spans.reverse();

        let readings: Vec<(String, String)> = spans
            .iter()
            .map(|&(s, e)| {
                let keys = &self.run[s..e];
                (keys.iter().map(|k| k.en.as_str()).collect(), keys.iter().map(|k| k.fa.as_str()).collect())
            })
            .collect();
        let refs: Vec<(&str, &str)> = readings.iter().map(|(e, f)| (e.as_str(), f.as_str())).collect();
        let context = self
            .last_fix
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(30))
            .map(|(lang, _)| lang);

        let Some(verdict) = detect::decide_phrase(&refs, typed, context) else {
            if !idle {
                self.last_fix = None;
            }
            return Action::None;
        };
        let target = verdict.target;
        let mut start = with_leading_punct(&self.run, spans[verdict.first].0);
        self.last_fix = Some((target, Instant::now()));
        println!(
            "hint: {} word(s) {:?} -> {:?} ({:?})",
            spans.len() - verdict.first,
            typed,
            target,
            verdict.confidence
        );

        let mut candidates: Vec<Candidate> = spans[verdict.first..]
            .iter()
            .map(|&(start, end)| Candidate {
                start,
                end,
                generation: self.generation,
                lang: typed,
                word: self.text_of(start, end),
            })
            .collect();

        if tray::get(&tray::AUTO_FIX) && verdict.confidence == Confidence::Sure && fields::allows_auto_retype() {
            if candidates.len() > 1 {
                // undoing a phrase teaches only the words that aren't everyday ones already
                candidates.retain(|c| !detect::is_common(c.lang, &c.word));
            }
            let action = self.convert_from(start, target, true);
            self.auto_fix = Some(AutoFix {
                start,
                seq: self.seq,
                generation: self.generation,
                at: Instant::now(),
                typed,
                candidates,
                spelling: None,
            });
            return action;
        }

        // only a hint for one word says anything about that word
        let mut candidate = if candidates.len() == 1 { candidates.pop() } else { None };
        // an earlier word in the same direction is still waiting: extend the hint
        if let Some(b) = &self.bubble {
            if b.target == target && b.start < start {
                start = b.start;
                candidate = None;
            }
        }
        let wrong = target.other();
        let text: String = self.run[start..end]
            .iter()
            .map(|k| k.text(if k.lang == wrong { target } else { k.lang }))
            .collect::<String>()
            .trim()
            .to_string();
        let text = if target == Lang::Fa { mapping::normalize_fa(&text) } else { text };
        Action::Show { text, target, start, candidate }
    }

    /// Retype everything from `run[start..]` so keys typed in the wrong layout
    /// become `target` (keys already in `target` stay as they are).
    fn convert_from(&mut self, start: usize, target: Lang, auto: bool) -> Action {
        if start >= self.run.len() {
            return Action::None;
        }
        let wrong = target.other();
        let tail = &mut self.run[start..];
        let text: String = tail.iter().map(|k| k.text(if k.lang == wrong { target } else { k.lang })).collect();
        let text = if target == Lang::Fa { mapping::normalize_fa(&text) } else { text };
        for k in tail.iter_mut() {
            k.lang = target;
        }
        let backspaces = tail.len();
        self.bubble = None;

        let switch_to = self.layout_switch(target);
        Action::Convert { backspaces, text, switch_to, auto }
    }

    /// The layout to switch to, remembered as pending until the app applies it.
    fn layout_switch(&mut self, target: Lang) -> Option<(HKL, HWND)> {
        let hkl = match target {
            Lang::En => self.en_hkl,
            Lang::Fa => self.fa_hkl,
        };
        hkl.filter(|_| SWITCH_LAYOUT).map(|h| {
            self.pending = Some((target, self.foreground, Instant::now() + Duration::from_secs(2)));
            (h, self.foreground)
        })
    }

    /// The hotkey or a click on the hint.
    fn on_hotkey(&mut self) -> Action {
        if let Some(b) = &self.bubble {
            let (start, target) = (b.start, b.target);
            if let Some(c) = &b.candidate {
                userwords::accepted(c.lang, &c.word);
            }
            return self.convert_from(start, target, false);
        }
        if let Some(action) = self.undo_auto_fix() {
            return action;
        }
        let (start, end) = last_word_span(&self.run, true);
        if start == end {
            return Action::None;
        }
        let target = self.run[start].lang.other();
        self.convert_from(with_leading_punct(&self.run, start), target, false)
    }

    /// Puts back what was typed before the last auto-fix. `None` if there is
    /// no auto-fix left to undo. The words it had changed wait in
    /// `State::undone` to see whether the user keeps them.
    fn undo_auto_fix(&mut self) -> Option<Action> {
        let fix = self.fresh_auto_fix()?;
        if let Some(undo) = &fix.spelling {
            let Some(action) = self.replace_word(fix.start, undo.end, fix.typed, &undo.word, false) else {
                return Some(Action::None);
            };
            // the word is back at `start`, at its own length, in a new generation
            let end = fix.start + undo.word.chars().count();
            self.undone = vec![Candidate {
                start: fix.start,
                end,
                generation: self.generation,
                lang: fix.typed,
                word: undo.word.clone(),
            }];
            return Some(action);
        }
        self.last_fix = None;
        let action = self.convert_from(fix.start, fix.typed, false);
        for k in &mut self.run[fix.start..] {
            k.kept = true;
        }
        // converted in place: the words are where they were, as typed
        self.undone = fix.candidates;
        Some(action)
    }

    /// Moves the words put back by an undo to `State::ignored` if they were
    /// left as typed, and forgets them either way: the first word typed after
    /// them, or Enter, settles it. True if any were moved.
    fn settle_undone(&mut self, typed_on: bool) -> bool {
        let undone = std::mem::take(&mut self.undone);
        let kept: Vec<Candidate> = undone.into_iter().filter(|c| self.was_left_as_typed(c, typed_on)).collect();
        let any = !kept.is_empty();
        self.ignored.extend(kept);
        any
    }

    /// The last auto-fix, if nothing has been typed since and it's recent.
    fn fresh_auto_fix(&mut self) -> Option<AutoFix> {
        let fix = self.auto_fix.take()?;
        self.is_fresh(&fix).then_some(fix)
    }

    fn is_fresh(&self, fix: &AutoFix) -> bool {
        fix.seq == self.seq && fix.generation == self.generation && fix.at.elapsed() < UNDO_WINDOW
    }

    /// An automatic typo fix can still be undone with Pause or Right Ctrl,
    /// even with layout hints off.
    fn spell_fix_pending(&self) -> bool {
        self.auto_fix.as_ref().is_some_and(|f| f.spelling.is_some() && self.is_fresh(f))
    }

    /// The word of a hint that is going away unused. With `typed_on` it only
    /// counts if the user carried on typing after it, since a hint that merely
    /// timed out may never have been seen. A word the user went back and
    /// changed doesn't count: that means the hint was right.
    fn rejected_hint(&mut self, typed_on: bool) -> Option<Candidate> {
        let c = self.bubble.as_ref()?.candidate.clone()?;
        if !self.was_left_as_typed(&c, typed_on) {
            return None;
        }
        for k in &mut self.run[c.start..c.end] {
            k.kept = true;
        }
        Some(c)
    }

    /// The same for the word of a suggestion list that is going away unused.
    fn rejected_spell(&self, typed_on: bool) -> Option<Candidate> {
        let t = &self.spell.as_ref()?.target;
        let c = Candidate { start: t.start, end: t.end, generation: t.generation, lang: t.lang, word: t.word.clone() };
        self.was_left_as_typed(&c, typed_on).then_some(c)
    }

    /// The word is still there unchanged and, with `typed_on`, another word
    /// was started after it.
    fn was_left_as_typed(&self, c: &Candidate, typed_on: bool) -> bool {
        c.generation == self.generation
            && c.end <= self.run.len()
            && self.text_of(c.start, c.end) == c.word
            && self.run.get(c.end).is_none_or(Key::is_sep)
            && !(typed_on && self.run[c.end..].iter().all(Key::is_sep))
    }

    // --------------------------------------------------------------- spelling ---

    fn text_of(&self, start: usize, end: usize) -> String {
        self.run[start..end].iter().map(|k| k.text(k.lang)).collect()
    }

    /// The word finished by the Space at `run[end - 1]`, with what its keys
    /// spell in the other layout. Only plain words qualify: anything glued to
    /// other symbols (URLs, emails, paths, code), numbers, ALL CAPS, mixedCase,
    /// and capitalized names in mid-sentence are left alone.
    fn spell_target(&self, end: usize) -> Option<(SpellTarget, String)> {
        let end = end.min(self.run.len());
        if end == 0 || !self.run[end - 1].is_space() {
            return None;
        }
        let token_end = end - 1;
        let mut token_start = token_end;
        while token_start > 0 && !self.run[token_start - 1].is_space() {
            token_start -= 1;
        }
        if token_start == token_end || (self.spell_barrier > token_start && self.spell_barrier <= end) {
            return None;
        }
        let keys = &self.run[token_start..token_end];
        let lang = keys[0].lang;
        if keys.iter().any(|k| k.lang != lang || k.text(lang).chars().count() != 1) {
            return None;
        }
        let chars: Vec<char> = keys.iter().filter_map(|k| k.text(lang).chars().next()).collect();
        let (mut a, mut b) = (0, chars.len());
        while a < b && mapping::is_word_edge(chars[a]) {
            a += 1;
        }
        while b > a && mapping::is_word_edge(chars[b - 1]) {
            b -= 1;
        }
        let word = &chars[a..b];
        let letters = word.iter().filter(|c| c.is_alphabetic()).count();
        if letters < spell::MIN_LETTERS {
            return None;
        }
        match lang {
            Lang::En => {
                let edge = |c: &char| c.is_ascii_alphabetic();
                if !word.iter().all(|c| c.is_ascii_alphabetic() || *c == '\'')
                    || !word.first().is_some_and(edge)
                    || !word.last().is_some_and(edge)
                    || word[1..].iter().any(char::is_ascii_uppercase)
                {
                    return None;
                }
                if word[0].is_ascii_uppercase() {
                    let before = self.run[..token_start].iter().rev().find(|k| !k.is_space());
                    let sentence_start =
                        before.is_none_or(|k| k.text(k.lang).chars().last().is_some_and(|c| ".!?؟:".contains(c)));
                    if !sentence_start {
                        return None;
                    }
                }
            }
            Lang::Fa => {
                if !word.iter().all(|c| mapping::is_persian_char(*c)) {
                    return None;
                }
            }
        }
        let word: String = word.iter().collect();
        if !userwords::can_add(lang, &word) {
            return None; // e.g. several apostrophes, or over 32 letters
        }
        let other: String = keys[a..b].iter().map(|k| k.text(lang.other())).collect();
        let target = SpellTarget {
            start: token_start + a,
            end: token_start + b,
            generation: self.generation,
            lang,
            word,
        };
        Some((target, other))
    }

    /// Sends the word just finished to the spelling thread.
    fn request_spelling(&mut self, end: usize) {
        let Some((target, other)) = self.spelling_request(end, spell_enabled) else { return };
        let window = self.window;
        let service = self.spell_service.get_or_insert_with(|| spell::Service::start(window, WM_APP_SPELL));
        self.spell_next += 1;
        service.check(self.spell_next, target.lang, target.word.clone(), other);
        self.spell_pending = Some((self.spell_next, target));
    }

    /// The word to send to the spelling thread, if any. The secure-field gate
    /// comes first: nothing from an unconfirmed field is looked at.
    fn spelling_request(&self, end: usize, enabled: impl Fn(Lang) -> bool) -> Option<(SpellTarget, String)> {
        if self.bubble.is_some() || !fields::is_safe() {
            return None; // a layout hint always comes first
        }
        let (target, other) = self.spell_target(end)?;
        if !enabled(target.lang) || userwords::contains(target.lang, &detect::lookup_key(target.lang, &target.word)) {
            return None;
        }
        Some((target, other))
    }

    /// The word is still exactly where it was when it was checked.
    fn is_current(&self, t: &SpellTarget) -> bool {
        t.generation == self.generation && t.end <= self.run.len() && self.text_of(t.start, t.end) == t.word
    }

    fn on_spell_reply(&mut self) -> Action {
        let mut action = Action::None;
        while let Some(reply) = self.spell_service.as_ref().and_then(|s| s.next_reply()) {
            if self.spell_pending.as_ref().map(|p| p.0) != Some(reply.id) {
                continue; // a newer word has been typed since
            }
            let Some((_, target)) = self.spell_pending.take() else { continue };
            if !spell_enabled(target.lang) {
                continue;
            }
            let reply_action = self.spell_result(target, reply.suggestions, tray::get(&tray::AUTOCORRECT_AUTO));
            if !matches!(reply_action, Action::None) {
                action = reply_action;
            }
        }
        action
    }

    /// What to do with the suggestions for `target`: nothing, show the list,
    /// or, with `auto` on and a top suggestion over 95%, fix it right away.
    fn spell_result(&mut self, target: SpellTarget, items: Vec<Suggestion>, auto: bool) -> Action {
        if items.is_empty() || self.bubble.is_some() || !fields::is_safe() || !self.is_current(&target) {
            return Action::None;
        }
        // the list for an earlier word makes way, unused, for this one
        if let Some(c) = self.rejected_spell(true) {
            self.ignored.push(c);
        }
        if auto
            && items[0].confidence > AUTO_CORRECT_CONFIDENCE
            && self.nothing_typed_after(&target)
            && fields::allows_auto_retype()
        {
            let (start, lang, typed) = (target.start, target.lang, target.word.clone());
            let fixed = items[0].word.clone();
            let Some(Action::Replace { backspaces, text, .. }) = self.replace_word(start, target.end, lang, &fixed, false)
            else {
                return Action::None;
            };
            // can be undone right after it, like a layout auto-fix
            let end = start + fixed.chars().count();
            self.auto_fix = Some(AutoFix {
                start,
                seq: self.seq,
                generation: self.generation,
                at: Instant::now(),
                typed: lang,
                candidates: vec![Candidate { start, end, generation: self.generation, lang, word: typed.clone() }],
                spelling: Some(SpellUndo { end, word: typed }),
            });
            return Action::Replace { backspaces, text, auto: true };
        }
        let rtl = target.lang == Lang::Fa;
        self.spell = Some(SpellChoice { target, items: items.clone(), selected: 0, rect: RECT::default(), navigated: false });
        Action::ShowSpell { items, rtl }
    }

    /// Only the separators that finished the word follow it, so retyping it
    /// can't race with more typing.
    fn nothing_typed_after(&self, t: &SpellTarget) -> bool {
        let tail = &self.run[t.end..];
        tail.last().is_some_and(Key::is_space) && tail.iter().filter(|k| k.is_space()).count() == 1
    }

    fn move_spell(&mut self, up: bool) -> Action {
        let Some(c) = &mut self.spell else { return Action::None };
        // Extra final row is "Add to dictionary".
        let n = c.items.len() + 1;
        c.selected = if up { (c.selected + n - 1) % n } else { (c.selected + 1) % n };
        c.navigated = true;
        Action::SelectSpell(c.selected)
    }

    fn hover_spell(&mut self, row: usize) -> Action {
        match &mut self.spell {
            Some(c) if row <= c.items.len() => {
                c.selected = row;
                Action::SelectSpell(row)
            }
            _ => Action::None,
        }
    }

    /// Replaces the word with the selected suggestion and retypes whatever
    /// was typed after it, or adds the typed word to the dictionary when the
    /// bottom action row is selected. With `add_space`, replacement text ends
    /// in exactly one space: the one that finished the word counts.
    fn accept_spell(&mut self, add_space: bool) -> Action {
        let Some(choice) = self.spell.take() else { return Action::None };
        let t = &choice.target;
        if !self.is_current(t) {
            return Action::HideSpell;
        }
        if choice.selected == choice.items.len() {
            return Action::AddWord { lang: t.lang, word: t.word.clone() };
        }
        userwords::accepted(t.lang, &t.word);
        let replacement = &choice.items[choice.selected].word;
        self.replace_word(t.start, t.end, t.lang, replacement, add_space).unwrap_or(Action::HideSpell)
    }

    /// Replaces `run[start..end]` with `replacement` and retypes whatever was
    /// typed after it. `None` if the text after it can't be retyped exactly.
    fn replace_word(&mut self, start: usize, end: usize, lang: Lang, replacement: &str, add_space: bool) -> Option<Action> {
        if self.spell_barrier > end || end > self.run.len() {
            return None;
        }
        let tail = &self.run[end..];
        if tail.iter().any(|k| k.text(k.lang).chars().count() != 1) {
            return None;
        }
        let tail_text: String = tail.iter().map(|k| k.text(k.lang)).collect();
        let backspaces = self.run.len() - start;
        let keys: Vec<Key> = replacement.chars().map(|c| spelled_key(c, lang)).collect();
        let mut text = format!("{replacement}{tail_text}");
        self.run.splice(start..end, keys);
        if add_space && !tail_text.ends_with(' ') {
            text.push(' ');
            self.run.push(Key::new(" ".into(), " ".into(), lang));
        }
        self.generation += 1; // indices after the word have moved
        self.seq += 1;
        Some(Action::Replace { backspaces, text, auto: false })
    }
}

fn spell_enabled(lang: Lang) -> bool {
    tray::get(match lang {
        Lang::En => &tray::AUTOCORRECT_EN,
        Lang::Fa => &tray::AUTOCORRECT_FA,
    })
}

/// Counts a word whose hint or suggestion list went unused, if learning is on.
fn learn_rejection(candidate: Option<Candidate>) {
    learn_rejection_if(tray::get(&tray::LEARN_WORDS), candidate);
}

fn learn_rejection_if(learning: bool, candidate: Option<Candidate>) {
    if learning && fields::is_safe() && candidate.is_some_and(|c| userwords::reject(c.lang, &c.word)) {
        save_learned();
    }
}

/// Counts the words in `State::ignored`. They got there behind the secure-field
/// gate, and are dropped if the field turns out not to be safe. The gate isn't
/// asked again here because Enter has just withdrawn the confirmation.
fn learn_ignored(learning: bool) {
    let ignored = with_state(|s| std::mem::take(&mut s.ignored)).unwrap_or_default();
    if count_ignored(learning, &ignored) {
        save_learned();
    }
}

/// True if one of them has now been ignored often enough to be learned.
fn count_ignored(learning: bool, ignored: &[Candidate]) -> bool {
    learning && ignored.iter().filter(|c| userwords::reject(c.lang, &c.word)).count() > 0
}

fn save_learned() {
    userwords::save();
    words::refresh();
    panel::refresh();
}

/// The installed keyboard layout for `lang`.
pub(crate) fn layout_for(lang: Lang) -> Option<HKL> {
    with_state(|s| {
        if s.en_hkl.is_none() || s.fa_hkl.is_none() {
            (s.en_hkl, s.fa_hkl) = installed_layouts();
        }
        match lang {
            Lang::En => s.en_hkl,
            Lang::Fa => s.fa_hkl,
        }
    })
    .flatten()
}

/// A key for a corrected letter, so later layout conversions still work.
fn spelled_key(c: char, lang: Lang) -> Key {
    let s = c.to_string();
    match lang {
        Lang::En => Key::new(s.clone(), mapping::en_to_fa(&s), lang),
        Lang::Fa => Key::new(mapping::fa_to_en(&s), s, lang),
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let msg = wparam.0 as u32;
    if code == HC_ACTION as i32 {
        LAST_HOOK_TICK.store((*(lparam.0 as *const KBDLLHOOKSTRUCT)).time, Ordering::Relaxed);
    }
    if code == HC_ACTION as i32 && tray::active() {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // ignore keys we inject ourselves with SendInput
        if k.flags.0 & LLKHF_INJECTED.0 == 0 {
            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                if with_state(|s| s.on_key(k.vkCode, k.scanCode)) == Some(true) {
                    return LRESULT(1);
                }
            } else if (msg == WM_KEYUP || msg == WM_SYSKEYUP) && with_state(|s| s.on_key_up(k.vkCode)) == Some(true) {
                    return LRESULT(1);
                }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

/// Focus just entered a password or number field. If the keyboard isn't
/// English, play the sound and, if set to, switch it.
fn on_field_entered() {
    let action = tray::field_action();
    if action == FieldAction::Disable {
        return;
    }
    let (window, thread) = foreground();
    if is_own_window(window) || lang_of(unsafe { GetKeyboardLayout(layout_thread(thread)) }) == Some(Lang::En)
    {
        return;
    }
    play_sound(SoundKind::Field);
    if action != FieldAction::English {
        return;
    }
    let english = with_state(|s| {
        if s.en_hkl.is_none() {
            (s.en_hkl, s.fa_hkl) = installed_layouts();
        }
        if s.en_hkl.is_some() {
            s.pending = Some((Lang::En, window, Instant::now() + Duration::from_secs(2)));
        }
        s.en_hkl
    })
    .flatten();
    if let Some(hkl) = english {
        unsafe {
            let _ = PostMessageW(window, WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(hkl.0 as isize));
        }
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let msg = wparam.0 as u32;
    if code == HC_ACTION as i32 {
        LAST_HOOK_TICK.store((*(lparam.0 as *const MSLLHOOKSTRUCT)).time, Ordering::Relaxed);
    }
    if code == HC_ACTION as i32 && (msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN) {
        let m = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if !with_state(|s| s.on_own_popup(m.pt)).unwrap_or(false) {
            fields::poke(); // a click may have moved focus
        }
    }
    if code == HC_ACTION as i32 && tray::active() {
        if msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN {
            let m = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            with_state(|s| s.on_click(m.pt));
        } else if msg == WM_MOUSEWHEEL {
            with_state(|s| s.tap_mod = None);
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

/// Runs the keyboard and mouse hooks on a thread of their own, so a busy
/// window thread (painting, the settings panel, a slow app's accessibility
/// reply) never delays a key long enough for Windows to drop the hook.
/// Returns once the hooks are in place, or with the reason they aren't.
fn start_hooks() -> Result<()> {
    let (report, setup) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("typeflow-hooks".into()).spawn(move || unsafe {
        let install = || -> Result<(HHOOK, HHOOK)> {
            let instance = GetModuleHandleW(None)?;
            let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), instance, 0)?;
            match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), instance, 0) {
                Ok(mouse) => Ok((keyboard, mouse)),
                Err(e) => {
                    let _ = UnhookWindowsHookEx(keyboard);
                    Err(e)
                }
            }
        };
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE); // the thread's queue, for posts
        HOOK_THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
        let mut hooks = match install() {
            Ok(h) => {
                let _ = report.send(Ok(()));
                Some(h)
            }
            Err(e) => {
                let _ = report.send(Err(e));
                return;
            }
        };
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.0.is_null() && msg.message == WM_HOOK_REINSTALL {
                if let Some((keyboard, mouse)) = hooks.take() {
                    let _ = UnhookWindowsHookEx(keyboard);
                    let _ = UnhookWindowsHookEx(mouse);
                }
                hooks = install().map_err(|e| eprintln!("could not put the hooks back: {e}")).ok();
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    if spawned.is_err() {
        return Err(E_FAIL.into());
    }
    setup.recv().unwrap_or_else(|_| Err(E_FAIL.into()))
}

/// Windows removes a hook that once took too long, without telling anyone.
/// If there was input the hooks never saw, put them back.
fn check_hooks() {
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return;
    }
    if hooks_went_quiet(info.dwTime, LAST_HOOK_TICK.load(Ordering::Relaxed)) {
        LAST_HOOK_TICK.store(info.dwTime, Ordering::Relaxed); // once per gap
        let thread = HOOK_THREAD.load(Ordering::SeqCst);
        if thread != 0 {
            unsafe {
                let _ = PostThreadMessageW(thread, WM_HOOK_REINSTALL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Times are on the input clock, which wraps after 49 days.
fn hooks_went_quiet(last_input: u32, last_seen_by_hooks: u32) -> bool {
    last_input.wrapping_sub(last_seen_by_hooks) as i32 > HOOK_QUIET_MS
}

// -------------------------------------------------------------------- bubble ---
// A one-line glass pill holding only the suggestion; colors follow Windows
// (theme.rs). Sizes are at 96 DPI.
const HEIGHT: i32 = 28;
const PAD: i32 = 12;
/// Longer phrases end in "…".
const MAX_WIDTH: i32 = 420;
/// 10 pt Persian, 11 pt English (96-DPI pixels).
const FA_PX: i32 = 13;
const EN_PX: i32 = 15;

// The Persian font is bundled into the exe and registered privately for this
// process (see assets/fonts/ and THIRD_PARTY_LICENSES.md). English uses Segoe UI.
const FONT_FILES: [&[u8]; 1] = [include_bytes!("../assets/fonts/Vazirmatn-RD-Light.ttf")];
const FA_FONT: PCWSTR = w!("Vazirmatn RD Light");
const EN_FONT: PCWSTR = w!("Segoe UI");

static FONTS_LOADED: std::sync::Once = std::sync::Once::new();

pub(crate) fn load_fonts() {
    FONTS_LOADED.call_once(|| {
        for data in FONT_FILES {
            // Windows writes the font count here, though the binding says `*const`
            let mut count = 0u32;
            unsafe {
                AddFontMemResourceEx(data.as_ptr() as *const _, data.len() as u32, None, &raw mut count);
            }
        }
    });
}

struct Fonts {
    fa: HFONT,
    en: HFONT,
    dpi: i32,
}

impl Fonts {
    fn main(&self, rtl: bool) -> HFONT {
        if rtl { self.fa } else { self.en }
    }

    /// 96-DPI pixels to device pixels.
    fn px(&self, v: i32) -> i32 {
        v * self.dpi / 96
    }
}

/// Played when the keyboard layout looks wrong (see THIRD_PARTY_LICENSES.md).
static LAYOUT_WAV: &[u8] = include_bytes!("../assets/sounds/layout.wav");
/// Played when the wrong keyboard layout is converted automatically, and when
/// a typo is corrected automatically.
static AUTO_FIX_WAV: &[u8] = include_bytes!("../assets/sounds/auto-fix.wav");
/// Played when the suggestion list opens for a typo.
static TYPO_WAV: &[u8] = include_bytes!("../assets/sounds/typo.wav");
/// Played when a password or number field opens with a non-English keyboard.
static FIELD_WAV: &[u8] = include_bytes!("../assets/sounds/password-layout.wav");

fn builtin_wav(kind: SoundKind) -> &'static [u8] {
    match kind {
        SoundKind::Layout => LAYOUT_WAV,
        SoundKind::AutoFix => AUTO_FIX_WAV,
        SoundKind::Typo => TYPO_WAV,
        // the same chime as converting the layout automatically
        SoundKind::AutoCorrect => AUTO_FIX_WAV,
        SoundKind::Field => FIELD_WAV,
    }
}

/// Plays the configured sound for `kind`: silent, built-in WAV, or custom file
/// (falling back to the built-in WAV if a custom file is missing or unreadable).
pub(crate) fn play_sound(kind: SoundKind) {
    match tray::sound(kind) {
        SoundChoice::None => {}
        SoundChoice::Default => play_bytes(builtin_wav(kind)),
        SoundChoice::Custom(path) => play_bytes(custom_wav(&path).unwrap_or(builtin_wav(kind))),
    }
}

/// Custom sounds bigger than this aren't played (the built-in one is).
const MAX_CUSTOM_WAV: u64 = 2 * 1024 * 1024;

/// A custom sound file, read once and kept: played from memory, so a missing
/// or broken file can fall back to the built-in sound (asynchronous playback
/// of a file name reports success before the file is even opened). A file
/// that changes on disk is read again; each version read stays in memory,
/// since a sound may still be playing from it.
fn custom_wav(path: &str) -> Option<&'static [u8]> {
    type Loaded = Vec<((String, u64, Option<std::time::SystemTime>), &'static [u8])>;
    static LOADED: Mutex<Loaded> = Mutex::new(Vec::new());
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= MAX_CUSTOM_WAV)?;
    let key = (path.to_string(), meta.len(), meta.modified().ok());
    let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, data)) = loaded.iter().find(|(k, _)| *k == key) {
        return Some(data);
    }
    let data = std::fs::read(path).ok().filter(|d| is_wav(d))?;
    let data: &'static [u8] = Box::leak(data.into_boxed_slice());
    loaded.push((key, data));
    Some(data)
}

fn is_wav(data: &[u8]) -> bool {
    data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE"
}

/// The data must outlive the playback.
fn play_bytes(sound: &'static [u8]) {
    unsafe {
        let _ = PlaySoundW(PCWSTR(sound.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

/// The bubble's fonts at the DPI of the monitor it's on (`BUBBLE_DPI`),
/// made again when it moves to a monitor with another scale.
fn with_fonts<R>(f: impl FnOnce(&Fonts) -> R) -> R {
    let dpi = BUBBLE_DPI.with(std::cell::Cell::get);
    FONTS.with(|cell| {
        let mut slot = cell.borrow_mut();
        if let Some(old) = slot.take_if(|fonts| fonts.dpi != dpi) {
            unsafe {
                let _ = DeleteObject(old.fa);
                let _ = DeleteObject(old.en);
            }
        }
        let fonts = slot.get_or_insert_with(|| unsafe {
            load_fonts();
            // ClearType: the bubble is solid, so sub-pixel text is fine
            let make = |px: i32, face: PCWSTR| {
                CreateFontW(-(px * dpi / 96), 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32, CLIP_DEFAULT_PRECIS.0 as u32, CLEARTYPE_QUALITY.0 as u32, 0, face)
            };
            Fonts { fa: make(FA_PX, FA_FONT), en: make(EN_PX, EN_FONT), dpi }
        });
        f(fonts)
    })
}

fn text_size(hdc: HDC, font: HFONT, s: &str, rtl: bool) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe { text_line(hdc, font, s, &mut r, DT_CALCRECT | line_flags(rtl)) };
    (r.right, r.bottom)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Draws (or with DT_CALCRECT, measures) one line of text.
unsafe fn text_line(hdc: HDC, font: HFONT, s: &str, rect: &mut RECT, flags: DRAW_TEXT_FORMAT) {
    SelectObject(hdc, font);
    let mut buf = wide(s);
    DrawTextW(hdc, &mut buf, rect, flags | DT_SINGLELINE | DT_NOPREFIX);
}

fn line_flags(rtl: bool) -> DRAW_TEXT_FORMAT {
    if rtl {
        DT_RTLREADING | DT_RIGHT
    } else {
        DT_LEFT
    }
}

fn show_bubble(window: HWND, text: &str, target: Lang, start: usize, candidate: Option<Candidate>) {
    let rtl = target == Lang::Fa;
    let theme = theme::Theme::current();
    BUBBLE_TEXT.with(|b| *b.borrow_mut() = (text.to_string(), rtl, theme));
    theme::apply(window, &theme);
    unsafe {
        // A growing bubble keeps the caret position it first appeared at, so
        // it doesn't jump around; only its size changes.
        let existing = with_state(|s| s.bubble.as_ref().map(|b| b.caret)).flatten();
        let caret = existing.unwrap_or_else(caret_rect);
        BUBBLE_DPI.with(|d| d.set(crate::ui::dpi_at(POINT { x: caret.left, y: caret.bottom })));
        let (width, height) = bubble_size(text, rtl);
        // the text on screen is in the layout that was typed, i.e. not `target`
        let rtl_text = target == Lang::En;
        let (x, y) = place_bubble(caret, width, height, work_area(caret), rtl_text);
        if existing.is_none() {
            play_sound(SoundKind::Layout);
        }
        // corners are rounded by DWM (theme::apply), not a window region,
        // which would clip the glass
        let _ = SetWindowPos(window, HWND_TOPMOST, x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(window, None, false);
        SetTimer(window, TIMER_HIDE, BUBBLE_MS, None);

        let rect = RECT { left: x, top: y, right: x + width, bottom: y + height };
        with_state(|s| s.bubble = Some(Bubble { start, target, rect, caret, candidate }));
    }
}

fn hide_bubble(window: HWND) {
    with_state(|s| s.bubble = None);
    unsafe {
        let _ = KillTimer(window, TIMER_HIDE);
        let _ = ShowWindow(window, SW_HIDE);
    }
}

unsafe fn paint(window: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(window, &mut ps);
    let mut client = RECT::default();
    let _ = GetClientRect(window, &mut client);
    let (text, rtl, theme) = BUBBLE_TEXT.with(|b| b.borrow().clone());
    let (w, h, pixels) = render_bubble(&text, rtl, &theme.colors());
    if w == client.right && h == client.bottom {
        SetDIBitsToDevice(hdc, 0, 0, w as u32, h as u32, 0, 0, 0, h as u32,
            pixels.as_ptr() as *const _, &dib_info(w, h), DIB_RGB_COLORS);
    }
    let _ = EndPaint(window, &ps);
}

/// Size the bubble needs for `text`: one 32 px line, at most 420 px wide.
unsafe fn bubble_size(text: &str, rtl: bool) -> (i32, i32) {
    with_fonts(|f| {
        let dc = CreateCompatibleDC(None);
        let (w, _) = text_size(dc, f.main(rtl), text, rtl);
        let _ = DeleteDC(dc);
        ((w + 2 * f.px(PAD)).min(f.px(MAX_WIDTH)), f.px(HEIGHT))
    })
}

fn dib_info(w: i32, h: i32) -> BITMAPINFO {
    BITMAPINFO {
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
    }
}

/// The bubble as premultiplied ARGB pixels. GDI can't draw text with alpha,
/// so the text is drawn white on black, its grey levels are used as coverage,
/// and it is composited here over the fill. With glass on the fill's alpha is
/// 0 in the pixels (the tint is in the acrylic itself, see theme.rs), so DWM
/// shows the blurred backdrop through everything but the letters.
unsafe fn render_bubble(text: &str, rtl: bool, c: &theme::Colors) -> (i32, i32, Vec<u32>) {
    let (w, h) = bubble_size(text, rtl);
    let rgb = |(r, g, b): (u8, u8, u8)| COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16);
    let pixels = with_fonts(|f| {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(dc, bmp);
        let mut rect = RECT { left: 0, top: 0, right: w, bottom: h };
        let brush = CreateSolidBrush(rgb(c.fill));
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, rgb(c.text));
        rect.left = f.px(PAD);
        rect.right = w - f.px(PAD);
        text_line(dc, f.main(rtl), text, &mut rect, line_flags(rtl) | DT_VCENTER | DT_END_ELLIPSIS);
        SelectObject(dc, old);
        let mut px = vec![0u32; (w * h) as usize];
        GetDIBits(dc, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut dib_info(w, h), DIB_RGB_COLORS);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        px.iter().map(|p| p | 0xFF00_0000).collect::<Vec<u32>>()
    });
    (w, h, pixels)
}

// -------------------------------------------------------------- window proc ---
fn perform(window: HWND, action: Action) {
    // focus may have moved since this was decided: never show or retype text then
    let uses_text = matches!(
        action,
        Action::Show { .. } | Action::Convert { .. } | Action::ShowSpell { .. } | Action::Replace { .. } | Action::AddWord { .. }
    );
    if uses_text && !still_in_confirmed_field() {
        wipe_text(window);
        return;
    }
    match action {
        Action::None => {}
        Action::Show { text, target, start, candidate } => {
            hide_spell(window); // one popup at a time, and layout comes first
            show_bubble(window, &text, target, start, candidate);
        }
        Action::Convert { backspaces, text, switch_to, auto } => {
            hide_spell(window);
            hide_bubble(window);
            if !send_unicode(&text, backspaces) {
                retype_failed();
                return;
            }
            if let Some((hkl, target_window)) = switch_to {
                unsafe {
                    let _ = PostMessageW(target_window, WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(hkl.0 as isize));
                }
            }
            if auto {
                play_sound(SoundKind::AutoFix);
            }
        }
        Action::ShowSpell { items, rtl } => {
            let caret = caret_rect();
            let rect = suggest::show(window, &items, 0, rtl, caret, work_area(caret));
            with_state(|s| {
                if let (Some(c), Some(r)) = (&mut s.spell, rect) {
                    c.rect = r;
                }
            });
            play_sound(SoundKind::Typo);
            unsafe { SetTimer(window, TIMER_SPELL, BUBBLE_MS, None) };
        }
        Action::SelectSpell(row) => {
            suggest::select(row);
            unsafe { SetTimer(window, TIMER_SPELL, BUBBLE_MS, None) };
        }
        Action::HideSpell => hide_spell(window),
        Action::Replace { backspaces, text, auto } => {
            hide_spell(window);
            if !send_unicode(&text, backspaces) {
                retype_failed();
                return;
            }
            if auto {
                play_sound(SoundKind::AutoCorrect);
            }
        }
        Action::AddWord { lang, word } => {
            hide_spell(window);
            if userwords::add(lang, &word).is_ok() {
                userwords::save();
                words::refresh();
                panel::refresh();
            }
        }
    }
}

/// Focus is still on the control the text was typed in, and that control is
/// still confirmed safe. The epoch alone isn't enough here: it only changes once
/// the field watcher has handled the focus event, and that thread can be held
/// up by a slow app while focus has already moved somewhere else.
fn still_in_confirmed_field() -> bool {
    let (hwnd, tid) = foreground();
    let control = fields::focused_control(tid);
    confirmed_target(with_state(|s| (s.foreground, s.control)), hwnd, control)
}

fn confirmed_target(typed_in: Option<(HWND, isize)>, hwnd: HWND, control: isize) -> bool {
    typed_in == Some((hwnd, control)) && fields::is_safe_for(hwnd.0 as isize, control)
}

/// The field is no longer confirmed safe: keep nothing from it.
fn wipe_text(window: HWND) {
    with_state(|s| {
        s.ignored.clear();
        s.undone.clear();
        if !s.run.is_empty() || s.auto_fix.is_some() {
            s.forget_text();
        }
    });
    hide_bubble(window);
    hide_spell(window);
}

fn hide_spell(window: HWND) {
    with_state(|s| s.spell = None);
    unsafe {
        let _ = KillTimer(window, TIMER_SPELL);
    }
    suggest::hide();
}

/// Starts or frees the spelling thread's data to match the two switches.
fn sync_spell() {
    let on = tray::get(&tray::AUTOCORRECT_EN) || tray::get(&tray::AUTOCORRECT_FA);
    with_state(|s| {
        s.run.clear();
        s.spell_barrier = 0;
        s.spell_pending = None;
        s.generation += 1;
        if on {
            let window = s.window;
            s.spell_service
                .get_or_insert_with(|| spell::Service::start(window, WM_APP_SPELL))
                .wake(spell_enabled(Lang::En), spell_enabled(Lang::Fa));
        } else if let Some(service) = &s.spell_service {
            service.unload();
        }
    });
    if let Some(window) = bubble_window() {
        hide_spell(window);
    }
}

/// Lazily starts and warms the spelling engine on first safe typing if enabled.
fn warm_spell_if_enabled() {
    if !(tray::get(&tray::AUTOCORRECT_EN) || tray::get(&tray::AUTOCORRECT_FA)) {
        return;
    }
    with_state(|s| {
        if s.spell_service.is_none() {
            let window = s.window;
            let service = spell::Service::start(window, WM_APP_SPELL);
            service.wake(spell_enabled(Lang::En), spell_enabled(Lang::Fa));
            s.spell_service = Some(service);
        }
    });
}

fn bubble_window() -> Option<HWND> {
    with_state(|s| s.window)
}

/// A tray menu command or a left click on the icon.
fn tray_command(tray_window: HWND, cmd: usize) {
    match cmd {
        tray::CMD_ENABLED => {
            let on = tray::toggle(&tray::ENABLED);
            with_state(|s| {
                s.run.clear();
                s.generation += 1;
            });
            if !on {
                if let Some(w) = bubble_window() {
                    hide_bubble(w);
                    hide_spell(w);
                }
            }
            tray::update(tray_window);
        }
        tray::CMD_AUTO_FIX => {
            tray::toggle(&tray::AUTO_FIX);
        }
        tray::CMD_SOUNDS => {
            panel::hide();
            acceptkeys::hide();
            sounds::show();
            return;
        }
        tray::CMD_ACCEPT_KEYS => {
            panel::hide();
            acceptkeys::show();
            return;
        }
        tray::CMD_LEARN => {
            if !tray::toggle(&tray::LEARN_WORDS) {
                userwords::forget_rejections();
            }
        }
        tray::CMD_WORDS => {
            panel::hide();
            acceptkeys::hide();
            words::show();
            return;
        }
        tray::CMD_AUTOSTART => sync_autostart(tray::toggle(&tray::START_WITH_WINDOWS)),
        tray::CMD_AUTOCORRECT_EN => {
            tray::toggle(&tray::AUTOCORRECT_EN);
            sync_spell();
        }
        tray::CMD_AUTOCORRECT_FA => {
            tray::toggle(&tray::AUTOCORRECT_FA);
            sync_spell();
        }
        tray::CMD_AUTOCORRECT_AUTO => {
            tray::toggle(&tray::AUTOCORRECT_AUTO);
        }
        tray::CMD_FIELD_ENGLISH => tray::set_field_action(FieldAction::English),
        tray::CMD_FIELD_NOTIFY => tray::set_field_action(FieldAction::Notify),
        tray::CMD_FIELD_DISABLE => tray::set_field_action(FieldAction::Disable),
        tray::CMD_OPEN => {
            panel::show(tray_window);
            return;
        }
        tray::CMD_EXIT => unsafe {
            panel::hide();
            acceptkeys::hide();
            words::hide();
            sounds::hide();
            tray::remove(tray_window);
            PostQuitMessage(0);
            return;
        },
        _ => return,
    }
    fields::poke(); // the watcher may have been idle while everything was off
    settings::save(&tray::current());
    panel::refresh();
}

/// Registers/unregisters the running exe to start at sign-in. Debug builds
/// leave the registry alone so it never points at target\debug.
fn sync_autostart(on: bool) {
    if cfg!(debug_assertions) {
        println!("(debug build: Start with Windows is saved as {on} but the registry is not changed)");
    } else {
        settings::autostart::set(on);
    }
}

/// Registers the tray icon, retrying briefly if Explorer's notification area
/// is not ready yet during Windows sign-in.
unsafe fn add_tray_or_retry(tray_window: HWND) {
    if tray::add(tray_window) {
        TRAY_RETRIES.with(|r| r.set(0));
        let _ = KillTimer(tray_window, TIMER_TRAY);
    } else {
        TRAY_RETRIES.with(|r| r.set(15));
        SetTimer(tray_window, TIMER_TRAY, 1000, None);
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let is_tray_window = TRAY_WINDOW.with(|t| t.get()) == window.0 as isize;
    if is_tray_window {
        if msg == tray::WM_TRAY {
            match (lparam.0 as u32) & 0xFFFF {
                WM_LBUTTONUP => panel::toggle(window),
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    let cmd = tray::show_menu(window);
                    tray_command(window, cmd);
                }
                _ => {}
            }
            return LRESULT(0);
        }
        if msg == tray::WM_PANEL_COMMAND {
            tray_command(window, wparam.0);
            return LRESULT(0);
        }
        if msg == WM_TIMER && wparam.0 == TIMER_TRAY {
            let left = TRAY_RETRIES.with(|r| {
                let v = r.get().saturating_sub(1);
                r.set(v);
                v
            });
            if tray::add(window) || left == 0 {
                TRAY_RETRIES.with(|r| r.set(0));
                let _ = KillTimer(window, TIMER_TRAY);
            }
            return LRESULT(0);
        }
        if msg == WM_TIMER && wparam.0 == TIMER_HOOKS {
            check_hooks();
            return LRESULT(0);
        }
        if msg != 0 && msg == EXIT_REQUEST.with(|t| t.get()) {
            tray_command(window, tray::CMD_EXIT);
            return LRESULT(0);
        }
        if msg != 0 && msg == TASKBAR_CREATED.with(|t| t.get()) {
            add_tray_or_retry(window); // Explorer restarted: put the icon back
            return LRESULT(0);
        }
        return DefWindowProcW(window, msg, wparam, lparam);
    }

    match msg {
        WM_APP_WORD => {
            let _ = KillTimer(window, TIMER_IDLE);
            let (end, generation) = (wparam.0, lparam.0 as usize);
            if !fields::is_safe() {
                wipe_text(window);
                return LRESULT(0);
            }
            if tray::get(&tray::ENABLED) && !detect::is_ready() {
                detect::warm();
                return LRESULT(0);
            }
            let action = with_state(|s| {
                // the text was cleared or shifted since that Space: indices are stale
                if s.generation == generation && tray::get(&tray::ENABLED) {
                    s.evaluate(end, false)
                } else {
                    Action::None
                }
            })
            .unwrap_or(Action::None);
            // spelling only gets a word the layout check had nothing to say about
            let layout_is_fine = matches!(action, Action::None);
            perform(window, action);
            if layout_is_fine {
                with_state(|s| {
                    if s.generation == generation {
                        s.request_spelling(end);
                    }
                });
            }
        }
        WM_APP_TYPED => {
            if fields::is_safe() {
                if tray::get(&tray::ENABLED) {
                    detect::warm();
                    SetTimer(window, TIMER_IDLE, IDLE_MS, None); // restarts on every key
                }
                warm_spell_if_enabled();
            }
        }
        WM_TIMER if wparam.0 == TIMER_IDLE => {
            let _ = KillTimer(window, TIMER_IDLE);
            if tray::get(&tray::ENABLED) && fields::is_safe() && !detect::is_ready() {
                detect::warm();
                return LRESULT(0);
            }
            let action = with_state(|s| {
                let finished = s.run.last().is_none_or(|k| k.is_sep());
                if finished || !tray::get(&tray::ENABLED) || !fields::is_safe() {
                    Action::None
                } else {
                    s.evaluate(s.run.len(), true)
                }
            });
            perform(window, action.unwrap_or(Action::None));
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            let rejected = with_state(|s| s.rejected_hint(true)).flatten();
            hide_bubble(window);
            learn_rejection(rejected);
        }
        WM_TIMER if wparam.0 == TIMER_SPELL => {
            let rejected = with_state(|s| s.rejected_spell(true)).flatten();
            hide_spell(window);
            learn_rejection(rejected);
        }
        WM_APP_SPELL => {
            let action = with_state(|s| s.on_spell_reply()).unwrap_or(Action::None);
            perform(window, action);
            learn_ignored(tray::get(&tray::LEARN_WORDS));
        }
        WM_APP_FIELD => {
            if wparam.0 & fields::FLAG_MOVED != 0 {
                // a word cut off by the move can't be judged or retyped
                with_state(|s| s.skip_word = s.run.last().is_some_and(|k| !k.is_sep()));
                wipe_text(window);
            } else if !fields::is_safe() {
                wipe_text(window);
            }
            if wparam.0 & fields::FLAG_ENTERED != 0 {
                on_field_entered();
            }
        }
        WM_APP_SPELL_ACCEPT => {
            let action = with_state(|s| s.accept_spell(wparam.0 == 1)).unwrap_or(Action::None);
            perform(window, action);
        }
        WM_APP_SPELL_PICK => {
            let action = with_state(|s| {
                s.hover_spell(wparam.0);
                s.accept_spell(false)
            })
            .unwrap_or(Action::None);
            perform(window, action);
        }
        WM_APP_SPELL_HOVER => {
            let action = with_state(|s| s.hover_spell(wparam.0)).unwrap_or(Action::None);
            perform(window, action);
        }
        WM_APP_SPELL_MOVE => {
            let action = with_state(|s| s.move_spell(wparam.0 == 1)).unwrap_or(Action::None);
            perform(window, action);
        }
        WM_APP_HOTKEY | WM_LBUTTONDOWN => {
            if let Some(action) = with_state(|s| s.on_hotkey()) {
                perform(window, action);
            }
        }
        WM_APP_UNDO => {
            // if focus moved meanwhile, `perform` wipes the text and the undone words with it
            if let Some(action) = with_state(|s| s.undo_auto_fix()).flatten() {
                perform(window, action);
            }
        }
        WM_APP_IGNORED => learn_ignored(tray::get(&tray::LEARN_WORDS)),
        WM_APP_RESET => {
            with_state(|s| s.last_fix = None);
            hide_bubble(window);
            hide_spell(window);
        }
        WM_APP_ESCAPE => {
            let rejected = with_state(|s| s.rejected_hint(false).or_else(|| s.rejected_spell(false))).flatten();
            hide_bubble(window);
            hide_spell(window);
            learn_rejection(rejected);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => paint(window),
        _ => return DefWindowProcW(window, msg, wparam, lparam),
    }
    LRESULT(0)
}

// ---------------------------------------------------------------------- run ---
pub fn run() -> Result<()> {
    unsafe {
        // only one copy at a time: two keyboard hooks would fight each other
        let _mutex = CreateMutexW(None, true, w!("Local\\TypeFlow-single-instance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            MessageBoxW(None, w!("TypeFlow is already running. Look for its icon near the clock."),
                w!("TypeFlow"), MB_OK | MB_ICONINFORMATION);
            return Ok(());
        }

        // saved settings (defaults on first run, written back so the file exists)
        let saved = settings::load();
        tray::apply(&saved);
        settings::ensure_saved(&saved);
        userwords::load();
        if settings::loaded() {
            sync_autostart(saved.start_with_windows); // also refreshes the exe path
        }

        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // COM is needed for the accessibility caret lookup (Chrome, Electron)
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("TypeFlowBubble"),
            hCursor: LoadCursorW(None, IDC_HAND)?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("TypeFlowBubble"),
            PCWSTR::null(),
            WS_POPUP,
            0, 0, 10, 10,
            None, None, instance, None,
        )?;
        // A separate, never-shown window owns the tray icon: the bubble window
        // can't be activated, which the tray menu needs to close properly.
        let tray_window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("TypeFlowBubble"),
            w!("TypeFlow"),
            WS_POPUP,
            0, 0, 0, 0,
            None, None, instance, None,
        )?;
        TRAY_WINDOW.with(|t| t.set(tray_window.0 as isize));
        TASKBAR_CREATED.with(|t| t.set(RegisterWindowMessageW(w!("TaskbarCreated"))));
        EXIT_REQUEST.with(|t| t.set(RegisterWindowMessageW(w!("TypeFlow.Exit"))));
        add_tray_or_retry(tray_window);

        let (en_hkl, fa_hkl) = installed_layouts();
        if en_hkl.is_none() || fa_hkl.is_none() {
            println!("warning: install both the English and Persian keyboards in Windows settings.");
        }
        *STATE.lock().unwrap_or_else(PoisonError::into_inner) = Some(State {
                window,
                run: Vec::new(),
                foreground: HWND::default(),
                en_hkl,
                fa_hkl,
                seq: 0,
                generation: 0,
                accept_keys: tray::accept_keys(),
                accept_keys_ver: tray::accept_keys_version(),
                tap_down: None,
                tap_mod: None,
                swallowed_vks: Vec::new(),
                pending: None,
                bubble: None,
                last_fix: None,
                control: 0,
                skip_word: false,
                spell: None,
                spell_pending: None,
                spell_service: None,
                spell_next: 0,
                spell_barrier: 0,
                auto_fix: None,
                ignored: Vec::new(),
                undone: Vec::new(),
        });

        let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        let _ = GetLastInputInfo(&mut info);
        LAST_HOOK_TICK.store(info.dwTime, Ordering::Relaxed);
        start_hooks()?;
        SetTimer(tray_window, TIMER_HOOKS, HOOK_CHECK_MS, None);
        fields::start(window, WM_APP_FIELD);

        // Debug builds: SMART_KEYBOARD_DEMO="سلام" shows that hint at startup,
        // to look at the glass without typing (simulated keys are ignored).
        #[cfg(debug_assertions)]
        if let Ok(demo) = std::env::var("SMART_KEYBOARD_DEMO") {
            let fa = demo.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c));
            show_bubble(window, &demo, if fa { Lang::Fa } else { Lang::En }, 0, None);
            if let Some(Some(b)) = with_state(|s| s.bubble.as_ref().map(|b| b.rect)) {
                println!("demo bubble at {},{} {}x{}", b.left, b.top, b.right - b.left, b.bottom - b.top);
            }
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

// -------------------------------------------------------------------- tests ---
#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            window: HWND::default(),
            run: Vec::new(),
            foreground: HWND::default(),
            en_hkl: None,
            fa_hkl: None,
            seq: 0,
            generation: 0,
            accept_keys: settings::default_accept_keys(),
            accept_keys_ver: tray::accept_keys_version(),
            tap_down: None,
            tap_mod: None,
            swallowed_vks: Vec::new(),
            pending: None,
            bubble: None,
            last_fix: None,
            control: 0,
            skip_word: false,
            spell: None,
            spell_pending: None,
            spell_service: None,
            spell_next: 0,
            spell_barrier: 0,
            auto_fix: None,
            ignored: Vec::new(),
            undone: Vec::new(),
        }
    }

    // --------------------------------------------------------- secure fields ---
    // These go through `on_key`, the code the real keyboard hook calls.
    const KEY_A: (u32, u32) = (0x41, 0x1E);
    const KEY_1: (u32, u32) = (0x31, 0x02);
    const KEY_SPACE: (u32, u32) = (0x20, 0x39);

    /// A state already settled on the current window, so the first key
    /// doesn't count as a focus change.
    fn settled() -> State {
        let mut st = state();
        let (hwnd, thread) = foreground();
        st.foreground = hwnd;
        st.control = fields::focused_control(thread);
        st
    }

    fn press(st: &mut State, (vk, scan): (u32, u32)) {
        st.on_key(vk, scan);
    }

    #[test]
    fn the_first_key_in_a_confirmed_field_keeps_its_confirmation() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        st.control = -1; // focus moved since the last key
        let before = fields::pokes_for_test();
        press(&mut st, KEY_A);
        fields::set_safe_for_test(None);
        assert_eq!(fields::pokes_for_test(), before, "must not withdraw a valid confirmation");
        assert_eq!(st.run.len(), 1);
    }

    #[test]
    fn an_unconfirmed_new_field_is_checked_once() {
        fields::set_safe_for_test(Some(false));
        let mut st = settled();
        st.control = -1;
        let before = fields::pokes_for_test();
        press(&mut st, KEY_A);
        press(&mut st, KEY_A);
        fields::set_safe_for_test(None);
        assert_eq!(fields::pokes_for_test(), before + 1, "repeated checks would never finish while typing");
    }

    #[test]
    fn nothing_is_recorded_in_an_unconfirmed_field() {
        fields::set_safe_for_test(Some(false));
        let mut st = settled();
        for key in [KEY_A, KEY_1, KEY_SPACE, KEY_A] {
            press(&mut st, key);
        }
        fields::set_safe_for_test(None);
        assert!(st.run.is_empty());
    }

    #[test]
    fn a_click_on_our_own_popup_keeps_the_text() {
        let mut st = state();
        hint_on(&mut st, "sghl ");
        let rect = RECT { left: 10, top: 10, right: 100, bottom: 40 };
        if let Some(b) = &mut st.bubble {
            b.rect = rect;
        }
        assert!(st.on_own_popup(POINT { x: 50, y: 20 }));
        st.on_click(POINT { x: 50, y: 20 });
        assert_eq!(st.run.len(), 5);
        assert!(!st.on_own_popup(POINT { x: 500, y: 20 }));
        st.on_click(POINT { x: 500, y: 20 });
        assert!(st.run.is_empty());
    }

    #[test]
    fn text_is_dropped_the_moment_the_field_stops_being_safe() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        press(&mut st, KEY_A);
        assert_eq!(st.run.len(), 1);
        st.auto_fix = Some(AutoFix { start: 0, seq: st.seq, generation: st.generation, at: Instant::now(), typed: Lang::En, candidates: Vec::new(), spelling: None });
        fields::set_safe_for_test(Some(false));
        press(&mut st, KEY_A);
        fields::set_safe_for_test(None);
        assert!(st.run.is_empty() && st.auto_fix.is_none());
    }

    #[test]
    fn a_word_cut_by_the_gate_is_skipped_until_space() {
        fields::set_safe_for_test(Some(false));
        let mut st = settled();
        press(&mut st, KEY_A);
        fields::set_safe_for_test(Some(true));
        press(&mut st, KEY_A);
        assert!(st.run.is_empty(), "the rest of a half-seen word");
        press(&mut st, KEY_SPACE);
        assert!(st.run.is_empty() && !st.skip_word);
        press(&mut st, KEY_A);
        fields::set_safe_for_test(None);
        assert_eq!(st.run.len(), 1);
    }

    #[test]
    fn digits_are_never_recorded() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        press(&mut st, KEY_A);
        press(&mut st, KEY_1);
        assert!(st.run.is_empty(), "the word it was in goes too");
        press(&mut st, KEY_1);
        press(&mut st, KEY_A);
        assert!(st.run.is_empty());
        press(&mut st, KEY_SPACE);
        press(&mut st, KEY_1);
        fields::set_safe_for_test(None);
        assert!(st.run.is_empty());
    }

    #[test]
    fn right_ctrl_is_not_tracked_in_a_secure_field() {
        fields::set_safe_for_test(Some(false));
        let mut st = settled();
        st.on_key_with_mods(VK_RCTRL_CODE, 0x1D, Modifiers { ctrl: true, ..Modifiers::default() });
        fields::set_safe_for_test(None);
        assert!(st.tap_down.is_none() && st.tap_mod.is_none());
    }

    #[test]
    fn default_accept_keys_work_for_both_hint_and_spell() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        let none = Modifiers::default();
        let ctrl = Modifiers { ctrl: true, ..none };

        // Neither popup open -> Tab passes through; Right Ctrl still arms tap.
        assert!(!st.on_key_with_mods(VK_TAB_CODE, 0x0F, none));
        assert!(!st.on_key_with_mods(VK_RCTRL_CODE, 0x1D, ctrl));
        assert_eq!(st.tap_mod.map(|(vk, _)| vk), Some(VK_RCTRL_CODE));
        assert!(!st.on_key_up(VK_RCTRL_CODE));
        assert!(st.tap_mod.is_none());

        // Hint bubble open -> Tab swallows down and up; Right Ctrl arms tap.
        hint_on(&mut st, "sghl ");
        assert!(st.on_key_with_mods(VK_TAB_CODE, 0x0F, none));
        assert!(st.on_key_up(VK_TAB_CODE));
        assert!(!st.on_key_up(VK_TAB_CODE));
        st.bubble = None;

        // Spell list open -> Tab swallows; Right Ctrl arms tap.
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        assert!(st.on_key_with_mods(VK_TAB_CODE, 0x0F, none));
        assert!(st.on_key_up(VK_TAB_CODE));
        assert!(!st.on_key_with_mods(VK_RCTRL_CODE, 0x1D, ctrl));
        assert_eq!(st.tap_mod.map(|(vk, _)| vk), Some(VK_RCTRL_CODE));
        assert!(!st.on_key_up(VK_RCTRL_CODE));

        fields::set_safe_for_test(None);
    }

    #[test]
    fn custom_combo_accepts_popup_and_passes_through_without_popup() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        let ctrl_space = AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 };
        st.accept_keys = vec![ctrl_space];
        let ctrl = Modifiers { ctrl: true, ..Modifiers::default() };

        // No popup -> Ctrl+Space passes through.
        assert!(!st.on_key_with_mods(0x20, 0x39, ctrl));
        assert!(st.swallowed_vks.is_empty());

        // Bubble showing -> Ctrl+Space swallows key-down and matching key-up.
        hint_on(&mut st, "sghl ");
        assert!(st.on_key_with_mods(0x20, 0x39, ctrl));
        assert!(st.on_key_up(0x20));
        assert!(!st.on_key_up(0x20));
        st.bubble = None;

        // Spell list showing -> Ctrl+Space swallows key-down and matching key-up.
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        assert!(st.on_key_with_mods(0x20, 0x39, ctrl));
        assert!(st.on_key_up(0x20));

        // Tab is no longer configured -> passes through even with popup open.
        assert!(!st.on_key_with_mods(VK_TAB_CODE, 0x0F, Modifiers::default()));

        fields::set_safe_for_test(None);
    }

    #[test]
    fn custom_accept_keys_are_blocked_in_a_secure_field() {
        let mut st = settled();
        st.accept_keys = vec![
            AcceptKey::key(VK_TAB_CODE),
            AcceptKey::key(0xA2),
            AcceptKey::key(VK_RCTRL_CODE),
            AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 },
        ];
        hint_on(&mut st, "sghl ");

        fields::set_safe_for_test(Some(false));
        let ctrl = Modifiers { ctrl: true, ..Modifiers::default() };
        assert!(!st.on_key_with_mods(VK_TAB_CODE, 0x0F, Modifiers::default()));
        assert!(!st.on_key_with_mods(0x20, 0x39, ctrl));
        assert!(!st.on_key_with_mods(0xA2, 0x1D, ctrl));
        assert!(!st.on_key_with_mods(VK_RCTRL_CODE, 0x1D, ctrl));
        fields::set_safe_for_test(None);

        assert!(st.run.is_empty());
        assert!(st.tap_mod.is_none());
        assert!(st.swallowed_vks.is_empty());
    }

    #[test]
    fn modifier_tap_cancels_on_other_key_or_click() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        st.accept_keys = vec![AcceptKey::key(0xA2), AcceptKey::key(VK_RCTRL_CODE)];
        let ctrl = Modifiers { ctrl: true, ..Modifiers::default() };

        // Left Ctrl followed by 'C' cancels the tap.
        assert!(!st.on_key_with_mods(0xA2, 0x1D, ctrl));
        assert!(st.tap_mod.is_some());
        assert!(!st.on_key_with_mods(0x43, 0x2E, ctrl));
        assert!(st.tap_mod.is_none());
        assert!(!st.on_key_up(0xA2));

        // Right Ctrl followed by a mouse click cancels the tap.
        assert!(!st.on_key_with_mods(VK_RCTRL_CODE, 0x1D, ctrl));
        assert!(st.tap_mod.is_some());
        st.on_click(POINT { x: 10, y: 10 });
        assert!(st.tap_mod.is_none());

        fields::set_safe_for_test(None);
    }

    #[test]
    fn unconfirmed_field_never_records_keys_or_typing_state() {
        fields::set_safe_for_test(Some(false));
        let mut st = settled();
        for key in [KEY_A, KEY_A, KEY_SPACE, KEY_1, (VK_RETURN.0 as u32, 0x1C)] {
            press(&mut st, key);
        }
        fields::set_safe_for_test(None);
        assert!(st.run.is_empty());
        assert!(st.auto_fix.is_none());
        assert!(st.bubble.is_none());
        assert!(st.spell.is_none());
    }

    /// Simulates typing `s` with the English layout active.
    fn type_en(st: &mut State, s: &str) {
        for ch in s.chars() {
            let c = ch.to_string();
            st.run.push(Key::new(c.clone(), mapping::en_to_fa(&c), Lang::En));
        }
    }

    fn shown(a: Action) -> Option<String> {
        match a {
            Action::Show { text, .. } => Some(text),
            _ => None,
        }
    }

    #[test]
    fn checks_the_word_before_the_space_even_if_typing_continued() {
        let mut st = state();
        type_en(&mut st, "sghl ");
        let end = st.run.len(); // what the Space message carries
        type_en(&mut st, "o,"); // typed before the message was handled
        assert_eq!(shown(st.evaluate(end, false)).as_deref(), Some("سلام"));
    }

    #[test]
    fn whole_phrase_is_suggested() {
        let mut st = state();
        type_en(&mut st, "di v, n, fh ");
        let end = st.run.len();
        assert_eq!(shown(st.evaluate(end, false)).as_deref(), Some("یه رو دو با"));
    }

    #[test]
    fn idle_check_on_unfinished_word() {
        let mut st = state();
        type_en(&mut st, "sghl");
        let end = st.run.len();
        assert_eq!(shown(st.evaluate(end, true)).as_deref(), Some("سلام"));
    }

    #[test]
    fn half_space_is_part_of_a_word() {
        assert!(!Key::new("_".into(), "\u{200c}".into(), Lang::Fa).is_sep());
        assert!(Key::new(".".into(), "/".into(), Lang::Fa).is_sep());
    }

    #[test]
    fn punctuation_around_a_word_is_a_separator() {
        let mut st = state();
        type_en(&mut st, "(sghl)");
        let end = st.run.len();
        assert_eq!(shown(st.evaluate(end, false)).as_deref(), Some("(سلام)"));
        let mut st = state();
        type_en(&mut st, "sghl.");
        let end = st.run.len();
        assert_eq!(shown(st.evaluate(end, false)).as_deref(), Some("سلام."));
    }

    // ------------------------------------------------------------- spelling ---
    fn spell_word(typed: &str) -> Option<String> {
        let mut st = state();
        type_en(&mut st, typed);
        let end = st.run.len();
        st.spell_target(end).map(|(t, _)| t.word)
    }

    #[test]
    fn spelling_takes_the_plain_word_before_the_space() {
        assert_eq!(spell_word("recieve ").as_deref(), Some("recieve"));
        assert_eq!(spell_word("(recieve), ").as_deref(), Some("recieve"));
        assert_eq!(spell_word("i recieve ").as_deref(), Some("recieve"));
        assert_eq!(spell_word("Recieve ").as_deref(), Some("Recieve"));
        assert_eq!(spell_word("done. Recieve ").as_deref(), Some("Recieve"));
    }

    #[test]
    fn spelling_skips_words_that_could_not_be_added_to_the_dictionary() {
        assert_eq!(spell_word("rock'n'roll "), None);
        assert_eq!(spell_word(&format!("{} ", "a".repeat(33))), None);
        assert_eq!(spell_word("recieve "), Some("recieve".into()));
    }

    #[test]
    fn spelling_skips_what_is_not_a_plain_word() {
        for typed in ["recieve", "a@example.com ", "example.com/page ", "abc123 ", "NASA ", "camelCase ", "my Tehran ", "ab "] {
            assert_eq!(spell_word(typed), None, "{typed}");
        }
    }

    #[test]
    fn spelling_reads_persian_keys() {
        let mut st = state();
        for c in "خاهش ".chars() {
            let c = c.to_string();
            st.run.push(Key::new(mapping::fa_to_en(&c), c, Lang::Fa));
        }
        let end = st.run.len();
        let (target, other) = st.spell_target(end).unwrap();
        assert_eq!((target.word.as_str(), other.as_str(), target.lang), ("خاهش", "ohia", Lang::Fa));
    }

    fn choose(st: &mut State, end: usize, word: &str) {
        let (target, _) = st.spell_target(end).unwrap();
        let items = vec![Suggestion { word: word.into(), confidence: 0.9 }];
        st.spell = Some(SpellChoice { target, items, selected: 0, rect: RECT::default(), navigated: false });
    }

    #[test]
    fn accepting_replaces_the_word_and_keeps_later_typing() {
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        type_en(&mut st, "it");
        choose(&mut st, end, "receive");
        match st.accept_spell(false) {
            Action::Replace { backspaces, text, auto } => assert_eq!((backspaces, text.as_str(), auto), (10, "receive it", false)),
            _ => panic!("expected a replacement"),
        }
        assert_eq!(st.text_of(0, st.run.len()), "receive it");
        assert!(st.spell.is_none());
    }

    #[test]
    fn a_word_of_another_length_keeps_the_text_in_sync() {
        let mut st = state();
        type_en(&mut st, "helllo ");
        let end = st.run.len();
        choose(&mut st, end, "hello");
        assert!(matches!(st.accept_spell(false), Action::Replace { backspaces: 7, .. }));
        assert_eq!(st.run.len(), 6);
    }

    // ------------------------------------------------- auto-correct when sure ---
    fn typo_target(st: &mut State, typed: &str) -> SpellTarget {
        type_en(st, typed);
        st.spell_target(st.run.len()).unwrap().0
    }

    fn one(word: &str, confidence: f32) -> Vec<Suggestion> {
        vec![Suggestion { word: word.into(), confidence }, Suggestion { word: "other".into(), confidence: 1.0 - confidence }]
    }

    #[test]
    fn a_sure_typo_is_fixed_without_asking() {
        fields::set_safe_for_test(Some(true));
        let mut st = state();
        let target = typo_target(&mut st, "recieve ");
        let action = st.spell_result(target, one("receive", 0.97), true);
        fields::set_safe_for_test(None);
        match action {
            Action::Replace { backspaces, text, auto } => assert_eq!((backspaces, text.as_str(), auto), (8, "receive ", true)),
            _ => panic!("expected an automatic replacement"),
        }
        assert_eq!(st.text_of(0, st.run.len()), "receive ");
        assert!(st.spell.is_none());
        // Ctrl+Z right after it can reject the fix, without switching layout
        let fix = st.fresh_auto_fix().expect("undoable");
        assert!(fix.spelling.is_some());
        assert_eq!(words_of(&fix.candidates), ["recieve"]);
    }

    #[test]
    fn a_box_that_suggests_as_you_type_only_gets_the_list() {
        fields::set_safe_for_test(Some(true));
        fields::set_retype_for_test(false);
        let mut st = state();
        let target = typo_target(&mut st, "recieve ");
        let action = st.spell_result(target, one("receive", 0.97), true);
        fields::set_safe_for_test(None);
        assert!(matches!(action, Action::ShowSpell { .. }), "no automatic retype");
        assert_eq!(st.text_of(0, st.run.len()), "recieve ");
        assert!(st.auto_fix.is_none());
    }

    #[test]
    fn the_hotkey_puts_back_the_typed_word_after_auto_correct() {
        fields::set_safe_for_test(Some(true));
        let mut st = state();
        type_en(&mut st, "I ");
        let target = typo_target(&mut st, "recieve, ");
        assert!(matches!(st.spell_result(target, one("receive", 0.99), true), Action::Replace { auto: true, .. }));
        fields::set_safe_for_test(None);
        assert_eq!(st.text_of(0, st.run.len()), "I receive, ");
        match st.on_hotkey() {
            Action::Replace { backspaces, text, auto } => {
                assert_eq!((backspaces, text.as_str(), auto), (9, "recieve, ", false));
            }
            _ => panic!("expected the typed word back"),
        }
        assert_eq!(st.text_of(0, st.run.len()), "I recieve, ");
        assert!(st.auto_fix.is_none());
        // waits where the typed word now is, to see whether it's kept
        let c = &st.undone[0];
        assert_eq!((c.start, c.end, c.generation), (2, 9, st.generation));
        assert_eq!(st.text_of(c.start, c.end), "recieve");
    }

    #[test]
    fn an_unsure_typo_only_shows_the_list() {
        fields::set_safe_for_test(Some(true));
        for (confidence, auto) in [(0.95, true), (0.6, true), (0.99, false)] {
            let mut st = state();
            let target = typo_target(&mut st, "recieve ");
            let action = st.spell_result(target, one("receive", confidence), auto);
            assert!(matches!(action, Action::ShowSpell { .. }), "{confidence} {auto}");
            assert_eq!(st.text_of(0, st.run.len()), "recieve ");
            assert!(st.auto_fix.is_none());
        }
        fields::set_safe_for_test(None);
    }

    #[test]
    fn auto_correct_waits_for_the_list_when_typing_went_on() {
        fields::set_safe_for_test(Some(true));
        let mut st = state();
        let target = typo_target(&mut st, "recieve ");
        type_en(&mut st, "it");
        let action = st.spell_result(target, one("receive", 0.99), true);
        fields::set_safe_for_test(None);
        assert!(matches!(action, Action::ShowSpell { .. }));
        assert_eq!(st.text_of(0, st.run.len()), "recieve it");
    }

    #[test]
    fn auto_correct_never_touches_a_secure_field() {
        fields::set_safe_for_test(Some(false));
        let mut st = state();
        let target = typo_target(&mut st, "recieve ");
        let action = st.spell_result(target, one("receive", 0.99), true);
        fields::set_safe_for_test(None);
        assert!(matches!(action, Action::None));
        assert_eq!(st.text_of(0, st.run.len()), "recieve ");
        assert!(st.spell.is_none() && st.auto_fix.is_none());
    }

    fn two_choices(st: &mut State, end: usize) {
        let (target, _) = st.spell_target(end).unwrap();
        let items = vec![
            Suggestion { word: "receive".into(), confidence: 0.9 },
            Suggestion { word: "relieve".into(), confidence: 0.1 },
        ];
        st.spell = Some(SpellChoice { target, items, selected: 0, rect: RECT::default(), navigated: false });
    }

    #[test]
    fn arrows_then_space_applies_the_choice_with_one_space() {
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        st.move_spell(false);
        assert!(st.spell.as_ref().unwrap().navigated);
        match st.accept_spell(true) {
            Action::Replace { backspaces, text, .. } => assert_eq!((backspaces, text.as_str()), (8, "relieve ")),
            _ => panic!("expected a replacement"),
        }
        assert_eq!(st.text_of(0, st.run.len()), "relieve ");
    }

    #[test]
    fn space_adds_one_when_more_was_typed_after_the_word() {
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        type_en(&mut st, "it");
        match st.accept_spell(true) {
            Action::Replace { text, .. } => assert_eq!(text, "receive it "),
            _ => panic!("expected a replacement"),
        }
        assert_eq!(st.text_of(0, st.run.len()), "receive it ");
    }

    #[test]
    fn hovering_does_not_arm_space() {
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        st.hover_spell(1);
        assert!(!st.spell.as_ref().unwrap().navigated);
    }

    #[test]
    fn add_to_dictionary_row_is_selectable_and_adds_the_typed_word() {
        let mut st = state();
        type_en(&mut st, "marmonix ");
        let end = st.run.len();
        two_choices(&mut st, end);
        // Move down past the 2 suggestions to the bottom "Add to dictionary" row (index 2).
        st.move_spell(false);
        st.move_spell(false);
        assert_eq!(st.spell.as_ref().unwrap().selected, 2);
        match st.accept_spell(false) {
            Action::AddWord { lang, word } => assert_eq!((lang, word.as_str()), (Lang::En, "marmonix")),
            _ => panic!("expected AddWord action"),
        }
        // Typed text stays untouched.
        assert_eq!(st.text_of(0, st.run.len()), "marmonix ");

        // Wrapping up from row 0 lands directly on "Add to dictionary".
        two_choices(&mut st, end);
        st.move_spell(true);
        assert_eq!(st.spell.as_ref().unwrap().selected, 2);
        // Clicking the bottom row also works via hover_spell + accept_spell.
        st.hover_spell(2);
        assert!(matches!(st.accept_spell(false), Action::AddWord { lang: Lang::En, .. }));
    }

    #[test]
    fn add_to_dictionary_is_blocked_in_a_secure_field() {
        userwords::clear_for_test();
        fields::set_safe_for_test(Some(false));
        perform(HWND::default(), Action::AddWord { lang: Lang::En, word: "marmonix".into() });
        fields::set_safe_for_test(None);
        assert!(!userwords::contains(Lang::En, "marmonix"));
    }

    #[test]
    fn spelling_never_sees_a_word_from_a_secure_field() {
        userwords::clear_for_test();
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        fields::set_safe_for_test(Some(true));
        assert!(st.spelling_request(end, |_| true).is_some(), "a confirmed field is checked");
        fields::set_safe_for_test(Some(false));
        assert!(st.spelling_request(end, |_| true).is_none());
        st.request_spelling(end);
        fields::set_safe_for_test(None);
        assert!(st.spell_pending.is_none() && st.spell_service.is_none());
    }

    #[test]
    fn learning_never_counts_a_word_from_a_secure_field() {
        userwords::clear_for_test();
        let candidate = || Some(Candidate { start: 0, end: 4, generation: 0, lang: Lang::En, word: "sghl".into() });
        fields::set_safe_for_test(Some(false));
        for _ in 0..5 {
            learn_rejection_if(true, candidate());
        }
        assert_eq!(userwords::rejections_for_test(), 0);
        assert!(!userwords::contains(Lang::En, "sghl"));
        fields::set_safe_for_test(Some(true));
        learn_rejection_if(true, candidate());
        fields::set_safe_for_test(None);
        assert_eq!(userwords::rejections_for_test(), 1, "a confirmed field is counted");
    }

    #[test]
    fn a_key_up_in_a_secure_field_is_not_looked_at() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        hint_on(&mut st, "sghl ");
        assert!(st.on_key_with_mods(VK_TAB_CODE, 0x0F, Modifiers::default()));
        st.on_key_with_mods(VK_RCTRL_CODE, 0x1D, Modifiers { ctrl: true, ..Modifiers::default() });
        assert!(st.tap_mod.is_some());
        fields::set_safe_for_test(Some(false));
        assert!(!st.on_key_up(VK_TAB_CODE), "passed on, not swallowed");
        assert!(!st.on_key_up(VK_RCTRL_CODE));
        fields::set_safe_for_test(None);
        assert!(st.swallowed_vks.is_empty() && st.tap_down.is_none() && st.tap_mod.is_none());
    }

    #[test]
    fn text_is_only_retyped_into_the_control_it_was_typed_in() {
        let (a, b) = (HWND(1 as _), HWND(2 as _));
        fields::set_safe_for_test(Some(true));
        assert!(confirmed_target(Some((a, 5)), a, 5));
        assert!(!confirmed_target(Some((a, 5)), b, 5), "another window");
        assert!(!confirmed_target(Some((a, 5)), a, 6), "another control");
        assert!(!confirmed_target(None, a, 5));
        fields::set_safe_for_test(Some(false));
        assert!(!confirmed_target(Some((a, 5)), a, 5), "no longer confirmed");
        fields::set_safe_for_test(None);
    }

    #[test]
    fn an_edited_word_is_not_replaced() {
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        choose(&mut st, end, "receive");
        st.run.truncate(3);
        assert!(matches!(st.accept_spell(false), Action::HideSpell));
        assert_eq!(st.run.len(), 3);
    }

    #[test]
    fn text_with_a_possible_half_space_is_not_retyped() {
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        choose(&mut st, end, "receive");
        type_en(&mut st, "x ");
        st.spell_barrier = st.run.len();
        assert!(matches!(st.accept_spell(false), Action::HideSpell));
    }

    // ------------------------------------------------------------- learning ---
    fn hint_on(st: &mut State, typed: &str) {
        type_en(st, typed);
        let end = st.run.len();
        let Action::Show { start, target, candidate, .. } = st.evaluate(end, false) else { panic!("no hint") };
        st.bubble = Some(Bubble { start, target, rect: RECT::default(), caret: RECT::default(), candidate });
    }

    #[test]
    fn esc_rejects_a_hint_whose_word_is_untouched() {
        let mut st = state();
        hint_on(&mut st, "sghl ");
        let c = st.rejected_hint(false).unwrap();
        assert_eq!((c.word.as_str(), c.lang), ("sghl", Lang::En));
    }

    #[test]
    fn a_timeout_counts_only_after_typing_on() {
        let mut st = state();
        hint_on(&mut st, "sghl ");
        assert!(st.rejected_hint(true).is_none(), "may never have been seen");
        type_en(&mut st, "there");
        assert_eq!(st.rejected_hint(true).unwrap().word, "sghl");
    }

    #[test]
    fn fixing_the_word_by_hand_is_not_a_rejection() {
        let mut st = state();
        hint_on(&mut st, "sghl ");
        st.run.truncate(2);
        type_en(&mut st, "xy ");
        assert!(st.rejected_hint(false).is_none());
    }

    #[test]
    fn a_hint_for_a_phrase_teaches_nothing() {
        let mut st = state();
        type_en(&mut st, "di v, n, fh ");
        let end = st.run.len();
        let Action::Show { candidate, .. } = st.evaluate(end, false) else { panic!("no hint") };
        assert!(candidate.is_none());
    }

    #[test]
    fn a_rejected_word_is_left_out_of_the_next_hint() {
        let mut st = state();
        hint_on(&mut st, "sghl ");
        st.rejected_hint(false);
        st.bubble = None;
        type_en(&mut st, "o,fd ");
        let end = st.run.len();
        assert_eq!(shown(st.evaluate(end, false)).as_deref(), Some("خوبی"));
    }

    fn auto_fixed(st: &mut State) {
        type_en(st, "sghl ");
        let candidate = Candidate { start: 0, end: 4, generation: st.generation, lang: Lang::En, word: "sghl".into() };
        let _ = st.convert_from(0, Lang::Fa, true);
        st.auto_fix = Some(AutoFix { start: 0, seq: st.seq, generation: st.generation, at: Instant::now(), typed: Lang::En, candidates: vec![candidate], spelling: None });
    }

    #[test]
    fn the_hotkey_undoes_an_auto_fix_and_waits_to_see_the_word_kept() {
        let mut st = state();
        auto_fixed(&mut st);
        match st.on_hotkey() {
            Action::Convert { backspaces, text, .. } => assert_eq!((backspaces, text.as_str()), (5, "sghl ")),
            _ => panic!("expected the original text back"),
        }
        assert_eq!(words_of(&st.undone), ["sghl"]);
        assert!(st.ignored.is_empty(), "not counted yet");
        assert!(st.run.iter().all(|k| k.kept && k.lang == Lang::En));
    }

    #[test]
    fn the_hotkey_is_no_undo_once_typing_went_on() {
        let mut st = state();
        auto_fixed(&mut st);
        st.seq += 1;
        st.on_hotkey();
        assert!(st.undone.is_empty());
    }

    #[test]
    fn an_old_auto_fix_cannot_be_undone() {
        let mut st = state();
        auto_fixed(&mut st);
        if let Some(fix) = &mut st.auto_fix {
            fix.at = Instant::now() - UNDO_WINDOW - Duration::from_secs(1);
        }
        assert!(st.fresh_auto_fix().is_none());
    }

    fn words_of(candidates: &[Candidate]) -> Vec<&str> {
        candidates.iter().map(|c| c.word.as_str()).collect()
    }

    const BACKSPACE: (u32, u32) = (VK_BACK_CODE, 0x0E);
    const CTRL: Modifiers = Modifiers { ctrl: true, alt: false, shift: false, win: false };
    const NO_MODS: Modifiers = Modifiers { ctrl: false, alt: false, shift: false, win: false };

    #[test]
    fn ctrl_z_and_backspace_undo_an_auto_fix_instead_of_reaching_the_app() {
        fields::set_safe_for_test(Some(true));
        for (vk, scan, mods) in [(VK_Z_CODE, 0x2C, CTRL), (BACKSPACE.0, BACKSPACE.1, NO_MODS)] {
            let mut st = settled();
            auto_fixed(&mut st);
            assert!(st.on_key_with_mods(vk, scan, mods), "swallowed");
            assert_eq!(st.text_of(0, st.run.len()), "سلام ", "the window procedure retypes it");
            let action = st.undo_auto_fix().expect("undoable");
            assert!(matches!(action, Action::Convert { backspaces: 5, ref text, auto: false, .. } if text == "sghl "));
            assert_eq!(words_of(&st.undone), ["sghl"]);
            assert_eq!(st.text_of(0, st.run.len()), "sghl ");
            // holding the key does nothing more, pressing it again is an ordinary key
            assert!(st.on_key_with_mods(vk, scan, mods));
            assert_eq!(st.run.len(), 5);
            assert!(st.on_key_up(vk));
            assert!(!st.on_key_with_mods(vk, scan, mods));
            assert!(st.undo_auto_fix().is_none());
        }
        fields::set_safe_for_test(None);
    }

    #[test]
    fn backspace_undoes_a_typo_fix() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        let target = typo_target(&mut st, "recieve ");
        st.spell_result(target, one("receive", 0.99), true);
        assert!(st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS));
        let action = st.undo_auto_fix().expect("undoable");
        fields::set_safe_for_test(None);
        assert!(matches!(action, Action::Replace { backspaces: 8, ref text, auto: false } if text == "recieve "));
        assert_eq!(words_of(&st.undone), ["recieve"]);
    }

    #[test]
    fn backspace_and_ctrl_z_are_ordinary_keys_without_a_fresh_auto_fix() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        type_en(&mut st, "sghl ");
        assert!(!st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS));
        assert_eq!(st.run.len(), 4);
        let mut st = settled();
        auto_fixed(&mut st);
        st.seq += 1; // typing went on
        assert!(!st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS));
        assert!(!st.on_key_with_mods(VK_Z_CODE, 0x2C, CTRL));
        // Ctrl+Backspace and Ctrl+Shift+Z are other commands
        for (vk, mods) in [(VK_BACK_CODE, CTRL), (VK_Z_CODE, Modifiers { shift: true, ..CTRL })] {
            let mut st = settled();
            auto_fixed(&mut st);
            assert!(!st.on_key_with_mods(vk, 0, mods));
        }
        fields::set_safe_for_test(None);
    }

    #[test]
    fn a_secure_field_gets_its_backspace_and_ctrl_z() {
        fields::set_safe_for_test(Some(false));
        for (vk, mods) in [(VK_BACK_CODE, NO_MODS), (VK_Z_CODE, CTRL)] {
            let mut st = settled();
            auto_fixed(&mut st);
            st.ignored.push(Candidate { start: 0, end: 4, generation: 0, lang: Lang::En, word: "sghl".into() });
            st.undone.push(Candidate { start: 0, end: 4, generation: 0, lang: Lang::En, word: "sghl".into() });
            assert!(!st.on_key_with_mods(vk, 0, mods), "passed on");
            assert!(st.run.is_empty() && st.auto_fix.is_none() && st.ignored.is_empty() && st.swallowed_vks.is_empty());
            assert!(st.undone.is_empty());
        }
        fields::set_safe_for_test(None);
    }

    const ENTER: (u32, u32) = (0x0D, 0x1C);

    /// An auto-fix undone with Backspace, as the window procedure would.
    fn undone_with_backspace(st: &mut State) {
        auto_fixed(st);
        assert!(st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS));
        assert!(st.on_key_up(BACKSPACE.0));
        st.undo_auto_fix().expect("undoable");
        assert_eq!(st.text_of(0, st.run.len()), "sghl ");
    }

    #[test]
    fn an_undone_word_counts_once_typing_goes_on_past_it_unchanged() {
        userwords::clear_for_test();
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        undone_with_backspace(&mut st);
        assert!(st.ignored.is_empty(), "not at once");
        press(&mut st, KEY_A);
        fields::set_safe_for_test(None);
        assert_eq!(words_of(&st.ignored), ["sghl"]);
        assert!(st.undone.is_empty());
        // one of the three: not a custom word yet
        assert!(!count_ignored(true, &st.ignored));
        assert!(!userwords::contains(Lang::En, "sghl"));
        userwords::clear_for_test();
    }

    #[test]
    fn a_backspace_that_goes_on_to_edit_the_word_teaches_nothing() {
        fields::set_safe_for_test(Some(true));
        let mut st = settled();
        undone_with_backspace(&mut st);
        // the user meant to fix the word: the space and its last letter go
        st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS);
        st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS);
        press(&mut st, KEY_A);
        press(&mut st, KEY_SPACE);
        press(&mut st, KEY_A);
        fields::set_safe_for_test(None);
        assert!(st.ignored.is_empty() && st.undone.is_empty());
    }

    #[test]
    fn deleting_an_undone_word_drops_it_even_if_typed_again() {
        fields::set_safe_for_test(Some(true));
        // its last letter, or all of it, then the same letters again
        for deleted in [2, 5] {
            let mut st = settled();
            undone_with_backspace(&mut st);
            for _ in 0..deleted {
                st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS);
            }
            assert!(st.undone.is_empty(), "deleted {deleted}");
            type_en(&mut st, &"sghl "[5 - deleted..]);
            assert_eq!(st.text_of(0, st.run.len()), "sghl ");
            assert!(!st.on_key_with_mods(ENTER.0, ENTER.1, NO_MODS));
            assert!(st.ignored.is_empty(), "deleted {deleted}");
        }
        // only the space after it: the word itself is untouched
        let mut st = settled();
        undone_with_backspace(&mut st);
        st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS);
        assert_eq!(words_of(&st.undone), ["sghl"]);
        fields::set_safe_for_test(None);
    }

    #[test]
    fn enter_counts_an_undone_word_only_if_it_was_left_as_typed() {
        fields::set_safe_for_test(Some(true));
        for (edited, counted) in [(false, 1), (true, 0)] {
            let mut st = settled();
            undone_with_backspace(&mut st);
            if edited {
                st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS);
                st.on_key_with_mods(BACKSPACE.0, BACKSPACE.1, NO_MODS);
            }
            assert!(!st.on_key_with_mods(ENTER.0, ENTER.1, NO_MODS));
            assert_eq!(st.ignored.len(), counted, "edited: {edited}");
            assert!(st.run.is_empty() && st.undone.is_empty());
        }
        fields::set_safe_for_test(None);
    }

    #[test]
    fn an_undone_word_is_never_counted_from_a_secure_field() {
        for key in [KEY_A, ENTER] {
            fields::set_safe_for_test(Some(true));
            let mut st = settled();
            undone_with_backspace(&mut st);
            fields::set_safe_for_test(Some(false));
            st.on_key_with_mods(key.0, key.1, NO_MODS);
            fields::set_safe_for_test(None);
            assert!(st.ignored.is_empty() && st.undone.is_empty() && st.run.is_empty());
        }
    }

    #[test]
    fn anything_that_drops_the_text_drops_the_undone_words() {
        let mut st = state();
        auto_fixed(&mut st);
        st.undo_auto_fix().expect("undoable");
        st.on_click(POINT { x: 500, y: 20 });
        assert!(st.undone.is_empty());
    }

    #[test]
    fn an_unused_suggestion_list_counts_only_after_typing_on() {
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        assert_eq!(st.rejected_spell(false).unwrap().word, "recieve", "Esc");
        assert!(st.rejected_spell(true).is_none(), "may never have been seen");
        type_en(&mut st, "it");
        assert_eq!(st.rejected_spell(true).unwrap().word, "recieve");
        st.run.truncate(3); // went back to fix it by hand
        assert!(st.rejected_spell(false).is_none());
    }

    #[test]
    fn a_list_replaced_by_the_next_one_counts_as_unused() {
        fields::set_safe_for_test(Some(true));
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        let target = typo_target(&mut st, "helllo ");
        st.spell_result(target, one("hello", 0.6), true);
        fields::set_safe_for_test(None);
        assert_eq!(words_of(&st.ignored), ["recieve"]);
        assert_eq!(st.spell.unwrap().target.word, "helllo");
    }

    #[test]
    fn enter_counts_an_unused_suggestion_before_the_text_is_cleared() {
        fields::set_safe_for_test(Some(true));
        for (after, counted) in [("there", 1), ("", 0)] {
            let mut st = settled();
            type_en(&mut st, "recieve ");
            let end = st.run.len();
            two_choices(&mut st, end);
            type_en(&mut st, after);
            assert!(!st.on_key_with_mods(ENTER.0, ENTER.1, NO_MODS));
            assert_eq!(st.ignored.len(), counted, "{after:?}");
            assert!(st.run.is_empty());
        }
        fields::set_safe_for_test(Some(false));
        let mut st = settled();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        type_en(&mut st, "there");
        st.on_key_with_mods(ENTER.0, ENTER.1, NO_MODS);
        fields::set_safe_for_test(None);
        assert!(st.ignored.is_empty(), "never from a secure field");
    }

    #[test]
    fn the_third_unused_suggestion_teaches_the_word_and_using_one_starts_over() {
        userwords::clear_for_test();
        let ignored = [Candidate { start: 0, end: 7, generation: 0, lang: Lang::En, word: "recieve".into() }];
        assert!(!count_ignored(false, &ignored) && userwords::rejections_for_test() == 0, "learning is off");
        assert!(!count_ignored(true, &ignored));
        assert!(!count_ignored(true, &ignored));
        let mut st = state();
        type_en(&mut st, "recieve ");
        let end = st.run.len();
        two_choices(&mut st, end);
        st.accept_spell(false);
        assert_eq!(userwords::rejections_for_test(), 0);
        assert!(!count_ignored(true, &ignored));
        assert!(!count_ignored(true, &ignored));
        assert!(count_ignored(true, &ignored));
        assert!(userwords::contains(Lang::En, "recieve"));
        userwords::clear_for_test();
    }

    #[test]
    fn ctrl_stays_held_after_retyping() {
        let ctrl = Some(VK_LCONTROL);
        assert_eq!(ctrl_to_hold_again(&[VK_LCONTROL, VK_LSHIFT], ctrl), ctrl);
        assert_eq!(ctrl_to_hold_again(&[VK_LCONTROL, VK_RMENU], ctrl), None, "AltGr");
        assert_eq!(ctrl_to_hold_again(&[], ctrl), None);
        assert_eq!(ctrl_to_hold_again(&[VK_LSHIFT], Some(VK_LSHIFT)), None);
    }

    #[test]
    fn a_tapped_ctrl_is_not_pressed_again_after_retyping() {
        fields::set_safe_for_test(Some(true));
        let mut st = state();
        let held = |st: &State| st.tap_down.map(|vk| VIRTUAL_KEY(vk as u16));
        st.on_key_with_mods(VK_RCTRL_CODE, 0x1D, Modifiers { ctrl: true, ..NO_MODS });
        assert_eq!(ctrl_to_hold_again(&[VK_RCONTROL], held(&st)), Some(VK_RCONTROL), "really held");
        // Windows still reports it as down while its key-up is in the hook
        st.on_key_up(VK_RCTRL_CODE);
        assert_eq!(ctrl_to_hold_again(&[VK_RCONTROL], held(&st)), None);
        fields::set_safe_for_test(None);
    }

    #[test]
    fn right_hand_modifiers_are_sent_as_extended_keys() {
        assert_eq!(extended_flag(VK_RCONTROL), KEYEVENTF_EXTENDEDKEY);
        assert_eq!(extended_flag(VK_LCONTROL), KEYBD_EVENT_FLAGS(0));
    }

    // ------------------------------------------------------------ placement ---
    const SCREEN: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 }; // taskbar below 1040
    const W: i32 = 300;
    const H: i32 = 80;

    fn caret(x: i32, y: i32) -> RECT {
        RECT { left: x, top: y, right: x + 1, bottom: y + 20 }
    }

    #[test]
    fn english_text_bubble_goes_below_and_to_the_right() {
        assert_eq!(place_bubble(caret(500, 300), W, H, SCREEN, false), (500, 326));
    }

    #[test]
    fn persian_text_bubble_goes_below_and_to_the_left() {
        assert_eq!(place_bubble(caret(1000, 300), W, H, SCREEN, true), (1001 - W, 326));
    }

    #[test]
    fn flips_above_near_the_taskbar() {
        // e.g. a chat box at the bottom of the screen
        let (_, y) = place_bubble(caret(500, 990), W, H, SCREEN, false);
        assert_eq!(y, 990 - CARET_GAP - H);
    }

    #[test]
    fn flips_sideways_near_the_right_and_left_edges() {
        let (x, _) = place_bubble(caret(1800, 300), W, H, SCREEN, false);
        assert_eq!(x, 1801 - W); // English near the right edge: extend left instead
        let (x, _) = place_bubble(caret(100, 300), W, H, SCREEN, true);
        assert_eq!(x, 100); // Persian near the left edge: extend right instead
    }

    #[test]
    fn stays_inside_when_nothing_fits() {
        let (x, y) = place_bubble(caret(960, 300), 1910, H, SCREEN, false);
        assert_eq!(x, EDGE_MARGIN); // too wide for either side: pinned to the left margin
        assert_eq!(y, 326);
    }

    #[test]
    fn respects_a_second_monitor() {
        let right_monitor = RECT { left: 1920, top: 0, right: 3840, bottom: 1040 };
        // Persian near that monitor's left edge: extends right, not onto the other monitor
        assert_eq!(place_bubble(caret(1950, 300), W, H, right_monitor, true), (1950, 326));
    }

    #[test]
    fn hooks_count_as_gone_only_after_a_gap() {
        assert!(!hooks_went_quiet(1000, 1000));
        assert!(!hooks_went_quiet(2500, 1000), "a short gap is normal");
        assert!(hooks_went_quiet(3500, 1000));
        assert!(!hooks_went_quiet(1000, 3500), "the hooks saw something newer");
        assert!(hooks_went_quiet(1500, u32::MAX - 1000), "across the wrap of the clock");
    }

    #[test]
    fn our_own_windows_are_recognized_by_process() {
        assert!(!is_own_window(HWND::default()));
        assert!(!is_own_window(unsafe { GetDesktopWindow() }));
    }

    #[test]
    fn a_nested_state_borrow_gets_none_instead_of_waiting() {
        // without a State: None, and the lock is free again afterwards
        assert!(with_state(|_| ()).is_none());
        assert!(HOLDING.with(|h| !h.get()));
    }

    #[test]
    fn a_custom_sound_is_read_once_and_must_be_a_wav() {
        let dir = std::env::temp_dir().join(format!("typeflow-sound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("ding.wav");
        std::fs::write(&wav, LAYOUT_WAV).unwrap();
        let path = wav.to_str().unwrap();
        let first = custom_wav(path).expect("a valid WAV");
        assert_eq!(first, LAYOUT_WAV);
        assert!(std::ptr::eq(first, custom_wav(path).unwrap()), "kept in memory");

        std::fs::write(&wav, b"not a sound at all").unwrap();
        assert!(custom_wav(path).is_none(), "not a WAV: the built-in sound plays");
        assert!(custom_wav(dir.join("missing.wav").to_str().unwrap()).is_none());
        assert!(custom_wav(dir.to_str().unwrap()).is_none(), "a folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_sounds_are_valid_wavs() {
        for wav in [LAYOUT_WAV, AUTO_FIX_WAV, TYPO_WAV, FIELD_WAV] {
            assert_eq!(&wav[..4], b"RIFF");
            assert_eq!(&wav[8..16], b"WAVEfmt ");
            assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize, wav.len() - 8);
        }
        assert_ne!(LAYOUT_WAV, TYPO_WAV);
        assert_ne!(LAYOUT_WAV, AUTO_FIX_WAV);
    }
}

// ------------------------------------------------------------------ previews ---
/// Renders the bubble and the tray icons to target/preview/*.bmp so they can be
/// looked at without running the app: `cargo test previews -- --ignored`.
#[cfg(test)]
mod previews {
    use super::*;

    fn save_bmp(path: &str, w: i32, h: i32, pixels: &[u32]) {
        let mut out = Vec::new();
        let size = 54 + pixels.len() as u32 * 4;
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&(-h).to_le_bytes()); // top-down
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&[0u8; 24]);
        for p in pixels {
            out.extend_from_slice(&p.to_le_bytes());
        }
        std::fs::create_dir_all("target/preview").unwrap();
        std::fs::write(path, out).unwrap();
    }

    /// The bubble as DWM would show it over a flat backdrop of `under`: the
    /// acrylic tint (theme.rs) first, then the pixels from `render_bubble`.
    unsafe fn preview_bubble(text: &str, rtl: bool, theme: &theme::Theme, under: (u8, u8, u8)) -> (i32, i32, Vec<u32>) {
        let c = theme.colors();
        let (w, h, px) = super::render_bubble(text, rtl, &c);
        let ta = c.fill_alpha as f64 / 255.0;
        let glass = |f: u8, u: u8| f as f64 * ta + u as f64 * (1.0 - ta);
        let back = (glass(c.fill.0, under.0), glass(c.fill.1, under.1), glass(c.fill.2, under.2));
        let out = px
            .iter()
            .map(|p| {
                let a = (p >> 24) as f64 / 255.0;
                let ch = |s: u32, b: f64| (((p >> s) & 0xFF) as f64 + b * (1.0 - a)).round().min(255.0) as u32;
                ch(16, back.0) << 16 | ch(8, back.1) << 8 | ch(0, back.2)
            })
            .collect();
        (w, h, out)
    }

    #[test]
    #[ignore]
    fn previews() {
        load_fonts();
        let light = theme::Theme { accent_on_surfaces: true, ..theme::Theme::DEFAULT };
        let dark = theme::Theme { light: false, ..light };
        unsafe {
            let (w, h, px) = preview_bubble("سلام خوبی؟", true, &light, (0xDB, 0xE4, 0xEF));
            save_bmp("target/preview/bubble_fa.bmp", w, h, &px);
            let (w, h, px) = preview_bubble("hello", false, &dark, (0x10, 0x17, 0x22));
            save_bmp("target/preview/bubble_en.bmp", w, h, &px);
        }
    }
}
