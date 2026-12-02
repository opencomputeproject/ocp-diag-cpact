// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! The validator proper: `iter_errors` / `descend` / `evolve().is_valid()` of
//! `jsonschema/validators.py`, the Draft 7 keyword functions of `_keywords.py` /
//! `_legacy_keywords.py`, and the parts of `referencing` a same-document `$ref` uses.
//!
//! Python generators are modelled eagerly with a [`Sink`]: a keyword pushes errors in
//! yield order and the caller post-processes the ones it added (`_set`, `schema_path` /
//! `path` prefixes), which is what each `descend` does to errors flowing through it. In
//! `is_valid` (`next(iter_errors)`) the sink stops at the first error ([`Flow::Stop`]),
//! so nothing after it runs, exactly like an abandoned generator.

use super::pyops::{js_equal, num, py_compare, py_eq, py_lt, tp_name, uniq, Num};
use super::refs::{self, Registry, Resource, Seg, Spec};
use super::urlparse::{geturl, urldefrag, urljoin};
use super::{JsonSchemaError as E, Path, PathElem, ValidationError, PY_RECURSION_LIMIT, TRANSIENT_FRAMES};
use cpact_pyshim::py_fmt::{repr, str as py_str_of, str_repr};
use cpact_pyshim::py_re::{self, Flags, ReError, Regex};
use cpact_pyshim::py_sort::py_list_sort;
use cpact_pyshim::py_str;
use cpact_pyshim::py_warnings::WarningLocation;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use std::borrow::Cow;
use std::collections::HashMap;

type R<T> = Result<T, E>;

/// Python `None`, for `validator_value` of a `false` schema and unset fields.
static PY_NONE: PyValue = PyValue::None;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flow {
    Go,
    Stop,
}

/// The consumer of a generator chain: `list(...)` (all errors) or `next(...)` (first).
struct Sink<'a> {
    errs: Vec<ValidationError<'a>>,
    first_only: bool,
}

impl<'a> Sink<'a> {
    fn new(first_only: bool) -> Self {
        Self { errs: Vec::new(), first_only }
    }

    fn flow(&self) -> Flow {
        if self.first_only { Flow::Stop } else { Flow::Go }
    }

    /// Yield `ValidationError(message)`.
    #[inline(never)]
    fn push(&mut self, pending: Pending) -> Flow {
        self.errs.push(unset_error(pending.0));
        self.flow()
    }

    /// Yield `ValidationError(message, context=errors)`.
    #[inline(never)]
    fn push_with_context(&mut self, message: String, context: Vec<ValidationError<'a>>) -> Flow {
        let mut e = unset_error(message);
        e.context = context;
        self.errs.push(e);
        self.flow()
    }

    /// The error a `false` schema yields (details set, `validator` = `None`).
    #[inline(never)]
    fn push_false(&mut self, schema: &'a PyValue, instance: &'a PyValue) -> Flow {
        let mut e = unset_error(format!("False schema does not allow {}", repr(instance)));
        e.instance = instance;
        e.schema = schema;
        e.is_set = true;
        self.errs.push(e);
        self.flow()
    }

    /// `ValidationError(message, validator=..., validator_value=...)` (`contains`).
    #[inline(never)]
    fn push_validator(&mut self, message: String, validator: &'static str, validator_value: &'a PyValue) -> Flow {
        let mut e = unset_error(message);
        e.validator = Some(validator);
        e.validator_value = validator_value;
        self.errs.push(e);
        self.flow()
    }

    /// An error whose details the keyword set itself (`error._set(...)` plus its own
    /// `path` / `schema_path` entries; `properties_draft3`).
    #[inline(never)]
    fn push_preset(&mut self, message: String, detail: Preset<'a>) -> Flow {
        let mut e = unset_error(message);
        e.validator = Some(detail.validator);
        e.validator_value = detail.validator_value;
        e.instance = detail.instance;
        e.schema = detail.schema;
        e.path.push_front(detail.path);
        e.schema_path.extend(detail.schema_path);
        e.is_set = true;
        self.errs.push(e);
        self.flow()
    }
}

/// What `properties_draft3` sets on its `required` error.
struct Preset<'a> {
    validator: &'static str,
    validator_value: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    path: PathElem<'a>,
    schema_path: [PathElem<'a>; 2],
}

/// The validator class (`Draft3Validator` ... `Draft202012Validator`): `evolve`
/// switches to the class a subschema's `$schema` names (`validators.validator_for`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Draft {
    D3,
    D4,
    D6,
    D7,
    D2019,
    D2020,
}

impl Draft {
    /// The class's `referencing` specification (`create(...)`'s `specification`).
    fn spec(self) -> Spec {
        match self {
            Self::D3 => Spec::D3,
            Self::D4 => Spec::D4,
            Self::D6 => Spec::D6,
            Self::D7 => Spec::D7,
            Self::D2019 => Spec::D2019,
            Self::D2020 => Spec::D2020,
        }
    }

    /// Whether the class keeps `create`'s default `applicable_validators`
    /// (`methodcaller("items")`) instead of `ignore_ref_siblings`.
    fn modern(self) -> bool {
        matches!(self, Self::D2019 | Self::D2020)
    }
}

/// No entry in the dynamic-scope list.
const NO_PREV: u32 = u32::MAX;

/// A validator's state below the schema: its class and its `referencing.Resolver`
/// (base URI, interned in [`Ctx`]; which registry it carries, the initial one or the
/// crawled one; `_previous`, the dynamic scope, as a node of [`Ctx::prev`]).
#[derive(Clone, Copy)]
struct Scope {
    base: u32,
    crawled: bool,
    draft: Draft,
    prev: u32,
}

/// Where Python's `re` attributes the warnings of a data-supplied pattern (the caller
/// of `re.search`, D12: file name relative to `site-packages`).
#[derive(Clone, Copy)]
enum ReSite {
    /// `jsonschema/_keywords.py:22` (`patternProperties`).
    PatternProperties,
    /// `jsonschema/_keywords.py:218` (`pattern`).
    Pattern,
    /// `jsonschema/_utils.py:82` (`find_additional_properties`).
    AdditionalProperties,
    /// `jsonschema/_utils.py:317` (`find_evaluated_property_keys_by_schema`).
    EvaluatedKeys,
    /// `jsonschema/_legacy_keywords.py:383` (draft 2019-09 `find_evaluated_property_keys_by_schema`).
    EvaluatedKeysLegacy,
}

const KEYWORDS_PY: &str = if cfg!(windows) { "jsonschema\\_keywords.py" } else { "jsonschema/_keywords.py" };
const UTILS_PY: &str = if cfg!(windows) { "jsonschema\\_utils.py" } else { "jsonschema/_utils.py" };
const LEGACY_PY: &str = if cfg!(windows) { "jsonschema\\_legacy_keywords.py" } else { "jsonschema/_legacy_keywords.py" };

impl ReSite {
    fn location(self) -> WarningLocation<'static> {
        match self {
            // Python reference: jsonschema/_keywords.py:22
            Self::PatternProperties => WarningLocation { filename: KEYWORDS_PY, lineno: 22, line: "if re.search(pattern, k):" },
            // Python reference: jsonschema/_keywords.py:218
            Self::Pattern => {
                WarningLocation { filename: KEYWORDS_PY, lineno: 218, line: "and not re.search(patrn, instance)" }
            }
            // Python reference: jsonschema/_utils.py:82
            Self::AdditionalProperties => WarningLocation {
                filename: UTILS_PY,
                lineno: 82,
                line: "if patterns and re.search(patterns, property):",
            },
            // Python reference: jsonschema/_utils.py:317
            Self::EvaluatedKeys => WarningLocation { filename: UTILS_PY, lineno: 317, line: "if re.search(pattern, property):" },
            // Python reference: jsonschema/_legacy_keywords.py:383
            Self::EvaluatedKeysLegacy => {
                WarningLocation { filename: LEGACY_PY, lineno: 383, line: "if re.search(pattern, property):" }
            }
        }
    }
}

/// Per-call state: Python frame count, the `re` cache, the active `(schema, instance)`
/// generator pairs (to tell a `$ref` cycle from deep data), the registry, the
/// interned base URIs of the resolvers and the nodes of their `_previous` lists
/// (`(uri, next)`).
struct Ctx<'a> {
    frames: usize,
    regexes: HashMap<String, Result<Regex, ReError>>,
    active: Vec<(usize, usize)>,
    registry: Registry<'a>,
    uris: Vec<String>,
    uri_ids: HashMap<String, u32>,
    prev: Vec<(u32, u32)>,
}

fn addr(v: &PyValue) -> usize {
    std::ptr::from_ref(v).addr()
}

impl Ctx<'_> {
    fn intern(&mut self, uri: &str) -> u32 {
        if let Some(id) = self.uri_ids.get(uri) {
            return *id;
        }
        let id = u32::try_from(self.uris.len()).unwrap_or(u32::MAX);
        self.uris.push(uri.to_owned());
        self.uri_ids.insert(uri.to_owned(), id);
        id
    }

    fn uri(&self, id: u32) -> String {
        usize::try_from(id).ok().and_then(|i| self.uris.get(i)).cloned().unwrap_or_default()
    }

    /// `resolver._evolve(base_uri=uri, ...)`: the new resolver's `_previous`.
    fn evolve_previous(&mut self, scope: Scope, new_base: u32) -> u32 {
        if self.uri(scope.base).is_empty() || (scope.prev != NO_PREV && new_base == scope.base) {
            return scope.prev;
        }
        let id = u32::try_from(self.prev.len()).unwrap_or(NO_PREV);
        self.prev.push((scope.base, scope.prev));
        id
    }

    /// `resolver.dynamic_scope()`: the URIs of `_previous`, most recent first.
    fn dynamic_scope(&self, scope: Scope) -> Vec<String> {
        let mut out = Vec::new();
        let mut node = scope.prev;
        while let Some((uri, next)) = usize::try_from(node).ok().and_then(|i| self.prev.get(i)).copied() {
            out.push(self.uri(uri));
            node = next;
        }
        out
    }

    fn overflow(&self, pair: Option<(usize, usize)>) -> E {
        let cycle = match pair {
            Some(p) => self.active.contains(&p),
            None => self.active.last().is_some_and(|last| {
                let n = self.active.len().saturating_sub(1);
                self.active.get(..n).is_some_and(|before| before.contains(last))
            }),
        };
        E::RecursionError(
            if cycle {
                "maximum recursion depth exceeded while calling a Python object"
            } else {
                "maximum recursion depth exceeded"
            }
            .to_owned(),
        )
    }

    /// Push a plain Python frame (keyword generator, `is_valid`, a comprehension).
    fn enter(&mut self) -> R<()> {
        self.frames = self.frames.saturating_add(1);
        if self.frames.saturating_add(TRANSIENT_FRAMES) > PY_RECURSION_LIMIT {
            return Err(self.overflow(None));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.frames = self.frames.saturating_sub(1);
    }

    /// Push an `iter_errors` / `descend` generator frame for `(schema, instance)`.
    fn enter_gen(&mut self, schema: &PyValue, instance: &PyValue) -> R<()> {
        let pair = (addr(schema), addr(instance));
        self.frames = self.frames.saturating_add(1);
        if self.frames.saturating_add(TRANSIENT_FRAMES) > PY_RECURSION_LIMIT {
            return Err(self.overflow(Some(pair)));
        }
        self.active.push(pair);
        Ok(())
    }

    fn leave_gen(&mut self) {
        self.frames = self.frames.saturating_sub(1);
        self.active.pop();
    }

    /// `re.search(pattern, string)` called from `site`: `re._compile` (warnings of a new
    /// pattern through [`py_re::compile_at`]; this per-call map only saves recompiling a
    /// pattern `re._cache` already holds).
    fn re_search(&mut self, pattern: &PyValue, string: &PyValue, site: ReSite) -> R<bool> {
        let PyValue::Str(p) = pattern else {
            return Err(E::TypeError("first argument must be string or compiled pattern".to_owned()));
        };
        let compiled =
            self.regexes.entry(p.clone()).or_insert_with(|| py_re::compile_at(p, Flags::NONE, &site.location()));
        let re = compiled.as_ref().map_err(|e| E::Re(e.clone()))?;
        let PyValue::Str(s) = string else {
            return Err(E::TypeError(format!("expected string or bytes-like object, got '{}'", tp_name(string))));
        };
        Ok(re.search(s)?.is_some())
    }
}

// ---------------------------------------------------------------------------------
// Python exceptions for malformed values
// ---------------------------------------------------------------------------------

pub(super) fn no_attr(v: &PyValue, attr: &str) -> E {
    E::AttributeError(format!("'{}' object has no attribute '{attr}'", tp_name(v)))
}

pub(super) fn not_iterable_in(v: &PyValue) -> E {
    E::TypeError(format!("argument of type '{}' is not iterable", tp_name(v)))
}

pub(super) fn not_iterable(v: &PyValue) -> E {
    E::TypeError(format!("'{}' object is not iterable", tp_name(v)))
}

/// The type `hash(v)` fails on, if any.
pub(super) fn unhashable_part(v: &PyValue) -> Option<&'static str> {
    match v {
        PyValue::List(_) => Some("list"),
        PyValue::Dict(_) => Some("dict"),
        PyValue::Tuple(items) => items.iter().find_map(unhashable_part),
        // CATCH-ALL: scalars hash.
        _ => None,
    }
}

/// `key in d` for a dict.
fn dict_contains(d: &PyDict, key: &PyValue) -> R<bool> {
    if let PyValue::Str(s) = key {
        return Ok(d.contains_key(&StrKey(s)));
    }
    if let Some(t) = unhashable_part(key) {
        return Err(E::TypeError(format!("unhashable type: '{t}'")));
    }
    Ok(d.contains_key(&PyKey(key.clone())))
}

/// `needle in container` for a `str` needle (`"$ref" in schema`).
pub(super) fn contains_str(container: &PyValue, needle: &str) -> R<bool> {
    match container {
        PyValue::Str(s) => Ok(s.contains(needle)),
        PyValue::List(xs) | PyValue::Tuple(xs) => Ok(xs.iter().any(|x| matches!(x, PyValue::Str(s) if s == needle))),
        PyValue::Dict(d) => Ok(d.contains_key(&StrKey(needle))),
        // CATCH-ALL: `in` on a non-container.
        _ => Err(not_iterable_in(container)),
    }
}

/// Iterate a value the way `for x in value` does (owned `str` characters).
fn py_iter(v: &PyValue) -> R<Vec<Cow<'_, PyValue>>> {
    match v {
        PyValue::List(xs) | PyValue::Tuple(xs) => Ok(xs.iter().map(Cow::Borrowed).collect()),
        PyValue::Dict(d) => Ok(d.keys().map(|k| Cow::Borrowed(&k.0)).collect()),
        PyValue::Str(s) => Ok(s.chars().map(|c| Cow::Owned(PyValue::Str(c.to_string()))).collect()),
        // CATCH-ALL: not iterable.
        _ => Err(not_iterable(v)),
    }
}

/// Iterate a value whose elements are descended into as schemas. A `str` yields
/// one-character strings, and descending into the first one raises.
fn schema_items(v: &PyValue) -> R<Vec<&PyValue>> {
    match v {
        PyValue::List(xs) | PyValue::Tuple(xs) => Ok(xs.iter().collect()),
        PyValue::Dict(d) => Ok(d.keys().map(|k| &k.0).collect()),
        PyValue::Str(s) if s.is_empty() => Ok(Vec::new()),
        PyValue::Str(_) => Err(E::AttributeError("'str' object has no attribute 'get'".to_owned())),
        // CATCH-ALL: not iterable.
        _ => Err(not_iterable(v)),
    }
}

/// `len(v)`.
fn py_len(v: &PyValue) -> R<usize> {
    match v {
        PyValue::List(xs) | PyValue::Tuple(xs) => Ok(xs.len()),
        PyValue::Dict(d) => Ok(d.len()),
        PyValue::Str(s) => Ok(s.chars().count()),
        // CATCH-ALL: no `__len__`.
        _ => Err(E::TypeError(format!("object of type '{}' has no len()", tp_name(v)))),
    }
}

fn int_value(n: usize) -> PyValue {
    PyValue::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

// ---------------------------------------------------------------------------------
// Type checker (`_types.draft7_type_checker`)
// ---------------------------------------------------------------------------------

fn is_object(v: &PyValue) -> bool {
    matches!(v, PyValue::Dict(_))
}

fn is_array(v: &PyValue) -> bool {
    matches!(v, PyValue::List(_))
}

fn is_string(v: &PyValue) -> bool {
    matches!(v, PyValue::Str(_))
}

fn is_number(v: &PyValue) -> bool {
    matches!(v, PyValue::Int(_) | PyValue::BigInt(_) | PyValue::Float(_))
}

fn is_integer(v: &PyValue, draft: Draft) -> bool {
    match v {
        PyValue::Int(_) | PyValue::BigInt(_) => true,
        // Drafts 3 and 4 (`draft4_type_checker`) take no floats as integers.
        PyValue::Float(f) => !matches!(draft, Draft::D3 | Draft::D4) && f.is_finite() && f.fract() == 0.0,
        // CATCH-ALL: bool and non-numbers are not integers.
        _ => false,
    }
}

/// `validator.is_type(instance, type)` for a type taken from the schema;
/// `schema_repr` is `repr(validator.schema)` for `UnknownType`.
fn is_type_named(instance: &PyValue, ty: &PyValue, draft: Draft, schema_repr: &dyn Fn() -> String) -> R<bool> {
    if let PyValue::Str(name) = ty {
        let known = match name.as_str() {
            "any" if draft == Draft::D3 => Some(true),
            "array" => Some(is_array(instance)),
            "boolean" => Some(matches!(instance, PyValue::Bool(_))),
            "integer" => Some(is_integer(instance, draft)),
            "null" => Some(matches!(instance, PyValue::None)),
            "number" => Some(is_number(instance)),
            "object" => Some(is_object(instance)),
            "string" => Some(is_string(instance)),
            // CATCH-ALL: unknown names raise UnknownType below.
            _ => None,
        };
        if let Some(b) = known {
            return Ok(b);
        }
    } else if let Some(t) = unhashable_part(ty) {
        // rpds `HashTrieMap.__getitem__` argument extraction (pyo3).
        return Err(E::TypeError(format!("argument 'key': unhashable type: '{t}'")));
    }
    Err(unknown_type(ty, instance, &schema_repr()))
}

/// `str(UnknownType(type, instance, schema))`.
fn unknown_type(ty: &PyValue, instance: &PyValue, schema_repr: &str) -> E {
    E::UnknownType(format!(
        "Unknown type {} for validator with schema:\n    {}\n\nWhile checking instance:\n    {}",
        repr(ty),
        schema_repr,
        repr(instance)
    ))
}

// ---------------------------------------------------------------------------------
// referencing: resolver lookups and pointers (`referencing/_core.py`)
// ---------------------------------------------------------------------------------

/// `resolver.in_subresource(specification.create_resource(sub))` for the class's
/// specification.
#[inline(never)]
fn in_subresource(ctx: &mut Ctx<'_>, scope: Scope, sub: &PyValue) -> R<Scope> {
    match refs::resource_id(scope.draft.spec(), sub)? {
        None => Ok(scope),
        Some(id) => {
            let uri = urljoin(&ctx.uri(scope.base), &id)?;
            Ok(Scope { base: ctx.intern(&uri), ..scope })
        }
    }
}

/// `urllib.parse.unquote(s)` (UTF-8, `errors="replace"`).
fn unquote(s: &str) -> String {
    if !s.contains('%') {
        return s.to_owned();
    }
    let mut bytes: Vec<u8> = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0usize;
    while let Some(&b) = raw.get(i) {
        let hex = |j: usize| raw.get(j).and_then(|c| char::from(*c).to_digit(16));
        if b == b'%'
            && let (Some(h), Some(l)) = (hex(i.saturating_add(1)), hex(i.saturating_add(2)))
        {
            bytes.push(u8::try_from(h.saturating_mul(16).saturating_add(l)).unwrap_or(0));
            i = i.saturating_add(3);
        } else {
            bytes.push(b);
            i = i.saturating_add(1);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `int(segment)` for a JSON-pointer segment into a sequence: `Ok(None)` when the
/// value does not fit an index (`IndexError`, so the pointer leads nowhere).
fn pointer_int(segment: &str) -> R<Option<i64>> {
    let invalid = || {
        let r = repr(&PyValue::Str(segment.to_owned()));
        let r: String = r.chars().take(200).collect();
        E::ValueError(format!("invalid literal for int() with base 10: {r}"))
    };
    let s = py_str::strip(segment);
    let (neg, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return Err(invalid());
    }
    let mut value: Option<i64> = Some(0);
    for c in digits.chars() {
        if c == '_' {
            continue;
        }
        let d = c.to_digit(10).ok_or_else(invalid)?;
        value = value.and_then(|v| v.checked_mul(10)).and_then(|v| v.checked_add(i64::from(d)));
    }
    Ok(if neg { value.and_then(i64::checked_neg) } else { value })
}

/// Where a pointer walk stands: inside the schema, or on a character of a `str`.
#[derive(Clone, Copy)]
enum Target<'a> {
    Value(&'a PyValue),
    Char(char),
}

fn pointer_to_nowhere(pointer: &str, base: &PyValue) -> E {
    let mut msg = format!("{} does not exist within {}", str_repr(pointer), repr(base));
    if pointer == "/" {
        msg.push_str(
            ". The pointer '/' is a valid JSON Pointer but it points to an empty string property ''. \
             If you intended to point to the entire resource, you should use '#'.",
        );
    }
    E::Referencing(format!("PointerToNowhere: {msg}"))
}

/// `Resource.pointer(pointer, resolver)` on the resource `resolver` was evolved to.
fn resolve_pointer<'a>(ctx: &mut Ctx<'a>, pointer: &str, resource: Resource<'a>, resolver: Scope) -> R<(Target<'a>, Scope)> {
    let base = resource.contents;
    let spec = resource.spec;
    let mut contents = Target::Value(base);
    let mut scope = resolver;
    let mut segments: Vec<Seg> = Vec::new();
    let unquoted = unquote(pointer.get(1..).unwrap_or(""));
    for raw in unquoted.split('/') {
        let next = match contents {
            Target::Value(PyValue::List(xs) | PyValue::Tuple(xs)) => {
                let i = pointer_int(raw)?;
                let item = i.and_then(|i| cpact_pyshim::py_index::py_get(xs, i));
                segments.push(Seg::Int);
                Target::Value(item.ok_or_else(|| pointer_to_nowhere(pointer, base))?)
            }
            Target::Value(PyValue::Str(s)) => {
                let i = pointer_int(raw)?;
                let chars: Vec<char> = s.chars().collect();
                let c = i.and_then(|i| cpact_pyshim::py_index::py_get(&chars, i)).copied();
                segments.push(Seg::Int);
                Target::Char(c.ok_or_else(|| pointer_to_nowhere(pointer, base))?)
            }
            Target::Char(c) => {
                let i = pointer_int(raw)?;
                segments.push(Seg::Int);
                match i {
                    Some(0 | -1) => Target::Char(c),
                    // CATCH-ALL: a one-character string has only indices 0 and -1.
                    _ => return Err(pointer_to_nowhere(pointer, base)),
                }
            }
            Target::Value(PyValue::Dict(d)) => {
                let key = raw.replace("~1", "/").replace("~0", "~");
                let item = d.get(&StrKey(&key));
                segments.push(Seg::Str(key));
                Target::Value(item.ok_or_else(|| pointer_to_nowhere(pointer, base))?)
            }
            Target::Value(other) => {
                return Err(E::TypeError(format!("'{}' object is not subscriptable", tp_name(other))));
            }
        };
        contents = next;
        let base_uri = ctx.uri(scope.base);
        let changed = match contents {
            Target::Value(v) => refs::maybe_in_subresource(spec, &segments, &base_uri, v)?,
            Target::Char(_) => {
                // A `str` subresource only matters if `in_subresource` is reached,
                // where `id_of` raises.
                let probe = PyValue::Str(String::new());
                if refs::maybe_in_subresource(spec, &segments, &base_uri, &probe).is_err() {
                    return Err(E::AttributeError("'str' object has no attribute 'get'".to_owned()));
                }
                None
            }
        };
        if let Some(uri) = changed {
            scope = Scope { base: ctx.intern(&uri), ..scope };
            segments.clear();
        }
    }
    Ok((contents, scope))
}

/// `resolver.lookup(ref)` (`referencing/_core.py:653`): the target and the resolver
/// to descend with.
#[inline(never)]
fn lookup<'a>(ctx: &mut Ctx<'a>, reference: &PyValue, scope: Scope) -> R<(Target<'a>, Scope)> {
    let PyValue::Str(r) = reference else {
        return Err(no_attr(reference, "startswith"));
    };
    let base = ctx.uri(scope.base);
    let (uri, fragment) = match r.strip_prefix('#') {
        Some(f) => (base, f.to_owned()),
        None => urldefrag(&urljoin(&base, r)?)?,
    };
    let Some((resource, crawled)) = ctx.registry.get_or_retrieve(&uri, scope.crawled)? else {
        return Err(refs::retrieve_failure(r, &uri));
    };
    let base_id = ctx.intern(&uri);
    let prev = ctx.evolve_previous(scope, base_id);
    let resolver = Scope { base: base_id, crawled, draft: scope.draft, prev };
    if fragment.starts_with('/') {
        return resolve_pointer(ctx, &fragment, resource, resolver);
    }
    if !fragment.is_empty() {
        let (anchor, crawled) = match ctx.registry.anchor(&uri, &fragment, crawled)? {
            refs::AnchorLookup::Found(a, c) => (a, c),
            refs::AnchorLookup::NoSuchAnchor(e) => return Err(e),
        };
        let resolver = Scope { crawled, ..resolver };
        if !anchor.dynamic {
            return Ok((Target::Value(anchor.contents), resolver));
        }
        return resolve_dynamic_anchor(ctx, &fragment, anchor, resolver);
    }
    Ok((Target::Value(resource.contents), resolver))
}

/// `DynamicAnchor.resolve(resolver)` (`referencing/jsonschema.py:603`): the outermost
/// dynamic anchor of that name in the dynamic scope.
fn resolve_dynamic_anchor<'a>(
    ctx: &mut Ctx<'a>,
    name: &str,
    anchor: refs::Anchor<'a>,
    resolver: Scope,
) -> R<(Target<'a>, Scope)> {
    let mut last = anchor;
    for uri in ctx.dynamic_scope(resolver) {
        match ctx.registry.anchor(&uri, name, resolver.crawled)? {
            refs::AnchorLookup::Found(a, _) if a.dynamic => last = a,
            // CATCH-ALL: a plain anchor, or `except exceptions.NoSuchAnchor: continue`.
            _ => {}
        }
    }
    let base = ctx.uri(resolver.base);
    let scope = match refs::in_subresource(last.spec, &base, last.contents)? {
        None => resolver,
        Some(uri) => Scope { base: ctx.intern(&uri), ..resolver },
    };
    Ok((Target::Value(last.contents), scope))
}

/// `referencing.jsonschema.lookup_recursive_ref(resolver)` (draft 2019-09
/// `$recursiveRef`).
fn lookup_recursive_ref<'a>(ctx: &mut Ctx<'a>, scope: Scope) -> R<(Target<'a>, Scope)> {
    let mut resolved = lookup(ctx, &PyValue::Str("#".to_owned()), scope)?;
    if let (Target::Value(PyValue::Dict(d)), _) = resolved
        && d.get(&StrKey("$recursiveAnchor")).is_some_and(PyValue::is_truthy)
    {
        for uri in ctx.dynamic_scope(scope) {
            let next = lookup(ctx, &PyValue::Str(uri), scope)?;
            match next {
                (Target::Value(PyValue::Dict(nd)), _) if nd.get(&StrKey("$recursiveAnchor")).is_some_and(PyValue::is_truthy) => {
                    resolved = next;
                }
                // CATCH-ALL: not a mapping, or no `$recursiveAnchor`: stop.
                _ => break,
            }
        }
    }
    Ok(resolved)
}

// ---------------------------------------------------------------------------------
// Validator construction / evolve checks
// ---------------------------------------------------------------------------------

/// `validators._META_SCHEMAS` (URIDict keys: `urlsplit(id).geturl()`).
const META_SCHEMAS: [(&str, Draft); 6] = [
    ("http://json-schema.org/draft-03/schema", Draft::D3),
    ("http://json-schema.org/draft-04/schema", Draft::D4),
    ("http://json-schema.org/draft-06/schema", Draft::D6),
    ("http://json-schema.org/draft-07/schema", Draft::D7),
    ("https://json-schema.org/draft/2019-09/schema", Draft::D2019),
    ("https://json-schema.org/draft/2020-12/schema", Draft::D2020),
];

/// `validator_for(schema, default=cls)` for a dict schema.
fn validator_for(d: &PyDict, default: Draft) -> R<Draft> {
    let Some(v) = d.get(&StrKey("$schema")) else { return Ok(default) };
    let uri = match v {
        PyValue::Str(s) => geturl(s)?,
        // `urlsplit` is lru-cached: the argument is hashed first.
        other if unhashable_part(other).is_some() => {
            return Err(E::TypeError(format!("unhashable type: '{}'", unhashable_part(other).unwrap_or("list"))));
        }
        other if !other.is_truthy() => String::new(),
        other => return Err(no_attr(other, "decode")),
    };
    Ok(META_SCHEMAS.iter().find(|(u, _)| *u == uri).map_or(default, |(_, draft)| *draft))
}

/// `validator_for(schema, default=cls)` then `NewValidator(schema=...)`'s
/// `__attrs_post_init__` (`applicable_validators(schema)`), as `evolve(schema=...)`
/// runs them: the new class.
#[inline(never)]
fn evolve_checks(schema: &PyValue, cls: Draft) -> R<Draft> {
    match schema {
        PyValue::Bool(_) => Ok(cls),
        PyValue::Dict(d) => validator_for(d, cls),
        PyValue::Str(_) if contains_str(schema, "$schema")? => {
            Err(E::TypeError("string indices must be integers, not 'str'".to_owned()))
        }
        PyValue::List(_) | PyValue::Tuple(_) if contains_str(schema, "$schema")? => Err(E::TypeError(format!(
            "{} indices must be integers or slices, not str",
            tp_name(schema)
        ))),
        PyValue::Str(_) | PyValue::List(_) | PyValue::Tuple(_) => {
            // `applicable_validators(schema)`: `schema.get` / `schema.items`.
            Err(no_attr(schema, if cls.modern() { "items" } else { "get" }))
        }
        // CATCH-ALL: `"$schema" not in schema` on a non-container.
        _ => Err(not_iterable_in(schema)),
    }
}

/// `Draft7Validator(schema)`: `resolver_with_root` (`resource.id()`) then
/// `applicable_validators(schema)`.
pub(super) fn check_root(schema: &PyValue) -> R<()> {
    refs::resource_id(Spec::D7, schema)?;
    match schema {
        PyValue::Bool(_) | PyValue::Dict(_) => Ok(()),
        // CATCH-ALL: `schema.get("$ref")` on anything else.
        _ => Err(no_attr(schema, "get")),
    }
}

/// `applicable_validators(schema)` of the class `appl` (`ignore_ref_siblings` for
/// drafts 3 to 7, `schema.items()` for 2019-09 / 2020-12) restricted to the keywords
/// of `cls.VALIDATORS`, in schema order.
fn applicable(schema: &PyValue, appl: Draft, cls: Draft) -> R<Vec<(&'static str, &PyValue)>> {
    let d = schema.as_dict().ok_or_else(|| no_attr(schema, if appl.modern() { "items" } else { "get" }))?;
    if !appl.modern()
        && let Some(r) = d.get(&StrKey("$ref"))
        && !matches!(r, PyValue::None)
    {
        return Ok(if keyword_name("$ref", cls).is_some() { vec![("$ref", r)] } else { Vec::new() });
    }
    Ok(d
        .iter()
        .filter_map(|(k, v)| match &k.0 {
            PyValue::Str(s) => keyword_name(s, cls).map(|n| (n, v)),
            // CATCH-ALL: non-string keys are never keywords.
            _ => None,
        })
        .collect())
}

/// The keyword `s` if `cls.VALIDATORS` has it (`validators.py:601-860`).
fn keyword_name(s: &str, cls: Draft) -> Option<&'static str> {
    use Draft::{D2019, D2020, D3, D4, D6, D7};
    /// Every keyword, with the classes that have it.
    const KEYWORDS: [(&str, &[Draft]); 42] = [
        ("$dynamicRef", &[D2020]),
        ("$recursiveRef", &[D2019]),
        ("$ref", &[D3, D4, D6, D7, D2019, D2020]),
        ("additionalItems", &[D3, D4, D6, D7, D2019]),
        ("additionalProperties", &[D3, D4, D6, D7, D2019, D2020]),
        ("allOf", &[D4, D6, D7, D2019, D2020]),
        ("anyOf", &[D4, D6, D7, D2019, D2020]),
        ("const", &[D6, D7, D2019, D2020]),
        ("contains", &[D6, D7, D2019, D2020]),
        ("dependencies", &[D3, D4, D6, D7]),
        ("dependentRequired", &[D2019, D2020]),
        ("dependentSchemas", &[D2019, D2020]),
        ("disallow", &[D3]),
        ("divisibleBy", &[D3]),
        ("enum", &[D3, D4, D6, D7, D2019, D2020]),
        ("exclusiveMaximum", &[D6, D7, D2019, D2020]),
        ("exclusiveMinimum", &[D6, D7, D2019, D2020]),
        ("extends", &[D3]),
        ("format", &[D3, D4, D6, D7, D2019, D2020]),
        ("if", &[D7, D2019, D2020]),
        ("items", &[D3, D4, D6, D7, D2019, D2020]),
        ("maxItems", &[D3, D4, D6, D7, D2019, D2020]),
        ("maxLength", &[D3, D4, D6, D7, D2019, D2020]),
        ("maxProperties", &[D4, D6, D7, D2019, D2020]),
        ("maximum", &[D3, D4, D6, D7, D2019, D2020]),
        ("minItems", &[D3, D4, D6, D7, D2019, D2020]),
        ("minLength", &[D3, D4, D6, D7, D2019, D2020]),
        ("minProperties", &[D4, D6, D7, D2019, D2020]),
        ("minimum", &[D3, D4, D6, D7, D2019, D2020]),
        ("multipleOf", &[D4, D6, D7, D2019, D2020]),
        ("not", &[D4, D6, D7, D2019, D2020]),
        ("oneOf", &[D4, D6, D7, D2019, D2020]),
        ("pattern", &[D3, D4, D6, D7, D2019, D2020]),
        ("patternProperties", &[D3, D4, D6, D7, D2019, D2020]),
        ("prefixItems", &[D2020]),
        ("properties", &[D3, D4, D6, D7, D2019, D2020]),
        ("propertyNames", &[D6, D7, D2019, D2020]),
        ("required", &[D4, D6, D7, D2019, D2020]),
        ("type", &[D3, D4, D6, D7, D2019, D2020]),
        ("unevaluatedItems", &[D2019, D2020]),
        ("unevaluatedProperties", &[D2019, D2020]),
        ("uniqueItems", &[D3, D4, D6, D7, D2019, D2020]),
    ];
    KEYWORDS.iter().find(|(k, has)| *k == s && has.contains(&cls)).map(|(k, _)| *k)
}

// ---------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------

/// The message of a `ValidationError(message)` a keyword is about to yield; the error
/// itself is built inside [`Sink::push`] so the large struct never lives in the frames
/// of the recursive descent.
struct Pending(String);

fn error(message: String) -> Pending {
    Pending(message)
}

/// `ValidationError(message)` with every detail still `_unset`.
fn unset_error<'a>(message: String) -> ValidationError<'a> {
    ValidationError {
        message,
        path: Path::new(),
        schema_path: Path::new(),
        absolute_path: Path::new(),
        absolute_schema_path: Path::new(),
        validator: None,
        validator_value: &PY_NONE,
        instance: &PY_NONE,
        schema: &PY_NONE,
        context: Vec::new(),
        is_set: false,
    }
}

/// What `iter_errors` / `descend` do to each error a keyword yields.
fn post_process<'a>(
    errs: &mut [ValidationError<'a>],
    k: &'static str,
    v: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    path: Option<PathElem<'a>>,
    schema_path: Option<PathElem<'a>>,
) {
    for e in errs {
        if !e.is_set {
            // `_set` fills each field still `_unset` (`contains` presets `validator` and
            // `validator_value`).
            if e.validator.is_none() {
                e.validator = Some(k);
                e.validator_value = v;
            }
            e.instance = instance;
            e.schema = schema;
            e.is_set = true;
        }
        if k != "if" && k != "$ref" {
            e.schema_path.push_front(PathElem::Keyword(k));
        }
        if let Some(p) = path {
            e.path.push_front(p);
        }
        if let Some(sp) = schema_path {
            e.schema_path.push_front(sp);
        }
    }
}

/// `error.absolute_path` / `absolute_schema_path`, resolved once iteration is over.
fn finalize<'a>(errs: &mut [ValidationError<'a>], parent: Option<(&Path<'a>, &Path<'a>)>) {
    for e in errs {
        let (mut ap, mut asp) = match parent {
            Some((p, sp)) => (p.clone(), sp.clone()),
            None => (Path::new(), Path::new()),
        };
        ap.extend(e.path.iter().copied());
        asp.extend(e.schema_path.iter().copied());
        e.absolute_path = ap;
        e.absolute_schema_path = asp;
        let (ap, asp) = (e.absolute_path.clone(), e.absolute_schema_path.clone());
        finalize(&mut e.context, Some((&ap, &asp)));
    }
}

fn elem_eq(a: &PathElem<'_>, b: &PathElem<'_>) -> bool {
    match (a, b) {
        (PathElem::Key(x), PathElem::Key(y)) if std::ptr::eq(*x, *y) => true,
        (PathElem::Index(x), PathElem::Index(y)) => x == y,
        (PathElem::Keyword(x), PathElem::Keyword(y)) => x == y,
        // CATCH-ALL: compare the Python values.
        _ => py_eq(&a.to_value(), &b.to_value()),
    }
}

/// `deque.__lt__`: first differing element decides; else the shorter one is smaller.
pub(super) fn deque_lt(a: &Path<'_>, b: &Path<'_>) -> R<bool> {
    for (x, y) in a.iter().zip(b) {
        if !elem_eq(x, y) {
            return py_lt(&x.to_value(), &y.to_value()).map_err(E::TypeError);
        }
    }
    Ok(a.len() < b.len())
}

// ---------------------------------------------------------------------------------
// iter_errors / descend / is_valid
// ---------------------------------------------------------------------------------

pub(super) fn iter_errors<'a>(
    schema: &'a PyValue,
    instance: &'a PyValue,
    caller_frames: usize,
    first_only: bool,
) -> R<Vec<ValidationError<'a>>> {
    let registry = Registry::new(schema)?;
    let root_uri = registry.root_uri().to_owned();
    let mut ctx = Ctx {
        frames: caller_frames,
        regexes: HashMap::new(),
        active: Vec::new(),
        registry,
        uris: Vec::new(),
        uri_ids: HashMap::new(),
        prev: Vec::new(),
    };
    let scope = Scope { base: ctx.intern(&root_uri), crawled: false, draft: Draft::D7, prev: NO_PREV };
    let mut sink = Sink::new(first_only);
    run_iter_errors(&mut ctx, scope, schema, instance, &mut sink)?;
    let mut errs = sink.errs;
    finalize(&mut errs, None);
    Ok(errs)
}

/// `Validator.iter_errors(instance)` of a validator (class `scope.draft`) whose schema
/// is `schema`.
fn run_iter_errors<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    schema: &'a PyValue,
    instance: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    ctx.enter_gen(schema, instance)?;
    let flow = match schema {
        PyValue::Bool(true) => Flow::Go,
        PyValue::Bool(false) => sink.push_false(schema, instance),
        _ => run_keywords(ctx, scope, scope.draft, schema, instance, None, None, sink)?,
    };
    ctx.leave_gen();
    Ok(flow)
}

/// The keyword loop shared by `iter_errors` and `descend` (`applicable_validators` of
/// the class `appl`, keywords of `scope.draft`).
#[expect(clippy::too_many_arguments, reason = "the descend arguments plus the applicable_validators class")]
fn run_keywords<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    appl: Draft,
    schema: &'a PyValue,
    instance: &'a PyValue,
    path: Option<PathElem<'a>>,
    schema_path: Option<PathElem<'a>>,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    for (k, v) in applicable(schema, appl, scope.draft)? {
        let start = sink.errs.len();
        ctx.enter()?;
        let flow = keyword(ctx, scope, k, v, instance, schema, sink)?;
        ctx.leave();
        if let Some(new) = sink.errs.get_mut(start..) {
            post_process(new, k, v, instance, schema, path, schema_path);
        }
        if flow == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

/// `Validator.descend(instance, schema, path, schema_path, resolver)`.
#[expect(clippy::too_many_arguments, reason = "mirrors descend(instance, schema, path, schema_path, resolver)")]
fn descend<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    instance: &'a PyValue,
    schema: &'a PyValue,
    path: Option<PathElem<'a>>,
    schema_path: Option<PathElem<'a>>,
    resolver: Option<Scope>,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    ctx.enter_gen(schema, instance)?;
    let flow = match schema {
        PyValue::Bool(true) => Flow::Go,
        // The false-schema error leaves `path` / `schema_path` untouched.
        PyValue::Bool(false) => sink.push_false(schema, instance),
        _ => {
            let scope = match resolver {
                Some(r) => r,
                None => in_subresource(ctx, scope, schema)?,
            };
            let draft = evolve_checks(schema, scope.draft)?;
            // `applicable_validators` is the closure of `self`'s class.
            let appl = scope.draft;
            run_keywords(ctx, Scope { draft, ..scope }, appl, schema, instance, path, schema_path, sink)?
        }
    };
    ctx.leave_gen();
    Ok(flow)
}

/// `descend` collecting everything (`list(validator.descend(...))`).
fn descend_all<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    instance: &'a PyValue,
    schema: &'a PyValue,
    schema_path: Option<PathElem<'a>>,
) -> R<Vec<ValidationError<'a>>> {
    let mut sink = Sink::new(false);
    descend(ctx, scope, instance, schema, None, schema_path, None, &mut sink)?;
    Ok(sink.errs)
}

/// `validator.evolve(schema=schema).is_valid(instance)`.
fn is_valid<'a>(ctx: &mut Ctx<'a>, scope: Scope, schema: &'a PyValue, instance: &'a PyValue) -> R<bool> {
    let draft = evolve_checks(schema, scope.draft)?;
    ctx.enter()?;
    let mut sink = Sink::new(true);
    run_iter_errors(ctx, Scope { draft, ..scope }, schema, instance, &mut sink)?;
    ctx.leave();
    Ok(sink.errs.is_empty())
}

// ---------------------------------------------------------------------------------
// Keywords
// ---------------------------------------------------------------------------------

fn keyword<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    k: &'static str,
    v: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let legacy = matches!(scope.draft, Draft::D3 | Draft::D4);
    let modern = scope.draft.modern();
    match k {
        "$ref" | "$dynamicRef" => kw_ref(ctx, scope, v, instance, sink),
        "$recursiveRef" => kw_recursive_ref(ctx, scope, instance, sink),
        "additionalItems" => kw_additional_items(ctx, scope, v, instance, schema, sink),
        "additionalProperties" => kw_additional_properties(ctx, scope, v, instance, schema, sink),
        "allOf" => kw_all_of(ctx, scope, v, instance, sink),
        "anyOf" => kw_any_of(ctx, scope, v, instance, sink),
        "const" => kw_const(v, instance, sink),
        "contains" if modern => kw_contains_modern(ctx, scope, v, instance, schema, sink),
        "contains" => kw_contains(ctx, scope, v, instance, sink),
        "dependencies" if scope.draft == Draft::D3 => kw_dependencies_draft3(ctx, scope, v, instance, sink),
        "dependencies" => kw_dependencies(ctx, scope, v, instance, sink),
        "dependentRequired" => kw_dependent_required(v, instance, sink),
        "dependentSchemas" => kw_dependent_schemas(ctx, scope, v, instance, sink),
        "disallow" => kw_disallow_draft3(ctx, scope, v, instance, sink),
        "divisibleBy" | "multipleOf" => kw_multiple_of(v, instance, sink),
        "enum" => kw_enum(v, instance, sink),
        "exclusiveMaximum" => kw_bound(v, instance, ">=", "is greater than or equal to the maximum of", sink),
        "exclusiveMinimum" => kw_bound(v, instance, "<=", "is less than or equal to the minimum of", sink),
        "extends" => kw_extends_draft3(ctx, scope, v, instance, sink),
        // No format checker: `validator.format_checker is None`.
        "format" => Ok(Flow::Go),
        "if" => kw_if(ctx, scope, v, instance, schema, sink),
        "items" if legacy => kw_items_draft3_draft4(ctx, scope, v, instance, sink),
        "items" if scope.draft == Draft::D2020 => kw_items_2020(ctx, scope, v, instance, schema, sink),
        "items" => kw_items(ctx, scope, v, instance, sink),
        "maxItems" => kw_size(v, instance, is_array(instance), ">", 0, "is expected to be empty", "is too long", sink),
        "maxLength" => kw_size(v, instance, is_string(instance), ">", 0, "is expected to be empty", "is too long", sink),
        "maxProperties" => {
            kw_size(v, instance, is_object(instance), ">", 0, "is expected to be empty", "has too many properties", sink)
        }
        "maximum" if legacy => kw_bound_draft3_draft4(v, instance, schema, true, sink),
        "maximum" => kw_bound(v, instance, ">", "is greater than the maximum of", sink),
        "minItems" => kw_size(v, instance, is_array(instance), "<", 1, "should be non-empty", "is too short", sink),
        "minLength" => kw_size(v, instance, is_string(instance), "<", 1, "should be non-empty", "is too short", sink),
        "minProperties" => kw_size(
            v,
            instance,
            is_object(instance),
            "<",
            1,
            "should be non-empty",
            "does not have enough properties",
            sink,
        ),
        "minimum" if legacy => kw_bound_draft3_draft4(v, instance, schema, false, sink),
        "minimum" => kw_bound(v, instance, "<", "is less than the minimum of", sink),
        "not" => kw_not(ctx, scope, v, instance, sink),
        "oneOf" => kw_one_of(ctx, scope, v, instance, sink),
        "pattern" => kw_pattern(ctx, v, instance, sink),
        "patternProperties" => kw_pattern_properties(ctx, scope, v, instance, sink),
        "prefixItems" => kw_prefix_items(ctx, scope, v, instance, sink),
        "properties" if scope.draft == Draft::D3 => kw_properties_draft3(ctx, scope, v, instance, schema, sink),
        "properties" => kw_properties(ctx, scope, v, instance, sink),
        "propertyNames" => kw_property_names(ctx, scope, v, instance, sink),
        "required" => kw_required(v, instance, sink),
        "type" if scope.draft == Draft::D3 => kw_type_draft3(ctx, scope, v, instance, schema, sink),
        "type" => kw_type(v, instance, schema, scope.draft, sink),
        "unevaluatedItems" => kw_unevaluated_items(ctx, scope, instance, schema, sink),
        "unevaluatedProperties" => kw_unevaluated_properties(ctx, scope, v, instance, schema, sink),
        "uniqueItems" => kw_unique_items(v, instance, sink),
        // CATCH-ALL: `applicable` only yields the names above.
        _ => Ok(Flow::Go),
    }
}

#[inline(never)]
fn kw_const<'a>(v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    Ok(if js_equal(instance, v) { Flow::Go } else { sink.push(error(format!("{} was expected", repr(v)))) })
}

fn kw_not<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    if is_valid(ctx, scope, v, instance)? {
        Ok(push_not(v, instance, sink))
    } else {
        Ok(Flow::Go)
    }
}

#[inline(never)]
fn push_not<'a>(v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> Flow {
    sink.push(error(format!("{} should not be valid under {}", repr(instance), repr(v))))
}

#[inline(never)]
fn kw_pattern<'a>(ctx: &mut Ctx<'a>, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    if is_string(instance) && !ctx.re_search(v, instance, ReSite::Pattern)? {
        Ok(sink.push(error(format!("{} does not match {}", repr(instance), repr(v)))))
    } else {
        Ok(Flow::Go)
    }
}

fn kw_property_names<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::Dict(d) = instance else { return Ok(Flow::Go) };
    for key in d.keys() {
        if descend(ctx, scope, &key.0, v, None, None, None, sink)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

#[inline(never)]
fn kw_unique_items<'a>(v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    match instance {
        PyValue::List(items) if v.is_truthy() && !uniq(items) => {
            Ok(sink.push(error(format!("{} has non-unique elements", repr(instance)))))
        }
        // CATCH-ALL: not an array, uniqueItems false, or unique.
        _ => Ok(Flow::Go),
    }
}

/// `_keywords.ref` → `_validate_reference`.
fn kw_ref<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let (target, resolver) = lookup(ctx, v, scope)?;
    match target {
        Target::Value(contents) => descend(ctx, scope, instance, contents, None, None, Some(resolver), sink),
        // Descending into a one-character string: `applicable_validators` fails.
        Target::Char(_) => Err(E::AttributeError("'str' object has no attribute 'get'".to_owned())),
    }
}

fn kw_properties<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let props = v.as_dict().ok_or_else(|| no_attr(v, "items"))?;
    for (name, sub) in props {
        if let Some(value) = inst.get(name) {
            let p = PathElem::Key(&name.0);
            if descend(ctx, scope, value, sub, Some(p), Some(p), None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
    }
    Ok(Flow::Go)
}

fn kw_pattern_properties<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let patterns = v.as_dict().ok_or_else(|| no_attr(v, "items"))?;
    for (pattern, sub) in patterns {
        for (k, value) in inst {
            if ctx.re_search(&pattern.0, &k.0, ReSite::PatternProperties)?
                && descend(ctx, scope, value, sub, Some(PathElem::Key(&k.0)), Some(PathElem::Key(&pattern.0)), None, sink)?
                    == Flow::Stop
            {
                return Ok(Flow::Stop);
            }
        }
    }
    Ok(Flow::Go)
}

/// `_utils.find_additional_properties(instance, schema)`, collected into the `set`.
#[inline(never)]
fn find_additional_properties<'a>(ctx: &mut Ctx<'_>, inst: &'a PyDict, schema: &PyValue) -> R<Vec<&'a PyValue>> {
    let empty = PyValue::Dict(PyDict::new());
    let properties = schema.get("properties").unwrap_or(&empty);
    let pattern_props = schema.get("patternProperties").unwrap_or(&empty);
    let mut parts: Vec<String> = Vec::new();
    for (i, item) in py_iter(pattern_props)?.iter().enumerate() {
        match item.as_ref() {
            PyValue::Str(s) => parts.push(s.clone()),
            other => {
                return Err(E::TypeError(format!("sequence item {i}: expected str instance, {} found", tp_name(other))));
            }
        }
    }
    let joined = parts.join("|");
    let has_patterns = !joined.is_empty();
    let patterns = PyValue::Str(joined);
    let mut extras = Vec::new();
    for key in inst.keys() {
        let property = &key.0;
        let known = match properties {
            PyValue::Dict(d) => dict_contains(d, property)?,
            PyValue::List(xs) | PyValue::Tuple(xs) => xs.iter().any(|x| py_eq(x, property)),
            PyValue::Str(s) => match property {
                PyValue::Str(p) => s.contains(p.as_str()),
                other => {
                    return Err(E::TypeError(format!(
                        "'in <string>' requires string as left operand, not {}",
                        tp_name(other)
                    )));
                }
            },
            // CATCH-ALL: `in` on a non-container.
            other => return Err(not_iterable_in(other)),
        };
        if !known {
            if has_patterns && ctx.re_search(&patterns, property, ReSite::AdditionalProperties)? {
                continue;
            }
            extras.push(property);
        }
    }
    Ok(extras)
}

/// `"%s %s unexpected" % extras_msg(extras)`.
fn extras_msg(extras: &[&PyValue]) -> (String, &'static str) {
    let joined = extras.iter().map(|e| repr(e)).collect::<Vec<_>>().join(", ");
    (joined, if extras.len() == 1 { "was" } else { "were" })
}

/// `sorted(values)` (natural order), `TypeError` on incomparable values.
fn py_sorted<'v>(values: &[&'v PyValue]) -> R<Vec<&'v PyValue>> {
    let order = py_list_sort(values.len(), &mut |i, j| match (values.get(i), values.get(j)) {
        (Some(a), Some(b)) => py_lt(a, b),
        // Invariant: indices come from 0..len.
        _ => Ok(false),
    })
    .map_err(E::TypeError)?;
    Ok(order.into_iter().filter_map(|i| values.get(i).copied()).collect())
}

fn kw_additional_properties<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    ap: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let extras = find_additional_properties(ctx, inst, schema)?;
    if is_object(ap) {
        for extra in extras {
            let Some(value) = inst.get(&PyKey(extra.clone())) else { continue };
            if descend(ctx, scope, value, ap, Some(PathElem::Key(extra)), None, None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        return Ok(Flow::Go);
    }
    if ap.is_truthy() || extras.is_empty() {
        return Ok(Flow::Go);
    }
    additional_properties_error(&extras, schema, sink)
}

/// The `additionalProperties: false` error (with or without `patternProperties`).
#[inline(never)]
fn additional_properties_error<'a>(extras: &[&'a PyValue], schema: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    if let Some(pp) = schema.get("patternProperties") {
        let verb = if extras.len() == 1 { "does" } else { "do" };
        let joined = py_sorted(extras)?.iter().map(|e| repr(e)).collect::<Vec<_>>().join(", ");
        let pattern_items = py_iter(pp)?;
        let pattern_refs: Vec<&PyValue> = pattern_items.iter().map(AsRef::as_ref).collect();
        let patterns = py_sorted(&pattern_refs)?.iter().map(|p| repr(p)).collect::<Vec<_>>().join(", ");
        Ok(sink.push(error(format!("{joined} {verb} not match any of the regexes: {patterns}"))))
    } else {
        // sorted(extras, key=str): stable on the str() keys.
        let keys: Vec<String> = extras.iter().map(|e| py_str_of(e)).collect();
        let order = py_list_sort::<()>(extras.len(), &mut |i, j| Ok(keys.get(i) < keys.get(j))).unwrap_or_default();
        let sorted: Vec<&PyValue> = order.into_iter().filter_map(|i| extras.get(i).copied()).collect();
        let (joined, verb) = extras_msg(&sorted);
        Ok(sink.push(error(format!("Additional properties are not allowed ({joined} {verb} unexpected)"))))
    }
}

fn kw_items<'a>(ctx: &mut Ctx<'a>, scope: Scope, items: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    if let PyValue::List(subs) = items {
        for (index, (item, sub)) in inst.iter().zip(subs).enumerate() {
            let p = PathElem::Index(index);
            if descend(ctx, scope, item, sub, Some(p), Some(p), None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
    } else {
        for (index, item) in inst.iter().enumerate() {
            if descend(ctx, scope, item, items, Some(PathElem::Index(index)), None, None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
    }
    Ok(Flow::Go)
}

fn kw_additional_items<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    ai: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    // `schema.get("items", {})` is an object (or absent) → nothing to do.
    let Some(items) = schema.get("items") else { return Ok(Flow::Go) };
    if is_object(items) {
        return Ok(Flow::Go);
    }
    let len_items = py_len(items)?;
    if is_object(ai) {
        for (index, item) in inst.iter().enumerate().skip(len_items) {
            if descend(ctx, scope, item, ai, Some(PathElem::Index(index)), None, None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        Ok(Flow::Go)
    } else if !ai.is_truthy() && inst.len() > len_items {
        let rest: Vec<&PyValue> = inst.iter().skip(len_items).collect();
        let (joined, verb) = extras_msg(&rest);
        Ok(sink.push(error(format!("Additional items are not allowed ({joined} {verb} unexpected)"))))
    } else {
        Ok(Flow::Go)
    }
}

fn kw_all_of<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    for (index, sub) in schema_items(v)?.into_iter().enumerate() {
        if descend(ctx, scope, instance, sub, None, Some(PathElem::Index(index)), None, sink)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

fn kw_any_of<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let mut all_errors = Vec::new();
    for (index, sub) in schema_items(v)?.into_iter().enumerate() {
        let errs = descend_all(ctx, scope, instance, sub, Some(PathElem::Index(index)))?;
        if errs.is_empty() {
            return Ok(Flow::Go);
        }
        all_errors.extend(errs);
    }
    Ok(sink.push_with_context(format!("{} is not valid under any of the given schemas", repr(instance)), all_errors))
}

fn kw_one_of<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let subs = schema_items(v)?;
    let mut all_errors = Vec::new();
    let mut first_valid: Option<(usize, &'a PyValue)> = None;
    for (index, sub) in subs.iter().copied().enumerate() {
        let errs = descend_all(ctx, scope, instance, sub, Some(PathElem::Index(index)))?;
        if errs.is_empty() {
            first_valid = Some((index, sub));
            break;
        }
        all_errors.extend(errs);
    }
    let Some((index, first)) = first_valid else {
        // The loop exhausted `subschemas`, so `more_valid` is empty.
        return Ok(sink.push_with_context(format!("{} is not valid under any of the given schemas", repr(instance)), all_errors));
    };
    ctx.enter()?; // the list comprehension
    let mut more_valid = Vec::new();
    for each in subs.iter().copied().skip(index.saturating_add(1)) {
        if is_valid(ctx, scope, each, instance)? {
            more_valid.push(each);
        }
    }
    ctx.leave();
    if more_valid.is_empty() {
        return Ok(Flow::Go);
    }
    more_valid.push(first);
    let reprs = more_valid.iter().map(|s| repr(s)).collect::<Vec<_>>().join(", ");
    Ok(sink.push(error(format!("{} is valid under each of {reprs}", repr(instance)))))
}

fn kw_contains<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    // `any(<genexpr>)`: the builtin's call into the generator expression and the
    // generator frame (calibrated against the oracle's RecursionError threshold).
    ctx.enter()?;
    ctx.enter()?;
    let mut any = false;
    for element in inst {
        if is_valid(ctx, scope, v, element)? {
            any = true;
            break;
        }
    }
    ctx.leave();
    ctx.leave();
    if any {
        Ok(Flow::Go)
    } else {
        Ok(sink.push(error(format!("None of {} are valid under the given schema", repr(instance)))))
    }
}

fn kw_dependencies<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let deps = v.as_dict().ok_or_else(|| no_attr(v, "items"))?;
    for (property, dependency) in deps {
        if !dict_contains(inst, &property.0)? {
            continue;
        }
        if let PyValue::List(each_list) = dependency {
            for each in each_list {
                if !dict_contains(inst, each)?
                    && sink.push(error(format!("{} is a dependency of {}", repr(each), repr(&property.0)))) == Flow::Stop
                {
                    return Ok(Flow::Stop);
                }
            }
        } else if descend(ctx, scope, instance, dependency, None, Some(PathElem::Key(&property.0)), None, sink)?
            == Flow::Stop
        {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

#[inline(never)]
fn kw_enum<'a>(v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let members = py_iter(v)?;
    if members.iter().all(|m| !js_equal(m, instance)) {
        Ok(sink.push(error(format!("{} is not one of {}", repr(instance), repr(v)))))
    } else {
        Ok(Flow::Go)
    }
}

/// `minimum` / `maximum` / `exclusiveMinimum` / `exclusiveMaximum`.
#[inline(never)]
fn kw_bound<'a>(v: &'a PyValue, instance: &'a PyValue, op: &str, text: &str, sink: &mut Sink<'a>) -> R<Flow> {
    if !is_number(instance) {
        return Ok(Flow::Go);
    }
    if py_compare(instance, v, op).map_err(E::TypeError)? {
        Ok(sink.push(error(format!("{} {text} {}", repr(instance), repr(v)))))
    } else {
        Ok(Flow::Go)
    }
}

/// `minItems` / `maxItems` / `minLength` / `maxLength` / `minProperties` /
/// `maxProperties`: `len(instance) <op> limit`, with the special wording when the
/// limit equals `special`.
#[expect(clippy::too_many_arguments, reason = "one helper for the six size keywords")]
#[inline(never)]
fn kw_size<'a>(
    limit: &'a PyValue,
    instance: &'a PyValue,
    applies: bool,
    op: &str,
    special: i64,
    special_text: &str,
    text: &str,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    if !applies {
        return Ok(Flow::Go);
    }
    let len = int_value(py_len(instance)?);
    if !py_compare(&len, limit, op).map_err(E::TypeError)? {
        return Ok(Flow::Go);
    }
    let message = if py_eq(limit, &PyValue::Int(special)) { special_text } else { text };
    Ok(sink.push(error(format!("{} {message}", repr(instance)))))
}

#[inline(never)]
fn kw_required<'a>(v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    for property in py_iter(v)? {
        if !dict_contains(inst, &property)?
            && sink.push(error(format!("{} is a required property", repr(&property)))) == Flow::Stop
        {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

#[inline(never)]
fn kw_type<'a>(v: &'a PyValue, instance: &'a PyValue, schema: &'a PyValue, draft: Draft, sink: &mut Sink<'a>) -> R<Flow> {
    let types: Vec<Cow<'a, PyValue>> = match v {
        PyValue::Str(_) => vec![Cow::Borrowed(v)],
        // CATCH-ALL: `ensure_list` leaves non-strings as they are; iterate them.
        _ => py_iter(v)?,
    };
    for t in &types {
        if is_type_named(instance, t, draft, &|| repr(schema))? {
            return Ok(Flow::Go);
        }
    }
    let reprs = types.iter().map(|t| repr(t)).collect::<Vec<_>>().join(", ");
    Ok(sink.push(error(format!("{} is not of type {reprs}", repr(instance)))))
}

// ---------------------------------------------------------------------------------
// Draft 3 / Draft 4 keywords (`_legacy_keywords.py`)
// ---------------------------------------------------------------------------------

/// `for x in _utils.ensure_list(value)` over schema values (a `str` is one item).
fn ensure_list_items(v: &PyValue) -> R<Vec<&PyValue>> {
    match v {
        PyValue::Str(_) => Ok(vec![v]),
        PyValue::List(xs) | PyValue::Tuple(xs) => Ok(xs.iter().collect()),
        PyValue::Dict(d) => Ok(d.keys().map(|k| &k.0).collect()),
        // CATCH-ALL: not iterable.
        _ => Err(not_iterable(v)),
    }
}

/// The loop of `type_draft3`: `None` when a type matches (the keyword returns), else
/// the collected `context` errors.
fn type_draft3_errors<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    types: &[&'a PyValue],
    instance: &'a PyValue,
    schema_repr: &dyn Fn() -> String,
) -> R<Option<Vec<ValidationError<'a>>>> {
    let mut all_errors = Vec::new();
    for (index, ty) in types.iter().copied().enumerate() {
        if is_object(ty) {
            let errs = descend_all(ctx, scope, instance, ty, Some(PathElem::Index(index)))?;
            if errs.is_empty() {
                return Ok(None);
            }
            all_errors.extend(errs);
        } else if is_type_named(instance, ty, scope.draft, schema_repr)? {
            return Ok(None);
        }
    }
    Ok(Some(all_errors))
}

/// `_legacy_keywords.type_draft3`.
fn kw_type_draft3<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let types = ensure_list_items(v)?;
    let Some(all_errors) = type_draft3_errors(ctx, scope, &types, instance, &|| repr(schema))? else {
        return Ok(Flow::Go);
    };
    // `repr(type["name"])`, `except Exception: repr(type)`.
    let reprs = types
        .iter()
        .map(|t| match t {
            PyValue::Dict(d) => d.get(&StrKey("name")).map_or_else(|| repr(t), repr),
            // CATCH-ALL: `type["name"]` raises for anything but a dict.
            other => repr(other),
        })
        .collect::<Vec<_>>()
        .join(", ");
    Ok(sink.push_with_context(format!("{} is not of type {reprs}", repr(instance)), all_errors))
}

/// `_legacy_keywords.disallow_draft3`.
fn kw_disallow_draft3<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    for disallowed in ensure_list_items(v)? {
        if disallow_is_valid(ctx, scope, disallowed, instance)?
            && sink.push(error(format!("{} is disallowed for {}", repr(disallowed), repr(instance)))) == Flow::Stop
        {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

/// `validator.evolve(schema={"type": [disallowed]}).is_valid(instance)`: the class is
/// kept (no `$schema`), and `iter_errors` runs `type_draft3` on `[disallowed]`.
fn disallow_is_valid<'a>(ctx: &mut Ctx<'a>, scope: Scope, disallowed: &'a PyValue, instance: &'a PyValue) -> R<bool> {
    // `is_valid`, the `iter_errors` generator, the `type_draft3` generator.
    ctx.enter()?;
    ctx.enter()?;
    ctx.enter()?;
    let schema_repr = || format!("{{'type': [{}]}}", repr(disallowed));
    let errors = type_draft3_errors(ctx, scope, &[disallowed], instance, &schema_repr)?;
    ctx.leave();
    ctx.leave();
    ctx.leave();
    Ok(errors.is_none())
}

/// `_legacy_keywords.extends_draft3`.
fn kw_extends_draft3<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    if is_object(v) {
        return descend(ctx, scope, instance, v, None, None, None, sink);
    }
    for (index, sub) in schema_items(v)?.into_iter().enumerate() {
        if descend(ctx, scope, instance, sub, None, Some(PathElem::Index(index)), None, sink)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

/// `_legacy_keywords.items_draft3_draft4`.
fn kw_items_draft3_draft4<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    items: &'a PyValue,
    instance: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    if is_object(items) {
        for (index, item) in inst.iter().enumerate() {
            if descend(ctx, scope, item, items, Some(PathElem::Index(index)), None, None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        return Ok(Flow::Go);
    }
    // `zip(enumerate(instance), items)`: `iter(items)` first, items pulled after
    // each instance element.
    let subs: Vec<&PyValue> = match items {
        PyValue::List(xs) | PyValue::Tuple(xs) => xs.iter().collect(),
        PyValue::Str(s) if inst.is_empty() || s.is_empty() => Vec::new(),
        // Descending into the first character: `_legacy_id` calls `.get`.
        PyValue::Str(_) => return Err(E::AttributeError("'str' object has no attribute 'get'".to_owned())),
        // CATCH-ALL: not iterable.
        other => return Err(not_iterable(other)),
    };
    for (index, (item, sub)) in inst.iter().zip(subs).enumerate() {
        let p = PathElem::Index(index);
        if descend(ctx, scope, item, sub, Some(p), Some(p), None, sink)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

/// `_legacy_keywords.minimum_draft3_draft4` / `maximum_draft3_draft4`.
#[inline(never)]
fn kw_bound_draft3_draft4<'a>(
    v: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    is_max: bool,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    if !is_number(instance) {
        return Ok(Flow::Go);
    }
    let exclusive = schema.get(if is_max { "exclusiveMaximum" } else { "exclusiveMinimum" }).is_some_and(PyValue::is_truthy);
    let (op, cmp) = match (is_max, exclusive) {
        (true, true) => (">=", "greater than or equal to"),
        (true, false) => (">", "greater than"),
        (false, true) => ("<=", "less than or equal to"),
        (false, false) => ("<", "less than"),
    };
    if !py_compare(instance, v, op).map_err(E::TypeError)? {
        return Ok(Flow::Go);
    }
    let bound = if is_max { "maximum" } else { "minimum" };
    Ok(sink.push(error(format!("{} is {cmp} the {bound} of {}", repr(instance), repr(v)))))
}

/// `_legacy_keywords.properties_draft3`.
fn kw_properties_draft3<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let props = v.as_dict().ok_or_else(|| no_attr(v, "items"))?;
    for (name, sub) in props {
        let p = PathElem::Key(&name.0);
        if let Some(value) = inst.get(name) {
            if descend(ctx, scope, value, sub, Some(p), Some(p), None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
            continue;
        }
        let sd = sub.as_dict().ok_or_else(|| no_attr(sub, "get"))?;
        if let Some(required) = sd.get(&StrKey("required"))
            && required.is_truthy()
        {
            let detail = Preset {
                validator: "required",
                validator_value: required,
                instance,
                schema,
                path: p,
                schema_path: [p, PathElem::Keyword("required")],
            };
            if sink.push_preset(format!("{} is a required property", repr(&name.0)), detail) == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
    }
    Ok(Flow::Go)
}

/// `_legacy_keywords.dependencies_draft3`.
fn kw_dependencies_draft3<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let deps = v.as_dict().ok_or_else(|| no_attr(v, "items"))?;
    for (property, dependency) in deps {
        if !dict_contains(inst, &property.0)? {
            continue;
        }
        if is_object(dependency) {
            if descend(ctx, scope, instance, dependency, None, Some(PathElem::Key(&property.0)), None, sink)? == Flow::Stop {
                return Ok(Flow::Stop);
            }
            continue;
        }
        let each_list: Vec<Cow<'_, PyValue>> =
            if is_string(dependency) { vec![Cow::Borrowed(dependency)] } else { py_iter(dependency)? };
        for each in each_list {
            if !dict_contains(inst, &each)?
                && sink.push(error(format!("{} is a dependency of {}", repr(&each), repr(&property.0)))) == Flow::Stop
            {
                return Ok(Flow::Stop);
            }
        }
    }
    Ok(Flow::Go)
}

fn kw_if<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    if is_valid(ctx, scope, v, instance)? {
        if let Some(then) = schema.get("then") {
            return descend(ctx, scope, instance, then, None, Some(PathElem::Keyword("then")), None, sink);
        }
    } else if let Some(otherwise) = schema.get("else") {
        return descend(ctx, scope, instance, otherwise, None, Some(PathElem::Keyword("else")), None, sink);
    }
    Ok(Flow::Go)
}

// ---------------------------------------------------------------------------------
// Draft 2019-09 / 2020-12 keywords (`_keywords.py`, `_legacy_keywords.py`)
// ---------------------------------------------------------------------------------

/// `_legacy_keywords.recursiveRef`.
fn kw_recursive_ref<'a>(ctx: &mut Ctx<'a>, scope: Scope, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let (target, resolver) = lookup_recursive_ref(ctx, scope)?;
    let contents = target_contents(target, scope.draft)?;
    descend(ctx, scope, instance, contents, None, None, Some(resolver), sink)
}

/// `resolved.contents` about to be descended into / evolved to: a one-character `str`
/// fails in `applicable_validators` (`evolve`).
fn target_contents(target: Target<'_>, cls: Draft) -> R<&PyValue> {
    match target {
        Target::Value(v) => Ok(v),
        Target::Char(_) => Err(E::AttributeError(format!(
            "'str' object has no attribute '{}'",
            if cls.modern() { "items" } else { "get" }
        ))),
    }
}

/// `_keywords.contains` (2019-09 / 2020-12: `minContains` / `maxContains`).
fn kw_contains_modern<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    v: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    let one = PyValue::Int(1);
    let len = int_value(inst.len());
    let min_contains = schema.get("minContains");
    let max_contains = schema.get("maxContains");
    // `contains_validator = validator.evolve(schema=contains)`
    evolve_checks(v, scope.draft)?;
    let mut matches = 0usize;
    for each in inst {
        if is_valid(ctx, scope, v, each)? {
            matches = matches.saturating_add(1);
            if py_compare(&int_value(matches), max_contains.unwrap_or(&len), ">").map_err(E::TypeError)? {
                // `matches > len(instance)` cannot happen: `maxContains` is in the schema.
                let Some(max) = max_contains else { return Ok(Flow::Go) };
                let msg = format!("Too many items match the given schema (expected at most {})", py_str_of(max));
                return Ok(sink.push_validator(msg, "maxContains", max));
            }
        }
    }
    let min = min_contains.unwrap_or(&one);
    if !py_compare(&int_value(matches), min, "<").map_err(E::TypeError)? {
        return Ok(Flow::Go);
    }
    if matches == 0 {
        return Ok(sink.push(error(format!("{} does not contain items matching the given schema", repr(instance)))));
    }
    // `matches < 1` is false for `matches >= 1`: `minContains` is in the schema.
    let Some(min) = min_contains else { return Ok(Flow::Go) };
    let msg = format!(
        "Too few items match the given schema (expected at least {} but only {matches} matched)",
        py_str_of(min)
    );
    Ok(sink.push_validator(msg, "minContains", min))
}

/// `_keywords.dependentRequired`.
#[inline(never)]
fn kw_dependent_required<'a>(v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let deps = v.as_dict().ok_or_else(|| no_attr(v, "items"))?;
    for (property, dependency) in deps {
        if !dict_contains(inst, &property.0)? {
            continue;
        }
        for each in py_iter(dependency)? {
            if !dict_contains(inst, &each)?
                && sink.push(error(format!("{} is a dependency of {}", repr(&each), repr(&property.0)))) == Flow::Stop
            {
                return Ok(Flow::Stop);
            }
        }
    }
    Ok(Flow::Go)
}

/// `_keywords.dependentSchemas`.
fn kw_dependent_schemas<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let deps = v.as_dict().ok_or_else(|| no_attr(v, "items"))?;
    for (property, dependency) in deps {
        if !dict_contains(inst, &property.0)? {
            continue;
        }
        if descend(ctx, scope, instance, dependency, None, Some(PathElem::Key(&property.0)), None, sink)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

/// `_keywords.items` (2020-12).
fn kw_items_2020<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    items: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    let prefix = match schema.get("prefixItems") {
        None => 0,
        Some(p) => py_len(p)?,
    };
    let total = inst.len();
    let Some(extra) = total.checked_sub(prefix).filter(|e| *e > 0) else { return Ok(Flow::Go) };
    if matches!(items, PyValue::Bool(false)) {
        let rest = if extra == 1 {
            inst.get(prefix).map(repr).unwrap_or_default()
        } else {
            repr(&PyValue::List(inst.get(prefix..).unwrap_or_default().to_vec()))
        };
        let item = if prefix == 1 { "item" } else { "items" };
        return Ok(sink.push(error(format!("Expected at most {prefix} {item} but found {extra} extra: {rest}"))));
    }
    for (index, item) in inst.iter().enumerate().skip(prefix) {
        if descend(ctx, scope, item, items, Some(PathElem::Index(index)), None, None, sink)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

/// `_keywords.prefixItems`.
fn kw_prefix_items<'a>(ctx: &mut Ctx<'a>, scope: Scope, v: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    // `zip(enumerate(instance), prefixItems)`.
    let subs: Vec<&PyValue> = match v {
        PyValue::List(xs) | PyValue::Tuple(xs) => xs.iter().collect(),
        PyValue::Dict(d) => d.keys().map(|k| &k.0).collect(),
        PyValue::Str(s) if inst.is_empty() || s.is_empty() => Vec::new(),
        // Descending into the first character: `_dollar_id` calls `.get`.
        PyValue::Str(_) => return Err(E::AttributeError("'str' object has no attribute 'get'".to_owned())),
        // CATCH-ALL: not iterable.
        other => return Err(not_iterable(other)),
    };
    for (index, (item, sub)) in inst.iter().zip(subs).enumerate() {
        let p = PathElem::Index(index);
        if descend(ctx, scope, item, sub, Some(p), Some(p), None, sink)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
    }
    Ok(Flow::Go)
}

/// `_keywords.unevaluatedItems` / `_legacy_keywords.unevaluatedItems_draft2019`.
fn kw_unevaluated_items<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::List(inst) = instance else { return Ok(Flow::Go) };
    let evaluated = evaluated_items(ctx, scope, instance, schema)?;
    let unevaluated: Vec<&PyValue> =
        inst.iter().enumerate().filter(|(i, _)| !evaluated.contains(i)).map(|(_, item)| item).collect();
    if unevaluated.is_empty() {
        return Ok(Flow::Go);
    }
    let (joined, verb) = extras_msg(&unevaluated);
    Ok(sink.push(error(format!("Unevaluated items are not allowed ({joined} {verb} unexpected)"))))
}

/// `_keywords.unevaluatedProperties` / `_legacy_keywords.unevaluatedProperties_draft2019`.
fn kw_unevaluated_properties<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    up: &'a PyValue,
    instance: &'a PyValue,
    schema: &'a PyValue,
    sink: &mut Sink<'a>,
) -> R<Flow> {
    let PyValue::Dict(inst) = instance else { return Ok(Flow::Go) };
    let evaluated = evaluated_keys(ctx, scope, instance, schema)?;
    let mut unevaluated: Vec<&'a PyValue> = Vec::new();
    for (key, value) in inst {
        if evaluated.iter().any(|e| py_eq(e, &key.0)) {
            continue;
        }
        let p = PathElem::Key(&key.0);
        let mut errs = Sink::new(false);
        descend(ctx, scope, value, up, Some(p), Some(p), None, &mut errs)?;
        unevaluated.extend(errs.errs.iter().map(|_| &key.0));
    }
    if unevaluated.is_empty() {
        return Ok(Flow::Go);
    }
    if matches!(up, PyValue::Bool(false)) {
        // sorted(unevaluated_keys, key=str): stable on the str() keys.
        let keys: Vec<String> = unevaluated.iter().map(|e| py_str_of(e)).collect();
        let order = py_list_sort::<()>(unevaluated.len(), &mut |i, j| Ok(keys.get(i) < keys.get(j))).unwrap_or_default();
        let sorted: Vec<&PyValue> = order.into_iter().filter_map(|i| unevaluated.get(i).copied()).collect();
        let (joined, verb) = extras_msg(&sorted);
        return Ok(sink.push(error(format!("Unevaluated properties are not allowed ({joined} {verb} unexpected)"))));
    }
    let (joined, verb) = extras_msg(&unevaluated);
    Ok(sink.push(error(format!(
        "Unevaluated properties are not valid under the given schema ({joined} {verb} unevaluated and invalid)"
    ))))
}

/// `is_valid(validator.descend(instance, schema))` / `next(validator.descend(...), None)
/// is None`.
fn descend_is_valid<'a>(ctx: &mut Ctx<'a>, scope: Scope, instance: &'a PyValue, schema: &'a PyValue) -> R<bool> {
    let mut sink = Sink::new(true);
    descend(ctx, scope, instance, schema, None, None, None, &mut sink)?;
    Ok(sink.errs.is_empty())
}

/// The validator `find_evaluated_*` recurse with after `$ref` / `$dynamicRef` /
/// `$recursiveRef`: `validator.evolve(schema=resolved.contents, _resolver=...)`.
fn evolved_target<'a>(target: Target<'a>, resolver: Scope) -> R<(&'a PyValue, Scope)> {
    let contents = target_contents(target, resolver.draft)?;
    let draft = evolve_checks(contents, resolver.draft)?;
    Ok((contents, Scope { draft, ..resolver }))
}

/// `find_evaluated_item_indexes_by_schema` (`_utils.py:184`; 2019-09:
/// `_legacy_keywords.py:242`). A plain function: one Python frame per call.
fn evaluated_items<'a>(ctx: &mut Ctx<'a>, scope: Scope, instance: &'a PyValue, schema: &'a PyValue) -> R<Vec<usize>> {
    ctx.enter()?;
    let r = evaluated_items_body(ctx, scope, instance, schema);
    ctx.leave();
    r
}

fn evaluated_items_body<'a>(ctx: &mut Ctx<'a>, scope: Scope, instance: &'a PyValue, schema: &'a PyValue) -> R<Vec<usize>> {
    if matches!(schema, PyValue::Bool(_)) {
        return Ok(Vec::new());
    }
    let legacy = scope.draft == Draft::D2019;
    let all = || (0..py_len(instance).unwrap_or(0)).collect::<Vec<usize>>();
    if !legacy && contains_str(schema, "items")? {
        return Ok(all());
    }
    let d = schema.as_dict().ok_or_else(|| no_attr(schema, "get"))?;
    let mut out = Vec::new();
    if let Some(r) = d.get(&StrKey("$ref")).filter(|r| !matches!(r, PyValue::None)) {
        let (target, resolver) = lookup(ctx, r, scope)?;
        let (contents, evolved) = evolved_target(target, resolver)?;
        out.extend(evaluated_items(ctx, evolved, instance, contents)?);
    }
    if legacy {
        if d.contains_key(&StrKey("$recursiveRef")) {
            let (target, resolver) = lookup_recursive_ref(ctx, scope)?;
            let (contents, evolved) = evolved_target(target, resolver)?;
            out.extend(evaluated_items(ctx, evolved, instance, contents)?);
        }
        if let Some(items) = d.get(&StrKey("items")) {
            if d.contains_key(&StrKey("additionalItems")) || is_object(items) {
                return Ok(all());
            }
            out.extend(0..py_len(items)?);
        }
    } else {
        if let Some(r) = d.get(&StrKey("$dynamicRef")).filter(|r| !matches!(r, PyValue::None)) {
            let (target, resolver) = lookup(ctx, r, scope)?;
            let (contents, evolved) = evolved_target(target, resolver)?;
            out.extend(evaluated_items(ctx, evolved, instance, contents)?);
        }
        if let Some(prefix) = d.get(&StrKey("prefixItems")) {
            out.extend(0..py_len(prefix)?);
        }
    }
    if let Some(if_s) = d.get(&StrKey("if")) {
        if is_valid(ctx, scope, if_s, instance)? {
            out.extend(evaluated_items(ctx, scope, instance, if_s)?);
            if let Some(then) = d.get(&StrKey("then")) {
                out.extend(evaluated_items(ctx, scope, instance, then)?);
            }
        } else if let Some(otherwise) = d.get(&StrKey("else")) {
            out.extend(evaluated_items(ctx, scope, instance, otherwise)?);
        }
    }
    for keyword in ["contains", "unevaluatedItems"] {
        if let Some(sub) = d.get(&StrKey(keyword)) {
            for (k, v) in py_iter(instance)?.iter().enumerate() {
                let Cow::Borrowed(v) = v else { continue };
                if is_valid(ctx, scope, sub, v)? {
                    out.push(k);
                }
            }
        }
    }
    for keyword in ["allOf", "oneOf", "anyOf"] {
        if let Some(subs) = d.get(&StrKey(keyword)) {
            for sub in schema_items(subs)? {
                if descend_is_valid(ctx, scope, instance, sub)? {
                    out.extend(evaluated_items(ctx, scope, instance, sub)?);
                }
            }
        }
    }
    Ok(out)
}

/// `find_evaluated_property_keys_by_schema` (`_utils.py:261`; 2019-09:
/// `_legacy_keywords.py:335`). A plain function: one Python frame per call.
fn evaluated_keys<'a>(ctx: &mut Ctx<'a>, scope: Scope, instance: &'a PyValue, schema: &'a PyValue) -> R<Vec<&'a PyValue>> {
    ctx.enter()?;
    let r = evaluated_keys_body(ctx, scope, instance, schema);
    ctx.leave();
    r
}

fn evaluated_keys_body<'a>(
    ctx: &mut Ctx<'a>,
    scope: Scope,
    instance: &'a PyValue,
    schema: &'a PyValue,
) -> R<Vec<&'a PyValue>> {
    if matches!(schema, PyValue::Bool(_)) {
        return Ok(Vec::new());
    }
    let legacy = scope.draft == Draft::D2019;
    let PyValue::Dict(inst) = instance else { return Err(no_attr(instance, "keys")) };
    let d = schema.as_dict().ok_or_else(|| no_attr(schema, "get"))?;
    let mut out: Vec<&'a PyValue> = Vec::new();
    if let Some(r) = d.get(&StrKey("$ref")).filter(|r| !matches!(r, PyValue::None)) {
        let (target, resolver) = lookup(ctx, r, scope)?;
        let (contents, evolved) = evolved_target(target, resolver)?;
        out.extend(evaluated_keys(ctx, evolved, instance, contents)?);
    }
    if legacy {
        if d.contains_key(&StrKey("$recursiveRef")) {
            let (target, resolver) = lookup_recursive_ref(ctx, scope)?;
            let (contents, evolved) = evolved_target(target, resolver)?;
            out.extend(evaluated_keys(ctx, evolved, instance, contents)?);
        }
        for keyword in ["properties", "additionalProperties", "unevaluatedProperties"] {
            match d.get(&StrKey(keyword)) {
                Some(PyValue::Bool(true)) => out.extend(inst.keys().map(|k| &k.0)),
                Some(PyValue::Dict(props)) => {
                    for property in props.keys() {
                        if dict_contains(inst, &property.0)? {
                            out.push(&property.0);
                        }
                    }
                }
                // CATCH-ALL: absent, false, or neither a boolean nor an object.
                _ => {}
            }
        }
    } else {
        if let Some(r) = d.get(&StrKey("$dynamicRef")).filter(|r| !matches!(r, PyValue::None)) {
            let (target, resolver) = lookup(ctx, r, scope)?;
            let (contents, evolved) = evolved_target(target, resolver)?;
            out.extend(evaluated_keys(ctx, evolved, instance, contents)?);
        }
        if let Some(PyValue::Dict(props)) = d.get(&StrKey("properties")) {
            // `properties.keys() & instance.keys()` (a set: order is not observable).
            for key in inst.keys() {
                if props.contains_key(key) {
                    out.push(&key.0);
                }
            }
        }
        for keyword in ["additionalProperties", "unevaluatedProperties"] {
            let Some(sub) = d.get(&StrKey(keyword)).filter(|s| !matches!(s, PyValue::None)) else { continue };
            // The generator expression's frame.
            ctx.enter()?;
            for (key, value) in inst {
                if descend_is_valid(ctx, scope, value, sub)? {
                    out.push(&key.0);
                }
            }
            ctx.leave();
        }
    }
    if let Some(patterns) = d.get(&StrKey("patternProperties")) {
        let site = if legacy { ReSite::EvaluatedKeysLegacy } else { ReSite::EvaluatedKeys };
        for property in inst.keys() {
            for pattern in py_iter(patterns)? {
                if ctx.re_search(&pattern, &property.0, site)? {
                    out.push(&property.0);
                }
            }
        }
    }
    if let Some(deps) = d.get(&StrKey("dependentSchemas")) {
        let deps = deps.as_dict().ok_or_else(|| no_attr(deps, "items"))?;
        for (property, sub) in deps {
            if dict_contains(inst, &property.0)? {
                out.extend(evaluated_keys(ctx, scope, instance, sub)?);
            }
        }
    }
    let applicators = |ctx: &mut Ctx<'a>, out: &mut Vec<&'a PyValue>| -> R<()> {
        for keyword in ["allOf", "oneOf", "anyOf"] {
            let Some(subs) = d.get(&StrKey(keyword)) else { continue };
            for sub in schema_items(subs)? {
                if descend_is_valid(ctx, scope, instance, sub)? {
                    out.extend(evaluated_keys(ctx, scope, instance, sub)?);
                }
            }
        }
        Ok(())
    };
    applicators(ctx, &mut out)?;
    if let Some(if_s) = d.get(&StrKey("if")) {
        if is_valid(ctx, scope, if_s, instance)? {
            out.extend(evaluated_keys(ctx, scope, instance, if_s)?);
            if let Some(then) = d.get(&StrKey("then")) {
                out.extend(evaluated_keys(ctx, scope, instance, then)?);
            }
        } else if let Some(otherwise) = d.get(&StrKey("else")) {
            out.extend(evaluated_keys(ctx, scope, instance, otherwise)?);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------
// multipleOf
// ---------------------------------------------------------------------------------

/// `float(int)`: `OverflowError` beyond the double range.
fn int_to_f64(n: Num<'_>) -> R<f64> {
    let overflow = || E::OverflowError("int too large to convert to float".to_owned());
    match n {
        // Python's int -> float conversion rounds to nearest-even, as `as` does.
        Num::Int(i) => Ok(i as f64),
        Num::Big(s) => s.parse::<f64>().ok().filter(|f| f.is_finite()).ok_or_else(overflow),
        Num::Float(f) => Ok(f),
    }
}

/// `(odd mantissa, binary exponent)` with `|x| = odd * 2**exp`; `None` for zero.
fn decompose_f64(f: f64) -> Option<(u64, i64)> {
    let bits = f.to_bits();
    let exp_bits = i64::try_from((bits >> 52) & 0x7ff).unwrap_or(0);
    let frac = bits & ((1u64 << 52) - 1);
    let (m, e) = if exp_bits == 0 { (frac, -1074i64) } else { (frac | (1u64 << 52), exp_bits.saturating_sub(1075)) };
    if m == 0 {
        return None;
    }
    let tz = m.trailing_zeros();
    Some((m >> tz, e.saturating_add(i64::from(tz))))
}

fn decompose_i64(i: i64) -> Option<(u64, i64)> {
    let m = i.unsigned_abs();
    if m == 0 {
        return None;
    }
    let tz = m.trailing_zeros();
    Some((m >> tz, i64::from(tz)))
}

/// `(Fraction(instance) / Fraction(dB)).denominator != 1`.
fn fraction_not_multiple(instance: Num<'_>, db: f64) -> R<bool> {
    let a = match instance {
        Num::Int(i) => decompose_i64(i),
        Num::Float(f) if f.is_nan() => return Err(E::ValueError("cannot convert NaN to integer ratio".to_owned())),
        Num::Float(f) if f.is_infinite() => {
            return Err(E::OverflowError("cannot convert Infinity to integer ratio".to_owned()));
        }
        Num::Float(f) => decompose_f64(f),
        Num::Big(s) => {
            // big / (ob * 2**eb) with eb < 0 (dB < 1, the only way the quotient overflows)
            // is an integer iff the odd ob divides big.
            return match decompose_f64(db) {
                Some((ob, eb)) if eb < 0 => Ok(i64::try_from(ob).is_ok_and(|ob| big_mod_nonzero(s, ob))),
                // CATCH-ALL: dB >= 1 cannot overflow the quotient of a float-sized int.
                _ => Err(E::Unsupported("multipleOf: exact division of a big integer".to_owned())),
            };
        }
    };
    let Some((oa, ea)) = a else { return Ok(false) };
    let Some((ob, eb)) = decompose_f64(db) else { return Ok(false) };
    Ok(!(oa.checked_rem(ob) == Some(0) && ea >= eb))
}

/// `a % b` for Python ints given as decimal strings / i64, reduced to "is it non-zero".
fn big_mod_nonzero(a: &str, b: i64) -> bool {
    let m = u128::from(b.unsigned_abs());
    let mut r: u128 = 0;
    for c in a.trim_start_matches('-').chars() {
        let d = u128::from(c.to_digit(10).unwrap_or(0));
        r = r.saturating_mul(10).saturating_add(d).checked_rem(m).unwrap_or(0);
    }
    r != 0
}

/// Decimal digits (most significant first, no leading zeros) of a canonical int string.
fn digits_of(s: &str) -> Vec<u8> {
    let mut d: Vec<u8> = s.trim_start_matches('-').bytes().map(|c| c.saturating_sub(b'0')).collect();
    let zeros = d.iter().take_while(|&&x| x == 0).count();
    d.drain(..zeros);
    d
}

/// `a >= b` for digit vectors without leading zeros.
fn digits_ge(a: &[u8], b: &[u8]) -> bool {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b)) != std::cmp::Ordering::Less
}

/// `a - b` for digit vectors with `a >= b`.
fn digits_sub(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = a.to_vec();
    let mut borrow = 0u8;
    let offset = a.len().saturating_sub(b.len());
    for i in (0..a.len()).rev() {
        let sub = i.checked_sub(offset).and_then(|j| b.get(j)).copied().unwrap_or(0).saturating_add(borrow);
        let cur = a.get(i).copied().unwrap_or(0);
        let (v, next_borrow) = if cur >= sub { (cur.saturating_sub(sub), 0) } else { (cur.saturating_add(10).saturating_sub(sub), 1) };
        if let Some(slot) = out.get_mut(i) {
            *slot = v;
        }
        borrow = next_borrow;
    }
    let zeros = out.iter().take_while(|&&x| x == 0).count();
    out.drain(..zeros);
    out
}

/// `a % b != 0` for two big ints (decimal strings); the sign does not change zero-ness.
fn big_mod_big_nonzero(a: &str, b: &str) -> bool {
    let divisor = digits_of(b);
    let mut r: Vec<u8> = Vec::new();
    for d in digits_of(a) {
        if !(r.is_empty() && d == 0) {
            r.push(d);
        }
        while !r.is_empty() && digits_ge(&r, &divisor) {
            r = digits_sub(&r, &divisor);
        }
    }
    !r.is_empty()
}

/// `instance % dB` truthiness (dB not a float).
fn mod_nonzero(instance: Num<'_>, db: &PyValue) -> R<bool> {
    let unsupported = || {
        E::TypeError(format!(
            "unsupported operand type(s) for %: '{}' and '{}'",
            match instance {
                Num::Float(_) => "float",
                Num::Int(_) | Num::Big(_) => "int",
            },
            tp_name(db)
        ))
    };
    let d = num(db).ok_or_else(unsupported)?;
    match (instance, d) {
        (Num::Float(x), d) => {
            let y = int_to_f64(d)?;
            if y == 0.0 {
                return Err(E::ZeroDivisionError("float modulo".to_owned()));
            }
            let r = x % y;
            Ok(r != 0.0 || r.is_nan())
        }
        (_, Num::Int(0)) => Err(E::ZeroDivisionError("integer modulo by zero".to_owned())),
        (Num::Int(a), Num::Int(b)) => Ok(a.checked_rem(b).unwrap_or(0) != 0),
        // |a| < |b| for a big b: the remainder is zero only for a == 0.
        (Num::Int(a), Num::Big(_)) => Ok(a != 0),
        (Num::Big(a), Num::Int(b)) => Ok(big_mod_nonzero(a, b)),
        (Num::Big(a), Num::Big(b)) => Ok(big_mod_big_nonzero(a, b)),
        // dB is never a float on this path.
        (_, Num::Float(_)) => Err(unsupported()),
    }
}

#[inline(never)]
fn kw_multiple_of<'a>(db: &'a PyValue, instance: &'a PyValue, sink: &mut Sink<'a>) -> R<Flow> {
    if !is_number(instance) {
        return Ok(Flow::Go);
    }
    let Some(n) = num(instance) else { return Ok(Flow::Go) };
    let failed = if let PyValue::Float(d) = db {
        let x = int_to_f64(n)?;
        if *d == 0.0 {
            return Err(E::ZeroDivisionError("float division by zero".to_owned()));
        }
        let q = x / *d;
        if q.is_nan() {
            return Err(E::ValueError("cannot convert float NaN to integer".to_owned()));
        }
        if q.is_infinite() {
            fraction_not_multiple(n, *d)?
        } else {
            // `int(quotient) != quotient`: exact int/float comparison.
            q.trunc() != q
        }
    } else {
        mod_nonzero(n, db)?
    };
    if failed {
        Ok(sink.push(error(format!("{} is not a multiple of {}", repr(instance), py_str_of(db)))))
    } else {
        Ok(Flow::Go)
    }
}
