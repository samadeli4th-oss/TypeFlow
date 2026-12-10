//! Watches which control has focus and decides whether keys may be read there.
//!
//! The rule (see CLAUDE.md): keys are only looked at in a control positively
//! confirmed to be an ordinary text box. Anything else counts as secure:
//! password, number and terminal input, and every control that can't be
//! identified. Whatever might have moved focus withdraws the confirmation
//! at once (`poke`), and it only comes back after the new control is checked.
//!
//! This runs on its own thread because accessibility calls go to the other
//! app and wait for it: on the main thread, a hung app would hold up the
//! keyboard hook and with it all typing. Only a control's role, state and input
//! type are read, never its name or contents.
//!
//! Chrome, Edge and Electron apps send no focus events until an accessibility
//! client has asked for their page, so each time a window comes forward or is
//! clicked, its page is asked once and its focused element is checked.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};

use windows::core::{IUnknown, Interface, BSTR, GUID, HRESULT, VARIANT};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IDispatch, IServiceProvider, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{
    AccessibleObjectFromEvent, AccessibleObjectFromWindow, CUIAutomation, IAccessible, IUIAutomation,
    IUIAutomationElement, SetWinEventHook, WindowFromAccessibleObject, HWINEVENTHOOK, UIA_CONTROLTYPE_ID,
    UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_IsValuePatternAvailablePropertyId,
    UIA_SpinnerControlTypeId, UIA_ValueIsReadOnlyPropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::settings::FieldAction;
use crate::tray;

/// Bit of the wparam posted to the main window: focus entered a password or
/// number field.
pub const FLAG_ENTERED: usize = 4;
/// Focus is on a different element than at the last report.
pub const FLAG_MOVED: usize = 8;

const WM_CHECK: u32 = WM_APP + 1;
/// Gives the app a moment to move focus after a click or window switch.
const CHECK_DELAY_MS: u32 = 120;
/// A page that's still loading may not know its focus yet: ask again.
const MAX_TRIES: u32 = 8;
/// Browsers and Electron apps hold many fields in one window and don't reliably
/// announce focus moving between them (Firefox not at all), so their focused
/// element is looked at on a timer while they're in front.
const POLLED_CLASSES: [&str; 2] = ["MozillaWindowClass", "Chrome_WidgetWin_1"];
/// Kept short on purpose: until the next look, a script that moves focus to a
/// password box inside the page goes unnoticed (see README, Privacy).
const POLL_MS: u32 = 100;

const STATE_FOCUSED: i32 = 0x0000_0004;
const STATE_PROTECTED: i32 = 0x2000_0000;
/// Opens a list while typing: autocomplete boxes, comboboxes, address bars.
const STATE_HASPOPUP: i32 = 0x4000_0000;
const ROLE_WINDOW: i32 = 0x09;
const ROLE_CLIENT: i32 = 0x0A;
const ROLE_DOCUMENT: i32 = 0x0F;
const ROLE_PANE: i32 = 0x10;
const ROLE_GROUPING: i32 = 0x14;
const ROLE_TEXT: i32 = 0x2A;
const ROLE_SPIN_BUTTON: i32 = 0x34;
/// Document editors that report a generic role but are never credential fields.
const EDITOR_CLASSES: [&str; 9] = [
    "_WwG",
    "Scintilla",
    "RichEditD2DPT",
    "EXCEL7",
    "EXCEL6",
    "EXCEL<",
    "paneClassDC",
    "mdiClass",
    "OneNote::DocumentCanvas",
];
/// Their password prompts look like ordinary input.
const TERMINAL_CLASSES: [&str; 8] = [
    "ConsoleWindowClass",
    "CASCADIA_HOSTING_WINDOW_CLASS",
    "TermControl",
    "mintty",
    "PuTTY",
    "VirtualConsoleClass",
    "Alacritty",
    "org.wezfurlong.wezterm",
];
/// The input element of terminals inside Electron apps such as VS Code.
const WEB_TERMINAL_CLASS: &str = "xterm-helper-textarea";
const IID_IACCESSIBLE2: GUID = GUID::from_u128(0xE89F726E_C4F4_4C19_BB19_B647D7FA8478);
// IAccessible2 vtable slots (IUnknown 3 + IDispatch 4 + IAccessible 21 = 28 first)
const IA2_ROLE: usize = 31;
const IA2_GET_STATES: usize = 35;
const IA2_GET_UNIQUE_ID: usize = 41;
const IA2_GET_ATTRIBUTES: usize = 45;
const IA2_STATE_EDITABLE: i32 = 0x8;

static THREAD: AtomicU32 = AtomicU32::new(0);
/// Goes up whenever focus may have moved.
static EPOCH: AtomicU64 = AtomicU64::new(1);
/// The epoch whose focused control was confirmed safe (0 = none).
static SAFE_EPOCH: AtomicU64 = AtomicU64::new(0);
/// The foreground window that confirmation is for.
static SAFE_FOREGROUND: AtomicIsize = AtomicIsize::new(0);
/// The control that confirmation is for.
static SAFE_CONTROL: AtomicIsize = AtomicIsize::new(0);
/// The confirmed control may be retyped without asking (see `Field::retype`).
static SAFE_RETYPE: AtomicBool = AtomicBool::new(false);

thread_local! {
    static TARGET: Cell<(isize, u32)> = const { Cell::new((0, 0)) };
    /// The field focus is in, so one field only counts as entered once.
    static LAST: Cell<Option<(isize, i64)>> = const { Cell::new(None) };
    /// The element the last report was about.
    static LAST_ELEMENT: Cell<Option<(isize, i64)>> = const { Cell::new(None) };
    static LAST_SAFE: Cell<bool> = const { Cell::new(false) };
    static IN_CHECK: Cell<bool> = const { Cell::new(false) };
    static UIA: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
    /// The browser element the last full check confirmed (see `quick_check`).
    static QUICK: RefCell<Option<Quick>> = const { RefCell::new(None) };
}

/// A full check of a browser walks the accessibility tree twice across
/// processes (~40 ms), ten times a second. When nothing has moved, it is
/// enough to ask the element found last time whether it still has focus and
/// to read its type again (~4 ms). This remembers that element. It is only
/// ever a shortcut to the same answer: a focus event, another window, other
/// page windows, or the element or its container losing focus all mean a full
/// check, and so does every `FULL_CHECK_EVERY`th poll.
struct Quick {
    at: QuickKey,
    polls: u32,
    /// The browser's container (the web view) that was focused when the
    /// element was found inside the page: if the browser's own bars take
    /// focus, it loses it.
    container: Option<(IAccessible, VARIANT)>,
    window: HWND,
    child: i32,
    element: IAccessible,
    id: VARIANT,
    chrome: bool,
}

#[derive(Clone, PartialEq, Debug)]
struct QuickKey {
    epoch: u64,
    foreground: isize,
    pages: Vec<isize>,
}

const FULL_CHECK_EVERY: u32 = 10;

/// Whether the element remembered at `then`, after `polls` quick checks, may
/// be checked again quickly at `now`.
fn quick_applies(then: &QuickKey, polls: u32, now: &QuickKey) -> bool {
    then == now && polls + 1 < FULL_CHECK_EVERY
}

fn forget_quick() {
    QUICK.with(|q| q.borrow_mut().take());
}

struct CheckGuard;

impl CheckGuard {
    fn enter() -> Option<Self> {
        IN_CHECK.with(|busy| {
            if busy.get() {
                None
            } else {
                busy.set(true);
                Some(CheckGuard)
            }
        })
    }
}

impl Drop for CheckGuard {
    fn drop(&mut self) {
        IN_CHECK.with(|busy| busy.set(false));
    }
}

#[cfg(test)]
thread_local! {
    static SAFE_FOR_TEST: Cell<Option<bool>> = const { Cell::new(None) };
    static RETYPE_FOR_TEST: Cell<bool> = const { Cell::new(true) };
    static POKES_FOR_TEST: Cell<u32> = const { Cell::new(0) };
}

#[cfg(test)]
pub fn pokes_for_test() -> u32 {
    POKES_FOR_TEST.with(Cell::get)
}

#[cfg(test)]
pub fn set_safe_for_test(safe: Option<bool>) {
    SAFE_FOR_TEST.with(|s| s.set(safe));
    RETYPE_FOR_TEST.with(|r| r.set(true));
}

#[cfg(test)]
pub fn set_retype_for_test(retype: bool) {
    RETYPE_FOR_TEST.with(|r| r.set(retype));
}

/// True only while the focused control is confirmed to be an ordinary text box.
/// Safe to call from a hook: it makes no calls to other apps.
pub fn is_safe() -> bool {
    #[cfg(test)]
    if let Some(safe) = SAFE_FOR_TEST.with(Cell::get) {
        return safe;
    }
    SAFE_EPOCH.load(Ordering::SeqCst) == EPOCH.load(Ordering::SeqCst)
}

/// `is_safe`, and the confirmation is for this very foreground window and control.
pub fn is_safe_for(foreground: isize, control: isize) -> bool {
    #[cfg(test)]
    if let Some(safe) = SAFE_FOR_TEST.with(Cell::get) {
        return safe;
    }
    is_safe()
        && SAFE_FOREGROUND.load(Ordering::SeqCst) == foreground
        && SAFE_CONTROL.load(Ordering::SeqCst) == control
}

/// `is_safe`, and the control is one TypeFlow may retype on its own (auto-fix,
/// auto-correct). Boxes that suggest as you type are left alone: their
/// selected completion would eat the first Backspace.
pub fn allows_auto_retype() -> bool {
    #[cfg(test)]
    if let Some(safe) = SAFE_FOR_TEST.with(Cell::get) {
        return safe && RETYPE_FOR_TEST.with(Cell::get);
    }
    is_safe() && SAFE_RETYPE.load(Ordering::SeqCst)
}

/// The control with keyboard focus in `thread`. Doesn't wait on the other app.
pub fn focused_control(thread: u32) -> isize {
    unsafe {
        let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(thread, &mut info).is_ok() {
            info.hwndFocus.0 as isize
        } else {
            0
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Field {
    password: bool,
    number: bool,
    /// Keys may be read here.
    safe: bool,
    /// Safe, and text may be retyped here without the user asking: not a box
    /// that completes or suggests as you type (combo boxes, search and
    /// address boxes, the browser's own bars).
    retype: bool,
}

/// What could be learned about a control. Never its name or contents.
#[derive(Default)]
struct Facts<'a> {
    /// `None` when the control wouldn't say.
    state: Option<i32>,
    role: Option<i32>,
    input_type: Option<&'a str>,
    number_edit: bool,
    password_edit: bool,
    editor: bool,
    /// The browser marks it as editable (rich text editors on web pages).
    editable: bool,
    terminal: bool,
    /// Part of a combo box, or of the browser's own window (address and find bars).
    suggests: bool,
}

fn classify(f: &Facts) -> Field {
    let protected = f.state.is_some_and(|s| s & STATE_PROTECTED != 0);
    let password = protected || f.password_edit || f.input_type == Some("password");
    let number = !password
        && (f.role == Some(ROLE_SPIN_BUTTON) || f.number_edit || matches!(f.input_type, Some("number" | "tel")));
    let plain_type = matches!(f.input_type, None | Some("text" | "search" | "url" | "email"));
    let text_box = f.role == Some(ROLE_TEXT) || (f.role.is_some() && (f.editor || f.editable));
    let safe = f.state.is_some() && text_box && plain_type && !password && !number && !f.terminal;
    let suggests = f.suggests
        || f.state.is_some_and(|s| s & STATE_HASPOPUP != 0)
        || matches!(f.input_type, Some("search" | "url"));
    Field { password, number, safe, retype: safe && !suggests }
}

/// What UI Automation could learn about a control's type and state. Never its
/// name, value or contents.
#[derive(Default)]
struct UiaFacts<'a> {
    control_type: Option<UIA_CONTROLTYPE_ID>,
    is_password: Option<bool>,
    is_enabled: Option<bool>,
    is_value_available: Option<bool>,
    is_read_only: Option<bool>,
    win_class: &'a str,
    root_class: &'a str,
    uia_class: &'a str,
    number_edit: bool,
    password_edit: bool,
}

fn classify_uia(u: &UiaFacts) -> Field {
    // Fail closed if we couldn't read password/enabled state or the control is disabled.
    let state = match (u.is_password, u.is_enabled) {
        (Some(true), _) => Some(STATE_PROTECTED),
        (Some(false), Some(true)) => Some(0),
        _ => None,
    };
    let role = u.control_type.map(|ct| {
        let editable_box = ct == UIA_EditControlTypeId && u.is_read_only != Some(true);
        let editable_combo = ct == UIA_ComboBoxControlTypeId
            && u.is_value_available == Some(true)
            && u.is_read_only == Some(false);
        if editable_box || editable_combo {
            ROLE_TEXT
        } else if ct == UIA_SpinnerControlTypeId {
            ROLE_SPIN_BUTTON
        } else if ct == UIA_DocumentControlTypeId {
            ROLE_DOCUMENT
        } else {
            ROLE_CLIENT
        }
    });
    let terminal = TERMINAL_CLASSES.contains(&u.win_class)
        || TERMINAL_CLASSES.contains(&u.root_class)
        || TERMINAL_CLASSES.contains(&u.uia_class)
        || u.uia_class.split_whitespace().any(|c| c == WEB_TERMINAL_CLASS);
    classify(&Facts {
        state,
        role,
        input_type: None,
        number_edit: u.number_edit,
        password_edit: u.password_edit,
        editor: EDITOR_CLASSES.contains(&u.win_class),
        editable: false,
        terminal,
        suggests: u.control_type == Some(UIA_ComboBoxControlTypeId),
    })
}

/// Whether a role on a Chromium top-level window is just a container (such as
/// RootView or WebView) rather than a focused leaf control like the address bar.
fn is_browser_container_role(role: Option<i32>, editable: bool) -> bool {
    !editable && matches!(role, None | Some(ROLE_WINDOW | ROLE_CLIENT | ROLE_PANE | ROLE_DOCUMENT | ROLE_GROUPING))
}

/// Whether an element with these ancestors is part of a web page: a document
/// comes before the window. The browser's own bars have none.
fn inside_document(ancestors: impl Iterator<Item = Option<i32>>) -> bool {
    ancestors
        .take(64)
        .take_while(|&role| role != Some(ROLE_WINDOW))
        .any(|role| role == Some(ROLE_DOCUMENT))
}

/// Whether IAccessible2's `class:a b;` attribute includes `name`.
fn has_class(attributes: &str, name: &str) -> bool {
    attributes
        .split(';')
        .find_map(|part| part.strip_prefix("class:"))
        .is_some_and(|classes| classes.split_whitespace().any(|c| c == name))
}

/// `text-input-type:number` out of IAccessible2's `key:value;` attributes.
fn input_type(attributes: &str) -> Option<&str> {
    attributes.split(';').find_map(|part| part.strip_prefix("text-input-type:"))
}

/// Stable key from a UIA runtime id. For Chromium/MSAA-bridged elements whose
/// runtime id is `[42, hwnd, 4, negative_unique_id]`, uses that unique id so
/// MSAA and UIA reports agree on element identity.
fn uia_runtime_key(runtime_id: &[i32]) -> i64 {
    if runtime_id.len() == 4 && runtime_id[0] == 42 && runtime_id[2] == 4 && runtime_id[3] < 0 {
        return runtime_id[3] as i64;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &part in runtime_id {
        for byte in part.to_le_bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash as i64
}

/// Whether moving focus to `key` counts as entering a field.
fn entered(last: Option<(isize, i64)>, key: (isize, i64), field: Field) -> bool {
    (field.password || field.number) && last != Some(key)
}

fn wanted() -> bool {
    tray::active() || tray::field_action() != FieldAction::Disable
}

/// Starts the watcher. `message` is posted to `window` after each check, with
/// FLAG_* in wparam.
pub fn start(window: HWND, message: u32) {
    let target = window.0 as isize;
    let _ = std::thread::Builder::new().name("typeflow-fields".into()).spawn(move || run(target, message));
}

/// Focus may have moved: nothing is safe until the control has been checked
/// again. Safe to call from a hook.
pub fn poke() {
    #[cfg(test)]
    POKES_FOR_TEST.with(|p| p.set(p.get() + 1));
    EPOCH.fetch_add(1, Ordering::SeqCst);
    let thread = THREAD.load(Ordering::Acquire);
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, WM_CHECK, WPARAM(0), LPARAM(0));
        }
    }
}

fn run(window: isize, message: u32) {
    TARGET.with(|t| t.set((window, message)));
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut msg = MSG::default();
        // creates this thread's message queue before anyone posts to it
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _focus = SetWinEventHook(EVENT_OBJECT_FOCUS, EVENT_OBJECT_FOCUS, HMODULE::default(), Some(on_focus), 0, 0, WINEVENT_OUTOFCONTEXT);
        let _foreground = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, HMODULE::default(), Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT);
        THREAD.store(GetCurrentThreadId(), Ordering::Release);
        poke();

        let (mut timer, mut tries) = (0usize, 0u32);
        let poll = SetTimer(None, 0, POLL_MS, None);
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.is_invalid() && msg.message == WM_CHECK {
                tries = 0;
                timer = SetTimer(None, timer, CHECK_DELAY_MS, None);
            } else if msg.hwnd.is_invalid() && msg.message == WM_TIMER && msg.wParam.0 == poll {
                if wanted() && POLLED_CLASSES.contains(&class_name(GetForegroundWindow()).as_str()) {
                    check_focus();
                }
            } else if msg.hwnd.is_invalid() && msg.message == WM_TIMER && timer != 0 && msg.wParam.0 == timer {
                tries += 1;
                // after the last try the field simply stays unconfirmed
                if check_focus() || tries >= MAX_TRIES {
                    let _ = KillTimer(None, timer);
                    timer = 0;
                }
            } else {
                DispatchMessageW(&msg);
            }
        }
    }
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    poke();
}

unsafe extern "system" fn on_focus(_: HWINEVENTHOOK, _: u32, hwnd: HWND, object: i32, child: i32, _: u32, _: u32) {
    let Some(_guard) = CheckGuard::enter() else {
        // STA COM pumped a focus event while an accessibility call was already
        // in flight: fail closed now and queue a clean re-check once it returns.
        poke();
        return;
    };
    let foreground = GetForegroundWindow();
    if GetAncestor(hwnd, GA_ROOT) != foreground {
        return;
    }
    if !wanted() {
        poke();
        return;
    }
    if object != OBJID_CLIENT.0 {
        // Standard non-client object ids (-16..=0: menus, scrollbars, titlebar)
        // aren't fields; UIA-bridged controls (WPF, WinUI 3, Excel, Qt) send
        // custom object ids outside that range.
        if (-16..=0).contains(&object) {
            poke();
            return;
        }
        let epoch = EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
        if !check_focus_at_unguarded(epoch) {
            poke();
        }
        return;
    }
    let epoch = EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    let mut acc = None;
    let mut id = VARIANT::default();
    if AccessibleObjectFromEvent(hwnd, object as u32, child as u32, &mut acc, &mut id).is_err() {
        if !check_focus_at_unguarded(epoch) {
            poke();
        }
        return;
    }
    match acc {
        Some(acc) => {
            let fg_class = class_name(foreground);
            let is_browser = POLLED_CLASSES.contains(&fg_class.as_str()) || !pages_of(foreground).is_empty();
            let (field, unique, is_editor) = inspect(hwnd, &acc, &id, false);
            if !is_browser && !field.safe && !field.password && !field.number && !is_terminal_window(hwnd, &fg_class) {
                if let Some((uia_field, uia_key)) = uia_focused(foreground, false) {
                    publish(foreground, uia_field, uia_key, epoch);
                    return;
                }
            }
            let key = msaa_key(hwnd, child, unique, is_editor);
            publish(foreground, field, key, epoch);
        }
        None => {
            if !check_focus_at_unguarded(epoch) {
                poke();
            }
        }
    }
}

/// What has focus inside `window`, waking its accessibility support if needed.
/// Walks down nested `IAccessible` containers until reaching the focused leaf.
unsafe fn focused_in(window: HWND) -> Option<(IAccessible, VARIANT, i32)> {
    let mut acc = client_object(window)?;
    let _ = accessible2(&acc); // in Chromium, this request turns accessibility on
    for depth in 0..16 {
        let Ok(focus) = acc.accFocus() else {
            return (depth > 0).then(|| (acc, VARIANT::from(0i32), 0));
        };
        if let Ok(next) = IDispatch::try_from(&focus).and_then(|d| d.cast::<IAccessible>()) {
            let same = acc
                .cast::<IUnknown>()
                .ok()
                .zip(next.cast::<IUnknown>().ok())
                .is_some_and(|(a, b)| Interface::as_raw(&a) == Interface::as_raw(&b));
            if same {
                return Some((acc, VARIANT::from(0i32), 0));
            }
            acc = next;
            continue;
        }
        if let Ok(child) = i32::try_from(&focus) {
            return Some((acc, focus, child));
        }
        return (depth > 0).then(|| (acc, VARIANT::from(0i32), 0));
    }
    Some((acc, VARIANT::from(0i32), 0))
}

unsafe fn is_focused(acc: &IAccessible, id: &VARIANT) -> bool {
    acc.get_accState(id).ok().and_then(|v| i32::try_from(&v).ok()).is_some_and(|s| s & STATE_FOCUSED != 0)
}

unsafe fn pages_of(foreground: HWND) -> Vec<HWND> {
    let mut pages: Vec<HWND> = Vec::new();
    let _ = EnumChildWindows(foreground, Some(collect_page), LPARAM(&mut pages as *mut Vec<HWND> as isize));
    pages
}

unsafe fn is_terminal_window(window: HWND, root_class: &str) -> bool {
    TERMINAL_CLASSES.contains(&root_class) || TERMINAL_CLASSES.contains(&class_name(window).as_str())
}

/// Checks the focused control. Returns false if a browser couldn't say what
/// has focus yet. Until it can, the field stays unconfirmed.
unsafe fn check_focus() -> bool {
    // read first: if focus moves during the check, its answer no longer counts
    check_focus_at(EPOCH.load(Ordering::SeqCst))
}

unsafe fn check_focus_at(epoch: u64) -> bool {
    let Some(_guard) = CheckGuard::enter() else {
        poke();
        return false;
    };
    check_focus_at_unguarded(epoch)
}

unsafe fn check_focus_at_unguarded(epoch: u64) -> bool {
    let foreground = GetForegroundWindow();
    if !wanted() || foreground.is_invalid() {
        not_safe();
        return true;
    }
    let pages = pages_of(foreground);
    if !pages.is_empty() {
        let key = QuickKey { epoch, foreground: foreground.0 as isize, pages: pages.iter().map(|p| p.0 as isize).collect() };
        if quick_check(foreground, &key) {
            return true;
        }
        forget_quick();
        return check_chromium_focus(foreground, &pages, key);
    }
    forget_quick();
    let fg_class = class_name(foreground);
    let is_browser = POLLED_CLASSES.contains(&fg_class.as_str());
    let thread = GetWindowThreadProcessId(foreground, None);
    let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    let focused = if GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndFocus.is_invalid() {
        info.hwndFocus
    } else {
        foreground
    };
    // the window with focus may only host the real control (Notepad, Firefox)
    let msaa = focused_in(focused)
        .map(|(element, id, child)| (owner_of(&element).unwrap_or(focused), child, element, id))
        .or_else(|| client_object(focused).map(|acc| (focused, 0, acc, VARIANT::from(0i32))));
    if let Some((window, child, acc, id)) = msaa {
        let (field, unique, is_editor) = inspect(window, &acc, &id, false);
        if !is_browser && !field.safe && !field.password && !field.number && !is_terminal_window(window, &fg_class) {
            if let Some((uia_field, uia_key)) = uia_focused(foreground, false) {
                publish(foreground, uia_field, uia_key, epoch);
                return true;
            }
        }
        let key = msaa_key(window, child, unique, is_editor);
        publish(foreground, field, key, epoch);
        return true;
    }
    if !is_browser && !TERMINAL_CLASSES.contains(&fg_class.as_str()) {
        if let Some((uia_field, uia_key)) = uia_focused(foreground, false) {
            publish(foreground, uia_field, uia_key, epoch);
            return true;
        }
    }
    not_safe();
    true
}

/// Checks a Chromium / Electron / WebView2 window.
///
/// Browser chrome controls (address bar, find bar) live on `foreground`
/// (`Chrome_WidgetWin_1`), while web pages live inside `Chrome_RenderWidgetHostHWND`
/// children (`pages`). Checking `Chrome_RenderWidgetHostHWND` first without
/// verifying `STATE_FOCUSED` would let an unfocused page shadow the address bar.
/// Checks again the element the last full check found, if nothing has moved
/// since. False means a full check is needed.
unsafe fn quick_check(foreground: HWND, now: &QuickKey) -> bool {
    let Some((container, window, child, element, id, chrome)) = QUICK.with(|q| {
        let mut q = q.borrow_mut();
        let quick = q.as_mut()?;
        if !quick_applies(&quick.at, quick.polls, now) {
            return None;
        }
        quick.polls += 1;
        Some((quick.container.clone(), quick.window, quick.child, quick.element.clone(), quick.id.clone(), quick.chrome))
    }) else {
        return false;
    };
    if container.is_some_and(|(acc, id)| !is_focused(&acc, &id)) || !is_focused(&element, &id) {
        return false;
    }
    report(foreground, window, child, &element, &id, now.epoch, chrome);
    true
}

unsafe fn check_chromium_focus(foreground: HWND, pages: &[HWND], key: QuickKey) -> bool {
    let epoch = key.epoch;
    let remember = |container: Option<(IAccessible, VARIANT)>, window, child, element: &IAccessible, id: &VARIANT, chrome| {
        QUICK.with(|q| {
            *q.borrow_mut() = Some(Quick {
                at: key.clone(),
                polls: 0,
                container,
                window,
                child,
                element: element.clone(),
                id: id.clone(),
                chrome,
            })
        });
    };
    let mut fg_container: Option<(HWND, i32, IAccessible, VARIANT)> = None;
    if let Some((element, id, child)) = focused_in(foreground) {
        if is_focused(&element, &id) {
            let extra = accessible2(&element);
            let role = element_role(&element, &id, extra.as_ref());
            let editable = extra.as_ref().is_some_and(|ia2| ia2.editable);
            if !is_browser_container_role(role, editable) {
                let owner = owner_of(&element).unwrap_or(foreground);
                // the top window also answers for boxes inside web pages
                let chrome = !inside_document(ancestor_roles(&element));
                report(foreground, owner, child, &element, &id, epoch, chrome);
                remember(None, owner, child, &element, &id, chrome);
                return true;
            }
            fg_container = Some((foreground, child, element, id));
        }
    }
    for &page in pages {
        if let Some((element, id, child)) = focused_in(page) {
            if is_focused(&element, &id) {
                report(foreground, page, child, &element, &id, epoch, false);
                // without a focused container, the browser's bars taking
                // focus can't be noticed quickly: always check fully
                if let Some((_, _, container, container_id)) = &fg_container {
                    remember(Some((container.clone(), container_id.clone())), page, child, &element, &id, false);
                }
                return true;
            }
        }
    }
    // Modern Chromium/Edge Views (Omnibox, Find bar) sometimes return S_FALSE /
    // VT_EMPTY for MSAA accFocus on Chrome_WidgetWin_1 while exposing focus via
    // native UIA. Only accept UIA for native browser chrome (never web content
    // inside Chrome_RenderWidgetHostHWND, which needs IAccessible2 for `tel`
    // and `xterm-helper-textarea`).
    if let Some((uia_field, uia_key)) = uia_focused(foreground, false) {
        publish(foreground, Field { retype: false, ..uia_field }, uia_key, epoch);
        return true;
    }
    if let Some((window, child, element, id)) = fg_container {
        report(foreground, window, child, &element, &id, epoch, true);
        return true;
    }
    false
}

/// The roles of the elements around `element`, nearest first. Roles only.
unsafe fn ancestor_roles(element: &IAccessible) -> impl Iterator<Item = Option<i32>> {
    let parent = |acc: &IAccessible| acc.accParent().ok().and_then(|d| d.cast::<IAccessible>().ok());
    std::iter::successors(parent(element), move |acc| parent(acc))
        .map(|acc| unsafe { element_role(&acc, &VARIANT::from(0i32), None) })
}

/// The window that really holds an accessible element.
unsafe fn owner_of(element: &IAccessible) -> Option<HWND> {
    let mut window = HWND::default();
    WindowFromAccessibleObject(element, Some(&mut window)).ok()?;
    (!window.is_invalid()).then_some(window)
}

unsafe fn not_safe() {
    forget_quick();
    SAFE_EPOCH.store(0, Ordering::SeqCst);
    let was_safe = LAST_SAFE.with(|s| s.replace(false));
    if should_notify(0, false, was_safe) {
        send(0);
    }
}

/// The window thread only hears about a check that changed something: a
/// field entered or left, or keys becoming safe or unsafe to read. Repeated
/// checks of the same field (browsers are checked every tenth of a second)
/// stay quiet. Losing safety is always reported, so text is dropped at once.
fn should_notify(flags: usize, safe: bool, was_safe: bool) -> bool {
    flags != 0 || safe != was_safe
}

unsafe fn send(flags: usize) {
    let (target, message) = TARGET.with(Cell::get);
    let _ = PostMessageW(HWND(target as *mut c_void), message, WPARAM(flags), LPARAM(0));
}

unsafe extern "system" fn collect_page(window: HWND, list: LPARAM) -> BOOL {
    let mut class = [0u16; 64];
    let n = GetClassNameW(window, &mut class) as usize;
    if String::from_utf16_lossy(&class[..n]).starts_with("Chrome_RenderWidgetHostHWND") {
        (*(list.0 as *mut Vec<HWND>)).push(window);
    }
    TRUE
}

unsafe fn client_object(window: HWND) -> Option<IAccessible> {
    let mut acc: Option<IAccessible> = None;
    AccessibleObjectFromWindow(window, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut acc as *mut _ as *mut *mut c_void).ok()?;
    acc
}

struct Ia2 {
    attributes: String,
    unique_id: i32,
    editable: bool,
    role: Option<i32>,
}

/// Attributes, unique id, editable state and numeric role from IAccessible2,
/// which browsers implement. The attribute string is read whole (IAccessible2
/// can't be asked for one key): only `text-input-type` and `class` are used
/// from it, and it's dropped with the check. CLAUDE.md rule 5 allows this.
unsafe fn accessible2(acc: &IAccessible) -> Option<Ia2> {
    let service = acc.cast::<IServiceProvider>().ok()?;
    let mut object: *mut c_void = std::ptr::null_mut();
    (Interface::vtable(&service).QueryService)(Interface::as_raw(&service), &IAccessible::IID, &IID_IACCESSIBLE2, &mut object)
        .ok()
        .ok()?;
    if object.is_null() {
        return None;
    }
    let table = *(object as *const *const *const c_void);
    let get_role: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT =
        std::mem::transmute(*table.add(IA2_ROLE));
    let get_attributes: unsafe extern "system" fn(*mut c_void, *mut BSTR) -> HRESULT =
        std::mem::transmute(*table.add(IA2_GET_ATTRIBUTES));
    let get_unique_id: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT =
        std::mem::transmute(*table.add(IA2_GET_UNIQUE_ID));
    let get_states: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT =
        std::mem::transmute(*table.add(IA2_GET_STATES));
    let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*table.add(2));
    let mut attributes = BSTR::new();
    let mut id = 0;
    let mut states = 0;
    let mut ia2_role = 0;
    let have_attributes = get_attributes(object, &mut attributes).is_ok();
    let have_id = get_unique_id(object, &mut id).is_ok();
    let editable = get_states(object, &mut states).is_ok() && states & IA2_STATE_EDITABLE != 0;
    let role = get_role(object, &mut ia2_role).is_ok().then_some(ia2_role);
    release(object);
    (have_attributes && have_id).then(|| Ia2 { attributes: attributes.to_string(), unique_id: id, editable, role })
}

/// Numeric role from MSAA `get_accRole`, falling back to `IAccessible2::role`
/// when a browser returns a string (`VT_BSTR`) role for ARIA/XUL controls.
unsafe fn element_role(acc: &IAccessible, id: &VARIANT, extra: Option<&Ia2>) -> Option<i32> {
    acc.get_accRole(id)
        .ok()
        .and_then(|v| i32::try_from(&v).ok())
        .or_else(|| extra.and_then(|ia2| ia2.role))
}

unsafe fn class_name(window: HWND) -> String {
    if window.is_invalid() {
        return String::new();
    }
    let mut class = [0u16; 64];
    let n = GetClassNameW(window, &mut class).max(0) as usize;
    String::from_utf16_lossy(&class[..n])
}

/// What kind of field this is, its IAccessible2 id if it has one, and whether
/// its window is in `EDITOR_CLASSES`.
unsafe fn inspect(window: HWND, acc: &IAccessible, id: &VARIANT, chrome: bool) -> (Field, Option<i32>, bool) {
    let state = acc.get_accState(id).ok().and_then(|v| i32::try_from(&v).ok());
    let extra = accessible2(acc);
    let role = element_role(acc, id, extra.as_ref());
    let attributes = extra.as_ref().map_or("", |ia2| ia2.attributes.as_str());
    let class = class_name(window);
    let root = class_name(GetAncestor(window, GA_ROOT));
    let is_edit = class.to_ascii_lowercase().contains("edit");
    let is_editor = EDITOR_CLASSES.contains(&class.as_str());
    let style = GetWindowLongW(window, GWL_STYLE);
    let field = classify(&Facts {
        state,
        role,
        input_type: input_type(attributes),
        number_edit: is_edit && style & ES_NUMBER != 0,
        password_edit: is_edit && style & ES_PASSWORD != 0,
        editor: is_editor,
        editable: extra.as_ref().is_some_and(|ia2| ia2.editable),
        terminal: TERMINAL_CLASSES.contains(&class.as_str())
            || TERMINAL_CLASSES.contains(&root.as_str())
            || has_class(attributes, WEB_TERMINAL_CLASS),
        suggests: chrome || class_name(GetParent(window).unwrap_or_default()).contains("ComboBox"),
    });
    (field, extra.as_ref().map(|ia2| ia2.unique_id), is_editor)
}

unsafe fn msaa_key(window: HWND, child: i32, unique: Option<i32>, is_editor: bool) -> (isize, i64) {
    match unique {
        // browsers: one window, many fields, each with its own id
        Some(unique) => (GetAncestor(window, GA_ROOT).0 as isize, unique as i64),
        // document editors (e.g. Excel cells switching from selection to edit mode)
        // never host mixed password/plain inputs inside the same HWND
        None if is_editor => (window.0 as isize, 0),
        None => (window.0 as isize, child as i64),
    }
}

/// `chrome`: the control is part of the browser itself, not a web page.
unsafe fn report(foreground: HWND, window: HWND, child: i32, acc: &IAccessible, id: &VARIANT, epoch: u64, chrome: bool) {
    let (field, unique, is_editor) = inspect(window, acc, id, chrome);
    let key = msaa_key(window, child, unique, is_editor);
    publish(foreground, field, key, epoch);
}

unsafe fn publish(foreground: HWND, field: Field, key: (isize, i64), epoch: u64) {
    // read current foreground & control: if focus moved during the check,
    // the confirmation won't match it
    let current_fg = GetForegroundWindow();
    if current_fg != foreground || EPOCH.load(Ordering::SeqCst) != epoch {
        not_safe();
        return;
    }
    let control = focused_control(GetWindowThreadProcessId(current_fg, None));
    let is_new = entered(LAST.with(Cell::get), key, field);
    LAST.with(|l| l.set((field.password || field.number).then_some(key)));
    let moved = LAST_ELEMENT.with(|l| l.replace(Some(key))).is_some_and(|last| last != key);
    let was_safe = LAST_SAFE.with(|s| s.replace(field.safe));
    SAFE_FOREGROUND.store(current_fg.0 as isize, Ordering::SeqCst);
    SAFE_CONTROL.store(control, Ordering::SeqCst);
    SAFE_RETYPE.store(field.retype, Ordering::SeqCst);
    SAFE_EPOCH.store(if field.safe { epoch } else { 0 }, Ordering::SeqCst);
    let flags = if is_new { FLAG_ENTERED } else { 0 } | if moved { FLAG_MOVED } else { 0 };
    if should_notify(flags, field.safe, was_safe) {
        send(flags);
    }
}

// ------------------------------------------------------------ UI Automation ---
// Fallback for modern Windows controls whose MSAA proxy only reports ROLE_CLIENT:
// WinUI 3 / UWP / XAML (Windows 11 File Explorer address bar, Search, Settings),
// WPF, Qt, Office formula bar, and Chromium Views (address bar / find bar) when
// MSAA accFocus returns empty. Reads only type and state, never name or value.

unsafe fn with_uia<R>(f: impl FnOnce(&IUIAutomation) -> Option<R>) -> Option<R> {
    // Never hold UIA's RefCell borrow across COM creation or UIA calls:
    // STA COM pumps WinEvent hooks, which can re-enter on_focus on this thread.
    let existing = UIA.with(|slot| slot.borrow().clone());
    let uia = match existing {
        Some(uia) => uia,
        None => {
            let created: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            UIA.with(|slot| {
                let mut guard = slot.borrow_mut();
                guard.get_or_insert_with(|| created.clone()).clone()
            })
        }
    };
    f(&uia)
}

/// First non-zero native HWND at or above `element` in the UIA tree, and
/// whether any ancestor is a UIA Document (used to keep web page inputs on the
/// IAccessible2 path even when Native UIA merges them under `Chrome_WidgetWin_1`).
unsafe fn uia_ancestry(uia: &IUIAutomation, foreground: HWND, element: &IUIAutomationElement) -> (Option<HWND>, bool) {
    let mut host = element.CurrentNativeWindowHandle().ok().filter(|h| !h.is_invalid());
    let mut inside_document = false;
    if host == Some(foreground) {
        return (host, false);
    }
    let Ok(walker) = uia.RawViewWalker() else {
        return (host, false);
    };
    let mut current = element.clone();
    for _ in 0..32 {
        let Ok(parent) = walker.GetParentElement(&current) else { break };
        if parent.CurrentControlType().ok() == Some(UIA_DocumentControlTypeId) {
            inside_document = true;
        }
        let parent_hwnd = parent.CurrentNativeWindowHandle().ok().filter(|h| !h.is_invalid());
        if host.is_none() {
            host = parent_hwnd;
        }
        if parent_hwnd == Some(foreground) || (host.is_some() && inside_document) {
            break;
        }
        current = parent;
    }
    (host, inside_document)
}

unsafe fn uia_bool_prop(element: &IUIAutomationElement, prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID) -> Option<bool> {
    let val = element.GetCurrentPropertyValue(prop).ok()?;
    bool::try_from(&val).ok()
}

unsafe fn uia_runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
    let psa = element.GetRuntimeId().ok()?;
    if psa.is_null() {
        return None;
    }
    let mut out = None;
    if let (Ok(lo), Ok(hi)) = (SafeArrayGetLBound(psa, 1), SafeArrayGetUBound(psa, 1)) {
        if hi >= lo && (hi - lo) < 64 {
            let mut ptr: *mut c_void = std::ptr::null_mut();
            if SafeArrayAccessData(psa, &mut ptr).is_ok() && !ptr.is_null() {
                let len = (hi - lo + 1) as usize;
                out = Some(std::slice::from_raw_parts(ptr as *const i32, len).to_vec());
                let _ = SafeArrayUnaccessData(psa);
            }
        }
    }
    let _ = SafeArrayDestroy(psa);
    out
}

/// Child `Windows.UI.Core.CoreWindow` inside a UWP `ApplicationFrameWindow`.
unsafe extern "system" fn find_core_window(window: HWND, out: LPARAM) -> BOOL {
    if class_name(window) == "Windows.UI.Core.CoreWindow" {
        *(out.0 as *mut HWND) = window;
        return FALSE;
    }
    TRUE
}

unsafe fn uia_belongs_to(foreground: HWND, host_hwnd: Option<HWND>, elem_pid: i32) -> bool {
    if let Some(hwnd) = host_hwnd {
        return GetAncestor(hwnd, GA_ROOT) == foreground;
    }
    let mut fg_pid = 0u32;
    GetWindowThreadProcessId(foreground, Some(&mut fg_pid));
    if elem_pid > 0 && elem_pid as u32 == fg_pid {
        return true;
    }
    if class_name(foreground) == "ApplicationFrameWindow" {
        let mut core = HWND::default();
        let _ = EnumChildWindows(foreground, Some(find_core_window), LPARAM(&mut core as *mut HWND as isize));
        if !core.is_invalid() {
            let mut core_pid = 0u32;
            GetWindowThreadProcessId(core, Some(&mut core_pid));
            return elem_pid > 0 && elem_pid as u32 == core_pid;
        }
    }
    false
}

unsafe fn inspect_uia_element(uia: &IUIAutomation, foreground: HWND, element: &IUIAutomationElement, allow_web_content: bool) -> Option<(Field, (isize, i64))> {
    let (host_hwnd, inside_document) = uia_ancestry(uia, foreground, element);
    let elem_pid = element.CurrentProcessId().ok()?;
    if !uia_belongs_to(foreground, host_hwnd, elem_pid) {
        return None;
    }
    let win_hwnd = host_hwnd.unwrap_or(foreground);
    let win_class = class_name(win_hwnd);
    let root_class = class_name(foreground);
    if !allow_web_content
        && (win_class.starts_with("Chrome_RenderWidgetHostHWND")
            || win_class == "Internet Explorer_Server"
            || (inside_document && POLLED_CLASSES.contains(&root_class.as_str())))
    {
        return None;
    }
    let uia_class = element.CurrentClassName().ok().map(|b| b.to_string()).unwrap_or_default();
    let is_edit = win_class.to_ascii_lowercase().contains("edit");
    let style = if !win_hwnd.is_invalid() { GetWindowLongW(win_hwnd, GWL_STYLE) } else { 0 };
    let field = classify_uia(&UiaFacts {
        control_type: element.CurrentControlType().ok(),
        is_password: element.CurrentIsPassword().ok().map(|b| b.as_bool()),
        is_enabled: element.CurrentIsEnabled().ok().map(|b| b.as_bool()),
        is_value_available: uia_bool_prop(element, UIA_IsValuePatternAvailablePropertyId),
        is_read_only: uia_bool_prop(element, UIA_ValueIsReadOnlyPropertyId),
        win_class: &win_class,
        root_class: &root_class,
        uia_class: &uia_class,
        number_edit: is_edit && style & ES_NUMBER != 0,
        password_edit: is_edit && style & ES_PASSWORD != 0,
    });
    let key = if EDITOR_CLASSES.contains(&win_class.as_str()) {
        (win_hwnd.0 as isize, 0)
    } else if let Some(rid) = uia_runtime_id(element) {
        (foreground.0 as isize, uia_runtime_key(&rid))
    } else {
        (win_hwnd.0 as isize, 0)
    };
    Some((field, key))
}

unsafe fn uia_focused(foreground: HWND, allow_web_content: bool) -> Option<(Field, (isize, i64))> {
    with_uia(|uia| {
        let element = uia.GetFocusedElement().ok()?;
        inspect_uia_element(uia, foreground, &element, allow_web_content)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_box<'a>() -> Facts<'a> {
        Facts { state: Some(0), role: Some(ROLE_TEXT), ..Facts::default() }
    }

    fn uia_edit<'a>() -> UiaFacts<'a> {
        UiaFacts {
            control_type: Some(UIA_EditControlTypeId),
            is_password: Some(false),
            is_enabled: Some(true),
            is_value_available: Some(true),
            is_read_only: Some(false),
            ..UiaFacts::default()
        }
    }

    #[test]
    fn recognizes_password_fields() {
        for facts in [
            Facts { state: Some(STATE_PROTECTED), ..text_box() },
            Facts { input_type: Some("password"), ..text_box() },
            Facts { password_edit: true, ..text_box() },
        ] {
            let field = classify(&facts);
            assert!(field.password && !field.safe);
        }
    }

    #[test]
    fn recognizes_number_fields() {
        for facts in [
            Facts { role: Some(ROLE_SPIN_BUTTON), input_type: Some("number"), ..text_box() },
            Facts { input_type: Some("tel"), ..text_box() },
            Facts { number_edit: true, ..text_box() },
        ] {
            let field = classify(&facts);
            assert!(field.number && !field.safe);
        }
    }

    #[test]
    fn only_changes_are_reported_to_the_window_thread() {
        assert!(should_notify(0, false, true), "became unsafe");
        assert!(should_notify(0, true, false), "became safe");
        assert!(should_notify(FLAG_MOVED, true, true), "moved to another safe field");
        assert!(should_notify(FLAG_ENTERED, false, false), "entered a password field");
        assert!(!should_notify(0, false, false), "still the same unsafe field");
        assert!(!should_notify(0, true, true), "still the same safe field");
    }

    #[test]
    fn a_quick_check_only_follows_a_full_check_when_nothing_moved() {
        let then = QuickKey { epoch: 7, foreground: 100, pages: vec![200] };
        assert!(quick_applies(&then, 0, &then.clone()));
        let focus_event = QuickKey { epoch: 8, ..then.clone() };
        assert!(!quick_applies(&then, 0, &focus_event), "a focus event or poke means a full check");
        let other_window = QuickKey { foreground: 101, ..then.clone() };
        assert!(!quick_applies(&then, 0, &other_window), "another foreground window");
        let new_page = QuickKey { pages: vec![200, 201], ..then.clone() };
        assert!(!quick_applies(&then, 0, &new_page), "the browser's page windows changed");
        assert!(quick_applies(&then, FULL_CHECK_EVERY - 2, &then));
        assert!(!quick_applies(&then, FULL_CHECK_EVERY - 1, &then), "a full check at least every N polls");
    }

    #[test]
    fn losing_safety_forgets_the_remembered_element() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let desktop = GetDesktopWindow();
            let element = client_object(desktop).expect("the desktop has an accessible object");
            QUICK.with(|q| {
                *q.borrow_mut() = Some(Quick {
                    at: QuickKey { epoch: 1, foreground: 1, pages: vec![] },
                    polls: 0,
                    container: None,
                    window: desktop,
                    child: 0,
                    element,
                    id: VARIANT::from(0i32),
                    chrome: false,
                })
            });
            not_safe();
            assert!(QUICK.with(|q| q.borrow().is_none()), "fail closed: the next check is a full one");
        }
    }

    #[test]
    fn plain_text_fields_are_safe() {
        for kind in [None, Some("text"), Some("email"), Some("search"), Some("url")] {
            let field = classify(&Facts { input_type: kind, ..text_box() });
            let retype = !matches!(kind, Some("search" | "url"));
            assert_eq!(field, Field { password: false, number: false, safe: true, retype }, "{kind:?}");
        }
    }

    #[test]
    fn a_web_page_box_found_through_the_top_window_is_not_a_browser_bar() {
        let inside = |roles: &[i32]| inside_document(roles.iter().map(|&r| Some(r)));
        // a text area in a page, as Chromium reports it through its top window
        assert!(inside(&[ROLE_GROUPING, ROLE_DOCUMENT, ROLE_WINDOW, ROLE_PANE]));
        // the address and find bars: no document before the window
        assert!(!inside(&[ROLE_GROUPING, ROLE_PANE, ROLE_WINDOW]));
        assert!(!inside(&[ROLE_PANE, ROLE_WINDOW, ROLE_DOCUMENT]));
        assert!(!inside(&[]));
    }

    #[test]
    fn boxes_that_suggest_as_you_type_are_never_retyped_on_their_own() {
        assert!(classify(&text_box()).retype);
        for facts in [
            Facts { state: Some(STATE_HASPOPUP), ..text_box() },
            Facts { input_type: Some("search"), ..text_box() },
            Facts { suggests: true, ..text_box() },
        ] {
            let field = classify(&facts);
            assert!(field.safe && !field.retype);
        }
        // a field that isn't safe is never retyped either
        assert!(!classify(&Facts { input_type: Some("password"), ..text_box() }).retype);
        let combo = classify_uia(&UiaFacts { control_type: Some(UIA_ComboBoxControlTypeId), ..uia_edit() });
        assert!(combo.safe && !combo.retype);
        assert!(classify_uia(&uia_edit()).retype);
    }

    #[test]
    fn anything_unconfirmed_is_secure() {
        for facts in [
            Facts::default(),
            Facts { state: None, ..text_box() },
            Facts { role: None, ..text_box() },
            Facts { role: Some(ROLE_CLIENT), ..text_box() },
            Facts { input_type: Some("some-future-type"), ..text_box() },
            Facts { state: None, editor: true, ..text_box() },
        ] {
            assert!(!classify(&facts).safe);
        }
    }

    #[test]
    fn a_field_is_secure_until_checked_and_after_focus_may_move() {
        assert!(!is_safe(), "nothing has been confirmed");
        let confirmed = EPOCH.load(Ordering::SeqCst);
        poke();
        assert_ne!(EPOCH.load(Ordering::SeqCst), confirmed, "an older confirmation no longer matches");
    }

    #[test]
    fn terminals_are_secure_even_as_text_boxes() {
        assert!(!classify(&Facts { terminal: true, ..text_box() }).safe);
        assert!(has_class("tag:textarea;class:foo xterm-helper-textarea;", WEB_TERMINAL_CLASS));
        assert!(!has_class("tag:textarea;class:inputarea;", WEB_TERMINAL_CLASS));
    }

    #[test]
    fn web_rich_text_editors_count_as_text_but_not_when_secure() {
        const BUTTON: i32 = 0x2B;
        let editor = |facts: Facts| classify(&Facts { role: Some(ROLE_GROUPING), editable: true, ..facts }).safe;
        assert!(editor(text_box()));
        assert!(!editor(Facts { state: Some(STATE_PROTECTED), ..text_box() }));
        assert!(!editor(Facts { terminal: true, ..text_box() }));
        assert!(!editor(Facts { state: None, ..text_box() }));
        assert!(!classify(&Facts { role: Some(BUTTON), ..text_box() }).safe, "not editable");
    }

    #[test]
    fn known_document_editors_count_as_text() {
        assert!(classify(&Facts { role: Some(ROLE_CLIENT), editor: true, ..text_box() }).safe);
        for class in ["_WwG", "EXCEL7", "EXCEL6", "EXCEL<", "paneClassDC", "OneNote::DocumentCanvas"] {
            assert!(EDITOR_CLASSES.contains(&class), "{class}");
        }
        // protected still overrides editor
        let protected_editor = classify(&Facts { state: Some(STATE_PROTECTED), role: Some(ROLE_CLIENT), editor: true, ..text_box() });
        assert!(protected_editor.password && !protected_editor.safe);
    }

    #[test]
    fn browser_container_roles_are_distinguished_from_text_inputs() {
        for role in [None, Some(ROLE_WINDOW), Some(ROLE_CLIENT), Some(ROLE_PANE), Some(ROLE_DOCUMENT), Some(ROLE_GROUPING)] {
            assert!(is_browser_container_role(role, false), "{role:?}");
        }
        assert!(!is_browser_container_role(Some(ROLE_TEXT), false));
        assert!(!is_browser_container_role(Some(ROLE_GROUPING), true));
        assert!(!is_browser_container_role(Some(0x2E), true), "editable combobox (Firefox URL bar)");
    }

    #[test]
    fn uia_classifies_text_password_number_combobox_and_fails_closed() {
        assert_eq!(classify_uia(&uia_edit()), Field { password: false, number: false, safe: true, retype: true });

        // Password, number, disabled, read-only, unknown -> never safe
        let pwd = classify_uia(&UiaFacts { is_password: Some(true), ..uia_edit() });
        assert!(pwd.password && !pwd.safe);

        let spinner = classify_uia(&UiaFacts { control_type: Some(UIA_SpinnerControlTypeId), ..uia_edit() });
        assert!(spinner.number && !spinner.safe);

        assert!(!classify_uia(&UiaFacts { is_password: None, ..uia_edit() }).safe, "fail closed on missing IsPassword");
        assert!(!classify_uia(&UiaFacts { is_enabled: None, ..uia_edit() }).safe, "fail closed on missing IsEnabled");
        assert!(!classify_uia(&UiaFacts { is_enabled: Some(false), ..uia_edit() }).safe, "disabled");
        assert!(!classify_uia(&UiaFacts { is_read_only: Some(true), ..uia_edit() }).safe, "read-only");
        assert!(!classify_uia(&UiaFacts { control_type: None, ..uia_edit() }).safe, "missing control type");

        // Editable combobox (e.g. File Explorer / address bar) vs read-only dropdown
        assert!(classify_uia(&UiaFacts { control_type: Some(UIA_ComboBoxControlTypeId), ..uia_edit() }).safe);
        assert!(
            !classify_uia(&UiaFacts { control_type: Some(UIA_ComboBoxControlTypeId), is_read_only: Some(true), ..uia_edit() }).safe
        );
        assert!(
            !classify_uia(&UiaFacts { control_type: Some(UIA_ComboBoxControlTypeId), is_value_available: Some(false), ..uia_edit() }).safe
        );

        // Document is only safe for known editor classes (never generic documents or terminals)
        assert!(!classify_uia(&UiaFacts { control_type: Some(UIA_DocumentControlTypeId), ..uia_edit() }).safe);
        assert!(classify_uia(&UiaFacts { control_type: Some(UIA_DocumentControlTypeId), win_class: "EXCEL7", ..uia_edit() }).safe);

        // Terminals are always blocked even if UIA reports Edit
        for facts in [
            UiaFacts { root_class: "CASCADIA_HOSTING_WINDOW_CLASS", ..uia_edit() },
            UiaFacts { uia_class: "TermControl", ..uia_edit() },
            UiaFacts { uia_class: "foo xterm-helper-textarea", ..uia_edit() },
        ] {
            assert!(!classify_uia(&facts).safe);
        }
    }

    #[test]
    fn uia_runtime_id_matches_chromium_ia2_unique_id() {
        assert_eq!(uia_runtime_key(&[42, 0x1234, 4, -77]), -77);
        assert_ne!(uia_runtime_key(&[42, 1, 2]), uia_runtime_key(&[42, 1, 3]));
    }

    #[test]
    fn real_windows_controls_are_classified() {
        use windows::core::w;
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let _ = LoadLibraryW(w!("msftedit.dll"));
            let instance = GetModuleHandleW(None).unwrap();
            let field_of = |class: windows::core::PCWSTR, style: i32| {
                let window = CreateWindowExW(WINDOW_EX_STYLE(0), class, None, WS_POPUP | WINDOW_STYLE(style as u32),
                    0, 0, 100, 30, None, None, instance, None).unwrap();
                let acc = client_object(window).unwrap();
                let (field, _, _) = inspect(window, &acc, &VARIANT::from(0i32), false);
                let _ = DestroyWindow(window);
                field
            };
            assert!(field_of(w!("EDIT"), 0).safe, "plain edit box");
            assert!(field_of(w!("RICHEDIT50W"), 0).safe, "rich edit box");
            let password = field_of(w!("EDIT"), ES_PASSWORD);
            assert!(password.password && !password.safe, "password box");
            let rich_password = field_of(w!("RICHEDIT50W"), ES_PASSWORD);
            assert!(rich_password.password && !rich_password.safe, "rich password box");
            let number = field_of(w!("EDIT"), ES_NUMBER);
            assert!(number.number && !number.safe, "number box");
            assert!(!field_of(w!("BUTTON"), 0).safe, "button");
            assert!(!field_of(w!("STATIC"), 0).safe, "label");
        }
    }

    #[test]
    fn real_windows_controls_are_classified_via_uia() {
        use windows::core::w;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let instance = GetModuleHandleW(None).unwrap();
            let uia_field_of = |class: windows::core::PCWSTR, style: i32| {
                let window = CreateWindowExW(WINDOW_EX_STYLE(0), class, None, WS_POPUP | WINDOW_STYLE(style as u32),
                    0, 0, 100, 30, None, None, instance, None).unwrap();
                let field = with_uia(|uia| {
                    let elem = uia.ElementFromHandle(window).ok()?;
                    inspect_uia_element(uia, window, &elem, false).map(|(f, _)| f)
                });
                let _ = DestroyWindow(window);
                field.unwrap()
            };
            assert!(uia_field_of(w!("EDIT"), 0).safe, "UIA plain edit box");
            let pwd = uia_field_of(w!("EDIT"), ES_PASSWORD);
            assert!(pwd.password && !pwd.safe, "UIA password box");
            let num = uia_field_of(w!("EDIT"), ES_NUMBER);
            assert!(num.number && !num.safe, "UIA number box");
            assert!(!uia_field_of(w!("BUTTON"), 0).safe, "UIA button");
            assert!(!uia_field_of(w!("STATIC"), 0).safe, "UIA label");
        }
    }

    #[test]
    fn reads_the_input_type() {
        assert_eq!(input_type("tag:input;text-input-type:tel;class:a"), Some("tel"));
        assert_eq!(input_type("tag:textarea"), None);
    }

    #[test]
    fn a_field_counts_as_entered_once() {
        let password = Field { password: true, number: false, safe: false, retype: false };
        assert!(entered(None, (1, 5), password));
        assert!(!entered(Some((1, 5)), (1, 5), password));
        assert!(entered(Some((1, 5)), (1, 6), password));
        assert!(!entered(None, (1, 7), Field::default()));
    }

    #[test]
    fn reentrant_with_uia_does_not_panic() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let depth = with_uia(|outer| {
                with_uia(|inner| {
                    let same = outer
                        .cast::<IUnknown>()
                        .ok()
                        .zip(inner.cast::<IUnknown>().ok())
                        .is_some_and(|(a, b)| Interface::as_raw(&a) == Interface::as_raw(&b));
                    Some(same)
                })
            });
            assert_eq!(depth, Some(true));
        }
    }

    #[test]
    fn reentrant_check_guard_rejects_nested_entry_and_fails_closed() {
        let _outer = CheckGuard::enter().expect("outer check guard");
        assert!(CheckGuard::enter().is_none(), "nested check must be rejected");
        poke();
        assert!(!is_safe(), "re-entry must leave the field unconfirmed");
    }
}

#[cfg(test)]
mod timing {
    use super::*;
    use std::time::Instant;

    /// Run with the browser or Electron app to measure in front:
    /// cargo test poll_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn poll_cost() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let fg = GetForegroundWindow();
            println!("foreground class {}", class_name(fg));
            let n = 20;
            let time = |label: &str, f: &mut dyn FnMut()| {
                let t = Instant::now();
                for _ in 0..n {
                    f();
                }
                println!("{label:28} {:>7.2} ms", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
            };
            let pages = pages_of(fg);
            println!("{} page window(s)", pages.len());
            time("pages_of", &mut || drop(pages_of(fg)));
            time("client_object(fg)", &mut || drop(client_object(fg)));
            time("focused_in(fg)", &mut || drop(focused_in(fg)));
            if let Some((e, id, _)) = focused_in(fg) {
                time("  is_focused", &mut || { let _ = is_focused(&e, &id); });
                time("  accessible2", &mut || drop(accessible2(&e)));
                time("  inspect", &mut || { let _ = inspect(fg, &e, &id, true); });
                println!("  fg focused: {}", is_focused(&e, &id));
            }
            for &p in &pages {
                time("focused_in(page)", &mut || drop(focused_in(p)));
                if let Some((e, id, _)) = focused_in(p) {
                    time("  is_focused", &mut || { let _ = is_focused(&e, &id); });
                    time("  inspect", &mut || { let _ = inspect(p, &e, &id, false); });
                    println!("  page focused: {}", is_focused(&e, &id));
                }
            }
            time("uia_focused(fg)", &mut || { let _ = uia_focused(fg, false); });
            forget_quick();
            time("full check", &mut || {
                forget_quick();
                let _ = check_focus_at_unguarded(EPOCH.load(Ordering::SeqCst));
            });
            let _ = check_focus_at_unguarded(EPOCH.load(Ordering::SeqCst));
            println!("remembered: {}", QUICK.with(|q| q.borrow().is_some()));
            time("poll (quick when it can)", &mut || {
                let _ = check_focus_at_unguarded(EPOCH.load(Ordering::SeqCst));
            });
        }
    }
}
