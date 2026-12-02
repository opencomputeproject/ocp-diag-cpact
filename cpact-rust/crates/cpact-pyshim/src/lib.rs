// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python-semantics helpers shared by every CPACT crate. No CPACT Python source maps
//! here; the crate exists because a faithful translation needs CPython's behaviour
//! for values, formatting, indexing, `str` methods, JSON, regexes (P34) and YAML (P35).
//!
//! Module index (one implementation each; later crates must not re-implement these):
//!
//! | Module | Python |
//! |---|---|
//! | [`value`] | `PyValue`/`PyDict`/`PyKey` (dict-key equality, truthiness, `tp_name`) |
//! | [`py_index`] | sequence indexing/slicing with Python's clamping |
//! | [`py_fmt`] | `repr()`/`str()`/`%`-free number formatting |
//! | [`py_str`] | `str` predicates and methods (Unicode 14 tables), `str.center`, `str.lower()`/`str.upper()` |
//! | [`py_unicodedata`] | `unicodedata.normalize("NFKC")` (identifiers), `\N{...}` name lookup, `unicodedata.name` |
//! | [`py_builtins`] | `float()`, int → float, `hash()` (dict-key hashability) |
//! | [`py_ops`] | `int()` (big ints, Unicode digits, 4300-digit limit, exception texts, C `long` narrowing), `round`, `format(x, ".Nf")`, iteration, `in`, `len()`, `<`, `dict.get` on a value |
//! | [`py_exception`] | the one Python exception type, `OSError` text/class tables (incl. `filename2`), `traceback` text |
//! | [`py_io`] | `open()` text I/O (`OSError` text with the file name), codecs, newlines, `TextIOWrapper` chunked decoding, text-I/O exceptions |
//! | [`py_sys`] | `sys.stdout`/`sys.stderr`, `sys.argv`, `print`, `excepthook`, `atexit`, exit status |
//! | [`py_logging`] | stdlib `logging` |
//! | [`py_warnings`] | `warnings.warn` default action (once-registry) and `showwarning` text |
//! | [`py_datetime`] | `time.time`/`gmtime`/`localtime`/`strftime`, `datetime.now`/`fromtimestamp` |
//! | [`py_env`] | `os.environ` behind a trait (`MapEnv` for tests) |
//! | [`py_os`] | `os.mkdir`/`makedirs`/`listdir`/`replace`/`utime`/`chmod`, `os.walk` (lazy, top-down) |
//! | [`py_tempfile`] | `tempfile.gettempdir`/`mkdtemp`/`mkstemp` |
//! | [`py_shutil`] | `shutil.copy2`/`copyfile`/`copystat`, `rmtree(ignore_errors=True)` |
//! | [`py_os_path`] | `os.path` (`ntpath`/`posixpath`) incl. `exists`/`isdir`/`isfile`/`getmtime`/`relpath` |
//! | [`py_pathlib`] | `str(Path(s))`, `Path.exists()`, `PurePath.name`/`.parent`, `Path.mkdir()`/`.touch()` |
//! | [`py_difflib`] | `difflib.SequenceMatcher(None, a, b).ratio()` |
//! | [`py_sort`] | `list.sort` / `sorted` comparison order |
//! | [`py_csv`] | `csv.writer` / `DictWriter` rows (excel dialect) |
//! | [`py_json`] | `json.dumps`/`json.loads`, chunked `json.dump(indent=)`, JSON exceptions |
//! | [`py_re`] | `re` |
//! | [`py_yaml`] | PyYAML `SafeLoader` / ruamel round-trip (caller-depth `RecursionError` model), loader exceptions |

pub mod py_builtins;
pub mod py_csv;
pub mod py_datetime;
pub mod py_difflib;
pub mod py_env;
pub mod py_exception;
pub mod py_fmt;
pub mod py_index;
pub mod py_io;
pub mod py_json;
pub mod py_logging;
pub mod py_ops;
pub mod py_os;
pub mod py_os_path;
pub mod py_pathlib;
pub mod py_shutil;
pub mod py_sort;
pub mod py_str;
pub mod py_sys;
pub mod py_tempfile;
pub mod py_unicodedata;
pub mod py_warnings;
pub mod py_yaml;
pub mod unicode_tables;
pub mod unicodedata_tables;
pub mod value;

pub mod py_re;

pub use py_exception::{PyException, ToPyException};
pub use value::{PyDate, PyDateTime, PyDict, PyKey, PyValue, RuamelDateTime, RuamelTzName, StrKey};

/// Stack the program must run on. Parsers are iterative, but formatting, encoding,
/// comparing and dropping nested values recurse once per level, bounded by Python's
/// recursion limit (~1000). Debug builds need more than the 1 MiB Windows main-thread
/// stack for that depth, so `cpact` runs its work on a thread with this stack size.
pub const MIN_STACK_BYTES: usize = 8 << 20;

/// CPython version the generated Unicode tables come from.
pub const ORACLE_PYTHON: &str = unicode_tables::PYTHON_VERSION;
/// Unicode database version of the oracle interpreter.
pub const ORACLE_UNICODE: &str = unicode_tables::UNICODE_VERSION;