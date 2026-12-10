//! Reading and writing TypeFlow's own small text files (settings.ini,
//! words.txt) so that a failed read never looks like an empty file and a
//! failed write never leaves a truncated one.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The file's text, `Ok(None)` when it doesn't exist. Any other failure is an
/// error, never an empty file: the caller must not save over a file it
/// couldn't read. A file that's briefly locked (antivirus, a sync client at
/// sign-in) is retried for a moment. UTF-8 (with or without BOM) and UTF-16
/// (as some editors save) are read.
pub fn read_text(path: &Path) -> io::Result<Option<String>> {
    let mut tries = 0;
    let bytes = loop {
        match std::fs::read(path) {
            Ok(bytes) => break bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                tries += 1;
                if tries >= 5 || path.is_dir() {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    };
    decode(&bytes).map(Some)
}

fn decode(bytes: &[u8]) -> io::Result<String> {
    let utf16 = |be: bool| {
        let (pairs, _) = bytes[2..].as_chunks::<2>();
        let units: Vec<u16> =
            pairs.iter().map(|&pair| if be { u16::from_be_bytes(pair) } else { u16::from_le_bytes(pair) }).collect();
        String::from_utf16(&units).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    };
    match bytes {
        [0xFF, 0xFE, ..] => utf16(false),
        [0xFE, 0xFF, ..] => utf16(true),
        [0xEF, 0xBB, 0xBF, rest @ ..] => {
            String::from_utf8(rest.to_vec()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        _ => String::from_utf8(bytes.to_vec()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// Writes `text` to a temporary file, flushes it to disk, then swaps it in:
/// a crash or power loss leaves either the old file or the new one.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = with_suffix(path, ".tmp");
    let written = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })()
    .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Copies a file TypeFlow couldn't read to `<name>.bak` before it gets
/// replaced, so a hand-edited or damaged file isn't lost. Keeps an existing backup.
pub fn back_up(path: &Path) {
    let backup = with_suffix(path, ".bak");
    if path.is_file() && !backup.exists() {
        let _ = std::fs::copy(path, backup);
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("typeflow-files-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_file_is_none_but_an_unreadable_one_is_an_error() {
        let d = dir("missing");
        assert!(read_text(&d.join("nope.txt")).unwrap().is_none());
        // a folder in its place can't be read
        assert!(read_text(&d).is_err());
    }

    #[test]
    fn reads_utf8_with_bom_and_utf16() {
        let d = dir("encodings");
        let file = d.join("a.txt");
        std::fs::write(&file, b"\xEF\xBB\xBFen\tword\n").unwrap();
        assert_eq!(read_text(&file).unwrap().unwrap(), "en\tword\n");
        let mut le = vec![0xFF, 0xFE];
        le.extend("fa\tسلام\n".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&file, le).unwrap();
        assert_eq!(read_text(&file).unwrap().unwrap(), "fa\tسلام\n");
        std::fs::write(&file, b"\xFF\x00bad").unwrap();
        assert!(read_text(&file).is_err(), "invalid UTF-8 is an error, not an empty file");
    }

    #[test]
    fn writes_replace_the_file_whole() {
        let d = dir("write");
        let file = d.join("sub").join("b.txt");
        write_atomic(&file, "one").unwrap();
        write_atomic(&file, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        assert!(!with_suffix(&file, ".tmp").exists());
        back_up(&file);
        write_atomic(&file, "three").unwrap();
        back_up(&file);
        assert_eq!(std::fs::read_to_string(with_suffix(&file, ".bak")).unwrap(), "two", "an existing backup is kept");
    }
}
