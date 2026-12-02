// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python text I/O: `open()` in text mode, codecs and `sys.stdout`/`sys.stderr` encoding.
//!
//! CPython 3.11 on Windows (no UTF-8 mode) uses the ANSI code page for `open()` without
//! `encoding=` and for redirected standard streams, translates `\n` to `\r\n` on write,
//! and reads with universal newlines. Redirected stdout uses `errors="surrogateescape"`
//! (an unencodable character raises `UnicodeEncodeError`), stderr `"backslashreplace"`
//! (decision D1). The locale encoding is fixed to cp1252 on Windows (en-US lab nodes,
//! the oracle's code page) and UTF-8 elsewhere; other ANSI code pages are UNVERIFIED.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::Path;

use crate::py_exception::{OsApi, PyException, ToPyException, io_error_class};

/// A text codec CPACT can meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Cp1252,
}

impl Encoding {
    /// The codec name Python prints in `UnicodeError` messages.
    #[must_use]
    pub fn error_name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Cp1252 => "charmap",
        }
    }

    /// `encoding=` argument as written in Python (`"utf-8"`, `"cp1252"`).
    #[must_use]
    pub fn from_python_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().replace('_', "-").as_str() {
            "utf-8" | "utf8" | "u8" => Some(Self::Utf8),
            "cp1252" | "windows-1252" => Some(Self::Cp1252),
            _ => None,
        }
    }
}

/// `locale.getpreferredencoding(False)`: the encoding of `open()` without `encoding=`.
#[must_use]
pub fn locale_encoding() -> Encoding {
    if cfg!(windows) { Encoding::Cp1252 } else { Encoding::Utf8 }
}

/// What Python does with a character the codec cannot encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeErrors {
    /// Raise `UnicodeEncodeError` (`"strict"`; also `"surrogateescape"` for non-surrogates).
    Strict,
    /// `\xNN`, `\uNNNN`, `\UNNNNNNNN` (`"backslashreplace"`).
    BackslashReplace,
}

/// Python's `UnicodeDecodeError`; `Display` equals `str(err)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.message())]
pub struct UnicodeDecodeError {
    pub encoding: Encoding,
    pub bytes: Vec<u8>,
    pub start: usize,
    pub end: usize,
    pub reason: &'static str,
}

impl UnicodeDecodeError {
    fn message(&self) -> String {
        let name = self.encoding.error_name();
        let first = self.bytes.get(self.start).copied().unwrap_or(0);
        if self.end == self.start.saturating_add(1) {
            format!("'{name}' codec can't decode byte 0x{first:02x} in position {}: {}", self.start, self.reason)
        } else {
            format!(
                "'{name}' codec can't decode bytes in position {}-{}: {}",
                self.start,
                self.end.saturating_sub(1),
                self.reason
            )
        }
    }
}

/// Python's `UnicodeEncodeError`; `Display` equals `str(err)`. Positions are code points.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.message())]
pub struct UnicodeEncodeError {
    pub encoding: Encoding,
    pub first_char: char,
    pub start: usize,
    pub end: usize,
}

impl UnicodeEncodeError {
    fn message(&self) -> String {
        let name = self.encoding.error_name();
        if self.end == self.start.saturating_add(1) {
            format!(
                "'{name}' codec can't encode character '{}' in position {}: character maps to <undefined>",
                escape_char(self.first_char),
                self.start
            )
        } else {
            format!(
                "'{name}' codec can't encode characters in position {}-{}: character maps to <undefined>",
                self.start,
                self.end.saturating_sub(1)
            )
        }
    }
}

/// Errors from Python-style file operations; `Display` mirrors the Python exception text.
#[derive(Debug, thiserror::Error)]
pub enum TextIoError {
    #[error(transparent)]
    Decode(#[from] UnicodeDecodeError),
    #[error(transparent)]
    Encode(#[from] UnicodeEncodeError),
    /// An `OSError` raised by a file call. `Display` is `str(e)` exactly as CPython builds
    /// it: `[Errno 2] No such file or directory: 'path'` for `open()` (C runtime,
    /// `filename` = the path as passed), `[Errno N] <strerror>` for `read()`/`write()` on
    /// an open file (`filename` = `None`), `[WinError N] ...: 'path'` for `api` =
    /// [`OsApi::Win32`] calls (`os.stat` behind `Path.exists()`).
    #[error("{}", os_error_text(.error, .filename, .api))]
    Io { error: std::io::Error, filename: Option<String>, api: OsApi },
}

/// `str(OSError)` of a failed file call.
fn os_error_text(error: &std::io::Error, filename: &Option<String>, api: &OsApi) -> String {
    PyException::from_io(error, filename.as_deref(), *api).message
}

impl TextIoError {
    /// The `OSError` CPython raises for `error` from a call through `api` on `filename`
    /// (`e.filename`; `None` for calls on an open file).
    #[must_use]
    pub fn os(error: std::io::Error, filename: Option<&str>, api: OsApi) -> Self {
        Self::Io { error, filename: filename.map(str::to_owned), api }
    }

    /// The `OSError` of `open(path, ...)` (C runtime, `e.filename == path`).
    #[must_use]
    pub fn open_error(error: std::io::Error, path: &str) -> Self {
        Self::os(error, Some(path), OsApi::Crt)
    }

    /// The `OSError` of `read()`/`write()`/`close()` on an open file (C runtime, no
    /// file name).
    #[must_use]
    pub fn file_error(error: std::io::Error) -> Self {
        Self::os(error, None, OsApi::Crt)
    }

    /// `type(e).__name__` (`FileNotFoundError`, `PermissionError`, `UnicodeDecodeError`, ...).
    #[must_use]
    pub fn python_type(&self) -> &'static str {
        match self {
            Self::Decode(_) => "UnicodeDecodeError",
            Self::Encode(_) => "UnicodeEncodeError",
            Self::Io { error, api, .. } => io_error_class(error, *api),
        }
    }
}

fn escape_char(c: char) -> String {
    let cp = u32::from(c);
    if cp <= 0xff {
        format!("\\x{cp:02x}")
    } else if cp <= 0xffff {
        format!("\\u{cp:04x}")
    } else {
        format!("\\U{cp:08x}")
    }
}

/// cp1252 bytes 0x80..=0x9F; `None` = undefined in Python's codec.
const CP1252_HIGH: [Option<char>; 32] = [
    Some('\u{20ac}'), None, Some('\u{201a}'), Some('\u{0192}'), Some('\u{201e}'), Some('\u{2026}'),
    Some('\u{2020}'), Some('\u{2021}'), Some('\u{02c6}'), Some('\u{2030}'), Some('\u{0160}'), Some('\u{2039}'),
    Some('\u{0152}'), None, Some('\u{017d}'), None, None, Some('\u{2018}'),
    Some('\u{2019}'), Some('\u{201c}'), Some('\u{201d}'), Some('\u{2022}'), Some('\u{2013}'), Some('\u{2014}'),
    Some('\u{02dc}'), Some('\u{2122}'), Some('\u{0161}'), Some('\u{203a}'), Some('\u{0153}'), None,
    Some('\u{017e}'), Some('\u{0178}'),
];

fn cp1252_decode_byte(b: u8) -> Option<char> {
    match b {
        0x80..=0x9f => CP1252_HIGH.get(usize::from(b.wrapping_sub(0x80))).copied().flatten(),
        _ => Some(char::from(b)),
    }
}

fn cp1252_encode_char(c: char) -> Option<u8> {
    let cp = u32::from(c);
    if cp < 0x80 || (0xa0..=0xff).contains(&cp) {
        return u8::try_from(cp).ok();
    }
    CP1252_HIGH
        .iter()
        .position(|&m| m == Some(c))
        .and_then(|i| u8::try_from(i).ok())
        .map(|i| i.wrapping_add(0x80))
}

/// `bytes.decode(encoding)` (strict).
///
/// # Errors
/// The first undecodable sequence, as Python reports it.
pub fn decode(bytes: &[u8], encoding: Encoding) -> Result<String, UnicodeDecodeError> {
    match encoding {
        Encoding::Utf8 => match std::str::from_utf8(bytes) {
            Ok(s) => Ok(s.to_owned()),
            Err(e) => {
                let start = e.valid_up_to();
                let lead = bytes.get(start).copied().unwrap_or(0);
                let (end, reason) = match e.error_len() {
                    Some(n) if (0xc2..=0xf4).contains(&lead) => (start.saturating_add(n), "invalid continuation byte"),
                    Some(n) => (start.saturating_add(n), "invalid start byte"),
                    None => (bytes.len(), "unexpected end of data"),
                };
                Err(UnicodeDecodeError { encoding, bytes: bytes.to_vec(), start, end, reason })
            }
        },
        Encoding::Cp1252 => {
            let mut out = String::with_capacity(bytes.len());
            for (i, &b) in bytes.iter().enumerate() {
                match cp1252_decode_byte(b) {
                    Some(c) => out.push(c),
                    None => {
                        return Err(UnicodeDecodeError {
                            encoding,
                            bytes: bytes.to_vec(),
                            start: i,
                            end: i.saturating_add(1),
                            reason: "character maps to <undefined>",
                        });
                    }
                }
            }
            Ok(out)
        }
    }
}

/// `str.encode(encoding, errors)`.
///
/// # Errors
/// With [`EncodeErrors::Strict`], the first run of unencodable characters.
pub fn encode(text: &str, encoding: Encoding, errors: EncodeErrors) -> Result<Vec<u8>, UnicodeEncodeError> {
    if encoding == Encoding::Utf8 {
        return Ok(text.as_bytes().to_vec());
    }
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars().enumerate().peekable();
    while let Some((i, c)) = chars.next() {
        if let Some(b) = cp1252_encode_char(c) {
            out.push(b);
            continue;
        }
        match errors {
            EncodeErrors::BackslashReplace => out.extend_from_slice(escape_char(c).as_bytes()),
            EncodeErrors::Strict => {
                let mut end = i.saturating_add(1);
                while chars.next_if(|&(_, n)| cp1252_encode_char(n).is_none()).is_some() {
                    end = end.saturating_add(1);
                }
                return Err(UnicodeEncodeError { encoding, first_char: c, start: i, end });
            }
        }
    }
    Ok(out)
}

/// Universal-newline input translation (`\r\n` and `\r` → `\n`).
#[must_use]
pub fn universal_newlines(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Text-mode output translation (`\n` → `os.linesep`).
#[must_use]
pub fn to_os_newlines(text: &str) -> Cow<'_, str> {
    if cfg!(windows) && text.contains('\n') {
        Cow::Owned(text.replace('\n', "\r\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// `open(path, "r")` / `open(path, "rb")`: the opened file.
///
/// # Errors
/// The `OSError` of `open()` (C runtime; `str(e)` ends in `: 'path'`).
pub fn open_read(path: &str) -> Result<std::fs::File, TextIoError> {
    let file = std::fs::File::open(Path::new(path)).map_err(|e| TextIoError::open_error(e, path))?;
    // `FileIO.__init__` rejects directories after a successful POSIX `open()` (EISDIR,
    // with the file name); on Windows opening a directory already fails (EACCES).
    #[cfg(unix)]
    if file.metadata().is_ok_and(|m| m.is_dir()) {
        const EISDIR: i32 = 21;
        return Err(TextIoError::open_error(std::io::Error::from_raw_os_error(EISDIR), path));
    }
    Ok(file)
}

/// `f.read()` of an opened file's raw bytes.
///
/// # Errors
/// The `OSError` of `read()` (C runtime, no file name).
pub fn read_all(file: &mut std::fs::File) -> Result<Vec<u8>, TextIoError> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(TextIoError::file_error)?;
    Ok(bytes)
}

/// `open(path, "rb").read()`: [`open_read`] then [`read_all`].
///
/// # Errors
/// The `OSError` of `open()` (with the file name) or of `read()` (without).
pub fn read_bytes(path: &str) -> Result<Vec<u8>, TextIoError> {
    read_all(&mut open_read(path)?)
}

/// `open(path, "r", encoding=...).read()`; `None` = locale encoding. `path` is the
/// `open()` argument (`str(Path(...))` for a `Path`), shown in the `OSError` text.
///
/// # Errors
/// I/O errors and `UnicodeDecodeError` as Python raises them.
pub fn read_text(path: &str, encoding: Option<Encoding>) -> Result<String, TextIoError> {
    let bytes = read_bytes(path)?;
    let text = decode(&bytes, encoding.unwrap_or_else(locale_encoding))?;
    Ok(universal_newlines(&text).into_owned())
}

/// `open(path, "w" | "a", encoding=...).write(text)`; `None` = locale encoding. `path`
/// is the `open()` argument, shown in the `OSError` text.
///
/// Python encodes chunk by chunk, so a strict encode error can leave earlier output in
/// the file; this writes nothing on error (callers that rely on partial files must
/// write in the same chunks Python did).
///
/// # Errors
/// I/O errors and `UnicodeEncodeError` as Python raises them.
pub fn write_text(path: &str, text: &str, encoding: Option<Encoding>, append: bool) -> Result<(), TextIoError> {
    use std::io::Write as _;
    let bytes = encode(&to_os_newlines(text), encoding.unwrap_or_else(locale_encoding), EncodeErrors::Strict)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .append(append)
        .truncate(!append)
        .open(Path::new(path))
        .map_err(|e| TextIoError::open_error(e, path))?;
    file.write_all(&bytes).map_err(TextIoError::file_error)?;
    Ok(())
}

/// A standard stream as CPython 3.11 configures it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdStream {
    Stdout,
    Stderr,
}

/// Bytes Python writes for `text` on a redirected (non-console) standard stream.
/// On a console Windows Python writes UTF-16 (any character works); write the `str`
/// directly instead of calling this.
///
/// # Errors
/// Redirected stdout raises `UnicodeEncodeError` for unencodable characters (D1).
pub fn encode_for_redirected_stream(text: &str, stream: StdStream) -> Result<Vec<u8>, UnicodeEncodeError> {
    let errors = match stream {
        StdStream::Stdout => EncodeErrors::Strict,
        StdStream::Stderr => EncodeErrors::BackslashReplace,
    };
    encode(&to_os_newlines(text), locale_encoding(), errors)
}

/// `"{:02x}"`-style hex dump helper used in diagnostics (`bytes.hex()`).
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

// ---------------------------------------------------------------------------------------
// Chunked text reading and the Python exceptions of text I/O (consolidation pass 2: moved
// from `cpact_schema::pycompat` and `cpact_utils::scenario_parser`).
// ---------------------------------------------------------------------------------------

/// `io.TextIOWrapper._CHUNK_SIZE` (bytes per `read1()` of the buffered file).
pub const CHUNK_SIZE: usize = 8192;

impl ToPyException for UnicodeDecodeError {
    fn to_py_exception(&self) -> PyException {
        PyException::builtin("UnicodeDecodeError", self.to_string())
    }
}

impl ToPyException for UnicodeEncodeError {
    fn to_py_exception(&self) -> PyException {
        PyException::builtin("UnicodeEncodeError", self.to_string())
    }
}

impl ToPyException for TextIoError {
    fn to_py_exception(&self) -> PyException {
        match self {
            Self::Io { error, filename, api } => PyException::from_io(error, filename.as_deref(), *api),
            Self::Encode(enc) => enc.to_py_exception(),
            Self::Decode(dec) => dec.to_py_exception(),
        }
    }
}

/// The bytes of a text file decoded as `TextIOWrapper` decodes them: [`CHUNK_SIZE`]-byte
/// chunks through an incremental decoder (an incomplete UTF-8 sequence at a chunk end is
/// carried into the next chunk), so a `UnicodeDecodeError`'s object and positions are
/// those of the failing chunk. Returns the text (no newline translation) or the error
/// with the index of the chunk that failed.
///
/// # Errors
/// The first `UnicodeDecodeError` and the index of its chunk.
pub fn decode_text_stream(bytes: &[u8], encoding: Encoding) -> Result<String, (UnicodeDecodeError, usize)> {
    let mut out = String::with_capacity(bytes.len());
    let mut carry: Vec<u8> = Vec::new();
    let chunks: Vec<&[u8]> = bytes.chunks(CHUNK_SIZE).collect();
    let last = chunks.len().saturating_sub(1);
    for (index, chunk) in chunks.iter().enumerate() {
        let mut input = std::mem::take(&mut carry);
        input.extend_from_slice(chunk);
        match decode(&input, encoding) {
            Ok(text) => out.push_str(&text),
            Err(err) if index < last && encoding == Encoding::Utf8 && err.reason == "unexpected end of data" => {
                // Incomplete sequence at the end of a non-final chunk: decode the rest later.
                let head = input.get(..err.start).unwrap_or_default();
                out.push_str(&String::from_utf8_lossy(head));
                carry = input.get(err.start..).unwrap_or_default().to_vec();
            }
            Err(err) => return Err((err, index)),
        }
    }
    if !carry.is_empty() {
        // Unreachable: the final chunk is decoded with `final=True` above.
        return Err((
            UnicodeDecodeError { encoding, bytes: carry.clone(), start: 0, end: carry.len(), reason: "unexpected end of data" },
            last,
        ));
    }
    Ok(out)
}

/// `open(path, "r", encoding=...)` read through a stream reader (PyYAML/ruamel `Reader`):
/// the decoded text with universal newlines. A decode error in a chunk after the first
/// is raised while the reader handles `IndexError` (`Reader.peek`), so it carries that
/// context.
///
/// # Errors
/// The `OSError` of `open()`/`read()` (C runtime); `UnicodeDecodeError`.
pub fn read_text_for_reader(path: &str, encoding: Encoding) -> Result<String, PyException> {
    let bytes = read_bytes(path).map_err(|e| e.to_py_exception())?;
    decode_for_reader(&bytes, encoding)
}

/// The bytes of an opened text file as a stream reader (PyYAML/ruamel `Reader`) gets
/// them: [`decode_text_stream`] plus universal newlines; a decode error in a chunk after
/// the first carries the `IndexError` context of `Reader.peek`.
///
/// # Errors
/// `UnicodeDecodeError`.
pub fn decode_for_reader(bytes: &[u8], encoding: Encoding) -> Result<String, PyException> {
    match decode_text_stream(bytes, encoding) {
        Ok(text) => Ok(universal_newlines(&text).into_owned()),
        Err((err, 0)) => Err(err.to_py_exception()),
        Err((err, _)) => {
            Err(err.to_py_exception().with_context(PyException::builtin("IndexError", "string index out of range")))
        }
    }
}

/// `open(path, "r", encoding=...).read()` (whole file decoded at once) with universal
/// newlines, as `json.load(f)` reads it.
///
/// # Errors
/// The `OSError` of `open()`/`read()` (C runtime); `UnicodeDecodeError`.
pub fn read_text_whole(path: &str, encoding: Encoding) -> Result<String, PyException> {
    let bytes = read_bytes(path).map_err(|e| e.to_py_exception())?;
    let text = decode(&bytes, encoding).map_err(|e| e.to_py_exception())?;
    Ok(universal_newlines(&text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_decoding() {
        let mut bytes = vec![b'a'; CHUNK_SIZE - 1];
        bytes.extend_from_slice("\u{2713}".as_bytes());
        bytes.extend_from_slice(b"\n# \xff");
        let (err, chunk) = decode_text_stream(&bytes, Encoding::Utf8).unwrap_err();
        assert_eq!((err.start, chunk), (6, 1));
        let ok = decode_text_stream("x\u{2713}".repeat(5000).as_bytes(), Encoding::Utf8).unwrap();
        assert_eq!(ok, "x\u{2713}".repeat(5000));
    }

    // Expected strings are CPython 3.11 `str(exc)` output.
    #[test]
    fn utf8_decode_errors_match_python() {
        let err = |b: &[u8]| decode(b, Encoding::Utf8).unwrap_err().to_string();
        assert_eq!(err(b"\xff"), "'utf-8' codec can't decode byte 0xff in position 0: invalid start byte");
        assert_eq!(err(b"a\xe2\x28\xa1"), "'utf-8' codec can't decode byte 0xe2 in position 1: invalid continuation byte");
        assert_eq!(err(b"\xe2\x82\x28"), "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte");
        assert_eq!(err(b"ab\xe2\x82"), "'utf-8' codec can't decode bytes in position 2-3: unexpected end of data");
        assert_eq!(err(b"\xed\xa0\x80"), "'utf-8' codec can't decode byte 0xed in position 0: invalid continuation byte");
    }

    #[test]
    fn cp1252_matches_python() {
        assert_eq!(decode(b"a\x80\xe9", Encoding::Cp1252).unwrap(), "a\u{20ac}\u{e9}");
        assert_eq!(
            decode(b"a\x81b", Encoding::Cp1252).unwrap_err().to_string(),
            "'charmap' codec can't decode byte 0x81 in position 1: character maps to <undefined>"
        );
        assert_eq!(
            encode("a\u{1f4c1}b", Encoding::Cp1252, EncodeErrors::Strict).unwrap_err().to_string(),
            "'charmap' codec can't encode character '\\U0001f4c1' in position 1: character maps to <undefined>"
        );
        assert_eq!(
            encode("a\u{1f4c1}\u{2705}b\u{100}", Encoding::Cp1252, EncodeErrors::Strict).unwrap_err().to_string(),
            "'charmap' codec can't encode characters in position 1-2: character maps to <undefined>"
        );
        // Raw stderr bytes captured from the oracle: sys.stderr.write('a\U0001f4c1\xe9\u20ac\x81\x9d\u0100b\n')
        let want: &[u8] = &[
            97, 92, 85, 48, 48, 48, 49, 102, 52, 99, 49, 233, 128, 92, 120, 56, 49, 92, 120, 57, 100, 92, 117, 48,
            49, 48, 48, 98,
        ];
        let got = encode("a\u{1f4c1}\u{e9}\u{20ac}\u{81}\u{9d}\u{100}b", Encoding::Cp1252, EncodeErrors::BackslashReplace).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn newline_translation() {
        assert_eq!(universal_newlines("a\r\nb\rc\n"), "a\nb\nc\n");
        if cfg!(windows) {
            assert_eq!(to_os_newlines("a\nb"), "a\r\nb");
        }
        assert_eq!(Encoding::from_python_name("UTF_8"), Some(Encoding::Utf8));
        assert_eq!(hex(&[0, 255]), "00ff");
    }

    #[test]
    fn io_error_displays_python_oserror_text() {
        // CPython 3.11: open("missing/x") -> "[Errno 2] No such file or directory: 'missing/x'"
        let missing = std::env::temp_dir().join("cpact_py_io_no_such_dir").join("x.txt");
        let missing = missing.to_string_lossy().into_owned();
        let err = read_text(&missing, None).unwrap_err();
        assert!(matches!(err, TextIoError::Io { .. }));
        assert_eq!(err.python_type(), "FileNotFoundError");
        assert_eq!(err.to_string(), format!("[Errno 2] No such file or directory: {}", crate::py_fmt::str_repr(&missing)));
        assert_eq!(err.to_py_exception().final_line(), format!("FileNotFoundError: {err}"));
        let err = write_text(&missing, "x", None, false).unwrap_err();
        assert_eq!(err.to_string(), format!("[Errno 2] No such file or directory: {}", crate::py_fmt::str_repr(&missing)));
        let other = TextIoError::file_error(std::io::Error::other("custom"));
        assert_eq!(other.to_string(), "custom");
        if cfg!(windows) {
            // Oracle: open(<a directory>) -> PermissionError: [Errno 13] Permission denied: '<dir>';
            // with a trailing backslash -> FileNotFoundError: [Errno 2] ...: '<dir>\\'.
            let dir = std::env::temp_dir().to_string_lossy().trim_end_matches('\\').to_owned();
            let err = read_text(&dir, None).unwrap_err();
            assert_eq!(err.python_type(), "PermissionError");
            assert_eq!(err.to_string(), format!("[Errno 13] Permission denied: {}", crate::py_fmt::str_repr(&dir)));
            let slash = format!("{dir}\\");
            let err = read_text(&slash, None).unwrap_err();
            assert_eq!(err.python_type(), "FileNotFoundError");
            assert_eq!(err.to_string(), format!("[Errno 2] No such file or directory: {}", crate::py_fmt::str_repr(&slash)));
        }
    }

    #[test]
    fn cp1252_round_trips_every_defined_byte() {
        for b in 0..=255_u8 {
            if let Some(c) = cp1252_decode_byte(b) {
                assert_eq!(cp1252_encode_char(c), Some(b), "byte {b:#x}");
            }
        }
    }
}
