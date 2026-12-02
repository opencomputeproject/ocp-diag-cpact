// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python-exact YAML loading (pitfall P35, decision D7).
//!
//! Two loaders, each a direct port of the Python library CPACT uses (no YAML 1.2
//! Rust parser underneath), because both the resulting values and the error text are
//! user-visible:
//!
//! * [`safe_load`]: PyYAML 6.0.3 `yaml.safe_load` (pure-Python `SafeLoader`, YAML 1.1
//!   implicit typing). Python reference: `cpact/utils/scenario_parser.py:46`,
//!   `cpact/schema_checker/base_schema.py:76`.
//! * [`ruamel_rt_load`]: ruamel.yaml 0.19.1 `YAML(typ="rt")` with
//!   `allow_duplicate_keys = True` (YAML 1.2 typing, first duplicate key wins).
//!   Python reference: `cpact/schema_checker/validators/validate_scenario_schema.py:96`.
//!
//! Input is already-decoded text, exactly what Python's text-mode `open()` yields:
//! the caller decodes the bytes (CPACT: locale encoding, cp1252 on Windows, for
//! PyYAML; UTF-8 for ruamel) and applies universal-newline translation (`\r\n`/`\r`
//! → `\n`). `name` is the path string as passed to `open()`; it appears in marks.
//!
//! The file-stream functions reproduce Python's behaviour for file objects (marks
//! without source snippets, 4096-character chunked printability checks); the `_str`
//! variants reproduce `str` input (`"<unicode string>"`, marks with snippets).
//!
//! Values use [`crate::value::PyValue`]. Python results the model cannot hold
//! (`bytes`, `set`, self-referencing containers, ruamel `TaggedScalar`, mapping keys
//! that are mappings, lone surrogates) produce [`YamlErrorKind::Unsupported`].

mod compose;
mod construct;
mod error;
mod num;
mod parse;
mod read;
mod resolve;
mod scan;

pub use error::{YamlError, YamlErrorKind, YamlWarning};

use crate::py_exception::PyException;
use crate::py_warnings::WarningLocation;
use crate::value::PyValue;
use error::{Raw, Source};

/// The caller depth the entry points without a `caller_frames` argument assume:
/// `YAML.load` called from a function called by a module's top level
/// (`len(inspect.stack(0)) == 2` in the caller). With it, ruamel fails at 248 nested
/// flow mappings at the document root.
pub const DEFAULT_CALLER_FRAMES: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavor {
    PyYaml,
    Ruamel,
}

/// A ruamel round-trip load: the value, Python's `type(data).__name__` of the root
/// (e.g. `CommentedMap`, `CommentedSeq`, `NoneType`, `ScalarFloat`), and the warnings
/// Python would have issued through `warnings.warn`.
#[derive(Debug, Clone)]
pub struct RtLoad {
    /// The loaded document (`None` for an empty stream).
    pub value: PyValue,
    /// `type(data).__name__`; observable in `'X' object has no attribute 'get'`.
    pub root_type: &'static str,
    /// `ReusedAnchorWarning` / `MantissaNoDotYAML1_1Warning`, in issue order.
    pub warnings: Vec<YamlWarning>,
}

/// `yaml.safe_load(open(name))`: PyYAML 6.0.3, file-stream form.
///
/// # Errors
/// Python's exception as a [`YamlError`]; `Display` equals `str(e)`.
pub fn safe_load(text: &str, name: &str) -> Result<PyValue, YamlError> {
    load(text, name, true, Flavor::PyYaml, DEFAULT_CALLER_FRAMES).map(|l| l.value)
}

/// `yaml.safe_load(text)` for a `str` argument (name `<unicode string>`, marks
/// include a source snippet).
///
/// # Errors
/// Python's exception as a [`YamlError`].
pub fn safe_load_str(text: &str) -> Result<PyValue, YamlError> {
    load(text, "<unicode string>", false, Flavor::PyYaml, DEFAULT_CALLER_FRAMES).map(|l| l.value)
}

/// `YAML(typ="rt")` with `allow_duplicate_keys = True`, `.load(open(name))`.
///
/// # Errors
/// Python's exception as a [`YamlError`].
pub fn ruamel_rt_load(text: &str, name: &str) -> Result<PyValue, YamlError> {
    load(text, name, true, Flavor::Ruamel, DEFAULT_CALLER_FRAMES).map(|l| l.value)
}

/// [`ruamel_rt_load`] plus the root type name and warnings.
///
/// # Errors
/// Python's exception as a [`YamlError`].
pub fn ruamel_rt_load_full(text: &str, name: &str) -> Result<RtLoad, YamlError> {
    load(text, name, true, Flavor::Ruamel, DEFAULT_CALLER_FRAMES)
}

/// [`ruamel_rt_load_full`] called from Python stack depth `caller_frames`
/// (`len(inspect.stack(0))` in the function that calls `YAML.load`): the nesting at which
/// ruamel's eager construction raises `RecursionError`, and its message
/// (`maximum recursion depth exceeded` or `... while getting the str of an object`),
/// follow CPython's recursion limit from there. The composer's depth limit does not
/// depend on it (UNVERIFIED beyond the measured shallow caller).
///
/// # Errors
/// Python's exception as a [`YamlError`].
pub fn ruamel_rt_load_full_at(text: &str, name: &str, caller_frames: usize) -> Result<RtLoad, YamlError> {
    load(text, name, true, Flavor::Ruamel, caller_frames)
}

/// [`ruamel_rt_load_full`] for a `str` argument (marks with snippets).
///
/// # Errors
/// Python's exception as a [`YamlError`].
pub fn ruamel_rt_load_str_full(text: &str) -> Result<RtLoad, YamlError> {
    load(text, "<unicode string>", false, Flavor::Ruamel, DEFAULT_CALLER_FRAMES)
}

/// A PyYAML (`yaml.safe_load`) failure as the Python exception (`type(e)` with its
/// module: `yaml.scanner.ScannerError`, built-ins for errors outside `YAMLError`).
#[must_use]
pub fn pyyaml_exception(e: &YamlError) -> PyException {
    let module = match e.kind() {
        YamlErrorKind::ReaderError => "yaml.reader",
        YamlErrorKind::ScannerError => "yaml.scanner",
        YamlErrorKind::ParserError => "yaml.parser",
        YamlErrorKind::ComposerError => "yaml.composer",
        YamlErrorKind::ConstructorError => "yaml.constructor",
        YamlErrorKind::DuplicateKeyError => "ruamel.yaml.constructor",
        YamlErrorKind::Unsupported => "cpact_pyshim.py_yaml",
        // CATCH-ALL: bare built-in exceptions escaping the loader.
        _ => "builtins",
    };
    PyException::new(module, e.kind().python_name(), e.message())
}

/// A ruamel.yaml failure as the Python exception (`ruamel.yaml.<module>.<Error>`).
#[must_use]
pub fn ruamel_exception(e: &YamlError) -> PyException {
    let module = match e.kind() {
        YamlErrorKind::ReaderError => "ruamel.yaml.reader",
        YamlErrorKind::ScannerError => "ruamel.yaml.scanner",
        YamlErrorKind::ParserError => "ruamel.yaml.parser",
        YamlErrorKind::ComposerError => "ruamel.yaml.composer",
        YamlErrorKind::ConstructorError | YamlErrorKind::DuplicateKeyError => "ruamel.yaml.constructor",
        YamlErrorKind::Unsupported => "cpact_pyshim.py_yaml",
        // CATCH-ALL: built-in exceptions escaping the loader (ValueError, RecursionError, ...).
        _ => "builtins",
    };
    PyException::new(module, e.kind().python_name(), e.message())
}

/// ruamel's `constructor.py` relative to `site-packages` (decision D12).
const RUAMEL_CONSTRUCTOR: &str = if cfg!(windows) { "ruamel\\yaml\\constructor.py" } else { "ruamel/yaml/constructor.py" };
/// ruamel's `composer.py` relative to `site-packages` (decision D12).
const RUAMEL_COMPOSER: &str = if cfg!(windows) { "ruamel\\yaml\\composer.py" } else { "ruamel/yaml/composer.py" };

/// Where `warnings.warn` attributes a warning ruamel issues (`filename` relative to
/// `site-packages`, decision D12), for [`crate::py_warnings::warn_default`].
#[must_use]
pub fn ruamel_warning_location(w: &YamlWarning) -> WarningLocation<'static> {
    match w.category {
        // Python reference: ruamel/yaml/constructor.py:1148 (RoundTripConstructor.construct_yaml_float)
        "MantissaNoDotYAML1_1Warning" => WarningLocation {
            filename: RUAMEL_CONSTRUCTOR,
            lineno: 1148,
            line: "warnings.warn(MantissaNoDotYAML1_1Warning(node, value_so), stacklevel=1)",
        },
        // Python reference: ruamel/yaml/composer.py:227 (stacklevel=2 caller of compose_node)
        // CATCH-ALL: ReusedAnchorWarning (unreachable from CPACT: PyYAML rejects duplicate
        // anchors before ruamel loads the file).
        _ => WarningLocation {
            filename: RUAMEL_COMPOSER,
            lineno: 227,
            line: "item_value = self.compose_node(node, item_key)",
        },
    }
}

fn load(text: &str, name: &str, file_mode: bool, flavor: Flavor, caller_frames: usize) -> Result<RtLoad, YamlError> {
    let chars: Vec<char> = text.chars().collect();
    let src_chars = chars.clone();
    let src = Source { name, buffer: if file_mode { None } else { Some(&src_chars) }, flavor };
    let mut warnings_raw = Vec::new();
    let result = run(chars, file_mode, flavor, caller_frames, &mut warnings_raw);
    let warnings = warnings_raw.into_iter().map(|w| render_warning(w, &src)).collect();
    match result {
        Ok((value, root_type)) => Ok(RtLoad { value, root_type, warnings }),
        Err(e) => Err(e.render(&src)),
    }
}

fn render_warning(w: YamlWarning, src: &Source<'_>) -> YamlWarning {
    if w.category != "ReusedAnchorWarning" {
        return w;
    }
    // Python reference: ruamel/yaml/composer.py compose_node (ReusedAnchorWarning).
    let parts: Vec<&str> = w.message.split('\u{0}').collect();
    let anchor = parts.get(1).copied().unwrap_or("");
    let first = compose::decode_mark(parts.get(2).copied().unwrap_or(""));
    let second = compose::decode_mark(parts.get(3).copied().unwrap_or(""));
    YamlWarning {
        category: w.category,
        message: format!(
            "\nfound duplicate anchor {}\nfirst occurrence {}\nsecond occurrence {}",
            crate::py_fmt::str_repr(anchor),
            src.mark_str(first),
            src.mark_str(second)
        ),
    }
}

fn run(
    chars: Vec<char>,
    file_mode: bool,
    flavor: Flavor,
    caller_frames: usize,
    warnings: &mut Vec<YamlWarning>,
) -> Result<(PyValue, &'static str), Raw> {
    let reader = read::Reader::new(chars, file_mode, flavor)?;
    let scanner = scan::Scanner::new(reader, flavor);
    let parser = parse::Parser::new(scanner, flavor);
    let mut composer = compose::Composer::new(parser, flavor);
    let root = composer.get_single_node();
    warnings.append(&mut composer.warnings);
    let Some(root) = root? else {
        return Ok((PyValue::None, "NoneType"));
    };
    let version = composer.p.s.pv();
    let mut ctor = construct::Ctor::new(flavor, &mut composer.nodes, version, caller_frames);
    let out = ctor.construct_document(root);
    warnings.append(&mut ctor.warnings);
    let c = out?;
    Ok((c.value, c.root_type))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::py_fmt::repr;

    fn py(s: &str) -> String {
        match safe_load(s, "t.yaml") {
            Ok(v) => repr(&v),
            Err(e) => format!("{}: {e}", e.kind().python_name()),
        }
    }
    fn rt(s: &str) -> String {
        match ruamel_rt_load(s, "t.yaml") {
            Ok(v) => repr(&v),
            Err(e) => format!("{}: {e}", e.kind().python_name()),
        }
    }

    #[test]
    fn basic_documents() {
        assert_eq!(py("a: 1\nb: [x, 2.5, yes, ~]\n"), "{'a': 1, 'b': ['x', 2.5, True, None]}");
        assert_eq!(rt("a: 1\nb: [x, 2.5, yes, ~]\n"), "{'a': 1, 'b': ['x', 2.5, 'yes', None]}");
        assert_eq!(py(""), "None");
        assert_eq!(py("on: 0777\n"), "{True: 511}");
        assert_eq!(rt("on: 0777\n"), "{'on': 777}");
    }

    #[test]
    fn duplicate_keys() {
        assert_eq!(py("a: 1\na: 2\n"), "{'a': 2}");
        assert_eq!(rt("a: 1\na: 2\n"), "{'a': 1}");
    }

    #[test]
    fn merge_keys_order() {
        let doc = "b: &b {x: 1, y: 2}\nc:\n  z: 3\n  <<: *b\n  x: 9\n";
        assert_eq!(py(doc), "{'b': {'x': 1, 'y': 2}, 'c': {'x': 9, 'y': 2, 'z': 3}}");
        assert_eq!(rt(doc), "{'b': {'x': 1, 'y': 2}, 'c': {'z': 3, 'x': 9, 'y': 2}}");
    }

    #[test]
    fn errors_render_like_python() {
        assert_eq!(
            py("a: [1, 2\n"),
            "ParserError: while parsing a flow sequence\n  in \"t.yaml\", line 1, column 4\nexpected ',' or ']', but got '<stream end>'\n  in \"t.yaml\", line 2, column 1"
        );
        assert_eq!(
            py("a: 1\n---\nb: 2\n"),
            "ComposerError: expected a single document in the stream\n  in \"t.yaml\", line 1, column 1\nbut found another document\n  in \"t.yaml\", line 2, column 1"
        );
        let e = safe_load_str("a: *x\n").unwrap_err();
        assert_eq!(e.to_string(), "found undefined alias 'x'\n  in \"<unicode string>\", line 1, column 4:\n    a: *x\n       ^");
        assert!(e.is_yaml_error());
        let e = safe_load("d: 2024-13-01\n", "t.yaml").unwrap_err();
        assert_eq!((e.kind(), e.message()), (YamlErrorKind::ValueError, "month must be in 1..12"));
        assert!(!e.is_yaml_error());
    }

    #[test]
    fn deep_nesting_is_an_error_not_a_crash() {
        let doc = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
        assert_eq!(safe_load(&doc, "t").unwrap_err().kind(), YamlErrorKind::RecursionError);
        let doc = format!("{}1{}", "{a: ".repeat(3000), "}".repeat(3000));
        assert_eq!(ruamel_rt_load(&doc, "t").unwrap_err().kind(), YamlErrorKind::RecursionError);
    }

    #[test]
    fn alias_bomb_is_bounded() {
        let mut doc = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..12 {
            doc.push_str(&format!("a{i}: &a{i} [*a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}]\n", p = i - 1));
        }
        assert_eq!(safe_load(&doc, "t").unwrap_err().kind(), YamlErrorKind::Unsupported);
    }

    #[test]
    fn ruamel_root_type_and_anchored_bool() {
        let l = ruamel_rt_load_full("- &t true\n- *t\n", "t").unwrap();
        assert_eq!(l.root_type, "CommentedSeq");
        assert_eq!(repr(&l.value), "[1, 1]");
        let l = ruamel_rt_load_full("a: &x 1\nb: &x 2\n", "t").unwrap();
        assert_eq!(l.warnings.len(), 1);
        assert_eq!(
            l.warnings[0].message,
            "\nfound duplicate anchor 'x'\nfirst occurrence   in \"t\", line 1, column 4\nsecond occurrence   in \"t\", line 2, column 4"
        );
    }

    /// ruamel's `RecursionError` threshold and message by caller depth, measured with
    /// the oracle (CPython 3.11.9, ruamel.yaml 0.19.1; `YAML.load` called from a function
    /// at stack depth `c`): `(shape, kind, c, first failing nesting, str() suffix)`.
    #[test]
    fn ruamel_recursion_follows_caller_depth() {
        const STR: &str = "maximum recursion depth exceeded while getting the str of an object";
        const PLAIN: &str = "maximum recursion depth exceeded";
        let nest = |kind: &str, n: usize| {
            if kind == "list" { format!("{}1{}", "[".repeat(n), "]".repeat(n)) } else { format!("{}1{}", "{a: ".repeat(n), "}".repeat(n)) }
        };
        let doc = |shape: &str, kind: &str, n: usize| match shape {
            "scen" => format!("test_scenario:\n  test_name: x\n  deep: {}\n", nest(kind, n)),
            "map1" => format!("deep: {}\n", nest(kind, n)),
            _ => format!("{}\n", nest(kind, n)),
        };
        let mut cases: Vec<(&str, &str, usize, usize, bool)> = Vec::new();
        for c in 2..=16_usize {
            let step = (c - 1) / 4;
            cases.push(("scen", "list", c, 246 - step, c % 4 == 0));
            cases.push(("scen", "dict", c, 246 - step, false));
        }
        for c in 2..=10_usize {
            let step = (c - 1) / 4;
            cases.push(("root", "dict", c, 248 - step, false));
            cases.push(("map1", "list", c, 247 - step, c % 4 == 0));
            cases.push(("map1", "dict", c, 247 - step, false));
        }
        for (shape, kind, c, fail, str_suffix) in cases {
            let ok = ruamel_rt_load_full_at(&doc(shape, kind, fail - 1), "t", c);
            assert!(ok.is_ok(), "{shape} {kind} c={c} n={}: {ok:?}", fail - 1);
            let e = ruamel_rt_load_full_at(&doc(shape, kind, fail), "t", c).unwrap_err();
            assert_eq!(e.kind(), YamlErrorKind::RecursionError, "{shape} {kind} c={c}");
            assert_eq!(e.message(), if str_suffix { STR } else { PLAIN }, "{shape} {kind} c={c}");
        }
        // A sequence at the root is not constructed eagerly (no RecursionError by 260).
        assert!(ruamel_rt_load_full_at(&doc("root", "list", 260), "t", 2).is_ok());
    }
}
