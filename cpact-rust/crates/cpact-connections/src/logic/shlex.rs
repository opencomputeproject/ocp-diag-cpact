// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11 `shlex.split(s)` (POSIX mode, `whitespace_split=True`, no comments) and
//! `shlex.quote(s)`, as `local_connection.py` and `docker_executor.py` use them.
//!
//! Python reference: CPython v3.11.9 `Lib/shlex.py` (`shlex.read_token`, `split`,
//! `quote`).

use cpact_pyshim::py_exception::PyException;

const WHITESPACE: &[char] = &[' ', '\t', '\r', '\n'];
const QUOTES: &[char] = &['\'', '"'];
const ESCAPE: char = '\\';
const ESCAPED_QUOTES: &[char] = &['"'];

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Whitespace,
    Word,
    Quote(char),
    Escape,
    Eof,
}

/// `shlex.split(s)`.
///
/// # Errors
/// `ValueError("No closing quotation")`, `ValueError("No escaped character")`.
pub fn split(s: &str) -> Result<Vec<String>, PyException> {
    let mut chars = s.chars();
    let mut state = State::Whitespace;
    let mut out = Vec::new();
    loop {
        // read_token()
        let mut quoted = false;
        let mut escapedstate = State::Whitespace;
        let mut token = String::new();
        loop {
            let next = chars.next();
            match state {
                State::Eof => break,
                State::Whitespace => match next {
                    None => {
                        state = State::Eof;
                        break;
                    }
                    Some(c) if WHITESPACE.contains(&c) => {
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some(ESCAPE) => {
                        escapedstate = State::Word;
                        state = State::Escape;
                    }
                    Some(c) if QUOTES.contains(&c) => state = State::Quote(c),
                    Some(c) => {
                        token = c.to_string();
                        state = State::Word;
                    }
                },
                State::Quote(q) => {
                    quoted = true;
                    match next {
                        None => return Err(PyException::builtin("ValueError", "No closing quotation")),
                        Some(c) if c == q => state = State::Word,
                        Some(ESCAPE) if ESCAPED_QUOTES.contains(&q) => {
                            escapedstate = State::Quote(q);
                            state = State::Escape;
                        }
                        Some(c) => token.push(c),
                    }
                }
                State::Escape => {
                    let Some(c) = next else {
                        return Err(PyException::builtin("ValueError", "No escaped character"));
                    };
                    // In posix shells, only the quote itself or the escape character may be
                    // escaped within quotes.
                    if let State::Quote(q) = escapedstate
                        && c != ESCAPE
                        && c != q
                    {
                        token.push(ESCAPE);
                    }
                    token.push(c);
                    state = escapedstate;
                }
                State::Word => match next {
                    None => {
                        state = State::Eof;
                        break;
                    }
                    Some(c) if WHITESPACE.contains(&c) => {
                        state = State::Whitespace;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some(c) if QUOTES.contains(&c) => state = State::Quote(c),
                    Some(ESCAPE) => {
                        escapedstate = State::Word;
                        state = State::Escape;
                    }
                    Some(c) => token.push(c),
                },
            }
        }
        if !quoted && token.is_empty() {
            return Ok(out);
        }
        out.push(token);
    }
}

/// `shlex.quote(s)`.
#[must_use]
pub fn quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_owned();
    }
    // _find_unsafe = re.compile(r'[^\w@%+=:,./-]', re.ASCII).search
    let safe = s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_matches_cpython() {
        assert_eq!(split(r#"echo "a b" c\ d 'e"f' "g\"h" "i\j" '' x"#).unwrap(), vec![
            "echo", "a b", "c d", "e\"f", "g\"h", "i\\j", "", "x"
        ]);
        assert_eq!(split("  ").unwrap(), Vec::<String>::new());
        assert_eq!(split("a\\").unwrap_err().message, "No escaped character");
        assert_eq!(split("'a").unwrap_err().message, "No closing quotation");
        assert_eq!(split("a&&b|c").unwrap(), vec!["a&&b|c"]);
    }

    #[test]
    fn quote_matches_cpython() {
        assert_eq!(quote(""), "''");
        assert_eq!(quote("abc-1.2/x"), "abc-1.2/x");
        assert_eq!(quote("it's"), "'it'\"'\"'s'");
        assert_eq!(quote("é"), "'é'");
    }
}
