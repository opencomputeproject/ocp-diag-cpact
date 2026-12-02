// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Placeholder resolution in recipes: `{name}` (paths, then parameters), `{env:VAR}`,
//! `{env:%VAR%}` and `{param:group.key}` / `{param:group->key}`.
//!
//! Python reference: `cpact/utils/path_resolver.py`.
//!
//! The Python function mutates `yaml_data` in place (also when it raises), and the
//! `paths` dict it looks names up in is, when no override is given, the very
//! `yaml_data["paths"]` object being rewritten: entries resolved earlier in the walk are
//! seen resolved by later lookups. [`resolve_paths_in_yaml`] takes `&mut PyValue` and
//! reads `yaml_data["paths"]` live to reproduce both. A `paths_override` is treated as a
//! separate object; callers that pass `yaml_data.get("paths", {})` (the same object)
//! must pass `None`, which Python's code makes equivalent.
//!
//! Not reproducible with value semantics: YAML anchors/aliases share one Python object
//! (rewriting one alias rewrites all); `PyValue` holds copies.

use std::collections::{HashMap, HashSet};

use cpact_pyshim::py_fmt;
use cpact_pyshim::py_index::py_str_slice;
use cpact_pyshim::py_logging::{Level, get_logger};
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};

use cpact_pyshim::py_env::{EnvSource, OsEnv};
use cpact_pyshim::py_exception::{PyException, ToPyException};
use cpact_pyshim::py_ops::{attribute_error, type_error};

/// Python logger name (`logging.getLogger(__name__)`).
const LOGGER: &str = "cpact.utils.path_resolver";
/// Python reference: `cpact/utils/path_resolver.py:9`.
const PARAM_PREFIX: &str = "param:";

/// Python reference: `cpact/utils/path_resolver.py:19` (`WINDOWS_ENV_MAP`).
pub const WINDOWS_ENV_MAP: [(&str, &str); 2] = [("HOME", "USERPROFILE"), ("APPDATA", "APPDATA")];
/// Python reference: `cpact/utils/path_resolver.py:24` (`LINUX_ENV_MAP`).
pub const LINUX_ENV_MAP: [(&str, &str); 1] = [("USERPROFILE", "HOME")];

/// Errors of [`resolve_paths_in_yaml`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathResolverError {
    /// `cpact.utils.path_resolver.PathResolutionError`.
    #[error("{0}")]
    Resolution(String),
    /// Any other Python exception (`ValueError`, `TypeError`, `AttributeError`).
    #[error("{0}")]
    Other(PyException),
}

impl ToPyException for PathResolverError {
    fn to_py_exception(&self) -> PyException {
        match self {
            Self::Resolution(m) => PyException::new("cpact.utils.path_resolver", "PathResolutionError", m.clone()),
            Self::Other(e) => e.clone(),
        }
    }
}

impl From<PyException> for PathResolverError {
    fn from(e: PyException) -> Self {
        Self::Other(e)
    }
}

/// One `report["unresolved"]` entry (keys `placeholder`, `context`, `reason`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Unresolved {
    pub placeholder: String,
    pub context: String,
    pub reason: String,
}

/// `report` (`{"resolved_count": int, "unresolved": [...]}`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolveReport {
    pub resolved_count: i64,
    pub unresolved: Vec<Unresolved>,
}

impl ResolveReport {
    /// The Python dict.
    #[must_use]
    pub fn to_py_value(&self) -> PyValue {
        let mut d = PyDict::new();
        d.insert(PyKey::str("resolved_count"), PyValue::Int(self.resolved_count));
        let items = self
            .unresolved
            .iter()
            .map(|u| {
                let mut e = PyDict::new();
                e.insert(PyKey::str("placeholder"), PyValue::Str(u.placeholder.clone()));
                e.insert(PyKey::str("context"), PyValue::Str(u.context.clone()));
                e.insert(PyKey::str("reason"), PyValue::Str(u.reason.clone()));
                PyValue::Dict(e)
            })
            .collect();
        d.insert(PyKey::str("unresolved"), PyValue::List(items));
        PyValue::Dict(d)
    }
}

/// `type(x).__name__` as `tp_name` prints it in error messages.
fn tp_name(v: &PyValue) -> &'static str {
    v.tp_name()
}

/// `".".join(parts)` / `", ".join(items)`: `TypeError` for a non-`str` item.
fn py_join(sep: &str, items: &[PyValue]) -> Result<String, PyException> {
    let mut parts = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        match item {
            PyValue::Str(s) => parts.push(s.as_str()),
            other => {
                return Err(type_error(format!("sequence item {i}: expected str instance, {} found", tp_name(other))));
            }
        }
    }
    Ok(parts.join(sep))
}

/// `a < b` for dict keys (`sorted()`), with Python's `TypeError` for unorderable types.
fn py_lt(a: &PyValue, b: &PyValue) -> Result<bool, PyException> {
    let num = |v: &PyValue| match v {
        PyValue::Bool(x) => Some(f64::from(u8::from(*x))),
        PyValue::Int(i) => i32::try_from(*i).ok().map(f64::from).or_else(|| i.to_string().parse().ok()),
        PyValue::Float(f) => Some(*f),
        // CATCH-ALL: not a number.
        _ => None,
    };
    if let (PyValue::Int(x), PyValue::Int(y)) = (a, b) {
        return Ok(x < y);
    }
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return Ok(x < y);
    }
    match (a, b) {
        (PyValue::Str(x), PyValue::Str(y)) => Ok(x < y),
        (PyValue::Tuple(x), PyValue::Tuple(y)) => {
            for (p, q) in x.iter().zip(y) {
                if p != q {
                    return py_lt(p, q);
                }
            }
            Ok(x.len() < y.len())
        }
        (PyValue::Date(x), PyValue::Date(y)) => Ok(x < y),
        (PyValue::DateTime(_), PyValue::Date(_)) | (PyValue::Date(_), PyValue::DateTime(_)) => {
            Err(type_error(format!("can't compare {} to {}", tp_name(a), tp_name(b))))
        }
        // CATCH-ALL: Python has no ordering between the remaining type pairs.
        _ => Err(type_error(format!(
            "'<' not supported between instances of '{}' and '{}'",
            tp_name(a),
            tp_name(b)
        ))),
    }
}

/// `sorted(items)` (stable binary insertion; the first failing comparison raises).
fn py_sorted(items: Vec<PyValue>) -> Result<Vec<PyValue>, PyException> {
    let mut out: Vec<PyValue> = Vec::with_capacity(items.len());
    for pivot in items {
        let (mut l, mut r) = (0usize, out.len());
        while l < r {
            let p = l.saturating_add(r.saturating_sub(l) / 2);
            let Some(at) = out.get(p) else { break };
            if py_lt(&pivot, at)? {
                r = p;
            } else {
                l = p.saturating_add(1);
            }
        }
        out.insert(l.min(out.len()), pivot);
    }
    Ok(out)
}

/// `_normalize_env_name(var)`.
fn normalize_env_name(var: &str, env: &dyn EnvSource) -> String {
    let map: &[(&str, &str)] = if cfg!(windows) { &WINDOWS_ENV_MAP } else { &LINUX_ENV_MAP };
    if let Some((_, alt)) = map.iter().find(|(k, _)| *k == var)
        && env.contains(alt)
    {
        return (*alt).to_owned();
    }
    var.to_owned()
}

/// `_resolve_env_var(token)` for `env:VAR` / `env:%VAR%`.
fn resolve_env_var(token: &str, env: &dyn EnvSource) -> Option<String> {
    let mut var = py_str_slice(token, Some(4), None).to_owned();
    // Windows style: %APPDATA%
    if var.starts_with('%') && var.ends_with('%') {
        var = py_str_slice(&var, Some(1), Some(-1)).to_owned();
    }
    let var = normalize_env_name(&var, env);
    env.get(&var)
}

/// `_param_to_str(val)`.
fn param_to_str(val: &PyValue) -> String {
    match val {
        PyValue::Bool(true) => "true".to_owned(),
        PyValue::Bool(false) => "false".to_owned(),
        // CATCH-ALL: str(val) for every other type.
        _ => py_fmt::str(val),
    }
}

fn is_re_space(c: char) -> bool {
    let cp = u32::from(c);
    cpact_pyshim::unicode_tables::RE_SPACE.iter().any(|&(lo, hi)| lo <= cp && cp <= hi)
}

/// `_split_param_ref(ref)`: `server.ip` / `server->ip` / `a.b->c` into key segments
/// (`_PARAM_SEP_RE = \s*(?:->|\.)\s*`).
fn split_param_ref(r: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = py_str::strip(r).chars().collect();
    let mut parts = Vec::new();
    let mut piece_start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        // Leftmost match at i: \s* (greedy), then "->" or ".", then \s*.
        let mut j = i;
        while chars.get(j).is_some_and(|&c| is_re_space(c)) {
            j = j.saturating_add(1);
        }
        let sep_len = if chars.get(j) == Some(&'-') && chars.get(j.saturating_add(1)) == Some(&'>') {
            2
        } else if chars.get(j) == Some(&'.') {
            1
        } else {
            0
        };
        if sep_len == 0 {
            i = i.saturating_add(1);
            continue;
        }
        let mut k = j.saturating_add(sep_len);
        while chars.get(k).is_some_and(|&c| is_re_space(c)) {
            k = k.saturating_add(1);
        }
        parts.push(chars.get(piece_start..i).unwrap_or_default().iter().collect::<String>());
        piece_start = k;
        i = k;
    }
    parts.push(chars.get(piece_start..).unwrap_or_default().iter().collect::<String>());
    if parts.iter().any(String::is_empty) {
        return None;
    }
    Some(parts)
}

/// `_PLACEHOLDER_RE = \{([^{}]+)\}` matches in `s`: (start, end, group 1) in code points.
fn placeholder_matches(chars: &[char]) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars.get(i) == Some(&'{') {
            let mut j = i.saturating_add(1);
            while chars.get(j).is_some_and(|&c| c != '{' && c != '}') {
                j = j.saturating_add(1);
            }
            if j > i.saturating_add(1) && chars.get(j) == Some(&'}') {
                let group: String = chars.get(i.saturating_add(1)..j).unwrap_or_default().iter().collect();
                out.push((i, j.saturating_add(1), group));
                i = j.saturating_add(1);
                continue;
            }
        }
        i = i.saturating_add(1);
    }
    out
}

/// `_PLACEHOLDER_RE.fullmatch(s)`: group 1.
fn placeholder_fullmatch(s: &str) -> Option<String> {
    let inner = s.strip_prefix('{')?.strip_suffix('}')?;
    if inner.is_empty() || inner.contains(['{', '}']) {
        return None;
    }
    Some(inner.to_owned())
}

/// `_ParamResolver`: resolves `parameters` entries on demand, so a param may reference
/// env vars, paths and other parameters regardless of declaration order. Circular
/// references and unsupported value types are reported, not raised.
struct ParamResolver {
    raw: PyDict,
    cache: HashMap<Vec<PyKey>, PyValue>,
    in_progress: HashSet<Vec<PyKey>>,
}

/// What a resolution step reads: the live `paths` dict, the report list, `os.environ`.
struct Ctx<'a> {
    paths: Option<&'a PyDict>,
    acc: &'a mut Vec<Unresolved>,
    env: &'a dyn EnvSource,
}

impl ParamResolver {
    /// `bool(params_)`.
    fn truthy(&self) -> bool {
        !self.raw.is_empty()
    }

    /// `has(ref)`.
    fn has(&self, r: &str) -> bool {
        split_param_ref(r).is_some_and(|parts| parts.first().is_some_and(|p| self.raw.contains_key(&StrKey(p))))
    }

    /// `lookup(ref)`.
    fn lookup(&mut self, r: &str, cx: &mut Ctx<'_>) -> Result<Option<PyValue>, PyException> {
        let Some(parts) = split_param_ref(r) else {
            return Ok(None);
        };
        self.resolve(parts.into_iter().map(PyKey::str).collect(), cx)
    }

    /// `_report(parts, problem)`.
    fn report(parts: &[PyKey], problem: &str, cx: &mut Ctx<'_>) -> Result<(), PyException> {
        let values: Vec<PyValue> = parts.iter().map(|k| k.0.clone()).collect();
        let name = py_join(".", &values)?;
        cx.acc.push(Unresolved {
            placeholder: format!("{PARAM_PREFIX}{name}"),
            context: format!("parameters.{name}"),
            reason: format!("parameters[{name}] {problem}"),
        });
        Ok(())
    }

    /// `_resolve(parts)`.
    fn resolve(&mut self, parts: Vec<PyKey>, cx: &mut Ctx<'_>) -> Result<Option<PyValue>, PyException> {
        if let Some(v) = self.cache.get(&parts) {
            return Ok(Some(v.clone()));
        }
        let mut node: Option<&PyValue> = None;
        let mut dict = &self.raw;
        for key in &parts {
            let Some(next) = dict.get(key) else {
                return Ok(None);
            };
            node = Some(next);
            match next {
                PyValue::Dict(d) => dict = d,
                // A later segment would fail `isinstance(node, dict)`.
                // CATCH-ALL: non-dict nodes end the descent.
                _ => dict = empty_dict(),
            }
        }
        let Some(node) = node.cloned() else {
            return Ok(None);
        };
        if self.in_progress.contains(&parts) {
            Self::report(&parts, "has a circular reference", cx)?;
            return Ok(None);
        }
        let out = match node {
            PyValue::Dict(d) => {
                self.in_progress.insert(parts.clone());
                let mut out = PyDict::with_capacity(d.len());
                for (key, raw_child) in d {
                    let mut child_parts = parts.clone();
                    child_parts.push(key.clone());
                    let child = self.resolve(child_parts, cx)?;
                    out.insert(key, child.unwrap_or(raw_child));
                }
                self.in_progress.remove(&parts);
                PyValue::Dict(out)
            }
            PyValue::Str(s) => {
                self.in_progress.insert(parts.clone());
                let values: Vec<PyValue> = parts.iter().map(|k| k.0.clone()).collect();
                let context = format!("parameters.{}", py_join(".", &values)?);
                let (out, _) = replace_placeholders_in_string(&s, &context, self, cx)?;
                self.in_progress.remove(&parts);
                out
            }
            v @ (PyValue::Int(_) | PyValue::BigInt(_) | PyValue::Float(_) | PyValue::Bool(_)) => v,
            // CATCH-ALL: None, lists, tuples, dates.
            _ => {
                Self::report(&parts, "must be a string, number, boolean or group", cx)?;
                return Ok(None);
            }
        };
        self.cache.insert(parts, out.clone());
        Ok(Some(out))
    }
}

fn empty_dict() -> &'static PyDict {
    static EMPTY: std::sync::OnceLock<PyDict> = std::sync::OnceLock::new();
    EMPTY.get_or_init(PyDict::new)
}

/// `_resolve_placeholder(token, paths, params_)`: (value, reason). `is_required` is
/// always `True` and unused.
fn resolve_placeholder(
    token: &str,
    params: &mut ParamResolver,
    cx: &mut Ctx<'_>,
) -> Result<(Option<PyValue>, String), PyException> {
    // Environment placeholder
    if token.starts_with("env:") {
        let val = resolve_env_var(token, cx.env);
        return Ok((val.map(PyValue::Str), format!("env:{}", py_str_slice(token, Some(4), None))));
    }
    // Explicit param placeholder: {param:name}, {param:group.key}, {param:group->key}
    if let Some(rest) = token.strip_prefix(PARAM_PREFIX) {
        let r = py_str::strip(rest).to_owned();
        let val = if params.truthy() { params.lookup(&r, cx)? } else { None };
        return Ok((val, format!("parameters[{r}]")));
    }
    if let Some(PyValue::Str(s)) = cx.paths.and_then(|p| p.get(&StrKey(token))) {
        return Ok((Some(PyValue::Str(s.clone())), format!("paths[{token}]")));
    }
    // Bare {name} falls back to parameters (param names never collide with paths)
    if params.truthy() && params.has(token) {
        return Ok((params.lookup(token, cx)?, format!("parameters[{token}]")));
    }
    let reason = if params.truthy() { format!("paths/parameters[{token}]") } else { format!("paths[{token}]") };
    Ok((None, reason))
}

/// `_replace_placeholders_in_string(s, paths, unresolved_acc, context, params_)`.
fn replace_placeholders_in_string(
    s: &str,
    context: &str,
    params: &mut ParamResolver,
    cx: &mut Ctx<'_>,
) -> Result<(PyValue, i64), PyException> {
    // A string that is exactly one param placeholder keeps the param's native type
    // (number/boolean/group) instead of being stringified.
    let whole = if params.truthy() { placeholder_fullmatch(py_str::strip(s)) } else { None };
    if let Some(inner) = whole {
        let (val, _) = resolve_placeholder(py_str::strip(&inner), params, cx)?;
        if let Some(v) = val
            && !matches!(v, PyValue::Str(_))
        {
            // Python reference: cpact/utils/path_resolver.py:205 (`copy.deepcopy(val)`)
            return Ok((v.deepcopy(), 1));
        }
    }
    let chars: Vec<char> = s.chars().collect();
    let mut resolved_count = 0i64;
    let mut result = String::with_capacity(s.len());
    let mut last = 0usize;
    for (start, end, group) in placeholder_matches(&chars) {
        result.extend(chars.get(last..start).unwrap_or_default());
        let token = py_str::strip(&group);
        let (mut val, mut reason) = resolve_placeholder(token, params, cx)?;
        if matches!(val, Some(PyValue::Dict(_))) {
            val = None;
            reason = format!("{reason} is a group, not a value");
        }
        match val {
            None => {
                cx.acc.push(Unresolved {
                    placeholder: token.to_owned(),
                    context: context.to_owned(),
                    reason,
                });
                result.extend(chars.get(start..end).unwrap_or_default());
            }
            Some(v) => {
                resolved_count = resolved_count.saturating_add(1);
                result.push_str(&param_to_str(&v));
            }
        }
        last = end;
    }
    result.extend(chars.get(last..).unwrap_or_default());
    Ok((PyValue::Str(result), resolved_count))
}

/// `_find_block(yaml_data, key)`: a recipe block at this level or under
/// `test_scenario` (`None` when absent).
fn find_block(yaml_data: &PyValue, key: &str) -> Result<PyValue, PyException> {
    match yaml_data {
        PyValue::Dict(d) => {
            if let Some(v) = d.get(&StrKey(key)) {
                return Ok(v.clone());
            }
            match d.get(&StrKey("test_scenario")) {
                Some(PyValue::Dict(s)) => Ok(s.get(&StrKey(key)).cloned().unwrap_or(PyValue::None)),
                // CATCH-ALL: a missing or non-dict test_scenario holds no block.
                _ => Ok(PyValue::None),
            }
        }
        PyValue::List(items) | PyValue::Tuple(items) => {
            if items.iter().any(|x| matches!(x, PyValue::Str(s) if s == key)) {
                Err(type_error(format!("{} indices must be integers or slices, not str", tp_name(yaml_data))))
            } else {
                Err(attribute_error(yaml_data, "get"))
            }
        }
        PyValue::Str(s) => {
            if s.contains(key) {
                Err(type_error("string indices must be integers, not 'str'"))
            } else {
                Err(attribute_error(yaml_data, "get"))
            }
        }
        // CATCH-ALL: `key in yaml_data` on a non-container.
        other => Err(type_error(format!("argument of type '{}' is not iterable", tp_name(other)))),
    }
}

/// Where `paths` lives: a separate object, or `yaml_data["paths"]` itself.
enum PathsSrc {
    Owned(PyDict),
    Alias,
}

fn paths_view<'a>(src: &'a PathsSrc, root: &'a PyValue) -> Option<&'a PyDict> {
    match src {
        PathsSrc::Owned(d) => Some(d),
        PathsSrc::Alias => root.get("paths").and_then(PyValue::as_dict),
    }
}

/// One step of the walk's position in `yaml_data`.
enum Step {
    Key(PyKey),
    Index(usize),
}

fn node_at<'a>(root: &'a PyValue, path: &[Step]) -> Option<&'a PyValue> {
    let mut node = root;
    for step in path {
        node = match (step, node) {
            (Step::Key(k), PyValue::Dict(d)) => d.get(k)?,
            (Step::Index(i), PyValue::List(v)) => v.get(*i)?,
            // CATCH-ALL: the walk only descends into dicts and lists.
            _ => return None,
        };
    }
    Some(node)
}

fn node_at_mut<'a>(root: &'a mut PyValue, path: &[Step]) -> Option<&'a mut PyValue> {
    let mut node = root;
    for step in path {
        node = match (step, node) {
            (Step::Key(k), PyValue::Dict(d)) => d.get_mut(k)?,
            (Step::Index(i), PyValue::List(v)) => v.get_mut(*i)?,
            // CATCH-ALL: the walk only descends into dicts and lists.
            _ => return None,
        };
    }
    Some(node)
}

struct Walk<'a> {
    src: PathsSrc,
    params: ParamResolver,
    report: ResolveReport,
    env: &'a dyn EnvSource,
}

impl Walk<'_> {
    /// `walk(node, ctx)`.
    fn walk(&mut self, root: &mut PyValue, path: &mut Vec<Step>, ctx: &str) -> Result<(), PyException> {
        enum Kind {
            Dict(Vec<PyKey>),
            List(usize),
            Str(String),
            Other,
        }
        let kind = match node_at(root, path) {
            Some(PyValue::Dict(d)) => Kind::Dict(d.keys().cloned().collect()),
            Some(PyValue::List(v)) => Kind::List(v.len()),
            Some(PyValue::Str(s)) => Kind::Str(s.clone()),
            // CATCH-ALL: other values are returned unchanged.
            _ => Kind::Other,
        };
        match kind {
            Kind::Dict(keys) => {
                for k in keys {
                    let child_ctx = format!("{ctx}.{}", py_fmt::str(&k.0));
                    path.push(Step::Key(k));
                    let r = self.walk(root, path, &child_ctx);
                    path.pop();
                    r?;
                }
            }
            Kind::List(n) => {
                for i in 0..n {
                    path.push(Step::Index(i));
                    let r = self.walk(root, path, &format!("{ctx}[{i}]"));
                    path.pop();
                    r?;
                }
            }
            Kind::Str(s) => {
                let (new_s, count) = {
                    let mut cx =
                        Ctx { paths: paths_view(&self.src, root), acc: &mut self.report.unresolved, env: self.env };
                    replace_placeholders_in_string(&s, ctx, &mut self.params, &mut cx)?
                };
                self.report.resolved_count = self.report.resolved_count.saturating_add(count);
                if let Some(slot) = node_at_mut(root, path) {
                    *slot = new_s;
                }
            }
            Kind::Other => {}
        }
        Ok(())
    }
}

/// `resolve_paths_in_yaml(yaml_data, paths_override=None, raise_on_unresolved=False)`:
/// rewrites placeholders in `yaml_data` in place and returns the report (Python returns
/// `(yaml_data, report)`).
///
/// # Errors
/// `ValueError("'paths' must be a dictionary")`, `ValueError("'parameters' must be a
/// dictionary")`, `PathResolutionError` (with `raise_on_unresolved`), and the
/// `TypeError`/`AttributeError` Python raises for non-dict data or non-`str` names.
pub fn resolve_paths_in_yaml(
    yaml_data: &mut PyValue,
    paths_override: Option<&PyValue>,
    raise_on_unresolved: bool,
) -> Result<ResolveReport, PathResolverError> {
    resolve_paths_in_yaml_with(yaml_data, paths_override, raise_on_unresolved, &OsEnv)
}

/// [`resolve_paths_in_yaml`] against `env`.
///
/// # Errors
/// See [`resolve_paths_in_yaml`].
pub fn resolve_paths_in_yaml_with(
    yaml_data: &mut PyValue,
    paths_override: Option<&PyValue>,
    raise_on_unresolved: bool,
    env: &dyn EnvSource,
) -> Result<ResolveReport, PathResolverError> {
    let not_dict = || PyException::builtin("ValueError", "'paths' must be a dictionary");
    // paths = paths_override if paths_override else yaml_data.get("paths", {})
    let src = match paths_override {
        Some(p) if p.is_truthy() => match p {
            PyValue::Dict(d) => PathsSrc::Owned(d.clone()),
            // CATCH-ALL: any other truthy override.
            _ => return Err(not_dict().into()),
        },
        // CATCH-ALL: None or a falsy override.
        _ => match yaml_data {
            PyValue::Dict(d) => match d.get(&StrKey("paths")) {
                None => PathsSrc::Owned(PyDict::new()),
                Some(PyValue::Dict(_)) => PathsSrc::Alias,
                // CATCH-ALL: a non-dict "paths" value.
                Some(_) => return Err(not_dict().into()),
            },
            other => return Err(attribute_error(other, "get").into()),
        },
    };

    let mut raw_params = match find_block(yaml_data, "parameters")? {
        v if !v.is_truthy() => PyDict::new(),
        PyValue::Dict(d) => d,
        // CATCH-ALL: any other truthy value.
        _ => return Err(PyException::builtin("ValueError", "'parameters' must be a dictionary").into()),
    };

    let paths_now = paths_view(&src, yaml_data).cloned().unwrap_or_default();
    // declared_paths = paths or _find_block(yaml_data, "paths") or {}
    let declared_paths = if paths_now.is_empty() {
        match find_block(yaml_data, "paths")? {
            PyValue::Dict(d) => d,
            // CATCH-ALL: falsy or non-dict → {}.
            _ => PyDict::new(),
        }
    } else {
        paths_now
    };
    // collisions = sorted(set(raw_params) & set(declared_paths))
    let both: Vec<PyValue> =
        raw_params.keys().filter(|k| declared_paths.contains_key(*k)).map(|k| k.0.clone()).collect();
    let collisions = py_sorted(both)?;

    let mut report = ResolveReport::default();
    if !collisions.is_empty() {
        // Paths take precedence; colliding parameters are ignored and reported.
        let joined = py_join(", ", &collisions)?;
        // Python reference: cpact/utils/path_resolver.py:266
        get_logger(LOGGER).log_args(
            Level::Error,
            "Param names must not duplicate path names (param ignored): %s",
            &[PyValue::Str(joined)],
        );
        for name in &collisions {
            let name = py_fmt::str(name);
            report.unresolved.push(Unresolved {
                placeholder: format!("{PARAM_PREFIX}{name}"),
                context: format!("parameters.{name}"),
                reason: format!("parameters[{name}] duplicates paths[{name}]"),
            });
        }
        raw_params.retain(|k, _| !collisions.contains(&k.0));
    }

    let mut w = Walk {
        src,
        // Python reference: cpact/utils/path_resolver.py:281 (`copy.deepcopy(raw_params)`)
        params: ParamResolver {
            raw: raw_params.iter().map(|(k, v)| (PyKey(k.0.deepcopy()), v.deepcopy())).collect(),
            cache: HashMap::new(),
            in_progress: HashSet::new(),
        },
        report,
        env,
    };
    for name in raw_params.keys() {
        let PyValue::Str(n) = &name.0 else {
            return Err(attribute_error(&name.0, "strip").into());
        };
        let mut cx = Ctx { paths: paths_view(&w.src, yaml_data), acc: &mut w.report.unresolved, env };
        w.params.lookup(n, &mut cx)?;
    }

    w.walk(yaml_data, &mut Vec::new(), "root")?;

    // Deduplicate unresolved items
    let mut seen = HashSet::new();
    let mut report = w.report;
    report.unresolved.retain(|u| seen.insert(u.clone()));

    if raise_on_unresolved && !report.unresolved.is_empty() {
        let msgs: Vec<String> =
            report.unresolved.iter().map(|u| format!("{} ({}) at {}", u.placeholder, u.reason, u.context)).collect();
        return Err(PathResolverError::Resolution(format!("Unresolved placeholders: {}", msgs.join("; "))));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn param_ref_split() {
        assert_eq!(split_param_ref(" a . b->c "), Some(vec!["a".into(), "b".into(), "c".into()]));
        assert_eq!(split_param_ref("a..b"), None);
        assert_eq!(split_param_ref(""), None);
        assert_eq!(split_param_ref("a-b"), Some(vec!["a-b".into()]));
    }

    #[test]
    fn placeholders() {
        let c: Vec<char> = "{a}{{b}x{}{c d}".chars().collect();
        let m: Vec<String> = placeholder_matches(&c).into_iter().map(|t| t.2).collect();
        assert_eq!(m, vec!["a", "b", "c d"]);
        assert_eq!(placeholder_fullmatch("{x}"), Some("x".into()));
        assert_eq!(placeholder_fullmatch("{x}{y}"), None);
    }
}
