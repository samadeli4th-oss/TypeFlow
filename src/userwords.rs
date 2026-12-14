//! The user's own valid words, per language.
//!
//! Words get here two ways: added by hand in the Custom words window
//! (words.rs), or learned when the user undoes an automatic change to them, or
//! ignores the suggestion to change them three times.
//!
//! File: `%APPDATA%\TypeFlow\words.txt`, one `language<TAB>word` per line, with
//! a third `learned` column for learned words. Only accepted words are ever
//! written. The rejection counts stay in memory, so text whose suggestion was
//! ignored only once or twice never reaches the disk.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use crate::detect::{self, Lang};
use crate::files;
use crate::mapping::{is_persian_char, normalize_fa};

/// A word is learned the 3rd time the suggestion to change it goes unused.
pub const LEARN_AFTER: u8 = 3;
const MIN_LETTERS: usize = 2;
/// Two-letter key combinations are too often a real word in the other language.
const MIN_LEARNED_LETTERS: usize = 3;
const MAX_LETTERS: usize = 32;
/// Words being counted at once; the counts start over past this.
const MAX_TRACKED: usize = 500;
const ZWNJ: char = '\u{200c}';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub lang: Lang,
    pub word: String,
    pub learned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordError {
    Empty,
    TooShort,
    TooLong,
    WrongLanguage,
    NotAWord,
    AlreadyAdded,
}

/// (word to show, lookup key), matching how detect.rs cleans what was typed.
fn parse_word(lang: Lang, input: &str) -> Result<(String, String), WordError> {
    let word = input.trim();
    if word.is_empty() {
        return Err(WordError::Empty);
    }
    let has_persian = word.chars().any(|c| c != ZWNJ && is_persian_char(c));
    let has_latin = word.chars().any(|c| c.is_ascii_alphabetic());
    if (lang == Lang::En && has_persian) || (lang == Lang::Fa && has_latin) {
        return Err(WordError::WrongLanguage);
    }
    let (shown, key) = match lang {
        Lang::En => (word.to_string(), crate::mapping::word_key(lang, word)),
        Lang::Fa => {
            let shown = normalize_fa(word);
            let key = crate::mapping::word_key(lang, &shown);
            (shown, key)
        }
    };
    let valid = match lang {
        Lang::En => detect::is_english_word(&key),
        Lang::Fa => !key.is_empty() && key.chars().all(is_persian_char),
    };
    if !valid {
        return Err(WordError::NotAWord);
    }
    let letters = key.chars().filter(|c| c.is_alphabetic()).count();
    if letters < MIN_LETTERS {
        return Err(WordError::TooShort);
    }
    if letters > MAX_LETTERS {
        return Err(WordError::TooLong);
    }
    Ok((shown, key))
}

/// What may be learned from typed text: plain words only. Anything with digits,
/// symbols or mixed case is skipped, because it could be a password typed into
/// a field Windows doesn't report as one.
fn learnable(lang: Lang, typed: &str) -> Option<(String, String)> {
    let word = crate::mapping::trim_word(typed);
    if word.chars().skip(1).any(char::is_uppercase) {
        return None;
    }
    let (shown, key) = parse_word(lang, word).ok()?;
    let letters = key.chars().filter(|c| c.is_alphabetic()).count();
    if letters < MIN_LEARNED_LETTERS {
        return None;
    }
    Some((if lang == Lang::En { key.clone() } else { shown }, key))
}

#[derive(Default)]
pub struct UserWords {
    en: BTreeMap<String, Entry>,
    fa: BTreeMap<String, Entry>,
    rejected: HashMap<(Lang, String), u8>,
    /// Lines of the file TypeFlow doesn't understand (comments, hand edits):
    /// written back as they were, so saving never deletes them.
    other_lines: Vec<String>,
}

const HEADER: &str = "# TypeFlow custom words: language<TAB>word, then <TAB>learned for learned words";

impl UserWords {
    fn map(&self, lang: Lang) -> &BTreeMap<String, Entry> {
        match lang {
            Lang::En => &self.en,
            Lang::Fa => &self.fa,
        }
    }

    fn map_mut(&mut self, lang: Lang) -> &mut BTreeMap<String, Entry> {
        match lang {
            Lang::En => &mut self.en,
            Lang::Fa => &mut self.fa,
        }
    }

    /// Bad lines are skipped, so the file can be edited by hand.
    fn parse(text: &str) -> UserWords {
        let mut words = UserWords::default();
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim_end_matches('\r');
            if line == HEADER || line.trim().is_empty() {
                continue;
            }
            let mut columns = line.split('\t');
            let lang = match columns.next().map(str::trim) {
                Some("en") => Some(Lang::En),
                Some("fa") => Some(Lang::Fa),
                _ => None,
            };
            let parsed = lang.and_then(|lang| Some((lang, columns.next().map(|w| parse_word(lang, w))?.ok()?)));
            let Some((lang, (word, key))) = parsed else {
                words.other_lines.push(line.to_string());
                continue;
            };
            let learned = columns.next().is_some_and(|c| c.trim() == "learned");
            words.map_mut(lang).insert(key, Entry { lang, word, learned });
        }
        words
    }

    fn to_text(&self) -> String {
        let mut text = format!("{HEADER}\n");
        for line in &self.other_lines {
            text.push_str(line);
            text.push('\n');
        }
        for entry in self.en.values().chain(self.fa.values()) {
            let lang = if entry.lang == Lang::En { "en" } else { "fa" };
            let suffix = if entry.learned { "\tlearned" } else { "" };
            text.push_str(&format!("{lang}\t{}{suffix}\n", entry.word));
        }
        text
    }

    /// What was on disk, with this list's words on top (they're newer).
    fn merge_under(&mut self, on_disk: UserWords) {
        let mut merged = on_disk;
        merged.rejected = std::mem::take(&mut self.rejected);
        merged.en.append(&mut self.en);
        merged.fa.append(&mut self.fa);
        *self = merged;
    }

    fn add(&mut self, lang: Lang, input: &str) -> Result<String, WordError> {
        let (word, key) = parse_word(lang, input)?;
        if self.map(lang).get(&key).is_some_and(|e| !e.learned) {
            return Err(WordError::AlreadyAdded);
        }
        self.rejected.remove(&(lang, key.clone()));
        self.map_mut(lang).insert(key, Entry { lang, word: word.clone(), learned: false });
        Ok(word)
    }

    fn remove(&mut self, lang: Lang, word: &str) -> bool {
        let Ok((_, key)) = parse_word(lang, word) else { return false };
        self.rejected.remove(&(lang, key.clone()));
        self.map_mut(lang).remove(&key).is_some()
    }

    /// Makes the word valid at once. True if it wasn't yet.
    fn learn(&mut self, lang: Lang, typed: &str) -> bool {
        let Some((word, key)) = learnable(lang, typed) else { return false };
        if self.map(lang).contains_key(&key) {
            return false;
        }
        self.rejected.remove(&(lang, key.clone()));
        self.map_mut(lang).insert(key, Entry { lang, word, learned: true });
        true
    }

    /// Counts one rejection. True when this one made the word valid.
    fn reject(&mut self, lang: Lang, typed: &str) -> bool {
        let Some((_, key)) = learnable(lang, typed) else { return false };
        if self.map(lang).contains_key(&key) {
            return false;
        }
        if self.rejected.len() >= MAX_TRACKED {
            self.rejected.clear();
        }
        let count = self.rejected.entry((lang, key)).or_insert(0);
        *count += 1;
        *count >= LEARN_AFTER && self.learn(lang, typed)
    }

    /// The suggestion was right after all: start counting from zero.
    fn accepted(&mut self, lang: Lang, typed: &str) {
        if let Some((_, key)) = learnable(lang, typed) {
            self.rejected.remove(&(lang, key));
        }
    }
}

// ----------------------------------------------------------------- the list ---
// Only the main thread decides on words, so the list lives there.

thread_local! {
    static WORDS: RefCell<UserWords> = RefCell::new(UserWords::default());
    /// The file exists but couldn't be read: saving would overwrite it with
    /// only what's in memory, so `save` reads it again first.
    static UNREAD: Cell<bool> = const { Cell::new(false) };
}

/// `key` as cleaned by detect.rs.
/// The custom words list would take `word`: spelling only flags words that
/// "Add to dictionary" can then add.
pub fn can_add(lang: Lang, word: &str) -> bool {
    parse_word(lang, word).is_ok()
}

pub fn contains(lang: Lang, key: &str) -> bool {
    !key.is_empty() && WORDS.with(|w| w.borrow().map(lang).contains_key(key))
}

pub fn entries() -> Vec<Entry> {
    WORDS.with(|w| {
        let w = w.borrow();
        w.en.values().chain(w.fa.values()).cloned().collect()
    })
}

pub fn count() -> usize {
    WORDS.with(|w| {
        let w = w.borrow();
        w.en.len() + w.fa.len()
    })
}

pub fn add(lang: Lang, input: &str) -> Result<String, WordError> {
    WORDS.with(|w| w.borrow_mut().add(lang, input))
}

pub fn remove(lang: Lang, word: &str) -> bool {
    WORDS.with(|w| w.borrow_mut().remove(lang, word))
}

pub fn learn(lang: Lang, typed: &str) -> bool {
    WORDS.with(|w| w.borrow_mut().learn(lang, typed))
}

pub fn reject(lang: Lang, typed: &str) -> bool {
    WORDS.with(|w| w.borrow_mut().reject(lang, typed))
}

pub fn accepted(lang: Lang, typed: &str) {
    WORDS.with(|w| w.borrow_mut().accepted(lang, typed));
}

/// Learning was turned off: drop every count.
pub fn forget_rejections() {
    WORDS.with(|w| w.borrow_mut().rejected.clear());
}

#[cfg(not(test))]
fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("TypeFlow").join("words.txt"))
}

/// Tests never touch the real list in %APPDATA%; each test thread has its own.
#[cfg(test)]
fn path() -> Option<PathBuf> {
    let thread = format!("{:?}", std::thread::current().id()).replace(|c: char| !c.is_ascii_alphanumeric(), "");
    Some(std::env::temp_dir().join(format!("typeflow-test-{}-{thread}", std::process::id())).join("words.txt"))
}

pub fn load() {
    let Some(file) = path() else { return };
    match files::read_text(&file) {
        Ok(text) => {
            let words = text.map(|t| UserWords::parse(&t)).unwrap_or_default();
            WORDS.with(|w| *w.borrow_mut() = words);
            UNREAD.with(|u| u.set(false));
        }
        Err(e) => {
            eprintln!("could not read {}: {e}", file.display());
            UNREAD.with(|u| u.set(true));
        }
    }
}

/// Writes the list, swapping the new file in whole. If the file couldn't be
/// read at start-up, it is read again first and merged, so a list that was
/// only locked for a moment is never replaced by an empty one; if it still
/// can't be read, nothing is written.
pub fn save() -> bool {
    let Some(file) = path() else { return false };
    if UNREAD.with(Cell::get) {
        match files::read_text(&file) {
            Ok(text) => {
                let on_disk = text.map(|t| UserWords::parse(&t)).unwrap_or_default();
                WORDS.with(|w| w.borrow_mut().merge_under(on_disk));
                UNREAD.with(|u| u.set(false));
            }
            Err(e) => {
                eprintln!("not saving {}: it couldn't be read ({e})", file.display());
                return false;
            }
        }
    }
    let text = WORDS.with(|w| w.borrow().to_text());
    let saved = files::write_atomic(&file, &text);
    if let Err(e) = &saved {
        eprintln!("could not save {}: {e}", file.display());
    }
    saved.is_ok()
}

#[cfg(test)]
pub fn clear_for_test() {
    WORDS.with(|w| *w.borrow_mut() = UserWords::default());
    UNREAD.with(|u| u.set(false));
}

/// How many words have a rejection count.
#[cfg(test)]
pub fn rejections_for_test() -> usize {
    WORDS.with(|w| w.borrow().rejected.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_words_are_checked_against_the_chosen_language() {
        let mut w = UserWords::default();
        assert_eq!(w.add(Lang::En, "  Marmonix "), Ok("Marmonix".to_string()));
        assert!(w.en.contains_key("marmonix"));
        assert_eq!(w.add(Lang::En, "marmonix"), Err(WordError::AlreadyAdded));
        assert_eq!(w.add(Lang::En, "سلام"), Err(WordError::WrongLanguage));
        assert_eq!(w.add(Lang::Fa, "hello"), Err(WordError::WrongLanguage));
        assert_eq!(w.add(Lang::En, "two words"), Err(WordError::NotAWord));
        assert_eq!(w.add(Lang::En, "abc123"), Err(WordError::NotAWord));
        assert_eq!(w.add(Lang::En, "a"), Err(WordError::TooShort));
        assert_eq!(w.add(Lang::En, "   "), Err(WordError::Empty));
        assert_eq!(w.add(Lang::En, &"a".repeat(33)), Err(WordError::TooLong));
    }

    #[test]
    fn persian_words_match_with_or_without_a_half_space() {
        let mut w = UserWords::default();
        w.add(Lang::Fa, "می\u{200c}خوامش").unwrap();
        assert!(w.fa.contains_key("میخوامش"));
        assert_eq!(w.add(Lang::Fa, "میخوامش"), Err(WordError::AlreadyAdded));
        w.add(Lang::Fa, "كتابش").unwrap(); // Arabic kaf
        assert!(w.fa.contains_key("کتابش"));
    }

    #[test]
    fn learned_on_the_third_rejection() {
        let mut w = UserWords::default();
        for _ in 1..LEARN_AFTER {
            assert!(!w.reject(Lang::En, "marmonix"));
        }
        assert!(!w.en.contains_key("marmonix"));
        assert!(w.reject(Lang::En, "marmonix"));
        assert!(w.en["marmonix"].learned);
        assert!(!w.reject(Lang::En, "marmonix"), "already known");
        assert!(w.rejected.is_empty());
    }

    #[test]
    fn an_undone_word_is_learned_at_once() {
        let mut w = UserWords::default();
        w.reject(Lang::En, "marmonix");
        assert!(w.learn(Lang::En, "Marmonix,"));
        assert!(w.en["marmonix"].learned && w.rejected.is_empty());
        assert!(!w.learn(Lang::En, "marmonix"), "already known");
        for typed in ["Hunter2", "p@ssword", "hUnTeR", "ab"] {
            assert!(!w.learn(Lang::En, typed), "{typed}");
        }
        assert_eq!(w.en.len(), 1);
    }

    #[test]
    fn accepting_the_suggestion_restarts_the_count() {
        let mut w = UserWords::default();
        for _ in 1..LEARN_AFTER {
            w.reject(Lang::En, "sghl");
        }
        w.accepted(Lang::En, "sghl");
        assert!(!w.reject(Lang::En, "sghl"));
        assert!(!w.en.contains_key("sghl"));
    }

    #[test]
    fn password_like_text_is_never_learned() {
        let mut w = UserWords::default();
        for typed in ["Hunter2", "p@ssword", "hUnTeR", "abc123", "ab", "pass word"] {
            for _ in 0..LEARN_AFTER {
                assert!(!w.reject(Lang::En, typed), "{typed}");
            }
        }
        assert!(w.en.is_empty() && w.rejected.is_empty());
    }

    #[test]
    fn punctuation_and_a_capital_first_letter_count_as_the_same_word() {
        let mut w = UserWords::default();
        for typed in ["marmonix,", "Marmonix", "(marmonix", "marmonix."] {
            w.reject(Lang::En, typed);
        }
        assert_eq!(w.en["marmonix"].word, "marmonix");
    }

    #[test]
    fn a_learned_word_is_stored_under_the_key_the_layout_check_looks_up() {
        for (lang, typed) in [
            (Lang::En, ".foozle"),
            (Lang::En, "(foozle)"),
            (Lang::En, "foozle'"),
            (Lang::En, "\"foozle!\""),
            (Lang::Fa, "«کتابک»"),
            (Lang::Fa, "کتابک؟"),
        ] {
            let (_, key) = learnable(lang, typed).unwrap_or_else(|| panic!("{typed} is learnable"));
            assert_eq!(key, detect::lookup_key(lang, typed), "{typed}");
        }
    }

    #[test]
    fn file_round_trip_keeps_language_and_origin() {
        let mut w = UserWords::default();
        w.add(Lang::En, "Marmonix").unwrap();
        w.add(Lang::Fa, "تهران\u{200c}پارس").unwrap();
        for _ in 0..LEARN_AFTER {
            w.reject(Lang::En, "typeflow");
        }
        let back = UserWords::parse(&w.to_text());
        assert_eq!(back.en, w.en);
        assert_eq!(back.fa, w.fa);
        assert!(back.rejected.is_empty());
    }

    #[test]
    fn rejection_counts_are_not_written_to_the_file() {
        let mut w = UserWords::default();
        w.reject(Lang::En, "almostsecret");
        assert!(!w.to_text().contains("almostsecret"));
    }

    #[test]
    fn tolerates_hand_edits() {
        let w = UserWords::parse("\u{feff}# note\nen\tgood\nxx\tbad\nen\tnot valid\nfa\thello\nen\n");
        assert_eq!(w.en.len(), 1);
        assert!(w.fa.is_empty());
        // lines it can't use are written back, not dropped
        let text = w.to_text();
        for line in ["# note", "xx\tbad", "en\tnot valid", "fa\thello", "en"] {
            assert!(text.lines().any(|l| l == line), "{line:?} kept");
        }
        assert_eq!(UserWords::parse(&text).to_text(), text, "saving twice changes nothing");
    }

    #[test]
    fn an_unreadable_list_is_never_saved_over() {
        clear_for_test();
        let file = path().unwrap();
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(&file);
        std::fs::create_dir_all(&file).unwrap(); // a folder in its place can't be read
        load();
        add(Lang::En, "marmonix").unwrap();
        assert!(!save(), "nothing is written while the file can't be read");
        assert!(file.is_dir());

        // readable again: what's on disk is kept and the new word added
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, "en\tzorblat\n# mine\n").unwrap();
        assert!(save());
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("en\tzorblat") && text.contains("en\tmarmonix") && text.contains("# mine"));
        let _ = std::fs::remove_file(&file);
        clear_for_test();
    }

    #[test]
    fn removing_a_word_also_clears_its_count() {
        let mut w = UserWords::default();
        w.add(Lang::En, "marmonix").unwrap();
        assert!(w.remove(Lang::En, "Marmonix"));
        assert!(!w.remove(Lang::En, "marmonix"));
        w.reject(Lang::En, "marmonix");
        w.remove(Lang::En, "marmonix");
        assert!(w.rejected.is_empty());
    }
}
