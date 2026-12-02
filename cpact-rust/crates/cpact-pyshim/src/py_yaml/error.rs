// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `YamlError` (the public error) and the internal, not-yet-rendered error form.
//!
//! Python reference: `yaml/error.py` (PyYAML 6.0.3), `ruamel/yaml/error.py` (0.19.1),
//! `yaml/reader.py::ReaderError`, `ruamel/yaml/reader.py::ReaderError`.

use super::Flavor;
use std::fmt::Write as _;

/// The Python exception class a load failure corresponds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum YamlErrorKind {
    /// `yaml.reader.ReaderError` / `ruamel.yaml.reader.ReaderError`.
    ReaderError,
    /// `ScannerError`.
    ScannerError,
    /// `ParserError`.
    ParserError,
    /// `ComposerError`.
    ComposerError,
    /// `ConstructorError`.
    ConstructorError,
    /// `ruamel.yaml.constructor.DuplicateKeyError` (duplicate `<<` merge keys).
    DuplicateKeyError,
    /// A bare `KeyError` escaping the constructor (e.g. `!!bool maybe`).
    KeyError,
    /// A bare `ValueError` (e.g. `2024-13-01` → `month must be in 1..12`).
    ValueError,
    /// A bare `TypeError` (e.g. unhashable ruamel key contents).
    TypeError,
    /// A bare `AttributeError` (e.g. `!!timestamp foo` under PyYAML).
    AttributeError,
    /// A bare `IndexError` (e.g. `!!int ""`).
    IndexError,
    /// A bare `OverflowError`.
    OverflowError,
    /// A bare `AssertionError` (ruamel internal asserts).
    AssertionError,
    /// `RecursionError`: nesting deeper than CPython's default recursion limit allows.
    RecursionError,
    /// Not a Python error: the document loads in Python but produces a value the
    /// [`crate::value::PyValue`] model cannot hold (bytes, set, self-recursive
    /// containers, ruamel `TaggedScalar`, lone surrogates, mapping keys that are
    /// mappings, or an alias expansion beyond the size budget).
    Unsupported,
}

impl YamlErrorKind {
    /// `type(e).__name__` of the Python exception.
    #[must_use]
    pub fn python_name(self) -> &'static str {
        match self {
            Self::ReaderError => "ReaderError",
            Self::ScannerError => "ScannerError",
            Self::ParserError => "ParserError",
            Self::ComposerError => "ComposerError",
            Self::ConstructorError => "ConstructorError",
            Self::DuplicateKeyError => "DuplicateKeyError",
            Self::KeyError => "KeyError",
            Self::ValueError => "ValueError",
            Self::TypeError => "TypeError",
            Self::AttributeError => "AttributeError",
            Self::IndexError => "IndexError",
            Self::OverflowError => "OverflowError",
            Self::AssertionError => "AssertionError",
            Self::RecursionError => "RecursionError",
            Self::Unsupported => "Unsupported",
        }
    }

    /// Whether Python's exception is a subclass of the library's `YAMLError`
    /// (`except yaml.YAMLError` in `cpact/utils/scenario_parser.py` catches only these).
    #[must_use]
    pub fn is_yaml_error(self) -> bool {
        matches!(
            self,
            Self::ReaderError
                | Self::ScannerError
                | Self::ParserError
                | Self::ComposerError
                | Self::ConstructorError
                | Self::DuplicateKeyError
        )
    }
}

/// A load failure. `Display` is byte-identical to Python's `str(e)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct YamlError {
    kind: YamlErrorKind,
    message: String,
}

impl YamlError {
    /// The Python exception class.
    #[must_use]
    pub fn kind(&self) -> YamlErrorKind {
        self.kind
    }

    /// `str(e)`.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// See [`YamlErrorKind::is_yaml_error`].
    #[must_use]
    pub fn is_yaml_error(&self) -> bool {
        self.kind.is_yaml_error()
    }
}

/// A Python `warnings.warn` issued while loading (ruamel only): the category class
/// name and `str(message)`. Python prints these to stderr through the `warnings`
/// module (with its own file/line prefix); the caller decides how to surface them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlWarning {
    /// e.g. `ReusedAnchorWarning`, `MantissaNoDotYAML1_1Warning`.
    pub category: &'static str,
    /// `str(warning)`.
    pub message: String,
}

/// A position in the character stream (`Mark` without name/buffer; both are
/// supplied when rendering).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mark {
    pub index: usize,
    pub line: usize,
    pub column: usize,
}

/// An error before rendering (marks need the stream name and buffer).
#[derive(Debug, Clone)]
pub(crate) enum Raw {
    /// Boxed to keep `Result<T, Raw>` small.
    Marked(Box<MarkedErr>),
    Reader { position: usize, character: u32 },
    Plain { kind: YamlErrorKind, message: String },
}

/// `MarkedYAMLError(context, context_mark, problem, problem_mark, note)`.
#[derive(Debug, Clone)]
pub(crate) struct MarkedErr {
    pub kind: YamlErrorKind,
    pub context: Option<String>,
    pub context_mark: Option<Mark>,
    pub problem: Option<String>,
    pub problem_mark: Option<Mark>,
    pub note: Option<String>,
}

pub(crate) type R<T> = Result<T, Raw>;

impl Raw {
    pub fn marked(
        kind: YamlErrorKind,
        context: Option<&str>,
        context_mark: Option<Mark>,
        problem: impl Into<String>,
        problem_mark: Option<Mark>,
    ) -> Self {
        Self::Marked(Box::new(MarkedErr {
            kind,
            context: context.map(str::to_owned),
            context_mark,
            problem: Some(problem.into()),
            problem_mark,
            note: None,
        }))
    }

    /// `MarkedYAMLError(context, context_mark)` with no problem part.
    pub fn context_only(kind: YamlErrorKind, context: &str, context_mark: Mark) -> Self {
        Self::Marked(Box::new(MarkedErr {
            kind,
            context: Some(context.to_owned()),
            context_mark: Some(context_mark),
            problem: None,
            problem_mark: None,
            note: None,
        }))
    }

    pub fn plain(kind: YamlErrorKind, message: impl Into<String>) -> Self {
        Self::Plain { kind, message: message.into() }
    }

    pub fn with_note(mut self, n: &str) -> Self {
        if let Self::Marked(m) = &mut self {
            m.note = Some(n.to_owned());
        }
        self
    }

    /// A value-model limitation (not a Python exception): never rewritten by
    /// ruamel's `construct_unknown` error swallowing.
    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Plain { kind: YamlErrorKind::Unsupported, .. })
    }

    /// `str(e)`.
    pub fn render(self, src: &Source<'_>) -> YamlError {
        match self {
            Self::Plain { kind, message } => YamlError { kind, message },
            Self::Reader { position, character } => {
                // Python reference: yaml/reader.py ReaderError.__str__ (ruamel identical).
                let message = format!(
                    "unacceptable character #x{character:04x}: special characters are not allowed\n  in \"{}\", position {position}",
                    src.name
                );
                YamlError { kind: YamlErrorKind::ReaderError, message }
            }
            Self::Marked(m) => {
                let MarkedErr { kind, context, context_mark, problem, problem_mark, note } = *m;
                // Python reference: yaml/error.py MarkedYAMLError.__str__.
                let mut lines: Vec<String> = Vec::new();
                if let Some(c) = &context {
                    lines.push(c.clone());
                }
                if let Some(cm) = context_mark {
                    let same = problem.is_some()
                        && problem_mark.is_some_and(|pm| pm.line == cm.line && pm.column == cm.column);
                    if !same {
                        lines.push(src.mark_str(cm));
                    }
                }
                if let Some(p) = &problem {
                    lines.push(p.clone());
                }
                if let Some(pm) = problem_mark {
                    lines.push(src.mark_str(pm));
                }
                if let Some(n) = note {
                    // PyYAML appends any non-None note; ruamel skips empty ones.
                    if src.flavor == Flavor::PyYaml || !n.is_empty() {
                        lines.push(n);
                    }
                }
                YamlError { kind, message: lines.join("\n") }
            }
        }
    }
}

/// The stream being loaded: what `Mark.__str__` needs.
pub(crate) struct Source<'a> {
    pub name: &'a str,
    /// The decoded text; `Some` for `str` input (marks carry a snippet), `None` for
    /// file streams (PyYAML/ruamel pass `buffer=None` / use `FileMark`).
    pub buffer: Option<&'a [char]>,
    pub flavor: Flavor,
}

const BREAKS_OR_NUL: [char; 6] = ['\0', '\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'];

impl Source<'_> {
    fn buf_at(&self, i: usize) -> Option<char> {
        let buf = self.buffer?;
        match buf.get(i) {
            Some(c) => Some(*c),
            None if i == buf.len() => Some('\0'),
            None => None,
        }
    }

    /// `str(mark)`. Python reference: yaml/error.py Mark.__str__ / get_snippet;
    /// ruamel/yaml/error.py StringMark (caret `^ (line: N)`).
    pub fn mark_str(&self, m: Mark) -> String {
        let mut where_ = format!(
            "  in \"{}\", line {}, column {}",
            self.name,
            m.line.saturating_add(1),
            m.column.saturating_add(1)
        );
        if let Some(buf) = self.buffer {
            let total = buf.len().saturating_add(1); // trailing '\0'
            let pointer = m.index;
            let half = 36; // `pointer - start > max_length/2 - 1` with max_length=75 → > 36.5
            let mut head = "";
            let mut start = pointer;
            while start > 0 && self.buf_at(start.saturating_sub(1)).is_some_and(|c| !BREAKS_OR_NUL.contains(&c)) {
                start = start.saturating_sub(1);
                if pointer.saturating_sub(start) > half {
                    head = " ... ";
                    start = start.saturating_add(5);
                    break;
                }
            }
            let mut tail = "";
            let mut end = pointer;
            while end < total && self.buf_at(end).is_some_and(|c| !BREAKS_OR_NUL.contains(&c)) {
                end = end.saturating_add(1);
                if end.saturating_sub(pointer) > half {
                    tail = " ... ";
                    end = end.saturating_sub(5);
                    break;
                }
            }
            let snippet: String = (start..end).filter_map(|i| self.buf_at(i)).collect();
            let pad = 4usize.saturating_add(pointer.saturating_sub(start)).saturating_add(head.len());
            let caret = match self.flavor {
                Flavor::PyYaml => "^".to_owned(),
                Flavor::Ruamel => format!("^ (line: {})", m.line.saturating_add(1)),
            };
            let _ = write!(where_, ":\n    {head}{snippet}{tail}\n{}{caret}", " ".repeat(pad));
        }
        where_
    }
}
