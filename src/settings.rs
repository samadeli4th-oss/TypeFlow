//! Settings saved between runs, and the "Start with Windows" registry entry.
//!
//! File: `%APPDATA%\TypeFlow\settings.ini`, plain `key=value` lines:
//!
//! ```text
//! enabled=true
//! auto_fix=false
//! start_with_windows=true
//! autocorrect_en=false
//! autocorrect_fa=false
//! autocorrect_auto=false
//! field_action=english
//! learn_words=false
//! accept_keys=Tab, Right Ctrl
//! sound_layout=default
//! sound_auto_fix=default
//! sound_auto_correct=default
//! sound_typo=default
//! sound_field=default
//! ```
//!
//! Unknown keys and bad values are ignored (the default is used), so the file
//! can be edited by hand.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::files;

/// What happens when a password or number field gets focus while the keyboard
/// isn't English.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldAction {
    /// Play the sound and switch the keyboard to English.
    English = 0,
    /// Only play the sound.
    Notify = 1,
    /// Do nothing.
    Disable = 2,
}

impl FieldAction {
    fn parse(value: &str) -> Option<FieldAction> {
        match value.to_ascii_lowercase().as_str() {
            "english" => Some(FieldAction::English),
            "notify" => Some(FieldAction::Notify),
            "disable" => Some(FieldAction::Disable),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            FieldAction::English => "english",
            FieldAction::Notify => "notify",
            FieldAction::Disable => "disable",
        }
    }
}

/// Which category of notification sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundKind {
    /// Wrong-layout hint.
    Layout,
    /// Layout converted automatically (auto-fix).
    AutoFix,
    /// Typo suggestion list.
    Typo,
    /// Typo corrected automatically (auto-correct when sure).
    AutoCorrect,
    /// Entering a password or number field with a non-English keyboard.
    Field,
}

impl SoundKind {
    pub const ALL: [SoundKind; 5] =
        [SoundKind::Layout, SoundKind::AutoFix, SoundKind::Typo, SoundKind::AutoCorrect, SoundKind::Field];
}

/// What sound to play for a category: silent, the built-in WAV, or a user file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SoundChoice {
    None,
    #[default]
    Default,
    Custom(String),
}

impl SoundChoice {
    pub fn parse(value: &str) -> SoundChoice {
        let trimmed = value.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "" | "none" | "off" | "false" | "0" => SoundChoice::None,
            "default" | "builtin" => SoundChoice::Default,
            _ => SoundChoice::Custom(trimmed.to_string()),
        }
    }

    pub fn to_value(&self) -> &str {
        match self {
            SoundChoice::None => "none",
            SoundChoice::Default => "default",
            SoundChoice::Custom(path) => path.as_str(),
        }
    }

    /// Short file name for display when a custom file is chosen.
    pub fn file_name(&self) -> Option<&str> {
        match self {
            SoundChoice::Custom(path) => Path::new(path).file_name().and_then(|s| s.to_str()).or(Some(path.as_str())),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SoundSettings {
    pub layout: SoundChoice,
    pub auto_fix: SoundChoice,
    pub typo: SoundChoice,
    pub auto_correct: SoundChoice,
    pub field: SoundChoice,
}

impl SoundSettings {
    pub fn get(&self, kind: SoundKind) -> &SoundChoice {
        match kind {
            SoundKind::Layout => &self.layout,
            SoundKind::AutoFix => &self.auto_fix,
            SoundKind::Typo => &self.typo,
            SoundKind::AutoCorrect => &self.auto_correct,
            SoundKind::Field => &self.field,
        }
    }

    pub fn set(&mut self, kind: SoundKind, choice: SoundChoice) {
        match kind {
            SoundKind::Layout => self.layout = choice,
            SoundKind::AutoFix => self.auto_fix = choice,
            SoundKind::Typo => self.typo = choice,
            SoundKind::AutoCorrect => self.auto_correct = choice,
            SoundKind::Field => self.field = choice,
        }
    }
}

/// A key or key combination that inserts a TypeFlow suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AcceptKey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u32,
}

impl AcceptKey {
    pub const fn key(vk: u32) -> Self {
        AcceptKey { ctrl: false, alt: false, shift: false, win: false, vk }
    }

    pub fn is_modifier_vk(vk: u32) -> bool {
        matches!(vk, 0xA0..=0xA5)
    }

    pub fn is_modifier_tap(self) -> bool {
        Self::is_modifier_vk(self.vk) && !self.ctrl && !self.alt && !self.shift && !self.win
    }

    pub fn validate(self) -> Result<(), &'static str> {
        if self.is_modifier_tap() {
            return Ok(());
        }
        if Self::is_modifier_vk(self.vk) || matches!(self.vk, 0x10..=0x12 | 0x5B | 0x5C) {
            return Err("Press a key with that modifier, or tap a single Ctrl/Shift/Alt key");
        }
        if self.vk == 0x1B && !(self.ctrl || self.alt || self.shift || self.win) {
            return Err("Esc is reserved for dismissing suggestions");
        }
        if matches!(self.vk, 0x08 | 0x2E | 0x25..=0x28) && !(self.ctrl || self.alt || self.shift || self.win) {
            return Err("That key is used for typing or navigating suggestions");
        }
        if matches!(self.vk, 0x20 | 0x30..=0x39 | 0x41..=0x5A | 0xBA..=0xC0 | 0xDB..=0xDE)
            && !(self.ctrl || self.alt || self.win)
        {
            return Err("Add Ctrl or Alt for a typing key, or pick a non-typing key");
        }
        if self.is_editing_shortcut() {
            return Err("That key is used for editing text");
        }
        Ok(())
    }

    /// Enter, and Ctrl+A/C/V/X/Y/Z (with or without Shift): while a popup is
    /// open an accept key is swallowed, which would lose a paste, a new line or an undo.
    fn is_editing_shortcut(self) -> bool {
        let plain = !(self.ctrl || self.alt || self.shift || self.win);
        let ctrl_only = self.ctrl && !self.alt && !self.win;
        (self.vk == 0x0D && plain) || (ctrl_only && matches!(self.vk, 0x41 | 0x43 | 0x56 | 0x58 | 0x59 | 0x5A))
    }

    pub fn label(self) -> String {
        if self.is_modifier_tap() {
            return modifier_tap_label(self.vk).unwrap_or("Unknown").to_string();
        }
        let mut parts: Vec<&str> = Vec::with_capacity(5);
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
        let key_name = vk_label(self.vk);
        if parts.is_empty() {
            key_name
        } else {
            format!("{}+{}", parts.join("+"), key_name)
        }
    }

    pub fn parse(text: &str) -> Option<AcceptKey> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(vk) = parse_modifier_tap(trimmed) {
            return Some(AcceptKey::key(vk));
        }
        let mut parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        let key_part = parts.pop()?;
        let vk = parse_vk(key_part)?;
        let mut ak = AcceptKey::key(vk);
        for part in parts {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ak.ctrl = true,
                "alt" => ak.alt = true,
                "shift" => ak.shift = true,
                "win" | "super" => ak.win = true,
                _ => return None,
            }
        }
        ak.validate().ok().map(|()| ak)
    }
}

fn modifier_tap_label(vk: u32) -> Option<&'static str> {
    match vk {
        0xA0 => Some("Left Shift"),
        0xA1 => Some("Right Shift"),
        0xA2 => Some("Left Ctrl"),
        0xA3 => Some("Right Ctrl"),
        0xA4 => Some("Left Alt"),
        0xA5 => Some("Right Alt"),
        _ => None,
    }
}

fn parse_modifier_tap(text: &str) -> Option<u32> {
    match text.to_ascii_lowercase().as_str() {
        "left shift" | "lshift" => Some(0xA0),
        "right shift" | "rshift" => Some(0xA1),
        "left ctrl" | "lctrl" | "left control" => Some(0xA2),
        "right ctrl" | "rctrl" | "right control" => Some(0xA3),
        "left alt" | "lalt" => Some(0xA4),
        "right alt" | "ralt" => Some(0xA5),
        _ => None,
    }
}

fn vk_label(vk: u32) -> String {
    match vk {
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x13 => "Pause".into(),
        0x14 => "CapsLock".into(),
        0x1B => "Esc".into(),
        0x20 => "Space".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x30..=0x39 | 0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x5D => "Apps".into(),
        0x60..=0x69 => format!("Numpad{}", vk - 0x60),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0xBA => ";".into(),
        0xBB => "=".into(),
        // not "," : accept keys are saved as a comma-separated list
        0xBC => "Comma".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        _ => format!("VK_{vk:02X}"),
    }
}

fn parse_vk(text: &str) -> Option<u32> {
    let lower = text.trim().to_ascii_lowercase();
    let vk = match lower.as_str() {
        "backspace" | "bs" => 0x08,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "pause" => 0x13,
        "capslock" => 0x14,
        "esc" | "escape" => 0x1B,
        "space" => 0x20,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "apps" | "menu" => 0x5D,
        ";" => 0xBA,
        "=" => 0xBB,
        "," | "comma" => 0xBC,
        "-" => 0xBD,
        "." => 0xBE,
        "/" => 0xBF,
        "`" => 0xC0,
        "[" => 0xDB,
        "\\" => 0xDC,
        "]" => 0xDD,
        "'" => 0xDE,
        _ => {
            if lower.len() == 1 {
                let b = lower.as_bytes()[0];
                if b.is_ascii_digit() {
                    return Some(b as u32);
                }
                if b.is_ascii_lowercase() {
                    return Some((b - b'a' + b'A') as u32);
                }
                return None;
            }
            if let Some(n) = lower.strip_prefix("numpad").and_then(|s| s.parse::<u32>().ok()) {
                return (n <= 9).then_some(0x60 + n);
            }
            if let Some(n) = lower.strip_prefix('f').and_then(|s| s.parse::<u32>().ok()) {
                return (1..=24).contains(&n).then_some(0x6F + n);
            }
            if let Some(hex) = lower.strip_prefix("vk_") {
                return u32::from_str_radix(hex, 16).ok().filter(|&v| (1..=254).contains(&v));
            }
            return None;
        }
    };
    Some(vk)
}

pub fn default_accept_keys() -> Vec<AcceptKey> {
    vec![AcceptKey::key(0x09), AcceptKey::key(0xA3)]
}

fn parse_accept_keys(value: &str) -> Vec<AcceptKey> {
    let mut keys = Vec::new();
    for token in value.split(',') {
        if let Some(k) = AcceptKey::parse(token) {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
    }
    keys
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub auto_fix: bool,
    pub start_with_windows: bool,
    /// Auto-correct for English text.
    pub autocorrect_en: bool,
    /// Auto-correct for Persian text.
    pub autocorrect_fa: bool,
    /// Apply the top typo suggestion without asking when its confidence is
    /// over 95%.
    pub autocorrect_auto: bool,
    /// Password and number fields.
    pub field_action: FieldAction,
    /// Treat a word as valid when its auto-fix is undone, or its suggestion went unused 3 times.
    pub learn_words: bool,
    /// Keys or key combinations that accept a suggestion popup.
    pub accept_keys: Vec<AcceptKey>,
    /// Per-category sound selection (none, built-in default, or custom .wav).
    pub sounds: SoundSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: true,
            auto_fix: false,
            start_with_windows: true,
            autocorrect_en: false,
            autocorrect_fa: false,
            autocorrect_auto: false,
            field_action: FieldAction::English,
            learn_words: false,
            accept_keys: default_accept_keys(),
            sounds: SoundSettings::default(),
        }
    }
}

impl Settings {
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        let mut legacy_sound: Option<bool> = None;
        let (mut has_layout, mut has_auto_fix, mut has_typo, mut has_auto_correct) = (false, false, false, false);

        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            match key.trim() {
                "field_action" => {
                    if let Some(action) = FieldAction::parse(value.trim()) {
                        s.field_action = action;
                    }
                    continue;
                }
                "learn_words" => {
                    // handled below as bool
                }
                "accept_keys" => {
                    s.accept_keys = parse_accept_keys(value);
                    continue;
                }
                "sound_layout" => {
                    s.sounds.layout = SoundChoice::parse(value);
                    has_layout = true;
                    continue;
                }
                "sound_auto_fix" => {
                    s.sounds.auto_fix = SoundChoice::parse(value);
                    has_auto_fix = true;
                    continue;
                }
                "sound_typo" => {
                    s.sounds.typo = SoundChoice::parse(value);
                    has_typo = true;
                    continue;
                }
                "sound_auto_correct" => {
                    s.sounds.auto_correct = SoundChoice::parse(value);
                    has_auto_correct = true;
                    continue;
                }
                "sound_field" => {
                    s.sounds.field = SoundChoice::parse(value);
                    continue;
                }
                _ => {}
            }
            let value = match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => true,
                "false" | "0" | "no" | "off" => false,
                _ => continue,
            };
            match key.trim() {
                "enabled" => s.enabled = value,
                "auto_fix" => s.auto_fix = value,
                "sound" => legacy_sound = Some(value),
                "start_with_windows" => s.start_with_windows = value,
                "autocorrect_en" => s.autocorrect_en = value,
                "autocorrect_fa" => s.autocorrect_fa = value,
                "autocorrect_auto" => s.autocorrect_auto = value,
                "learn_words" => s.learn_words = value,
                _ => {}
            }
        }
        // Migrate old `sound=false` files (which muted layout & typo sounds).
        if legacy_sound == Some(false) {
            if !has_layout {
                s.sounds.layout = SoundChoice::None;
            }
            if !has_auto_fix {
                s.sounds.auto_fix = SoundChoice::None;
            }
            if !has_typo {
                s.sounds.typo = SoundChoice::None;
            }
            if !has_auto_correct {
                s.sounds.auto_correct = SoundChoice::None;
            }
        }
        s
    }

    pub fn to_text(&self) -> String {
        let accept_keys = self.accept_keys.iter().map(|k| k.label()).collect::<Vec<_>>().join(", ");
        format!(
            "# TypeFlow settings (also changed from the TypeFlow window and tray menu)\n\
             enabled={}\nauto_fix={}\nstart_with_windows={}\n\
             autocorrect_en={}\nautocorrect_fa={}\nautocorrect_auto={}\nfield_action={}\nlearn_words={}\n\
             accept_keys={}\n\
             sound_layout={}\nsound_auto_fix={}\nsound_typo={}\nsound_auto_correct={}\nsound_field={}\n",
            self.enabled,
            self.auto_fix,
            self.start_with_windows,
            self.autocorrect_en,
            self.autocorrect_fa,
            self.autocorrect_auto,
            self.field_action.name(),
            self.learn_words,
            accept_keys,
            self.sounds.layout.to_value(),
            self.sounds.auto_fix.to_value(),
            self.sounds.typo.to_value(),
            self.sounds.auto_correct.to_value(),
            self.sounds.field.to_value(),
        )
    }
}

#[cfg(not(test))]
fn settings_file(app_folder: &str) -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join(app_folder).join("settings.ini"))
}

/// Tests never touch the real settings in %APPDATA%.
#[cfg(test)]
fn settings_file(app_folder: &str) -> Option<PathBuf> {
    Some(std::env::temp_dir().join(format!("typeflow-test-{}", std::process::id())).join(app_folder).join("settings.ini"))
}

fn path() -> Option<PathBuf> {
    settings_file("TypeFlow")
}

/// Folders the app saved settings in under its earlier names, newest first.
const OLD_FOLDERS: [&str; 2] = ["Smart Keyboard", "layout-hint"];

/// Loads the saved settings. With no file yet, takes over the settings saved
/// under one of the app's old names, else uses the defaults.
pub fn load() -> Settings {
    let read = |p: PathBuf| files::read_text(&p).ok().flatten();
    let Some(file) = path() else { return Settings::default() };
    match files::read_text(&file) {
        Ok(Some(text)) => Settings::parse(&text),
        Ok(None) => OLD_FOLDERS
            .iter()
            .find_map(|f| settings_file(f).and_then(read))
            .map(|text| Settings::parse(&text))
            .unwrap_or_default(),
        Err(e) => {
            // The defaults are used for now, but they mustn't act as if they
            // were the user's choice (see `loaded`), and the file is backed up
            // before it is first replaced.
            eprintln!("could not read {}: {e}", file.display());
            LOAD_FAILED.store(true, Ordering::Relaxed);
            Settings::default()
        }
    }
}

/// Whether `load` read the user's settings (or found none). False when the
/// file exists but couldn't be read: then the defaults in use are a guess,
/// and settings with side effects outside TypeFlow (Start with Windows) are
/// left as they are.
pub fn loaded() -> bool {
    !LOAD_FAILED.load(Ordering::Relaxed)
}

static LOAD_FAILED: AtomicBool = AtomicBool::new(false);

pub fn save(settings: &Settings) {
    let Some(p) = path() else { return };
    if LOAD_FAILED.swap(false, Ordering::Relaxed) {
        files::back_up(&p);
    }
    if let Err(e) = files::write_atomic(&p, &settings.to_text()) {
        eprintln!("could not save {}: {e}", p.display());
    }
}

/// Writes the settings file only if it does not exist yet.
pub fn ensure_saved(settings: &Settings) {
    if loaded() && path().is_some_and(|p| !p.exists()) {
        save(settings);
    }
}

// ------------------------------------------------------- start with Windows ---
#[cfg(windows)]
pub mod autostart {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::*;

    const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    const VALUE: PCWSTR = w!("TypeFlow");
    /// Entries written under the app's old names.
    const OLD_VALUES: [PCWSTR; 2] = [w!("Smart Keyboard"), w!("layout-hint")];

    unsafe fn matches_run_value(expected: &[u16]) -> bool {
        let mut size = (expected.len() * 2) as u32;
        let mut buf = vec![0u16; expected.len()];
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        );
        status == ERROR_SUCCESS && size as usize == expected.len() * 2 && buf == expected
    }

    /// Adds or removes `HKCU\...\Run\TypeFlow`. When adding, it points at the
    /// exe that is running now, so moving the exe and starting it once fixes
    /// the entry. Any entry from an old name is removed.
    pub fn set(on: bool) {
        unsafe {
            for old in OLD_VALUES {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, old);
            }
            if on {
                let Ok(exe) = std::env::current_exe() else { return };
                let command: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain([0]).collect();
                if matches_run_value(&command) {
                    return;
                }
                let _ = RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    RUN_KEY,
                    VALUE,
                    REG_SZ.0,
                    Some(command.as_ptr() as *const _),
                    (command.len() * 2) as u32,
                );
            } else {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_empty() {
        assert_eq!(Settings::parse(""), Settings::default());
        assert!(Settings::default().start_with_windows);
    }

    #[test]
    fn round_trip() {
        let s = Settings {
            enabled: false,
            auto_fix: true,
            start_with_windows: false,
            autocorrect_en: true,
            autocorrect_fa: false,
            autocorrect_auto: true,
            field_action: FieldAction::Notify,
            learn_words: true,
            accept_keys: vec![
                AcceptKey::key(0x09),
                AcceptKey::key(0xA3),
                AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 },
                AcceptKey { ctrl: true, alt: false, shift: true, win: false, vk: 0x4A },
                AcceptKey::key(0x71),
            ],
            sounds: SoundSettings {
                layout: SoundChoice::Custom(r"C:\My Sounds\ding.wav".into()),
                auto_fix: SoundChoice::Custom(r"C:\My Sounds\swap.wav".into()),
                typo: SoundChoice::None,
                auto_correct: SoundChoice::Custom(r"C:\My Sounds\fixed.wav".into()),
                field: SoundChoice::Default,
            },
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
    }

    #[test]
    fn field_action_has_three_states_and_a_safe_default() {
        assert_eq!(Settings::default().field_action, FieldAction::English);
        for (text, want) in [("english", FieldAction::English), ("Notify", FieldAction::Notify), ("disable", FieldAction::Disable)] {
            assert_eq!(Settings::parse(&format!("field_action={text}\n")).field_action, want);
        }
        assert_eq!(Settings::parse("field_action=maybe\n").field_action, FieldAction::English);
    }

    #[test]
    fn autocorrect_is_set_per_language_and_off_for_old_files() {
        let old = Settings::parse("enabled=true\nauto_fix=false\nsound=true\nstart_with_windows=true\n");
        assert!(!old.autocorrect_en && !old.autocorrect_fa);
        let fa_only = Settings::parse("autocorrect_fa=true\n");
        assert!(!fa_only.autocorrect_en && fa_only.autocorrect_fa);
    }

    #[test]
    fn auto_correct_when_sure_is_off_unless_turned_on() {
        assert!(!Settings::default().autocorrect_auto);
        assert!(!Settings::parse("autocorrect_en=true\n").autocorrect_auto);
        assert!(Settings::parse("autocorrect_auto=true\n").autocorrect_auto);
        assert_eq!(Settings::default().sounds.auto_correct, SoundChoice::Default);
    }

    #[test]
    fn learning_is_off_unless_turned_on() {
        assert!(!Settings::default().learn_words);
        assert!(!Settings::parse("enabled=true\n").learn_words);
        assert!(Settings::parse("learn_words=true\n").learn_words);
    }

    #[test]
    fn per_category_sounds_and_legacy_sound_migration() {
        let legacy_off = Settings::parse("sound=false\n");
        assert_eq!(legacy_off.sounds.layout, SoundChoice::None);
        assert_eq!(legacy_off.sounds.auto_fix, SoundChoice::None);
        assert_eq!(legacy_off.sounds.typo, SoundChoice::None);
        assert_eq!(legacy_off.sounds.auto_correct, SoundChoice::None);
        assert_eq!(legacy_off.sounds.field, SoundChoice::Default);

        // Explicit per-category keys win over legacy `sound=false`.
        let mixed = Settings::parse("sound=false\nsound_layout=C:\\chime.wav\nsound_auto_fix=default\nsound_field=none\n");
        assert_eq!(mixed.sounds.layout, SoundChoice::Custom("C:\\chime.wav".into()));
        assert_eq!(mixed.sounds.auto_fix, SoundChoice::Default);
        assert_eq!(mixed.sounds.typo, SoundChoice::None);
        assert_eq!(mixed.sounds.field, SoundChoice::None);
    }

    #[test]
    fn tolerates_hand_edits() {
        let s = Settings::parse("# comment\n sound = off \nauto_fix=maybe\nunknown=true\nenabled=0\n");
        assert_eq!(
            s,
            Settings {
                enabled: false,
                sounds: SoundSettings {
                    layout: SoundChoice::None,
                    auto_fix: SoundChoice::None,
                    typo: SoundChoice::None,
                    auto_correct: SoundChoice::None,
                    field: SoundChoice::Default,
                },
                ..Settings::default()
            }
        );
    }

    #[test]
    fn accept_keys_parse_format_validate_and_dedup() {
        assert_eq!(Settings::default().accept_keys, default_accept_keys());
        assert_eq!(AcceptKey::key(0x09).label(), "Tab");
        assert_eq!(AcceptKey::key(0xA3).label(), "Right Ctrl");
        assert_eq!(
            AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 }.label(),
            "Ctrl+Space"
        );

        assert_eq!(AcceptKey::parse("ctrl + space"), Some(AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 }));
        assert_eq!(AcceptKey::parse("rctrl"), Some(AcceptKey::key(0xA3)));
        assert_eq!(AcceptKey::parse("Left Ctrl"), Some(AcceptKey::key(0xA2)));
        assert_eq!(AcceptKey::parse("a"), None);
        assert_eq!(AcceptKey::parse("Esc"), None);
        assert_eq!(AcceptKey::parse("Space"), None);
        assert_eq!(AcceptKey::parse("Left"), None);

        // Missing key preserves defaults; explicit empty key clears them.
        assert_eq!(Settings::parse("enabled=true\n").accept_keys, default_accept_keys());
        assert!(Settings::parse("accept_keys=\n").accept_keys.is_empty());

        let parsed = Settings::parse("accept_keys=Tab, Ctrl+Space, tab, Right Ctrl, Alt+Enter, F2, bad_key\n");
        assert_eq!(
            parsed.accept_keys,
            vec![
                AcceptKey::key(0x09),
                AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0x20 },
                AcceptKey::key(0xA3),
                AcceptKey { ctrl: false, alt: true, shift: false, win: false, vk: 0x0D },
                AcceptKey::key(0x71),
            ]
        );
    }

    #[test]
    fn a_comma_key_survives_saving() {
        let ctrl_comma = AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk: 0xBC };
        assert_eq!(ctrl_comma.label(), "Ctrl+Comma");
        let saved = Settings { accept_keys: vec![ctrl_comma, AcceptKey::key(0x09)], ..Settings::default() };
        assert_eq!(Settings::parse(&saved.to_text()).accept_keys, saved.accept_keys);
        assert_eq!(AcceptKey::parse("Ctrl+,"), Some(ctrl_comma), "the old spelling still reads");
    }

    #[test]
    fn editing_shortcuts_are_refused_as_accept_keys() {
        let ctrl = |vk| AcceptKey { ctrl: true, alt: false, shift: false, win: false, vk };
        for vk in [0x41, 0x43, 0x56, 0x58, 0x59, 0x5A] {
            assert!(ctrl(vk).validate().is_err(), "Ctrl+{}", vk as u8 as char);
            assert!(AcceptKey { shift: true, ..ctrl(vk) }.validate().is_err());
        }
        assert!(AcceptKey::key(0x0D).validate().is_err(), "Enter");
        assert!(AcceptKey { alt: true, ..AcceptKey::key(0x0D) }.validate().is_ok(), "Alt+Enter");
        assert!(ctrl(0x42).validate().is_ok(), "Ctrl+B");
        assert!(AcceptKey { alt: true, ..ctrl(0x56) }.validate().is_ok(), "Ctrl+Alt+V");
    }
}
