// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Character reader. Python reference: `yaml/reader.py` (PyYAML), `ruamel/yaml/reader.py`.
//!
//! For a file stream, both libraries read 4096 characters per `stream.read()` and
//! check printability per chunk, so a bad character is reported only when the scanner
//! first needs a character from that chunk; this reader replays that chunking exactly.

use super::Flavor;
use super::error::{Mark, R, Raw};

/// `stream.read(size)` default in both readers.
const CHUNK: usize = 4096;

/// Python reference: yaml/reader.py Reader.NON_PRINTABLE.
fn is_printable(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{7e}' | '\u{85}' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

pub(crate) struct Reader {
    chars: Vec<char>,
    flavor: Flavor,
    /// `self.index` (== global offset of the next character).
    pub index: usize,
    pub line: usize,
    pub column: usize,
    /// Characters decoded into `self.buffer` so far.
    buffer_end: usize,
    /// Characters read from the stream so far.
    stream_pos: usize,
    /// Characters read but not yet moved into the buffer (`len(self.raw_buffer)`).
    raw_len: usize,
    eof: bool,
    /// `raw_buffer is None`: the '\0' sentinel has been appended.
    finished: bool,
}

impl Reader {
    /// `Reader(stream)`: `file_mode` selects a file object (chunked reads, marks
    /// without snippets) over a `str`.
    pub fn new(chars: Vec<char>, file_mode: bool, flavor: Flavor) -> R<Self> {
        let mut r = Self {
            chars,
            flavor,
            index: 0,
            line: 0,
            column: 0,
            buffer_end: 0,
            stream_pos: 0,
            raw_len: 0,
            eof: true,
            finished: true,
        };
        if file_mode {
            r.eof = false;
            r.finished = false;
            // determine_encoding(): read until at least two characters or EOF.
            let mut first = true;
            while !r.eof && (first || r.raw_len < 2) {
                first = false;
                r.update_raw();
            }
            r.update(1)?;
        } else {
            r.check_printable(0, r.chars.len())?;
            r.buffer_end = r.chars.len();
        }
        Ok(r)
    }

    fn check_printable(&self, from: usize, to: usize) -> R<()> {
        let slice = self.chars.get(from..to).unwrap_or(&[]);
        if let Some(off) = slice.iter().position(|c| !is_printable(*c)) {
            let ch = slice.get(off).copied().unwrap_or('\0');
            return Err(Raw::Reader { position: from.saturating_add(off), character: u32::from(ch) });
        }
        Ok(())
    }

    fn update_raw(&mut self) {
        let n = CHUNK.min(self.chars.len().saturating_sub(self.stream_pos));
        self.stream_pos = self.stream_pos.saturating_add(n);
        self.raw_len = self.raw_len.saturating_add(n);
        if n == 0 {
            self.eof = true;
        }
    }

    /// `len(self.buffer) - self.pointer`.
    fn avail(&self) -> usize {
        self.buffer_end.saturating_sub(self.index).saturating_add(usize::from(self.finished))
    }

    fn update(&mut self, length: usize) -> R<()> {
        if self.finished {
            return Ok(());
        }
        while self.buffer_end.saturating_sub(self.index) < length {
            if !self.eof {
                self.update_raw();
            }
            let to = self.buffer_end.saturating_add(self.raw_len);
            self.check_printable(self.buffer_end, to)?;
            self.buffer_end = to;
            self.raw_len = 0;
            if self.eof {
                self.finished = true;
                break;
            }
        }
        Ok(())
    }

    fn at(&self, i: usize) -> Option<char> {
        if i < self.buffer_end {
            self.chars.get(i).copied()
        } else if self.finished && i == self.buffer_end {
            Some('\0')
        } else {
            None
        }
    }

    /// `peek(index)`.
    pub fn peek(&mut self, i: usize) -> R<char> {
        let at = self.index.saturating_add(i);
        if let Some(c) = self.at(at) {
            return Ok(c);
        }
        self.update(i.saturating_add(1))?;
        // Python would raise IndexError past the sentinel; the scanner never asks.
        Ok(self.at(at).unwrap_or('\0'))
    }

    /// `prefix(length)` (may include the '\0' sentinel, like Python's slice).
    pub fn prefix(&mut self, length: usize) -> R<String> {
        if length >= self.avail() {
            self.update(length)?;
        }
        let mut s = String::new();
        for k in 0..length {
            match self.at(self.index.saturating_add(k)) {
                Some(c) => s.push(c),
                None => break,
            }
        }
        Ok(s)
    }

    /// `forward(length)`.
    pub fn forward(&mut self, length: usize) -> R<()> {
        if length.saturating_add(1) >= self.avail() {
            self.update(length.saturating_add(1))?;
        }
        for _ in 0..length {
            let Some(ch) = self.at(self.index) else { break };
            self.index = self.index.saturating_add(1);
            let next = self.at(self.index).unwrap_or('\0');
            let is_break = match self.flavor {
                Flavor::PyYaml => matches!(ch, '\n' | '\u{85}' | '\u{2028}' | '\u{2029}'),
                Flavor::Ruamel => ch == '\n',
            } || (ch == '\r' && next != '\n');
            if is_break {
                self.line = self.line.saturating_add(1);
                self.column = 0;
            } else if ch != '\u{feff}' {
                self.column = self.column.saturating_add(1);
            }
        }
        Ok(())
    }

    pub fn mark(&self) -> Mark {
        Mark { index: self.index, line: self.line, column: self.column }
    }
}
