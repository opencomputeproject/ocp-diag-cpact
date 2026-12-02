// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! CPython 3.11.9 `argparse`: the subset CPACT's command line reaches.
//!
//! One `ArgumentParser` with `add_help=True`, `prefix_chars="-"`, `allow_abbrev=True`,
//! `exit_on_error=True`, no `fromfile_prefix_chars`, no `usage`/`epilog`, no parents, no
//! mutually exclusive groups and optionals only. Actions: `store` (`nargs=None` or `"+"`),
//! `store_true`, `store_false`, `append` (`nargs=None`) and `help`; `type=str` (identity).
//! Output goes through `cpact_pyshim::py_sys` (`sys.stdout`/`sys.stderr`); `SystemExit`
//! is [`ArgExit::Exit`], any other exception escaping argparse is [`ArgExit::Raise`].
//!
//! Python reference: CPython v3.11.9 `Lib/argparse.py` (line numbers below), `Lib/shutil.py`
//! (`get_terminal_size`), `Lib/textwrap.py` (via `cpact_pylibs::tabulate::textwrap`).

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock};

use cpact_pylibs::tabulate::textwrap;
use cpact_pyshim::py_env::{EnvSource, OsEnv};
use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_fmt::str_repr;
use cpact_pyshim::py_ops::int_from_str;
use cpact_pyshim::py_re::{self, FindAllItem, Flags, ReError, Regex};
use cpact_pyshim::py_str;
use cpact_pyshim::py_sys::{self, StreamError, TextStream};
use cpact_pyshim::value::PyValue;
use indexmap::IndexMap;

/// `argparse.SUPPRESS`.
// Python reference: argparse.py:96
pub const SUPPRESS: &str = "==SUPPRESS==";

/// `shutil.get_terminal_size()`'s default `fallback`.
// Python reference: shutil.py:1426
const TERMINAL_FALLBACK: (i64, i64) = (80, 24);

// ------------------------------------------------------------------------------ values

/// A value stored on the [`Namespace`] (or an action default / `set_defaults` value).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgValue {
    /// `None`.
    None,
    /// `True` / `False`.
    Bool(bool),
    /// A `str`.
    Str(String),
    /// A `list` of `str`.
    List(Vec<String>),
}

impl ArgValue {
    /// `repr(value)`.
    #[must_use]
    pub fn py_repr(&self) -> String {
        match self {
            Self::None => "None".to_owned(),
            Self::Bool(true) => "True".to_owned(),
            Self::Bool(false) => "False".to_owned(),
            Self::Str(s) => str_repr(s),
            Self::List(items) => format!("[{}]", items.iter().map(|s| str_repr(s)).collect::<Vec<_>>().join(", ")),
        }
    }

    /// `str(value)`.
    #[must_use]
    pub fn py_str(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            // CATCH-ALL: str() of None/bool/list is their repr().
            _ => self.py_repr(),
        }
    }

    /// `bool(value)`.
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Self::None => false,
            Self::Bool(b) => *b,
            Self::Str(s) => !s.is_empty(),
            Self::List(items) => !items.is_empty(),
        }
    }
}

/// `argparse.Namespace`: attributes in insertion order (the instance `__dict__`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Namespace {
    attrs: IndexMap<String, ArgValue>,
}

impl Namespace {
    /// `getattr(ns, dest)`; `None` when the attribute does not exist.
    #[must_use]
    pub fn get(&self, dest: &str) -> Option<&ArgValue> {
        self.attrs.get(dest)
    }

    /// The attribute when it is a `str`.
    #[must_use]
    pub fn str_opt(&self, dest: &str) -> Option<&str> {
        match self.attrs.get(dest) {
            Some(ArgValue::Str(s)) => Some(s),
            // CATCH-ALL: missing, None, bool or list.
            _ => None,
        }
    }

    /// The attribute when it is a `list`.
    #[must_use]
    pub fn list(&self, dest: &str) -> Option<&[String]> {
        match self.attrs.get(dest) {
            Some(ArgValue::List(items)) => Some(items),
            // CATCH-ALL: missing, None, bool or str.
            _ => None,
        }
    }

    /// `bool(getattr(ns, dest))` (a missing attribute is false).
    #[must_use]
    pub fn flag(&self, dest: &str) -> bool {
        self.attrs.get(dest).is_some_and(ArgValue::truthy)
    }

    /// `dest in ns`.
    #[must_use]
    pub fn contains(&self, dest: &str) -> bool {
        self.attrs.contains_key(dest)
    }

    /// `vars(ns).items()`.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &ArgValue)> {
        self.attrs.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// `setattr(ns, dest, value)` (an existing attribute keeps its position).
    pub fn set(&mut self, dest: &str, value: ArgValue) {
        self.attrs.insert(dest.to_owned(), value);
    }

    /// `repr(ns)`: `_AttributeHolder.__repr__` (`_get_kwargs` is `__dict__` order in 3.11).
    #[must_use]
    pub fn py_repr(&self) -> String {
        // Python reference: argparse.py:118-131
        let mut arg_strings = Vec::new();
        let mut star_args = Vec::new();
        for (name, value) in &self.attrs {
            if is_identifier(name) {
                arg_strings.push(format!("{name}={}", value.py_repr()));
            } else {
                star_args.push(format!("{}: {}", str_repr(name), value.py_repr()));
            }
        }
        if !star_args.is_empty() {
            arg_strings.push(format!("**{{{}}}", star_args.join(", ")));
        }
        format!("Namespace({})", arg_strings.join(", "))
    }
}

/// `name.isidentifier()`.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c == '_' || py_str::is_xid_start(c)) && chars.all(py_str::is_xid_continue)
}

/// How `parse_args` ended without returning a namespace: `SystemExit(status)` or another
/// exception propagating out of argparse (e.g. `UnicodeEncodeError` from a strict
/// redirected `sys.stdout` while printing help).
#[derive(Clone, Debug)]
pub enum ArgExit {
    /// `SystemExit(status)`.
    Exit(i32),
    /// Any other exception.
    Raise(PyException),
}

// ------------------------------------------------------------------------------ actions

/// `nargs` values CPACT uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nargs {
    /// `nargs=None`: exactly one argument, stored as a `str`.
    Single,
    /// `nargs="+"` (`ONE_OR_MORE`).
    OneOrMore,
    /// `nargs=0` (the `store_const` family and `help`).
    Zero,
}

/// `action=` values CPACT uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionName {
    /// `"store"` (the default).
    Store,
    /// `"store_true"`.
    StoreTrue,
    /// `"store_false"`.
    StoreFalse,
    /// `"append"`.
    Append,
    /// `"help"`.
    Help,
}

/// `type=` values: both convert a `str` to itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeFunc {
    /// No `type=`: the registry's `identity` function.
    Identity,
    /// `type=str`.
    Str,
}

/// An action's `default`: a value or `argparse.SUPPRESS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgDefault {
    /// `default=SUPPRESS`.
    Suppress,
    /// Any other default.
    Value(ArgValue),
}

/// The keyword arguments of `add_argument` (only those CPACT passes).
#[derive(Clone, Debug, Default)]
pub struct Kwargs {
    action: Option<ActionName>,
    dest: Option<String>,
    nargs: Option<Nargs>,
    default: Option<ArgDefault>,
    type_func: Option<TypeFunc>,
    required: Option<bool>,
    help: Option<String>,
    metavar: Option<String>,
}

impl Kwargs {
    /// No keyword arguments.
    #[must_use]
    pub fn new() -> Self {
        <Self as Default>::default()
    }

    /// `action=`.
    #[must_use]
    pub fn action(mut self, action: ActionName) -> Self {
        self.action = Some(action);
        self
    }

    /// `dest=`.
    #[must_use]
    pub fn dest(mut self, dest: &str) -> Self {
        self.dest = Some(dest.to_owned());
        self
    }

    /// `nargs=`.
    #[must_use]
    pub fn nargs(mut self, nargs: Nargs) -> Self {
        self.nargs = Some(nargs);
        self
    }

    /// `default=value`.
    #[must_use]
    pub fn default(mut self, value: ArgValue) -> Self {
        self.default = Some(ArgDefault::Value(value));
        self
    }

    /// `default=SUPPRESS`.
    #[must_use]
    pub fn default_suppress(mut self) -> Self {
        self.default = Some(ArgDefault::Suppress);
        self
    }

    /// `type=`.
    #[must_use]
    pub fn type_func(mut self, type_func: TypeFunc) -> Self {
        self.type_func = Some(type_func);
        self
    }

    /// `required=`.
    #[must_use]
    pub fn required(mut self, required: bool) -> Self {
        self.required = Some(required);
        self
    }

    /// `help=`.
    #[must_use]
    pub fn help(mut self, help: &str) -> Self {
        self.help = Some(help.to_owned());
        self
    }

    /// `metavar=`.
    #[must_use]
    pub fn metavar(mut self, metavar: &str) -> Self {
        self.metavar = Some(metavar.to_owned());
        self
    }
}

/// An `argparse.Action` (`_StoreAction`, `_StoreTrueAction`, `_StoreFalseAction`,
/// `_AppendAction`, `_HelpAction`).
#[derive(Clone, Debug)]
pub struct Action {
    kind: ActionName,
    option_strings: Vec<String>,
    dest: String,
    nargs: Nargs,
    const_value: ArgValue,
    default: ArgDefault,
    type_func: TypeFunc,
    required: bool,
    help: Option<String>,
    metavar: Option<String>,
}

impl Action {
    /// `action.option_strings`.
    #[must_use]
    pub fn option_strings(&self) -> &[String] {
        &self.option_strings
    }

    /// `action.dest`.
    #[must_use]
    pub fn dest(&self) -> &str {
        &self.dest
    }

    /// `action.default`.
    #[must_use]
    pub fn default_value(&self) -> &ArgDefault {
        &self.default
    }

    /// `action.help`.
    #[must_use]
    pub fn help(&self) -> Option<&str> {
        self.help.as_deref()
    }

    fn help_is_suppress(&self) -> bool {
        self.help.as_deref() == Some(SUPPRESS)
    }

    /// `Action.format_usage()`.
    fn format_usage(&self) -> String {
        // Python reference: argparse.py:881-882
        self.option_strings.first().cloned().unwrap_or_default()
    }

    /// Builds the action the way `action_class(**kwargs)` does (`TypeError` for a keyword
    /// the class does not accept, `ValueError` for `nargs=0` on store/append).
    fn build(kind: ActionName, option_strings: Vec<String>, dest: String, kwargs: Kwargs) -> Result<Self, PyException> {
        let class = match kind {
            ActionName::Store => "_StoreAction",
            ActionName::StoreTrue => "_StoreTrueAction",
            ActionName::StoreFalse => "_StoreFalseAction",
            ActionName::Append => "_AppendAction",
            ActionName::Help => "_HelpAction",
        };
        let unexpected = |name: &str| {
            PyException::builtin("TypeError", format!("{class}.__init__() got an unexpected keyword argument '{name}'"))
        };
        match kind {
            ActionName::Store | ActionName::Append => {
                let nargs = kwargs.nargs.unwrap_or(Nargs::Single);
                if nargs == Nargs::Zero {
                    // Python reference: argparse.py:939-942, argparse.py:1033-1036
                    let msg = if kind == ActionName::Store {
                        "nargs for store actions must be != 0; if you have nothing to store, actions such as store true or store const may be more appropriate"
                    } else {
                        "nargs for append actions must be != 0; if arg strings are not supplying the value to append, the append const action may be more appropriate"
                    };
                    return Err(PyException::builtin("ValueError", msg));
                }
                Ok(Self {
                    kind,
                    option_strings,
                    dest,
                    nargs,
                    const_value: ArgValue::None,
                    default: kwargs.default.unwrap_or(ArgDefault::Value(ArgValue::None)),
                    type_func: kwargs.type_func.unwrap_or(TypeFunc::Identity),
                    required: kwargs.required.unwrap_or(false),
                    help: kwargs.help,
                    metavar: kwargs.metavar,
                })
            }
            ActionName::StoreTrue | ActionName::StoreFalse => {
                // Python reference: argparse.py:985-1016 (keyword order of the check is
                // nargs, type, metavar here; Python reports the first in call order)
                if kwargs.nargs.is_some() {
                    return Err(unexpected("nargs"));
                }
                if kwargs.type_func.is_some() {
                    return Err(unexpected("type"));
                }
                if kwargs.metavar.is_some() {
                    return Err(unexpected("metavar"));
                }
                let flag = kind == ActionName::StoreTrue;
                Ok(Self {
                    kind,
                    option_strings,
                    dest,
                    nargs: Nargs::Zero,
                    const_value: ArgValue::Bool(flag),
                    default: kwargs.default.unwrap_or(ArgDefault::Value(ArgValue::Bool(!flag))),
                    type_func: TypeFunc::Identity,
                    required: kwargs.required.unwrap_or(false),
                    help: kwargs.help,
                    metavar: None,
                })
            }
            ActionName::Help => {
                // Python reference: argparse.py:1107-1119
                if kwargs.nargs.is_some() {
                    return Err(unexpected("nargs"));
                }
                if kwargs.type_func.is_some() {
                    return Err(unexpected("type"));
                }
                if kwargs.required.is_some() {
                    return Err(unexpected("required"));
                }
                if kwargs.metavar.is_some() {
                    return Err(unexpected("metavar"));
                }
                Ok(Self {
                    kind,
                    option_strings,
                    dest,
                    nargs: Nargs::Zero,
                    const_value: ArgValue::None,
                    default: kwargs.default.unwrap_or(ArgDefault::Suppress),
                    type_func: TypeFunc::Identity,
                    required: false,
                    help: kwargs.help,
                    metavar: None,
                })
            }
        }
    }
}

/// `_get_action_name(argument)`.
fn get_action_name(action: &Action) -> Option<String> {
    // Python reference: argparse.py:749-762 (choices are never set)
    if !action.option_strings.is_empty() {
        Some(action.option_strings.join("/"))
    } else if let Some(metavar) = action.metavar.as_deref().filter(|m| *m != SUPPRESS) {
        Some(metavar.to_owned())
    } else if action.dest != SUPPRESS {
        Some(action.dest.clone())
    } else {
        None
    }
}

/// `argparse.ArgumentError`.
#[derive(Clone, Debug)]
struct ArgumentError {
    argument_name: Option<String>,
    message: String,
}

impl ArgumentError {
    fn new(action: &Action, message: String) -> Self {
        Self { argument_name: get_action_name(action), message }
    }

    /// `str(err)`.
    fn to_str(&self) -> String {
        match &self.argument_name {
            None => self.message.clone(),
            // Python reference: argparse.py:779
            Some(name) => format!("argument {name}: {}", self.message),
        }
    }

    fn to_exception(&self) -> PyException {
        PyException::new("argparse", "ArgumentError", self.to_str())
    }
}

/// How the internal parse steps fail: an `ArgumentError` (turned into `parser.error`
/// by `parse_known_args`) or anything that already ends the parse.
enum ParseErr {
    Argument(ArgumentError),
    Exit(ArgExit),
}

impl From<ArgExit> for ParseErr {
    fn from(e: ArgExit) -> Self {
        Self::Exit(e)
    }
}

impl From<PyException> for ParseErr {
    fn from(e: PyException) -> Self {
        Self::Exit(ArgExit::Raise(e))
    }
}

// ------------------------------------------------------------------------------ regexes

type Compiled = LazyLock<Result<Regex, ReError>>;

/// `HelpFormatter._whitespace_matcher`. Python reference: argparse.py:189
static WHITESPACE: Compiled = LazyLock::new(|| py_re::compile(r"\s+", Flags::ASCII));
/// `HelpFormatter._long_break_matcher`. Python reference: argparse.py:190
static LONG_BREAK: Compiled = LazyLock::new(|| py_re::compile(r"\n\n\n+", Flags::UNICODE));
/// `_ActionsContainer._negative_number_matcher`. Python reference: argparse.py:1386
static NEGATIVE_NUMBER: Compiled = LazyLock::new(|| py_re::compile(r"^-\d+$|^-\d*\.\d+$", Flags::UNICODE));
/// `_format_usage`'s `part_regexp`. Python reference: argparse.py:333-337
static USAGE_PART: Compiled = LazyLock::new(|| py_re::compile(r"\(.*?\)+(?=\s|$)|\[.*?\]+(?=\s|$)|\S+", Flags::UNICODE));
/// `_format_actions_usage` separator clean-ups. Python reference: argparse.py:499-503
static OPEN_SPACE: Compiled = LazyLock::new(|| py_re::compile(r"([\[(]) ", Flags::UNICODE));
static SPACE_CLOSE: Compiled = LazyLock::new(|| py_re::compile(r" ([\])])", Flags::UNICODE));
static EMPTY_GROUP: Compiled = LazyLock::new(|| py_re::compile(r"[\[(] *[\])]", Flags::UNICODE));
/// `_get_nargs_pattern` for optionals (`-*` and `-` removed). Python reference:
/// argparse.py:2349, 2361, 2377, 2380-2382
static NARGS_SINGLE: Compiled = LazyLock::new(|| py_re::compile("(A)", Flags::UNICODE));
static NARGS_ONE_OR_MORE: Compiled = LazyLock::new(|| py_re::compile("(A[A]*)", Flags::UNICODE));
static NARGS_ZERO: Compiled = LazyLock::new(|| py_re::compile("()", Flags::UNICODE));

fn compiled(re: &'static Compiled) -> Result<&'static Regex, PyException> {
    re.as_ref().map_err(py_re::re_exception)
}

fn re_err(e: &ReError) -> PyException {
    py_re::re_exception(e)
}

fn sub(re: &'static Compiled, repl: &str, text: &str) -> Result<String, PyException> {
    compiled(re)?.sub(repl, text, 0).map_err(|e| re_err(&e))
}

// ------------------------------------------------------------------------------ small helpers

/// `len(s)` (code points) as an `i64`.
fn plen(s: &str) -> i64 {
    i64::try_from(py_str::len(s)).unwrap_or(i64::MAX)
}

/// `'%*s' % (n, '')`: `|n|` spaces.
fn pad(n: i64) -> String {
    " ".repeat(usize::try_from(n.unsigned_abs()).unwrap_or(0))
}

/// `'%-*s' % (n, s)`: `s` left-justified to `|n|` code points.
fn ljust(s: &str, n: i64) -> String {
    let width = usize::try_from(n.unsigned_abs()).unwrap_or(0);
    let len = py_str::len(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(len)))
}

/// `s[n:]` by code points.
fn skip_chars(s: &str, n: usize) -> String {
    s.chars().skip(n).collect()
}

/// `IndexError: list index out of range` / `string index out of range`.
fn index_error(what: &str) -> PyException {
    PyException::builtin("IndexError", format!("{what} index out of range"))
}

/// `mapping[name]` for [`percent_format`]: `(str(v), repr(v))`, `Ok(None)` for a missing key.
type FormatLookup<'a> = dyn Fn(&str) -> Result<Option<(String, String)>, PyException> + 'a;

/// A `%`-format with a mapping argument (`text % dict(...)`): `%%`, `%(name)s` and
/// `%(name)r`. `lookup(name)` gives `(str(v), repr(v))`, `Ok(None)` for a missing key.
/// Other conversions, flags and widths are not ported (no CPACT text uses them).
fn percent_format(text: &str, lookup: &FormatLookup<'_>) -> Result<String, PyException> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some('(') => {
                let mut name = String::new();
                let mut depth: u32 = 1;
                loop {
                    match chars.next() {
                        Some('(') => {
                            depth = depth.saturating_add(1);
                            name.push('(');
                        }
                        Some(')') => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                break;
                            }
                            name.push(')');
                        }
                        Some(ch) => name.push(ch),
                        None => return Err(PyException::builtin("ValueError", "incomplete format key")),
                    }
                }
                let Some((as_str, as_repr)) = lookup(&name)? else {
                    return Err(PyException::builtin("KeyError", str_repr(&name)));
                };
                match chars.next() {
                    Some('s') => out.push_str(&as_str),
                    Some('r') => out.push_str(&as_repr),
                    None => return Err(PyException::builtin("ValueError", "incomplete format")),
                    Some(other) => {
                        return Err(PyException::builtin(
                            "NotImplementedError",
                            format!("argparse %-format conversion {other:?} is not ported"),
                        ));
                    }
                }
            }
            None => return Err(PyException::builtin("ValueError", "incomplete format")),
            Some(other) => {
                return Err(PyException::builtin(
                    "NotImplementedError",
                    format!("argparse %-format conversion {other:?} without a mapping key is not ported"),
                ));
            }
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------------ terminal size

/// `shutil.get_terminal_size(fallback=(80, 24))` against an environment and an
/// `os.get_terminal_size(sys.__stdout__.fileno())` probe (`None` where it raises
/// `OSError`/`ValueError`/`AttributeError`).
#[must_use]
pub fn get_terminal_size_with(env: &dyn EnvSource, probe: &dyn Fn() -> Option<(i64, i64)>) -> (i64, i64) {
    // Python reference: shutil.py:1446-1454 (`int(os.environ[...])`, KeyError/ValueError -> 0)
    let read = |key: &str| -> i64 {
        env.get(key).and_then(|v| int_from_str(&v)).map_or(0, |n| match n.to_value() {
            PyValue::Int(i) => i,
            // CATCH-ALL: a BigInt beyond i64; only its sign matters to the comparisons.
            _ => {
                if n.to_string().starts_with('-') {
                    i64::MIN
                } else {
                    i64::MAX
                }
            }
        })
    };
    let mut columns = read("COLUMNS");
    let mut lines = read("LINES");
    // Python reference: shutil.py:1457-1467
    if columns <= 0 || lines <= 0 {
        let size = probe().unwrap_or(TERMINAL_FALLBACK);
        if columns <= 0 {
            columns = if size.0 != 0 { size.0 } else { TERMINAL_FALLBACK.0 };
        }
        if lines <= 0 {
            lines = if size.1 != 0 { size.1 } else { TERMINAL_FALLBACK.1 };
        }
    }
    (columns, lines)
}

/// `os.get_terminal_size(sys.__stdout__.fileno())` (fd 1): `None` when standard output is
/// not a console (Python raises `OSError` and `get_terminal_size` uses the fallback).
#[must_use]
pub fn default_terminal_probe() -> Option<(i64, i64)> {
    // Python reference: shutil.py:1460 (`os.get_terminal_size(sys.__stdout__.fileno())`)
    cpact_connections::console::get_terminal_size(1)
}

type Probe = Box<dyn Fn() -> Option<(i64, i64)> + Send + Sync>;

// ------------------------------------------------------------------------------ parser

/// One parsed option token: `(action, option_string, sep, explicit_arg)`.
#[derive(Clone, Debug)]
struct OptionTuple {
    action: Option<usize>,
    option_string: String,
    sep: Option<&'static str>,
    explicit_arg: Option<String>,
}

/// An argument group (`_ArgumentGroup`): a title and the actions shown under it.
#[derive(Clone, Debug)]
struct ActionGroup {
    title: String,
    description: Option<String>,
    actions: Vec<usize>,
}

/// `argparse.ArgumentParser`.
pub struct ArgumentParser {
    prog: String,
    description: Option<String>,
    prefix_chars: String,
    allow_abbrev: bool,
    exit_on_error: bool,
    actions: Vec<Action>,
    option_string_actions: IndexMap<String, usize>,
    action_groups: Vec<ActionGroup>,
    defaults: IndexMap<String, ArgValue>,
    has_negative_number_optionals: bool,
    env: Box<dyn EnvSource + Send + Sync>,
    probe: Probe,
}

impl ArgumentParser {
    /// `argparse.ArgumentParser(prog=prog, description=description)`.
    #[must_use]
    pub fn new(prog: &str, description: Option<&str>) -> Self {
        // Python reference: argparse.py:1742-1806
        let mut parser = Self {
            prog: prog.to_owned(),
            description: description.map(str::to_owned),
            prefix_chars: "-".to_owned(),
            allow_abbrev: true,
            exit_on_error: true,
            actions: Vec::new(),
            option_string_actions: IndexMap::new(),
            action_groups: vec![
                // Python reference: argparse.py:1777-1778
                ActionGroup { title: "positional arguments".to_owned(), description: None, actions: Vec::new() },
                ActionGroup { title: "options".to_owned(), description: None, actions: Vec::new() },
            ],
            defaults: IndexMap::new(),
            has_negative_number_optionals: false,
            env: Box::new(OsEnv),
            probe: Box::new(default_terminal_probe),
        };
        // Python reference: argparse.py:1788-1793. The option strings are valid and the
        // parser is empty, so `_get_optional_kwargs`/`_check_conflict` cannot raise.
        let help = Action {
            kind: ActionName::Help,
            option_strings: vec!["-h".to_owned(), "--help".to_owned()],
            dest: "help".to_owned(),
            nargs: Nargs::Zero,
            const_value: ArgValue::None,
            default: ArgDefault::Suppress,
            type_func: TypeFunc::Identity,
            required: false,
            help: Some("show this help message and exit".to_owned()),
            metavar: None,
        };
        parser.push_action(help);
        parser
    }

    /// The environment (`COLUMNS`/`LINES`) and console probe `shutil.get_terminal_size`
    /// reads for every help formatter.
    pub fn set_terminal(&mut self, env: Box<dyn EnvSource + Send + Sync>, probe: Probe) {
        self.env = env;
        self.probe = probe;
    }

    /// `parser.prog`.
    #[must_use]
    pub fn prog(&self) -> &str {
        &self.prog
    }

    /// `parser._actions`.
    #[must_use]
    pub fn actions(&self) -> &[Action] {
        &self.actions
    }

    fn is_prefix(&self, c: Option<char>) -> bool {
        c.is_some_and(|c| self.prefix_chars.contains(c))
    }

    /// `parser.set_defaults(**{dest: value})`.
    pub fn set_defaults(&mut self, dest: &str, value: ArgValue) {
        // Python reference: argparse.py:1405-1412
        self.defaults.insert(dest.to_owned(), value.clone());
        for action in &mut self.actions {
            if action.dest == dest {
                action.default = ArgDefault::Value(value.clone());
            }
        }
    }

    /// `parser.get_default(dest)`.
    #[must_use]
    pub fn get_default(&self, dest: &str) -> ArgDefault {
        // Python reference: argparse.py:1414-1418
        for action in &self.actions {
            if action.dest == dest && action.default != ArgDefault::Value(ArgValue::None) {
                return action.default.clone();
            }
        }
        ArgDefault::Value(self.defaults.get(dest).cloned().unwrap_or(ArgValue::None))
    }

    /// `parser.add_argument(*option_strings, **kwargs)` for optionals.
    ///
    /// # Errors
    /// The `ValueError`/`TypeError`/`argparse.ArgumentError` Python raises for an invalid
    /// declaration; `NotImplementedError` for a positional argument (not ported).
    pub fn add_argument(&mut self, option_strings: &[&str], mut kwargs: Kwargs) -> Result<(), PyException> {
        // Python reference: argparse.py:1424-1473
        let first_char = option_strings.first().map(|s| s.chars().next());
        if option_strings.is_empty() || (option_strings.len() == 1 && !self.is_prefix(first_char.flatten())) {
            if first_char == Some(None) {
                return Err(index_error("string"));
            }
            return Err(PyException::builtin("NotImplementedError", "argparse positional arguments are not ported"));
        }
        let (option_strings, dest) = self.get_optional_kwargs(option_strings, kwargs.dest.take())?;
        if kwargs.default.is_none()
            && let Some(value) = self.defaults.get(&dest)
        {
            kwargs.default = Some(ArgDefault::Value(value.clone()));
        }
        let kind = kwargs.action.unwrap_or(ActionName::Store);
        let action = Action::build(kind, option_strings, dest, kwargs)?;
        // (`type_func` is callable and the metavar is never a tuple: the checks at
        // argparse.py:1456-1471 cannot fail.)
        self.add_action(action)
    }

    /// `_get_optional_kwargs`: the option strings and the destination.
    fn get_optional_kwargs(&self, args: &[&str], dest: Option<String>) -> Result<(Vec<String>, String), PyException> {
        // Python reference: argparse.py:1565-1597
        let mut option_strings = Vec::new();
        let mut long_option_strings = Vec::new();
        for option_string in args {
            let mut chars = option_string.chars();
            let Some(c0) = chars.next() else {
                return Err(index_error("string"));
            };
            if !self.is_prefix(Some(c0)) {
                return Err(PyException::builtin(
                    "ValueError",
                    format!(
                        "invalid option string {}: must start with a character {}",
                        str_repr(option_string),
                        str_repr(&self.prefix_chars)
                    ),
                ));
            }
            option_strings.push((*option_string).to_owned());
            if self.is_prefix(chars.next()) {
                long_option_strings.push((*option_string).to_owned());
            }
        }
        let dest = match dest {
            Some(dest) => dest,
            None => {
                let dest_option_string =
                    long_option_strings.first().or_else(|| option_strings.first()).cloned().unwrap_or_default();
                let stripped = dest_option_string.trim_start_matches(|c| self.prefix_chars.contains(c));
                if stripped.is_empty() {
                    let last = args.last().copied().unwrap_or_default();
                    return Err(PyException::builtin(
                        "ValueError",
                        format!("dest= is required for options like {}", str_repr(last)),
                    ));
                }
                stripped.replace('-', "_")
            }
        };
        Ok((option_strings, dest))
    }

    /// `ArgumentParser._add_action` -> `_optionals._add_action` -> `_ActionsContainer._add_action`.
    fn add_action(&mut self, action: Action) -> Result<(), PyException> {
        // Python reference: argparse.py:1612-1633 (conflict_handler='error')
        let conflicts: Vec<&str> = action
            .option_strings
            .iter()
            .filter(|s| self.option_string_actions.contains_key(s.as_str()))
            .map(String::as_str)
            .collect();
        if !conflicts.is_empty() {
            let noun = if conflicts.len() == 1 { "conflicting option string" } else { "conflicting option strings" };
            let message = format!("{noun}: {}", conflicts.join(", "));
            return Err(ArgumentError::new(&action, message).to_exception());
        }
        self.push_action(action);
        Ok(())
    }

    fn push_action(&mut self, action: Action) {
        // Python reference: argparse.py:1485-1504, argparse.py:1853-1858
        let index = self.actions.len();
        for option_string in &action.option_strings {
            self.option_string_actions.insert(option_string.clone(), index);
            if NEGATIVE_NUMBER.as_ref().is_ok_and(|re| re.match_(option_string).is_ok_and(|m| m.is_some())) {
                self.has_negative_number_optionals = true;
            }
        }
        let group = usize::from(!action.option_strings.is_empty());
        if let Some(g) = self.action_groups.get_mut(group) {
            g.actions.push(index);
        }
        self.actions.push(action);
    }

    // -------------------------------------------------------------------------- parsing

    /// `parser.parse_args(args)`.
    ///
    /// # Errors
    /// [`ArgExit::Exit`] for `SystemExit` (help: 0; usage errors: 2, after printing
    /// usage and the message to `sys.stderr`), [`ArgExit::Raise`] for another exception.
    pub fn parse_args(&self, args: &[String]) -> Result<Namespace, ArgExit> {
        // Python reference: argparse.py:1873-1878
        let (namespace, argv) = self.parse_known_args(args)?;
        if !argv.is_empty() {
            return Err(self.error(&format!("unrecognized arguments: {}", argv.join(" "))));
        }
        Ok(namespace)
    }

    /// `parser.parse_known_args(args)`.
    ///
    /// # Errors
    /// As [`ArgumentParser::parse_args`].
    pub fn parse_known_args(&self, args: &[String]) -> Result<(Namespace, Vec<String>), ArgExit> {
        // Python reference: argparse.py:1880-1916
        let args = args.to_vec();
        let mut namespace = Namespace::default();
        for action in &self.actions {
            if action.dest != SUPPRESS
                && !namespace.contains(&action.dest)
                && let ArgDefault::Value(value) = &action.default
            {
                namespace.set(&action.dest, value.clone());
            }
        }
        for (dest, value) in &self.defaults {
            if !namespace.contains(dest) {
                namespace.set(dest, value.clone());
            }
        }
        match self.parse_known_args_inner(args, namespace) {
            Ok(result) => Ok(result),
            Err(ParseErr::Argument(err)) => {
                if self.exit_on_error {
                    Err(self.error(&err.to_str()))
                } else {
                    Err(ArgExit::Raise(err.to_exception()))
                }
            }
            Err(ParseErr::Exit(exit)) => Err(exit),
        }
        // (`_UNRECOGNIZED_ARGS_ATTR` is only set by subparsers: none here.)
    }

    /// `_parse_known_args`.
    fn parse_known_args_inner(&self, arg_strings: Vec<String>, namespace: Namespace) -> Result<(Namespace, Vec<String>), ParseErr> {
        // Python reference: argparse.py:1918-2175 (no fromfile_prefix_chars, no mutually
        // exclusive groups: `action_conflicts` is empty)
        let mut option_string_indices = BTreeMap::new();
        let mut pattern = String::new();
        let mut iter = arg_strings.iter().enumerate();
        while let Some((i, arg_string)) = iter.next() {
            // Python reference: argparse.py:1941-1945 (all args after -- are non-options)
            if arg_string == "--" {
                pattern.push('-');
                for _ in iter.by_ref() {
                    pattern.push('A');
                }
            } else {
                match self.parse_optional(arg_string)? {
                    None => pattern.push('A'),
                    Some(tuple) => {
                        option_string_indices.insert(i, tuple);
                        pattern.push('O');
                    }
                }
            }
        }
        let mut state = ParseState {
            parser: self,
            arg_strings,
            pattern,
            option_string_indices,
            namespace,
            extras: Vec::new(),
            seen_actions: HashSet::new(),
            seen_non_default_actions: HashSet::new(),
        };
        state.run()?;
        let ParseState { namespace, extras, .. } = state;
        Ok((namespace, extras))
    }

    /// `_match_argument`: how many of the pattern's leading arguments the action takes.
    fn match_argument(&self, action: &Action, pattern: &str) -> Result<usize, ParseErr> {
        // Python reference: argparse.py:2205-2225
        let re = compiled(match action.nargs {
            Nargs::Single => &NARGS_SINGLE,
            Nargs::OneOrMore => &NARGS_ONE_OR_MORE,
            Nargs::Zero => &NARGS_ZERO,
        })?;
        match re.match_(pattern).map_err(|e| re_err(&e))? {
            Some(m) => Ok(m.group(1).map_or(0, py_str::len)),
            None => {
                let msg = match action.nargs {
                    // Python reference: argparse.py:2213, 2215
                    Nargs::Single => "expected one argument".to_owned(),
                    Nargs::OneOrMore => "expected at least one argument".to_owned(),
                    // Python reference: argparse.py:2219-2221
                    Nargs::Zero => "expected 0 arguments".to_owned(),
                };
                Err(ParseErr::Argument(ArgumentError::new(action, msg)))
            }
        }
    }

    /// `_parse_optional`.
    fn parse_optional(&self, arg_string: &str) -> Result<Option<OptionTuple>, ArgExit> {
        // Python reference: argparse.py:2243-2298
        let first = arg_string.chars().next();
        if first.is_none() || !self.is_prefix(first) {
            return Ok(None);
        }
        if let Some(&action) = self.option_string_actions.get(arg_string) {
            return Ok(Some(OptionTuple {
                action: Some(action),
                option_string: arg_string.to_owned(),
                sep: None,
                explicit_arg: None,
            }));
        }
        if py_str::len(arg_string) == 1 {
            return Ok(None);
        }
        if let Some((option_string, explicit_arg)) = arg_string.split_once('=')
            && let Some(&action) = self.option_string_actions.get(option_string)
        {
            return Ok(Some(OptionTuple {
                action: Some(action),
                option_string: option_string.to_owned(),
                sep: Some("="),
                explicit_arg: Some(explicit_arg.to_owned()),
            }));
        }
        let mut option_tuples = self.get_option_tuples(arg_string)?;
        if option_tuples.len() > 1 {
            let options: Vec<&str> = option_tuples.iter().map(|t| t.option_string.as_str()).collect();
            // Python reference: argparse.py:2276
            return Err(self.error(&format!("ambiguous option: {arg_string} could match {}", options.join(", "))));
        } else if option_tuples.len() == 1 {
            return Ok(option_tuples.pop());
        }
        // Python reference: argparse.py:2288-2290
        let negative = compiled(&NEGATIVE_NUMBER)
            .and_then(|re| re.match_(arg_string).map_err(|e| re_err(&e)))
            .map_err(ArgExit::Raise)?;
        if negative.is_some() && !self.has_negative_number_optionals {
            return Ok(None);
        }
        // Python reference: argparse.py:2293
        if arg_string.contains(' ') {
            return Ok(None);
        }
        Ok(Some(OptionTuple { action: None, option_string: arg_string.to_owned(), sep: None, explicit_arg: None }))
    }

    /// `_get_option_tuples` (3.11.9).
    fn get_option_tuples(&self, option_string: &str) -> Result<Vec<OptionTuple>, ArgExit> {
        // Python reference: argparse.py:2300-2340
        let mut result = Vec::new();
        let mut chars = option_string.chars();
        let (c0, c1) = (chars.next(), chars.next());
        if c1.is_none() {
            return Err(ArgExit::Raise(index_error("string")));
        }
        if self.is_prefix(c0) && self.is_prefix(c1) {
            if self.allow_abbrev {
                let (option_prefix, sep, explicit_arg) = match option_string.split_once('=') {
                    Some((prefix, arg)) => (prefix, Some("="), Some(arg.to_owned())),
                    None => (option_string, None, None),
                };
                for (candidate, &action) in &self.option_string_actions {
                    if candidate.starts_with(option_prefix) {
                        result.push(OptionTuple {
                            action: Some(action),
                            option_string: candidate.clone(),
                            sep,
                            explicit_arg: explicit_arg.clone(),
                        });
                    }
                }
            }
        } else if self.is_prefix(c0) && !self.is_prefix(c1) {
            let option_prefix = option_string;
            let short_option_prefix: String = option_string.chars().take(2).collect();
            let short_explicit_arg = skip_chars(option_string, 2);
            for (candidate, &action) in &self.option_string_actions {
                if *candidate == short_option_prefix {
                    result.push(OptionTuple {
                        action: Some(action),
                        option_string: candidate.clone(),
                        sep: Some(""),
                        explicit_arg: Some(short_explicit_arg.clone()),
                    });
                } else if candidate.starts_with(option_prefix) {
                    result.push(OptionTuple {
                        action: Some(action),
                        option_string: candidate.clone(),
                        sep: None,
                        explicit_arg: None,
                    });
                }
            }
        } else {
            // Python reference: argparse.py:2337
            return Err(self.error(&format!("unexpected option string: {option_string}")));
        }
        Ok(result)
    }

    /// `_get_values` for an optional (`--` is only removed for positionals).
    fn get_values(&self, action: &Action, mut arg_strings: Vec<String>) -> ArgValue {
        // Python reference: argparse.py:2475-2529 (OPTIONAL, ZERO_OR_MORE, REMAINDER,
        // PARSER and SUPPRESS nargs are never declared; choices are never set, so
        // `_check_value` accepts everything)
        if action.option_strings.is_empty()
            && let Some(pos) = arg_strings.iter().position(|s| s == "--")
        {
            arg_strings.remove(pos);
        }
        if arg_strings.len() == 1 && action.nargs == Nargs::Single {
            match arg_strings.pop() {
                Some(arg_string) => ArgValue::Str(self.get_value(action, arg_string)),
                None => ArgValue::List(Vec::new()),
            }
        } else {
            ArgValue::List(arg_strings.into_iter().map(|s| self.get_value(action, s)).collect())
        }
    }

    /// `_get_value`: `type_func(arg_string)`; `str` and `identity` return the string.
    fn get_value(&self, action: &Action, arg_string: String) -> String {
        // Python reference: argparse.py:2531-2555 (neither function raises)
        match action.type_func {
            TypeFunc::Identity | TypeFunc::Str => arg_string,
        }
    }

    /// `action(parser, namespace, values, option_string)`.
    fn call_action(&self, action: &Action, namespace: &mut Namespace, values: ArgValue) -> Result<(), ParseErr> {
        match action.kind {
            // Python reference: argparse.py:958-959
            ActionName::Store => namespace.set(&action.dest, values),
            // Python reference: argparse.py:981-982
            ActionName::StoreTrue | ActionName::StoreFalse => namespace.set(&action.dest, action.const_value.clone()),
            ActionName::Append => {
                // Python reference: argparse.py:1050-1054, `_copy_items` argparse.py:140-150
                let mut items = match namespace.get(&action.dest) {
                    None | Some(ArgValue::None) => Vec::new(),
                    Some(ArgValue::List(items)) => items.clone(),
                    Some(ArgValue::Str(_)) => {
                        return Err(PyException::builtin("AttributeError", "'str' object has no attribute 'append'").into());
                    }
                    Some(ArgValue::Bool(_)) => {
                        return Err(PyException::builtin("AttributeError", "'bool' object has no attribute 'append'").into());
                    }
                };
                match values {
                    ArgValue::Str(value) => items.push(value),
                    // CATCH-ALL: append with nargs != None (a list of lists) is not declared by CPACT.
                    _ => {
                        return Err(PyException::builtin("NotImplementedError", "argparse append of a list value is not ported").into());
                    }
                }
                namespace.set(&action.dest, ArgValue::List(items));
            }
            ActionName::Help => {
                // Python reference: argparse.py:1121-1123
                self.print_help(None).map_err(ArgExit::Raise)?;
                return Err(ParseErr::Exit(self.exit(0, None)));
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------- help

    fn get_formatter(&self) -> HelpFormatter<'_> {
        // Python reference: argparse.py:2597-2598, argparse.py:164-190
        let (columns, _lines) = get_terminal_size_with(self.env.as_ref(), self.probe.as_ref());
        HelpFormatter::new(self, columns.saturating_sub(2))
    }

    /// `parser.format_usage()`.
    ///
    /// # Errors
    /// Exceptions from the formatter (regex engine limits, `textwrap` width checks).
    pub fn format_usage(&self) -> Result<String, PyException> {
        // Python reference: argparse.py:2568-2572
        let mut formatter = self.get_formatter();
        formatter.add_usage();
        formatter.format_help()
    }

    /// `parser.format_help()`.
    ///
    /// # Errors
    /// As [`ArgumentParser::format_usage`].
    pub fn format_help(&self) -> Result<String, PyException> {
        // Python reference: argparse.py:2574-2595
        let mut formatter = self.get_formatter();
        formatter.add_usage();
        formatter.add_text(self.description.as_deref());
        for group in &self.action_groups {
            formatter.start_section(&group.title);
            formatter.add_text(group.description.as_deref());
            formatter.add_arguments(&group.actions);
            formatter.end_section();
        }
        // (epilog is None)
        formatter.format_help()
    }

    /// `parser.print_usage(file)` (`None`: `sys.stdout`).
    ///
    /// # Errors
    /// A formatter exception, or a write error `_print_message` does not swallow.
    pub fn print_usage(&self, file: Option<Arc<dyn TextStream>>) -> Result<(), PyException> {
        // Python reference: argparse.py:2603-2606
        let file = file.unwrap_or_else(py_sys::stdout);
        self.print_message(&self.format_usage()?, Some(file))
    }

    /// `parser.print_help(file)` (`None`: `sys.stdout`).
    ///
    /// # Errors
    /// As [`ArgumentParser::print_usage`].
    pub fn print_help(&self, file: Option<Arc<dyn TextStream>>) -> Result<(), PyException> {
        // Python reference: argparse.py:2608-2611
        let file = file.unwrap_or_else(py_sys::stdout);
        self.print_message(&self.format_help()?, Some(file))
    }

    /// `_print_message`: `file.write(message)`, swallowing `AttributeError`/`OSError`.
    fn print_message(&self, message: &str, file: Option<Arc<dyn TextStream>>) -> Result<(), PyException> {
        // Python reference: argparse.py:2613-2619
        if message.is_empty() {
            return Ok(());
        }
        let file = file.unwrap_or_else(py_sys::stderr);
        match file.write(message) {
            Ok(()) | Err(StreamError::Os { .. }) => Ok(()),
            Err(StreamError::Other(exc)) if exc.is_os_error() || exc.type_name() == "AttributeError" => Ok(()),
            Err(err) => Err(PyException::from(err)),
        }
    }

    /// `parser.exit(status, message)`: writes `message` to `sys.stderr` and returns the
    /// `SystemExit(status)` to propagate (or the exception the write raised).
    #[must_use]
    pub fn exit(&self, status: i32, message: Option<&str>) -> ArgExit {
        // Python reference: argparse.py:2624-2627
        if let Some(message) = message.filter(|m| !m.is_empty())
            && let Err(exc) = self.print_message(message, Some(py_sys::stderr()))
        {
            return ArgExit::Raise(exc);
        }
        ArgExit::Exit(status)
    }

    /// `parser.error(message)`: usage and `prog: error: message` on `sys.stderr`, then
    /// `SystemExit(2)` (returned, to propagate).
    #[must_use]
    pub fn error(&self, message: &str) -> ArgExit {
        // Python reference: argparse.py:2629-2640
        if let Err(exc) = self.print_usage(Some(py_sys::stderr())) {
            return ArgExit::Raise(exc);
        }
        self.exit(2, Some(&format!("{}: error: {message}\n", self.prog)))
    }
}

/// The locals of `_parse_known_args` its nested functions share.
struct ParseState<'p> {
    parser: &'p ArgumentParser,
    arg_strings: Vec<String>,
    pattern: String,
    option_string_indices: BTreeMap<usize, OptionTuple>,
    namespace: Namespace,
    extras: Vec<String>,
    seen_actions: HashSet<usize>,
    seen_non_default_actions: HashSet<usize>,
}

impl<'p> ParseState<'p> {
    fn action(&self, index: usize) -> Result<&'p Action, ParseErr> {
        self.parser.actions.get(index).ok_or_else(|| index_error("list").into())
    }

    fn arg_slice(&self, start: usize, stop: usize) -> Vec<String> {
        self.arg_strings.get(start..stop.min(self.arg_strings.len())).map(<[String]>::to_vec).unwrap_or_default()
    }

    /// The main loop of `_parse_known_args` and its final checks.
    fn run(&mut self) -> Result<(), ParseErr> {
        // Python reference: argparse.py:2096-2131
        let max_option_string_index = self.option_string_indices.keys().next_back().copied();
        let mut start_index: usize = 0;
        while max_option_string_index.is_some_and(|max| start_index <= max) {
            let Some(next_option_string_index) = self.option_string_indices.range(start_index..).next().map(|(k, _)| *k)
            else {
                break;
            };
            if start_index != next_option_string_index {
                let positionals_end_index = self.consume_positionals(start_index);
                if positionals_end_index > start_index {
                    start_index = positionals_end_index;
                    continue;
                }
                start_index = positionals_end_index;
            }
            if !self.option_string_indices.contains_key(&start_index) {
                let strings = self.arg_slice(start_index, next_option_string_index);
                self.extras.extend(strings);
                start_index = next_option_string_index;
            }
            start_index = self.consume_optional(start_index)?;
        }
        let stop_index = self.consume_positionals(start_index);
        let rest = self.arg_slice(stop_index, self.arg_strings.len());
        self.extras.extend(rest);

        // Python reference: argparse.py:2133-2157
        let mut required_actions = Vec::new();
        for (index, action) in self.parser.actions.iter().enumerate() {
            if self.seen_actions.contains(&index) {
                continue;
            }
            if action.required {
                required_actions.push(get_action_name(action));
            } else if let ArgDefault::Value(ArgValue::Str(default)) = &action.default
                && self.namespace.get(&action.dest) == Some(&ArgValue::Str(default.clone()))
            {
                // (`action.default is getattr(namespace, action.dest)`: identity is
                // approximated by equality; `type` is the identity, so either way the
                // attribute keeps its value.)
                let value = self.parser.get_value(action, default.clone());
                self.namespace.set(&action.dest, ArgValue::Str(value));
            }
        }
        if !required_actions.is_empty() {
            let mut names = Vec::new();
            for (i, name) in required_actions.into_iter().enumerate() {
                match name {
                    Some(name) => names.push(name),
                    None => {
                        return Err(PyException::builtin(
                            "TypeError",
                            format!("sequence item {i}: expected str instance, NoneType found"),
                        )
                        .into());
                    }
                }
            }
            // Python reference: argparse.py:2156
            return Err(self.parser.error(&format!("the following arguments are required: {}", names.join(", "))).into());
        }
        // (no mutually exclusive groups: argparse.py:2159-2172)
        Ok(())
    }

    /// `consume_positionals`: no positional actions exist, so `_match_arguments_partial`
    /// matches nothing and the index does not move.
    fn consume_positionals(&self, start_index: usize) -> usize {
        // Python reference: argparse.py:2076-2091
        start_index
    }

    /// `take_action`.
    fn take_action(&mut self, index: usize, argument_strings: Vec<String>) -> Result<(), ParseErr> {
        // Python reference: argparse.py:1965-1983
        let parser = self.parser;
        let action = self.action(index)?;
        self.seen_actions.insert(index);
        let argument_values = parser.get_values(action, argument_strings);
        // (`argument_values is not action.default`, approximated by equality; there are
        // no conflicting actions to check)
        if action.default != ArgDefault::Value(argument_values.clone()) {
            self.seen_non_default_actions.insert(index);
        }
        parser.call_action(action, &mut self.namespace, argument_values)
    }

    /// `consume_optional`.
    fn consume_optional(&mut self, start_index: usize) -> Result<usize, ParseErr> {
        // Python reference: argparse.py:1986-2073
        let Some(tuple) = self.option_string_indices.get(&start_index).cloned() else {
            return Err(PyException::builtin("KeyError", start_index.to_string()).into());
        };
        let OptionTuple { mut action, mut option_string, mut sep, mut explicit_arg } = tuple;
        let parser = self.parser;
        let mut action_tuples: Vec<(usize, Vec<String>)> = Vec::new();
        let stop;
        loop {
            // Python reference: argparse.py:2000-2002
            let Some(index) = action else {
                let arg = self.arg_slice(start_index, start_index.saturating_add(1));
                self.extras.extend(arg);
                return Ok(start_index.saturating_add(1));
            };
            let current = self.action(index)?;
            if let Some(explicit) = explicit_arg.take() {
                // Python reference: argparse.py:2006-2051
                let arg_count = parser.match_argument(current, "A")?;
                let second = option_string.chars().nth(1);
                if second.is_none() {
                    return Err(index_error("string").into());
                }
                if arg_count == 0 && !parser.is_prefix(second) && !explicit.is_empty() {
                    let explicit_first = explicit.chars().next();
                    if sep.is_some_and(|s| !s.is_empty()) || parser.is_prefix(explicit_first) {
                        // Python reference: argparse.py:2018
                        let msg = format!("ignored explicit argument {}", str_repr(&explicit));
                        return Err(ParseErr::Argument(ArgumentError::new(current, msg)));
                    }
                    action_tuples.push((index, Vec::new()));
                    let ch = option_string.chars().next().unwrap_or_default();
                    option_string = format!("{ch}{}", explicit_first.unwrap_or_default());
                    if let Some(&next) = parser.option_string_actions.get(&option_string) {
                        action = Some(next);
                        let rest = skip_chars(&explicit, 1);
                        if rest.is_empty() {
                            sep = None;
                            explicit_arg = None;
                        } else if let Some(after) = rest.strip_prefix('=') {
                            sep = Some("=");
                            explicit_arg = Some(after.to_owned());
                        } else {
                            sep = Some("");
                            explicit_arg = Some(rest);
                        }
                    } else {
                        self.extras.push(format!("{ch}{explicit}"));
                        stop = start_index.saturating_add(1);
                        break;
                    }
                } else if arg_count == 1 {
                    stop = start_index.saturating_add(1);
                    action_tuples.push((index, vec![explicit]));
                    break;
                } else {
                    // Python reference: argparse.py:2049
                    let msg = format!("ignored explicit argument {}", str_repr(&explicit));
                    return Err(ParseErr::Argument(ArgumentError::new(current, msg)));
                }
            } else {
                // Python reference: argparse.py:2056-2063
                let start = start_index.saturating_add(1);
                let selected_patterns: String = self.pattern.chars().skip(start).collect();
                let arg_count = parser.match_argument(current, &selected_patterns)?;
                stop = start.saturating_add(arg_count);
                let args = self.arg_slice(start, stop);
                action_tuples.push((index, args));
                break;
            }
        }
        // Python reference: argparse.py:2067-2070
        for (index, args) in action_tuples {
            self.take_action(index, args)?;
        }
        Ok(stop)
    }
}

// ------------------------------------------------------------------------------ HelpFormatter

/// An item of a formatter section (`(func, args)` in Python), formatted lazily.
enum Item {
    Usage,
    Text(String),
    Action(usize),
    Section(Section),
}

/// `HelpFormatter._Section`.
struct Section {
    heading: Option<String>,
    has_parent: bool,
    items: Vec<Item>,
}

/// `argparse.HelpFormatter` (`indent_increment=2`, `max_help_position=24`).
struct HelpFormatter<'p> {
    parser: &'p ArgumentParser,
    prog: String,
    indent_increment: i64,
    max_help_position: i64,
    width: i64,
    current_indent: i64,
    action_max_length: i64,
    sections: Vec<Section>,
}

impl<'p> HelpFormatter<'p> {
    fn new(parser: &'p ArgumentParser, width: i64) -> Self {
        // Python reference: argparse.py:164-190
        let indent_increment: i64 = 2;
        let max_help_position: i64 = 24;
        Self {
            parser,
            prog: parser.prog.clone(),
            indent_increment,
            max_help_position: max_help_position.min(width.saturating_sub(20).max(indent_increment.saturating_mul(2))),
            width,
            current_indent: 0,
            action_max_length: 0,
            sections: vec![Section { heading: None, has_parent: false, items: Vec::new() }],
        }
    }

    fn indent(&mut self) {
        // Python reference: argparse.py:195-197
        // (`_level` is never read by the formatting code.)
        self.current_indent = self.current_indent.saturating_add(self.indent_increment);
    }

    fn dedent(&mut self) {
        // Python reference: argparse.py:199-202
        self.current_indent = self.current_indent.saturating_sub(self.indent_increment);
    }

    fn add_item(&mut self, item: Item) {
        if let Some(section) = self.sections.last_mut() {
            section.items.push(item);
        }
    }

    fn start_section(&mut self, heading: &str) {
        // Python reference: argparse.py:242-246
        self.indent();
        self.sections.push(Section { heading: Some(heading.to_owned()), has_parent: true, items: Vec::new() });
    }

    fn end_section(&mut self) {
        // Python reference: argparse.py:248-250 (the section item was added to its parent
        // at start_section; nothing was added to the parent since, so the order is equal)
        if self.sections.len() > 1
            && let Some(section) = self.sections.pop()
        {
            self.add_item(Item::Section(section));
        }
        self.dedent();
    }

    fn add_text(&mut self, text: Option<&str>) {
        // Python reference: argparse.py:252-254
        if let Some(text) = text.filter(|t| *t != SUPPRESS) {
            self.add_item(Item::Text(text.to_owned()));
        }
    }

    fn add_usage(&mut self) {
        // Python reference: argparse.py:256-259 (usage=None, actions=parser._actions, no groups)
        self.add_item(Item::Usage);
    }

    fn add_arguments(&mut self, actions: &[usize]) {
        // Python reference: argparse.py:261-283
        for &index in actions {
            let Some(action) = self.parser.actions.get(index) else { continue };
            if action.help_is_suppress() {
                continue;
            }
            let invocation_length = plen(&self.format_action_invocation(action));
            let action_length = invocation_length.saturating_add(self.current_indent);
            self.action_max_length = self.action_max_length.max(action_length);
            self.add_item(Item::Action(index));
        }
    }

    fn format_help(&mut self) -> Result<String, PyException> {
        // Python reference: argparse.py:286-291
        let Some(root) = self.sections.drain(..).next() else {
            return Ok(String::new());
        };
        let mut help = self.format_section(&root)?;
        if !help.is_empty() {
            help = sub(&LONG_BREAK, "\n\n", &help)?;
            help = format!("{}\n", help.trim_matches('\n'));
        }
        Ok(help)
    }

    fn format_section(&mut self, section: &Section) -> Result<String, PyException> {
        // Python reference: argparse.py:212-234
        if section.has_parent {
            self.indent();
        }
        let mut parts = Vec::with_capacity(section.items.len());
        for item in &section.items {
            parts.push(self.format_item(item)?);
        }
        let item_help = join_parts(&parts);
        if section.has_parent {
            self.dedent();
        }
        if item_help.is_empty() {
            return Ok(String::new());
        }
        let heading = match section.heading.as_deref().filter(|h| *h != SUPPRESS) {
            // Python reference: argparse.py:228-229
            Some(heading) => format!("{}{heading}:\n", pad(self.current_indent)),
            None => String::new(),
        };
        Ok(join_parts(&["\n".to_owned(), heading, item_help, "\n".to_owned()]))
    }

    fn format_item(&mut self, item: &Item) -> Result<String, PyException> {
        match item {
            Item::Usage => self.format_usage(None),
            Item::Text(text) => self.format_text(text),
            Item::Action(index) => match self.parser.actions.get(*index) {
                Some(action) => self.format_action(action),
                None => Err(index_error("list")),
            },
            Item::Section(section) => self.format_section(section),
        }
    }

    /// `_format_usage(usage=None, actions=parser._actions, groups=[], prefix)`.
    fn format_usage(&self, prefix: Option<&str>) -> Result<String, PyException> {
        // Python reference: argparse.py:298-391 ('usage: ' at argparse.py:300)
        let prefix = prefix.unwrap_or("usage: ");
        let actions = &self.parser.actions;
        let usage = if actions.is_empty() {
            self.prog.clone()
        } else {
            let prog = self.prog.clone();
            let mut optionals = Vec::new();
            let mut positionals = Vec::new();
            for (index, action) in actions.iter().enumerate() {
                if action.option_strings.is_empty() {
                    positionals.push(index);
                } else {
                    optionals.push(index);
                }
            }
            let all: Vec<usize> = optionals.iter().chain(positionals.iter()).copied().collect();
            let action_usage = self.format_actions_usage(&all)?;
            let mut usage = [prog.as_str(), action_usage.as_str()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ");

            // Python reference: argparse.py:329-330
            let text_width = self.width.saturating_sub(self.current_indent);
            if plen(prefix).saturating_add(plen(&usage)) > text_width {
                let opt_usage = self.format_actions_usage(&optionals)?;
                let pos_usage = self.format_actions_usage(&positionals)?;
                let opt_parts = usage_parts(&opt_usage)?;
                let pos_parts = usage_parts(&pos_usage)?;
                // Python reference: argparse.py:342-343
                if opt_parts.join(" ") != opt_usage || pos_parts.join(" ") != pos_usage {
                    return Err(PyException::builtin("AssertionError", ""));
                }

                let lines: Vec<String> = if i128::from(plen(prefix)).saturating_add(i128::from(plen(&prog))).saturating_mul(4)
                    <= i128::from(text_width).saturating_mul(3)
                {
                    // Python reference: argparse.py:367-376 (`<= 0.75 * text_width`)
                    let indent = pad(plen(prefix).saturating_add(plen(&prog)).saturating_add(1));
                    if !opt_parts.is_empty() {
                        let first: Vec<String> = std::iter::once(prog.clone()).chain(opt_parts.iter().cloned()).collect();
                        let mut lines = get_lines(&first, &indent, Some(prefix), text_width)?;
                        lines.extend(get_lines(&pos_parts, &indent, None, text_width)?);
                        lines
                    } else if !pos_parts.is_empty() {
                        let first: Vec<String> = std::iter::once(prog.clone()).chain(pos_parts.iter().cloned()).collect();
                        get_lines(&first, &indent, Some(prefix), text_width)?
                    } else {
                        vec![prog.clone()]
                    }
                } else {
                    // Python reference: argparse.py:378-386
                    let indent = pad(plen(prefix));
                    let parts: Vec<String> = opt_parts.iter().chain(pos_parts.iter()).cloned().collect();
                    let mut lines = get_lines(&parts, &indent, None, text_width)?;
                    if lines.len() > 1 {
                        lines = Vec::new();
                        lines.extend(get_lines(&opt_parts, &indent, None, text_width)?);
                        lines.extend(get_lines(&pos_parts, &indent, None, text_width)?);
                    }
                    std::iter::once(prog.clone()).chain(lines).collect()
                };
                usage = lines.join("\n");
            }
            usage
        };
        // Python reference: argparse.py:391
        Ok(format!("{prefix}{usage}\n\n"))
    }

    /// `_format_actions_usage(actions, groups=[])`.
    fn format_actions_usage(&self, actions: &[usize]) -> Result<String, PyException> {
        // Python reference: argparse.py:394-507 (no groups: no inserts)
        let mut parts: Vec<Option<String>> = Vec::new();
        for &index in actions {
            let Some(action) = self.parser.actions.get(index) else {
                return Err(index_error("list"));
            };
            if action.help_is_suppress() {
                parts.push(None);
            } else if action.option_strings.is_empty() {
                parts.push(Some(self.format_args(action, &action.dest)));
            } else {
                let option_string = action.option_strings.first().cloned().unwrap_or_default();
                let mut part = if action.nargs == Nargs::Zero {
                    action.format_usage()
                } else {
                    let default = cpact_pyshim::py_str::upper(&action.dest);
                    // Python reference: argparse.py:482
                    format!("{option_string} {}", self.format_args(action, &default))
                };
                if !action.required {
                    // Python reference: argparse.py:486
                    part = format!("[{part}]");
                }
                parts.push(Some(part));
            }
        }
        let text = parts.into_iter().flatten().collect::<Vec<_>>().join(" ");
        let text = sub(&OPEN_SPACE, r"\1", &text)?;
        let text = sub(&SPACE_CLOSE, r"\1", &text)?;
        let text = sub(&EMPTY_GROUP, "", &text)?;
        Ok(py_str::strip(&text).to_owned())
    }

    /// `_format_text`.
    fn format_text(&self, text: &str) -> Result<String, PyException> {
        // Python reference: argparse.py:509-514
        let text = if text.contains("%(prog)") {
            let prog = self.prog.clone();
            percent_format(text, &|name: &str| Ok((name == "prog").then(|| (prog.clone(), str_repr(&prog)))))?
        } else {
            text.to_owned()
        };
        let text_width = self.width.saturating_sub(self.current_indent).max(11);
        let indent = pad(self.current_indent);
        Ok(format!("{}\n\n", fill_text(&text, text_width, &indent)?))
    }

    /// `_format_action`.
    fn format_action(&self, action: &Action) -> Result<String, PyException> {
        // Python reference: argparse.py:516-562
        let help_position = self.action_max_length.saturating_add(2).min(self.max_help_position);
        let help_width = self.width.saturating_sub(help_position).max(11);
        let action_width = help_position.saturating_sub(self.current_indent).saturating_sub(2);
        let mut action_header = self.format_action_invocation(action);
        let help = action.help.as_deref().filter(|h| !h.is_empty());

        let mut indent_first = 0;
        if help.is_none() {
            action_header = format!("{}{action_header}\n", pad(self.current_indent));
        } else if plen(&action_header) <= action_width {
            action_header = format!("{}{}  ", pad(self.current_indent), ljust(&action_header, action_width));
            indent_first = 0;
        } else {
            action_header = format!("{}{action_header}\n", pad(self.current_indent));
            indent_first = help_position;
        }

        let mut parts = vec![action_header.clone()];
        if let Some(help) = help.filter(|h| !py_str::strip(h).is_empty()) {
            let help_text = self.expand_help(action, help)?;
            if !help_text.is_empty() {
                let help_lines = split_lines(&help_text, help_width)?;
                let Some(first) = help_lines.first() else {
                    return Err(index_error("list"));
                };
                parts.push(format!("{}{first}\n", pad(indent_first)));
                for line in help_lines.iter().skip(1) {
                    parts.push(format!("{}{line}\n", pad(help_position)));
                }
            }
        } else if !action_header.ends_with('\n') {
            parts.push("\n".to_owned());
        }
        // (no subactions)
        Ok(join_parts(&parts))
    }

    /// `_format_action_invocation`.
    fn format_action_invocation(&self, action: &Action) -> String {
        // Python reference: argparse.py:564-586
        if action.option_strings.is_empty() {
            return action.metavar.clone().unwrap_or_else(|| action.dest.clone());
        }
        if action.nargs == Nargs::Zero {
            return action.option_strings.join(", ");
        }
        let default = cpact_pyshim::py_str::upper(&action.dest);
        let args_string = self.format_args(action, &default);
        action.option_strings.iter().map(|o| format!("{o} {args_string}")).collect::<Vec<_>>().join(", ")
    }

    /// `_format_args` with `_metavar_formatter` (no tuple metavars, no choices).
    fn format_args(&self, action: &Action, default_metavar: &str) -> String {
        // Python reference: argparse.py:588-630
        let metavar = action.metavar.as_deref().unwrap_or(default_metavar);
        match action.nargs {
            Nargs::Single => metavar.to_owned(),
            Nargs::OneOrMore => format!("{metavar} [{metavar} ...]"),
            Nargs::Zero => String::new(),
        }
    }

    /// `_expand_help`: `help % dict(vars(action), prog=prog)` without SUPPRESS values.
    fn expand_help(&self, action: &Action, help: &str) -> Result<String, PyException> {
        // Python reference: argparse.py:632-643
        if !help.contains('%') {
            return Ok(help.to_owned());
        }
        let both = |s: String| Some((s.clone(), str_repr(&s)));
        let value = |v: &ArgValue| Some((v.py_str(), v.py_repr()));
        let lookup = |name: &str| -> Result<Option<(String, String)>, PyException> {
            Ok(match name {
                "option_strings" => value(&ArgValue::List(action.option_strings.clone())),
                "dest" if action.dest != SUPPRESS => both(action.dest.clone()),
                "nargs" => match action.nargs {
                    Nargs::Single => value(&ArgValue::None),
                    Nargs::OneOrMore => both("+".to_owned()),
                    Nargs::Zero => Some(("0".to_owned(), "0".to_owned())),
                },
                "const" => value(&action.const_value),
                "default" => match &action.default {
                    ArgDefault::Value(v) => value(v),
                    ArgDefault::Suppress => None,
                },
                "type" => match action.type_func {
                    TypeFunc::Identity => value(&ArgValue::None),
                    TypeFunc::Str => both("str".to_owned()),
                },
                "choices" => value(&ArgValue::None),
                "required" => value(&ArgValue::Bool(action.required)),
                "help" => both(help.to_owned()),
                "metavar" => value(&action.metavar.clone().map_or(ArgValue::None, ArgValue::Str)),
                "container" => {
                    return Err(PyException::builtin("NotImplementedError", "argparse %(container)s is not ported"));
                }
                "prog" => both(self.prog.clone()),
                // CATCH-ALL: any other key is missing (KeyError).
                _ => None,
            })
        };
        percent_format(help, &lookup)
    }
}

/// `_join_parts`: the non-empty parts concatenated (no part is ever `SUPPRESS`).
fn join_parts(parts: &[String]) -> String {
    // Python reference: argparse.py:293-296
    parts.iter().filter(|p| !p.is_empty()).map(String::as_str).collect()
}

/// `re.findall(part_regexp, text)`.
fn usage_parts(text: &str) -> Result<Vec<String>, PyException> {
    let items = compiled(&USAGE_PART)?.findall(text).map_err(|e| re_err(&e))?;
    Ok(items
        .into_iter()
        .map(|item| match item {
            FindAllItem::Str(s) => s.to_owned(),
            FindAllItem::Tuple(groups) => groups.concat(),
        })
        .collect())
}

/// `get_lines` (nested in `_format_usage`).
fn get_lines(parts: &[String], indent: &str, prefix: Option<&str>, text_width: i64) -> Result<Vec<String>, PyException> {
    // Python reference: argparse.py:346-364
    let mut lines = Vec::new();
    let mut line: Vec<&str> = Vec::new();
    let mut line_len = match prefix {
        Some(prefix) => plen(prefix).saturating_sub(1),
        None => plen(indent).saturating_sub(1),
    };
    for part in parts {
        if line_len.saturating_add(1).saturating_add(plen(part)) > text_width && !line.is_empty() {
            lines.push(format!("{indent}{}", line.join(" ")));
            line.clear();
            line_len = plen(indent).saturating_sub(1);
        }
        line.push(part);
        line_len = line_len.saturating_add(plen(part)).saturating_add(1);
    }
    if !line.is_empty() {
        lines.push(format!("{indent}{}", line.join(" ")));
    }
    if prefix.is_some() {
        let Some(first) = lines.first_mut() else {
            return Err(index_error("list"));
        };
        *first = skip_chars(first, py_str::len(indent));
    }
    Ok(lines)
}

/// `_split_lines`.
fn split_lines(text: &str, width: i64) -> Result<Vec<String>, PyException> {
    // Python reference: argparse.py:655-660
    let text = sub(&WHITESPACE, " ", text)?;
    textwrap::wrap(py_str::strip(&text), width).map_err(|e| e.to_py_exception())
}

/// `_fill_text`: `textwrap.fill(text, width, initial_indent=indent, subsequent_indent=indent)`.
fn fill_text(text: &str, width: i64, indent: &str) -> Result<String, PyException> {
    // Python reference: argparse.py:662-667
    let text = sub(&WHITESPACE, " ", text)?;
    if !indent.is_empty() {
        // Text items only exist at the root level (description; epilog and group
        // descriptions are None), where the indent is ''.
        return Err(PyException::builtin("NotImplementedError", "argparse indented text is not ported"));
    }
    let lines = textwrap::wrap(py_str::strip(&text), width).map_err(|e| e.to_py_exception())?;
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpact_pyshim::py_env::MapEnv;

    fn env(columns: Option<&str>) -> MapEnv {
        MapEnv::new(columns.map(|c| ("COLUMNS".to_owned(), c.to_owned())))
    }

    #[test]
    fn terminal_size_reads_columns_like_python_int() {
        let none = || None;
        assert_eq!(get_terminal_size_with(&env(None), &none), (80, 24));
        assert_eq!(get_terminal_size_with(&env(Some(" 90 ")), &none), (90, 24));
        assert_eq!(get_terminal_size_with(&env(Some("abc")), &none), (80, 24));
        assert_eq!(get_terminal_size_with(&env(Some("0")), &none), (80, 24));
        assert_eq!(get_terminal_size_with(&env(Some("-5")), &none), (80, 24));
        assert_eq!(get_terminal_size_with(&env(Some("1_00")), &none), (100, 24));
        assert_eq!(get_terminal_size_with(&env(Some("99999999999999999999999")), &none).0, i64::MAX);
        let console = || Some((132, 0));
        assert_eq!(get_terminal_size_with(&env(None), &console), (132, 24));
    }

    #[test]
    fn namespace_repr_and_accessors() {
        let mut ns = Namespace::default();
        ns.set("b", ArgValue::List(vec!["x".to_owned(), "it's".to_owned()]));
        ns.set("a", ArgValue::Str("v".to_owned()));
        ns.set("not-ident", ArgValue::Bool(true));
        ns.set("n", ArgValue::None);
        assert_eq!(ns.py_repr(), "Namespace(b=['x', \"it's\"], a='v', n=None, **{'not-ident': True})");
        assert_eq!(ns.str_opt("a"), Some("v"));
        assert_eq!(ns.list("b").map(<[String]>::len), Some(2));
        assert!(ns.flag("not-ident"));
        assert!(!ns.flag("n"));
        assert!(!ns.flag("missing"));
    }

    #[test]
    fn add_argument_errors() {
        let mut p = ArgumentParser::new("prog", None);
        let err = p.add_argument(&["--help"], Kwargs::new()).unwrap_err();
        assert_eq!(err.message, "argument --help: conflicting option string: --help");
        let err = p.add_argument(&["--x", "y"], Kwargs::new()).unwrap_err();
        assert_eq!(err.message, "invalid option string 'y': must start with a character '-'");
        let err = p.add_argument(&["--"], Kwargs::new()).unwrap_err();
        assert_eq!(err.message, "dest= is required for options like '--'");
        let err = p.add_argument(&["--s"], Kwargs::new().nargs(Nargs::Zero)).unwrap_err();
        assert!(err.message.starts_with("nargs for store actions must be != 0"));
        let err = p.add_argument(&["--t"], Kwargs::new().action(ActionName::StoreTrue).type_func(TypeFunc::Str)).unwrap_err();
        assert_eq!(err.message, "_StoreTrueAction.__init__() got an unexpected keyword argument 'type'");
        p.add_argument(&["--no-x"], Kwargs::new().action(ActionName::StoreFalse)).unwrap();
        assert_eq!(p.actions().last().map(Action::dest), Some("no_x"));
    }

    #[test]
    fn percent_format_mapping() {
        let lookup = |n: &str| Ok((n == "prog").then(|| ("p".to_owned(), "'p'".to_owned())));
        assert_eq!(percent_format("%(prog)s: 100%% %(prog)r", &lookup).unwrap(), "p: 100% 'p'");
        assert_eq!(percent_format("%(x)s", &lookup).unwrap_err().message, "'x'");
    }
}
