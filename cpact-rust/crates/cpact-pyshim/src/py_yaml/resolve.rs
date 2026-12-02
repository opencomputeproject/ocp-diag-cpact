// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Implicit tag resolution and the timestamp pattern.
//!
//! Python reference: PyYAML 6.0.3 `yaml/resolver.py` (`Resolver`) and
//! `yaml/constructor.py` (`SafeConstructor.timestamp_regexp`); ruamel.yaml 0.19.1
//! `ruamel/yaml/resolver.py` (`implicit_resolvers`, `VersionedResolver`) and
//! `ruamel/yaml/util.py` (`timestamp_regexp`).
//!
//! Each Python resolver is a `re.X` pattern tried with `regexp.match(value)` on the
//! resolvers registered for the value's first character, in registration order. The
//! patterns below are those regexes with verbose-mode whitespace removed (whitespace
//! inside `[...]` is kept, as Python does) and Python's non-MULTILINE `$` (end of text
//! or before a final `\n`) written as `\n?\z`.

use super::Flavor;
use super::error::{R, Raw, YamlErrorKind};
use regex::Regex;
use std::sync::LazyLock;

pub(crate) const STR: &str = "tag:yaml.org,2002:str";
pub(crate) const SEQ: &str = "tag:yaml.org,2002:seq";
pub(crate) const MAP: &str = "tag:yaml.org,2002:map";
pub(crate) const BOOL: &str = "tag:yaml.org,2002:bool";
pub(crate) const INT: &str = "tag:yaml.org,2002:int";
pub(crate) const FLOAT: &str = "tag:yaml.org,2002:float";
pub(crate) const NULL: &str = "tag:yaml.org,2002:null";
pub(crate) const TIMESTAMP: &str = "tag:yaml.org,2002:timestamp";
pub(crate) const MERGE: &str = "tag:yaml.org,2002:merge";
pub(crate) const VALUE: &str = "tag:yaml.org,2002:value";
pub(crate) const YAML: &str = "tag:yaml.org,2002:yaml";

/// One implicit resolver: tag, pattern, and the first characters it is registered for
/// (`""` stands for the empty value).
struct Implicit {
    tag: &'static str,
    re: Option<Regex>,
    first: &'static [&'static str],
}

const BOOL_FIRST: &[&str] = &["y", "Y", "n", "N", "t", "T", "f", "F", "o", "O"];
const BOOL12_FIRST: &[&str] = &["t", "T", "f", "F"];
const FLOAT_FIRST: &[&str] = &["-", "+", "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "."];
const INT_FIRST: &[&str] = &["-", "+", "0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
const DIGITS: &[&str] = &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];

const PY_BOOL: &str = r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)\n?\z";
const PY_FLOAT: &str = r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\n?\z";
const PY_INT: &str = r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)\n?\z";

const RT11_BOOL: &str = r"^(?:y|Y|yes|Yes|YES|n|N|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)\n?\z";
const RT11_FLOAT: &str = r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+]?[0-9]+)?|[-+]?(?:[0-9][0-9_]*)(?:[eE][-+]?[0-9]+)|\.[0-9_]+(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\n?\z";
const RT11_INT: &str = r"^(?:[-+]?0b[0-1_]+|[-+]?0?[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)\n?\z";

const RT12_BOOL: &str = r"^(?:true|True|TRUE|false|False|FALSE)\n?\z";
const RT12_FLOAT: &str = r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+]?[0-9]+)?|[-+]?(?:[0-9][0-9_]*)(?:[eE][-+]?[0-9]+)|[-+]?\.[0-9_]+(?:[eE][-+][0-9]+)?|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\n?\z";
const RT12_INT: &str = r"^(?:[-+]?0b[0-1_]+|[-+]?0o?[0-7_]+|[-+]?[0-9_]+|[-+]?0x[0-9a-fA-F_]+)\n?\z";

const MERGE_RE: &str = r"^(?:<<)\n?\z";
const NULL_RE: &str = r"^(?:~|null|Null|NULL|)\n?\z";
const TIMESTAMP_RE: &str = r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)\n?\z";
const VALUE_RE: &str = r"^(?:=)\n?\z";
const YAML_RE: &str = r"^(?:!|&|\*)\n?\z";

/// The `timestamp_regexp` both constructors use (ruamel additionally names the `T`
/// separator `t`; the accepted language is identical).
const TIMESTAMP_GROUPS_RE: &str = r"^(?P<year>[0-9][0-9][0-9][0-9])-(?P<month>[0-9][0-9]?)-(?P<day>[0-9][0-9]?)(?:(?:(?P<t>[Tt])|[ \t]+)(?P<hour>[0-9][0-9]?):(?P<minute>[0-9][0-9]):(?P<second>[0-9][0-9])(?:\.(?P<fraction>[0-9]*))?(?:[ \t]*(?P<tz>Z|(?P<tz_sign>[-+])(?P<tz_hour>[0-9][0-9]?)(?::(?P<tz_minute>[0-9][0-9]))?))?)?\n?\z";

/// Compile a pattern written in this file. Every pattern is a constant covered by
/// `every_pattern_compiles`; `None` (never matches) avoids a panic path in shipped code.
fn compile(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

fn implicit(tag: &'static str, pattern: &str, first: &'static [&'static str]) -> Implicit {
    Implicit { tag, re: compile(pattern), first }
}

/// Resolvers shared by every table after bool/float/int, in registration order.
fn common() -> [Implicit; 5] {
    [
        implicit(MERGE, MERGE_RE, &["<"]),
        implicit(NULL, NULL_RE, &["~", "n", "N", ""]),
        implicit(TIMESTAMP, TIMESTAMP_RE, DIGITS),
        implicit(VALUE, VALUE_RE, &["="]),
        implicit(YAML, YAML_RE, &["!", "&", "*"]),
    ]
}

fn table(bool_re: (&str, &'static [&'static str]), float_re: &str, int_re: &str) -> Vec<Implicit> {
    let mut t = vec![
        implicit(BOOL, bool_re.0, bool_re.1),
        implicit(FLOAT, float_re, FLOAT_FIRST),
        implicit(INT, int_re, INT_FIRST),
    ];
    t.extend(common());
    t
}

static PYYAML: LazyLock<Vec<Implicit>> = LazyLock::new(|| table((PY_BOOL, BOOL_FIRST), PY_FLOAT, PY_INT));
static RUAMEL_11: LazyLock<Vec<Implicit>> = LazyLock::new(|| table((RT11_BOOL, BOOL_FIRST), RT11_FLOAT, RT11_INT));
static RUAMEL_12: LazyLock<Vec<Implicit>> = LazyLock::new(|| table((RT12_BOOL, BOOL12_FIRST), RT12_FLOAT, RT12_INT));
static TIMESTAMP_GROUPS: LazyLock<Option<Regex>> = LazyLock::new(|| compile(TIMESTAMP_GROUPS_RE));

/// `Resolver.resolve(ScalarNode, value, implicit)`: the tag of a scalar without an
/// explicit tag. `version` is the document's `%YAML` version (ruamel picks its 1.1 or
/// 1.2 rules from it; PyYAML ignores it).
pub(crate) fn resolve_scalar(flavor: Flavor, version: (u64, u64), value: &str, implicit: (bool, bool)) -> R<String> {
    if !implicit.0 {
        return Ok(STR.to_owned());
    }
    let resolvers: &[Implicit] = match flavor {
        Flavor::PyYaml => &PYYAML,
        Flavor::Ruamel => match version {
            (1, 1) => &RUAMEL_11,
            (1, 2) => &RUAMEL_12,
            (major, minor) => {
                // `self._version_implicit_resolver[version]` on a version with no rules.
                return Err(Raw::plain(YamlErrorKind::KeyError, format!("({major}, {minor})")));
            }
        },
    };
    let mut buf = [0_u8; 4];
    let first: &str = match value.chars().next() {
        Some(c) => c.encode_utf8(&mut buf),
        None => "",
    };
    Ok(resolvers
        .iter()
        .filter(|r| r.first.contains(&first))
        .find(|r| r.re.as_ref().is_some_and(|re| re.is_match(value)))
        .map_or(STR, |r| r.tag)
        .to_owned())
}

/// Named groups of a successful `timestamp_regexp.match(value)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TimestampGroups {
    pub year: String,
    pub month: String,
    pub day: String,
    /// ruamel's `t` group matched (a `T`/`t` separator rather than blanks).
    pub t: bool,
    pub hour: Option<String>,
    /// Empty when `hour` is `None`.
    pub minute: String,
    /// Empty when `hour` is `None`.
    pub second: String,
    pub fraction: Option<String>,
    pub tz: Option<String>,
    pub tz_sign: Option<char>,
    pub tz_hour: Option<String>,
    pub tz_minute: Option<String>,
}

/// `timestamp_regexp.match(value)`.
pub(crate) fn match_timestamp(value: &str) -> Option<TimestampGroups> {
    let caps = TIMESTAMP_GROUPS.as_ref()?.captures(value)?;
    let text = |name: &str| caps.name(name).map(|m| m.as_str().to_owned());
    Some(TimestampGroups {
        year: text("year").unwrap_or_default(),
        month: text("month").unwrap_or_default(),
        day: text("day").unwrap_or_default(),
        t: caps.name("t").is_some(),
        hour: text("hour"),
        minute: text("minute").unwrap_or_default(),
        second: text("second").unwrap_or_default(),
        fraction: text("fraction"),
        tz: text("tz"),
        tz_sign: caps.name("tz_sign").and_then(|m| m.as_str().chars().next()),
        tz_hour: text("tz_hour"),
        tz_minute: text("tz_minute"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn py(v: &str) -> String {
        resolve_scalar(Flavor::PyYaml, (1, 1), v, (true, false)).unwrap()
    }

    fn rt(v: &str) -> String {
        resolve_scalar(Flavor::Ruamel, (1, 2), v, (true, false)).unwrap()
    }

    fn rt11(v: &str) -> String {
        resolve_scalar(Flavor::Ruamel, (1, 1), v, (true, false)).unwrap()
    }

    #[test]
    fn every_pattern_compiles() {
        for p in [
            PY_BOOL, PY_FLOAT, PY_INT, RT11_BOOL, RT11_FLOAT, RT11_INT, RT12_BOOL, RT12_FLOAT, RT12_INT, MERGE_RE,
            NULL_RE, TIMESTAMP_RE, VALUE_RE, YAML_RE, TIMESTAMP_GROUPS_RE,
        ] {
            assert!(Regex::new(p).is_ok(), "{p}");
        }
    }

    // Expected tags are PyYAML 6.0.3 / ruamel.yaml 0.19.1 output (oracle-verified table
    // in the plan, pitfall P35).
    #[test]
    fn pyyaml_resolution_matches_python() {
        for (v, tag) in [
            ("on", BOOL), ("yes", BOOL), ("y", STR), ("0777", INT), ("0o17", STR), ("1_000", INT),
            ("1:30", INT), ("1e3", STR), ("1.0e3", STR), ("1.0e+3", FLOAT), (".5", FLOAT), ("+1", INT),
            ("0x1F", INT), ("2024-01-01", TIMESTAMP), ("~", NULL), ("", NULL), ("null", NULL), ("<<", MERGE),
            ("=", VALUE), (".inf", FLOAT), ("-.Inf", FLOAT), (".NaN", FLOAT), ("190:20:30.15", FLOAT),
            ("2001-12-14t21:59:43.10-05:00", TIMESTAMP), ("2001-12-14 21:59:43.10 ", STR), ("abc", STR),
        ] {
            assert_eq!(py(v), tag, "pyyaml {v:?}");
        }
    }

    #[test]
    fn ruamel_resolution_matches_python() {
        for (v, tag) in [
            ("on", STR), ("yes", STR), ("true", BOOL), ("0777", INT), ("0o17", INT), ("1:30", STR),
            ("1e3", FLOAT), ("1_000", INT), ("2024-01-01", TIMESTAMP), (".5", FLOAT), ("-.5", FLOAT),
        ] {
            assert_eq!(rt(v), tag, "ruamel 1.2 {v:?}");
        }
        for (v, tag) in [("y", BOOL), ("on", BOOL), ("1:30", INT), ("-.5", STR), ("0o17", STR)] {
            assert_eq!(rt11(v), tag, "ruamel 1.1 {v:?}");
        }
        assert_eq!(resolve_scalar(Flavor::Ruamel, (1, 2), "yes", (false, true)).unwrap(), STR);
        let err = resolve_scalar(Flavor::Ruamel, (1, 3), "x", (true, false)).unwrap_err();
        assert!(matches!(err, Raw::Plain { kind: YamlErrorKind::KeyError, .. }));
    }

    #[test]
    fn dollar_is_python_dollar() {
        assert_eq!(py("1\n"), INT);
        assert_eq!(py("1\n\n"), STR);
    }

    #[test]
    fn timestamp_groups_match_python() {
        let g = match_timestamp("2001-12-14t21:59:43.10-05:00").unwrap();
        assert_eq!((g.year.as_str(), g.hour.as_deref(), g.fraction.as_deref()), ("2001", Some("21"), Some("10")));
        assert!(g.t);
        assert_eq!((g.tz.as_deref(), g.tz_sign, g.tz_hour.as_deref(), g.tz_minute.as_deref()), (Some("-05:00"), Some('-'), Some("05"), Some("00")));
        let d = match_timestamp("2002-12-14").unwrap();
        assert_eq!((d.hour, d.minute.as_str(), d.t), (None, "", false));
        assert!(match_timestamp("2001-12-14 21:59:43 ").is_none());
        assert!(match_timestamp("2001-12-14 21:59:43\n").is_some());
        assert_eq!(match_timestamp("2001-12-14 21:59:43 Z").unwrap().tz.as_deref(), Some("Z"));
    }
}
