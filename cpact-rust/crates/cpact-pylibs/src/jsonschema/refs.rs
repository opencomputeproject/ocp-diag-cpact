// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `referencing` 0.37.0 as `jsonschema` 4.26.0 drives it: the six JSON Schema
//! specifications of `referencing/jsonschema.py` (`id_of`, `anchors_in`,
//! `subresources_of`, `maybe_in_subresource`, dialect detection) and the `Registry`
//! of `referencing/_core.py` that a `Draft7Validator(schema)` resolves `$ref`s in:
//! `jsonschema_specifications.REGISTRY` (the bundled metaschemas and vocabularies,
//! crawled), the root schema under `resource.id() or ""`, and the lazy crawl of the root
//! (`get_or_retrieve`, `anchor`, `crawl`).
//!
//! Retrieval (`validators._warn_for_remote_retrieve`, `urlopen`) is reproduced as it
//! behaves offline: every failure becomes `Unresolvable(ref)`. `file:` and `data:`
//! URLs, which `urlopen` reads without the network, are `Unsupported`.
//!
//! Python iterates the specifications' keyword sets (`frozenset`s) in hash order; the
//! crawl here visits them in a fixed order. Only documents that register the same URI
//! or anchor twice can tell the difference (Python's own winner is random per process).
//!
//! Python reference: `referencing/_core.py:182-725`, `referencing/jsonschema.py:43-560`,
//! `jsonschema_specifications/_core.py:18-38`, `jsonschema/validators.py:108-133`.

use super::JsonSchemaError as E;
use super::engine::{contains_str, no_attr, not_iterable, not_iterable_in, unhashable_part};
use super::urlparse::{request_type, urljoin};
use cpact_pyshim::py_fmt::{repr, str_repr};
use cpact_pyshim::value::{PyValue, StrKey};
use std::collections::HashMap;
use std::sync::OnceLock;

type R<T> = Result<T, E>;

/// A `referencing.Specification` for JSON Schema.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Spec {
    D3,
    D4,
    D6,
    D7,
    D2019,
    D2020,
}

/// `referencing.jsonschema._SPECIFICATIONS` (dialect id without trailing `#`).
const DIALECTS: [(&str, Spec); 6] = [
    ("https://json-schema.org/draft/2020-12/schema", Spec::D2020),
    ("https://json-schema.org/draft/2019-09/schema", Spec::D2019),
    ("http://json-schema.org/draft-07/schema", Spec::D7),
    ("http://json-schema.org/draft-06/schema", Spec::D6),
    ("http://json-schema.org/draft-04/schema", Spec::D4),
    ("http://json-schema.org/draft-03/schema", Spec::D3),
];

/// The keyword sets of one specification (`in_value`, `in_subarray`, `in_subvalues`).
struct Sets {
    in_value: &'static [&'static str],
    in_subarray: &'static [&'static str],
    in_subvalues: &'static [&'static str],
}

const LEGACY_SUBARRAY: &[&str] = &["allOf", "anyOf", "oneOf"];
const LEGACY_SUBVALUES: &[&str] = &["definitions", "patternProperties", "properties"];
const MODERN_SUBVALUES: &[&str] = &["$defs", "definitions", "dependentSchemas", "patternProperties", "properties"];

impl Spec {
    /// The sets `subresources_of` uses.
    fn subresource_sets(self) -> Sets {
        match self {
            Self::D3 => Sets { in_value: &[], in_subarray: &["extends"], in_subvalues: LEGACY_SUBVALUES },
            Self::D4 => Sets { in_value: &["not"], in_subarray: LEGACY_SUBARRAY, in_subvalues: LEGACY_SUBVALUES },
            _ => self.walk_sets(),
        }
    }

    /// The sets `maybe_in_subresource` uses.
    fn walk_sets(self) -> Sets {
        match self {
            Self::D3 => Sets {
                in_value: &["additionalItems", "additionalProperties"],
                in_subarray: &["extends"],
                in_subvalues: LEGACY_SUBVALUES,
            },
            Self::D4 => Sets {
                in_value: &["additionalItems", "additionalProperties", "not"],
                in_subarray: LEGACY_SUBARRAY,
                in_subvalues: LEGACY_SUBVALUES,
            },
            Self::D6 => Sets {
                in_value: &["additionalItems", "additionalProperties", "contains", "not", "propertyNames"],
                in_subarray: LEGACY_SUBARRAY,
                in_subvalues: LEGACY_SUBVALUES,
            },
            Self::D7 => Sets {
                in_value: &["additionalItems", "additionalProperties", "contains", "else", "if", "not", "propertyNames", "then"],
                in_subarray: LEGACY_SUBARRAY,
                in_subvalues: LEGACY_SUBVALUES,
            },
            Self::D2019 => Sets {
                in_value: &[
                    "additionalItems",
                    "additionalProperties",
                    "contains",
                    "contentSchema",
                    "else",
                    "if",
                    "not",
                    "propertyNames",
                    "then",
                    "unevaluatedItems",
                    "unevaluatedProperties",
                ],
                in_subarray: LEGACY_SUBARRAY,
                in_subvalues: MODERN_SUBVALUES,
            },
            Self::D2020 => Sets {
                in_value: &[
                    "additionalProperties",
                    "contains",
                    "contentSchema",
                    "else",
                    "if",
                    "items",
                    "not",
                    "propertyNames",
                    "then",
                    "unevaluatedItems",
                    "unevaluatedProperties",
                ],
                in_subarray: &["allOf", "anyOf", "oneOf", "prefixItems"],
                in_subvalues: MODERN_SUBVALUES,
            },
        }
    }
}

/// `specification.id_of(contents)` (`_legacy_dollar_id`, `_legacy_id`, `_dollar_id`).
fn id_of(spec: Spec, contents: &PyValue) -> R<Option<&PyValue>> {
    let key = match spec {
        Spec::D6 | Spec::D7 => {
            if matches!(contents, PyValue::Bool(_)) || contains_str(contents, "$ref")? {
                return Ok(None);
            }
            "$id"
        }
        Spec::D3 | Spec::D4 => {
            if contains_str(contents, "$ref")? {
                return Ok(None);
            }
            "id"
        }
        Spec::D2019 | Spec::D2020 => {
            if matches!(contents, PyValue::Bool(_)) {
                return Ok(None);
            }
            let d = contents.as_dict().ok_or_else(|| no_attr(contents, "get"))?;
            return Ok(match d.get(&StrKey("$id")) {
                None | Some(PyValue::None) => None,
                Some(v) => Some(v),
            });
        }
    };
    let d = contents.as_dict().ok_or_else(|| no_attr(contents, "get"))?;
    match d.get(&StrKey(key)) {
        None | Some(PyValue::None) => Ok(None),
        Some(v @ PyValue::Str(s)) => Ok(if s.starts_with('#') { None } else { Some(v) }),
        Some(other) => Err(no_attr(other, "startswith")),
    }
}

/// `Resource(contents, spec).id()`: the id with trailing `#`s removed.
pub(super) fn resource_id(spec: Spec, contents: &PyValue) -> R<Option<String>> {
    match id_of(spec, contents)? {
        None => Ok(None),
        Some(PyValue::Str(s)) => Ok(Some(s.trim_end_matches('#').to_owned())),
        Some(other) => Err(no_attr(other, "rstrip")),
    }
}

/// `Resource.from_contents(contents, default_specification=default)`.
pub(super) fn detect(default: Spec, contents: &PyValue) -> R<Spec> {
    let PyValue::Dict(d) = contents else { return Ok(default) };
    match d.get(&StrKey("$schema")) {
        None | Some(PyValue::None) => Ok(default),
        Some(PyValue::Str(s)) => {
            let id = s.trim_end_matches('#');
            Ok(DIALECTS.iter().find(|(u, _)| *u == id).map_or(default, |(_, sp)| *sp))
        }
        Some(other) => Err(no_attr(other, "rstrip")),
    }
}

/// An anchor a resource declares.
#[derive(Clone, Copy, Debug)]
pub(super) struct Anchor<'a> {
    /// The resource the anchor names.
    pub contents: &'a PyValue,
    /// Its specification.
    pub spec: Spec,
    /// `DynamicAnchor` (draft 2020-12 `$dynamicAnchor`) rather than `Anchor`.
    pub dynamic: bool,
}

/// `registry.anchor(uri, name)`: found (with whether the registry is the crawled one),
/// or `NoSuchAnchor` (which `DynamicAnchor.resolve` catches).
pub(super) enum AnchorLookup<'a> {
    Found(Anchor<'a>, bool),
    NoSuchAnchor(E),
}

/// `specification.anchors_in(contents)`: `(name, anchor)` pairs. Names that are not
/// strings can never match a `$ref` fragment and are left out (an unhashable one makes
/// Python's registry insert raise `TypeError`).
fn anchors_in(spec: Spec, contents: &PyValue) -> R<Vec<(String, Anchor<'_>)>> {
    let plain = |contents| Anchor { contents, spec, dynamic: false };
    match spec {
        Spec::D3 | Spec::D4 | Spec::D6 | Spec::D7 => {
            if matches!(contents, PyValue::Bool(_)) && matches!(spec, Spec::D6 | Spec::D7) {
                return Ok(Vec::new());
            }
            let key = if matches!(spec, Spec::D6 | Spec::D7) { "$id" } else { "id" };
            let d = contents.as_dict().ok_or_else(|| no_attr(contents, "get"))?;
            match d.get(&StrKey(key)) {
                None => Ok(Vec::new()),
                Some(PyValue::Str(s)) => {
                    Ok(s.strip_prefix('#').map(|name| vec![(name.to_owned(), plain(contents))]).unwrap_or_default())
                }
                Some(other) => Err(no_attr(other, "startswith")),
            }
        }
        Spec::D2019 | Spec::D2020 => {
            if matches!(contents, PyValue::Bool(_)) {
                return Ok(Vec::new());
            }
            let d = contents.as_dict().ok_or_else(|| no_attr(contents, "get"))?;
            let mut out = Vec::new();
            let keys: &[(&str, bool)] =
                if spec == Spec::D2020 { &[("$anchor", false), ("$dynamicAnchor", true)] } else { &[("$anchor", false)] };
            for (key, dynamic) in keys {
                match d.get(&StrKey(key)) {
                    None | Some(PyValue::None) => {}
                    Some(PyValue::Str(name)) => out.push((name.clone(), Anchor { contents, spec, dynamic: *dynamic })),
                    Some(other) => {
                        if let Some(t) = unhashable_part(other) {
                            return Err(E::TypeError(format!("unhashable type: '{t}'")));
                        }
                    }
                }
            }
            Ok(out)
        }
    }
}

/// A subresource found while crawling.
#[derive(Clone, Copy)]
enum Sub<'a> {
    Value(&'a PyValue),
    /// One character of a `str` iterated as a list of schemas (its `id()` raises).
    Char,
}

/// `yield from value` for a subarray / `items` sequence.
fn yield_from<'a>(value: &'a PyValue, out: &mut Vec<Sub<'a>>) -> R<()> {
    match value {
        PyValue::List(xs) | PyValue::Tuple(xs) => out.extend(xs.iter().map(Sub::Value)),
        PyValue::Dict(d) => out.extend(d.keys().map(|k| Sub::Value(&k.0))),
        PyValue::Str(s) => out.extend(s.chars().map(|_| Sub::Char)),
        // CATCH-ALL: not iterable.
        other => return Err(not_iterable(other)),
    }
    Ok(())
}

/// `specification.subresources_of(contents)`: the subresources yielded, then the error
/// that ended the generator early (if any).
fn subresources_of(spec: Spec, contents: &PyValue) -> (Vec<Sub<'_>>, Option<E>) {
    let mut out = Vec::new();
    let err = subresources_into(spec, contents, &mut out).err();
    (out, err)
}

fn subresources_into<'a>(spec: Spec, contents: &'a PyValue, out: &mut Vec<Sub<'a>>) -> R<()> {
    let d = match contents {
        PyValue::Dict(d) => d,
        // The draft 3/4 variant has no bool check: `each in contents` raises.
        PyValue::Bool(_) if matches!(spec, Spec::D3 | Spec::D4) => {
            let sets = spec.subresource_sets();
            if sets.in_value.is_empty() && sets.in_subarray.is_empty() && sets.in_subvalues.is_empty() {
                return Ok(());
            }
            return Err(not_iterable_in(contents));
        }
        PyValue::Bool(_) => return Ok(()),
        // CATCH-ALL: `id()` / `anchors()` already raised for anything else.
        other => return Err(no_attr(other, "get")),
    };
    let sets = spec.subresource_sets();
    for each in sets.in_value {
        if let Some(v) = d.get(&StrKey(each)) {
            out.push(Sub::Value(v));
        }
    }
    for each in sets.in_subarray {
        if let Some(v) = d.get(&StrKey(each)) {
            yield_from(v, out)?;
        }
    }
    for each in sets.in_subvalues {
        if let Some(v) = d.get(&StrKey(each)) {
            let vd = v.as_dict().ok_or_else(|| no_attr(v, "values"))?;
            out.extend(vd.values().map(Sub::Value));
        }
    }
    if spec == Spec::D2020 {
        return Ok(());
    }
    match d.get(&StrKey("items")) {
        None | Some(PyValue::None) => {}
        Some(items @ (PyValue::List(_) | PyValue::Tuple(_) | PyValue::Str(_))) => yield_from(items, out)?,
        Some(items) => out.push(Sub::Value(items)),
    }
    if spec == Spec::D2019 {
        return Ok(());
    }
    match d.get(&StrKey("dependencies")) {
        None | Some(PyValue::None) => {}
        Some(PyValue::Dict(deps)) => {
            if deps.values().next().is_some_and(|v| matches!(v, PyValue::Dict(_))) {
                out.extend(deps.values().map(Sub::Value));
            }
        }
        Some(other) => return Err(no_attr(other, "values")),
    }
    if matches!(spec, Spec::D3 | Spec::D4) {
        for each in ["additionalItems", "additionalProperties"] {
            if let Some(v @ PyValue::Dict(_)) = d.get(&StrKey(each)) {
                out.push(Sub::Value(v));
            }
        }
    }
    Ok(())
}

/// One JSON-pointer segment as Python sees it (`int` for sequences, `str` otherwise).
pub(super) enum Seg {
    Int,
    Str(String),
}

/// `specification.maybe_in_subresource(segments, resolver, create_resource(sub))`:
/// `Ok(None)` when the resolver is unchanged, else the new base URI.
pub(super) fn maybe_in_subresource(spec: Spec, segments: &[Seg], base: &str, sub: &PyValue) -> R<Option<String>> {
    let sets = spec.walk_sets();
    let is = |s: &Seg, set: &[&str]| matches!(s, Seg::Str(x) if set.contains(&x.as_str()));
    let special: &[&str] = match spec {
        Spec::D2020 => &[],
        Spec::D2019 => &["items"],
        // CATCH-ALL: drafts 3 to 7 (`_maybe_in_subresource_crazy_items_dependencies`).
        _ => &["items", "dependencies"],
    };
    let mut it = segments.iter();
    while let Some(seg) = it.next() {
        if is(seg, special) && matches!(sub, PyValue::Dict(_)) {
            return in_subresource(spec, base, sub);
        }
        let in_child = is(seg, sets.in_subarray) || is(seg, sets.in_subvalues);
        if !is(seg, sets.in_value) && (!in_child || it.next().is_none()) {
            return Ok(None);
        }
    }
    in_subresource(spec, base, sub)
}

/// `resolver.in_subresource(Resource(sub, spec))`: `None` when `id()` is `None` (the
/// same resolver), else the joined base URI (a new resolver, even if equal).
pub(super) fn in_subresource(spec: Spec, base: &str, sub: &PyValue) -> R<Option<String>> {
    match resource_id(spec, sub)? {
        None => Ok(None),
        Some(id) => Ok(Some(urljoin(base, &id)?)),
    }
}

// ---------------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------------

/// A `referencing.Resource`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Resource<'a> {
    pub contents: &'a PyValue,
    pub spec: Spec,
}

/// Resources and anchors by URI.
#[derive(Default)]
struct Tables<'a> {
    resources: HashMap<String, Resource<'a>>,
    anchors: HashMap<(String, String), Anchor<'a>>,
}

/// `Registry.crawl()` from `start`, writing into `t` (which already holds the
/// registry's resources and anchors; later insertions win).
fn crawl<'a>(t: &mut Tables<'a>, start: Vec<(String, Sub<'a>, Spec)>) -> R<()> {
    let mut uncrawled = start;
    while let Some((mut uri, sub, spec)) = uncrawled.pop() {
        let Sub::Value(contents) = sub else {
            return Err(E::AttributeError("'str' object has no attribute 'get'".to_owned()));
        };
        let resource = Resource { contents, spec };
        if let Some(id) = resource_id(spec, contents)? {
            uri = urljoin(&uri, &id)?;
            t.resources.insert(uri.clone(), resource);
        }
        for (name, anchor) in anchors_in(spec, contents)? {
            t.anchors.insert((uri.clone(), name), anchor);
        }
        let (subs, err) = subresources_of(spec, contents);
        for each in subs {
            let each_spec = match each {
                Sub::Value(v) => detect(spec, v)?,
                Sub::Char => spec,
            };
            uncrawled.push((uri.clone(), each, each_spec));
        }
        if let Some(e) = err {
            return Err(e);
        }
    }
    Ok(())
}

/// The files of `jsonschema_specifications/schemas` (jsonschema-specifications
/// 2025.9.1, MIT, see `metaschemas/COPYING`), in `iterdir()` order.
const BUNDLED_FILES: [&str; 20] = [
    include_str!("metaschemas/draft201909-metaschema.json"),
    include_str!("metaschemas/draft201909-applicator.json"),
    include_str!("metaschemas/draft201909-content.json"),
    include_str!("metaschemas/draft201909-core.json"),
    include_str!("metaschemas/draft201909-format.json"),
    include_str!("metaschemas/draft201909-meta-data.json"),
    include_str!("metaschemas/draft201909-validation.json"),
    include_str!("metaschemas/draft202012-metaschema.json"),
    include_str!("metaschemas/draft202012-applicator.json"),
    include_str!("metaschemas/draft202012-content.json"),
    include_str!("metaschemas/draft202012-core.json"),
    include_str!("metaschemas/draft202012-format-annotation.json"),
    include_str!("metaschemas/draft202012-format-assertion.json"),
    include_str!("metaschemas/draft202012-meta-data.json"),
    include_str!("metaschemas/draft202012-unevaluated.json"),
    include_str!("metaschemas/draft202012-validation.json"),
    include_str!("metaschemas/draft3-metaschema.json"),
    include_str!("metaschemas/draft4-metaschema.json"),
    include_str!("metaschemas/draft6-metaschema.json"),
    include_str!("metaschemas/draft7-metaschema.json"),
];

static BUNDLED_VALUES: OnceLock<Result<Vec<PyValue>, String>> = OnceLock::new();
static BUNDLED: OnceLock<Result<Tables<'static>, String>> = OnceLock::new();

/// `jsonschema_specifications.REGISTRY`: `(_schemas() @ Registry()).crawl()`.
fn bundled() -> Result<&'static Tables<'static>, String> {
    BUNDLED
        .get_or_init(|| {
            let values = BUNDLED_VALUES
                .get_or_init(|| {
                    BUNDLED_FILES.iter().map(|text| cpact_pyshim::py_json::loads(text).map_err(|e| e.to_string())).collect()
                })
                .as_ref()
                .map_err(Clone::clone)?;
            let mut t = Tables::default();
            let mut start = Vec::new();
            for contents in values {
                // `Resource.from_contents` without a default: every file names its dialect.
                let spec = match contents.get("$schema") {
                    Some(PyValue::Str(s)) => DIALECTS
                        .iter()
                        .find(|(u, _)| *u == s.trim_end_matches('#'))
                        .map(|(_, sp)| *sp)
                        .ok_or_else(|| format!("UnknownDialect: {s}"))?,
                    // CATCH-ALL: CannotDetermineSpecification (not met by the bundled files).
                    _ => return Err("CannotDetermineSpecification".to_owned()),
                };
                let id = resource_id(spec, contents).map_err(|e| e.to_string())?.ok_or("NoInternalID")?;
                t.resources.insert(id.clone(), Resource { contents, spec });
                start.push((id, Sub::Value(contents), spec));
            }
            crawl(&mut t, start).map_err(|e| e.to_string())?;
            Ok(t)
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// The registry a `Draft7Validator(schema)` resolves in: `_REMOTE_WARNING_REGISTRY`
/// with the root resource added (`resolver_with_root`), and the result of crawling it
/// (computed on first need, as `get_or_retrieve` / `anchor` crawl).
pub(super) struct Registry<'a> {
    root_uri: String,
    root: Resource<'a>,
    bundled: Option<&'static Tables<'static>>,
    crawled: Option<Result<Tables<'a>, E>>,
}

impl<'a> Registry<'a> {
    /// `registry.resolver_with_root(DRAFT7.create_resource(schema))`.
    ///
    /// # Errors
    /// What `resource.id()` raises.
    pub(super) fn new(root: &'a PyValue) -> R<Self> {
        let root_uri = resource_id(Spec::D7, root)?.unwrap_or_default();
        Ok(Self { root_uri, root: Resource { contents: root, spec: Spec::D7 }, bundled: bundled().ok(), crawled: None })
    }

    /// The root resource's URI (the base URI of the initial resolver).
    pub(super) fn root_uri(&self) -> &str {
        &self.root_uri
    }

    fn initial_resource(&self, uri: &str) -> Option<Resource<'a>> {
        if uri == self.root_uri {
            return Some(self.root);
        }
        self.bundled.and_then(|b| b.resources.get(uri).copied())
    }

    fn crawled(&mut self) -> R<&Tables<'a>> {
        if self.crawled.is_none() {
            let mut t = Tables::default();
            let r = crawl(&mut t, vec![(self.root_uri.clone(), Sub::Value(self.root.contents), self.root.spec)]).map(|()| t);
            self.crawled = Some(r);
        }
        match &self.crawled {
            Some(Ok(t)) => Ok(t),
            Some(Err(e)) => Err(e.clone()),
            // Invariant: filled above.
            None => Err(E::Unsupported("registry crawl".to_owned())),
        }
    }

    fn crawled_resource(&mut self, uri: &str) -> R<Option<Resource<'a>>> {
        if let Some(r) = self.crawled()?.resources.get(uri).copied() {
            return Ok(Some(r));
        }
        Ok(self.initial_resource(uri))
    }

    fn anchor_in(&mut self, key: &(String, String), crawled: bool) -> R<Option<Anchor<'a>>> {
        if crawled && let Some(a) = self.crawled()?.anchors.get(key).copied() {
            return Ok(Some(a));
        }
        Ok(self.bundled.and_then(|b| b.anchors.get(key).copied()))
    }

    /// `registry.get_or_retrieve(uri)` (`crawled`: whether the registry is the crawled
    /// one). `Ok(None)` when retrieval would be attempted.
    pub(super) fn get_or_retrieve(&mut self, uri: &str, crawled: bool) -> R<Option<(Resource<'a>, bool)>> {
        let first = if crawled { self.crawled_resource(uri)? } else { self.initial_resource(uri) };
        if let Some(r) = first {
            return Ok(Some((r, crawled)));
        }
        Ok(self.crawled_resource(uri)?.map(|r| (r, true)))
    }

    /// `registry.anchor(uri, name)`.
    ///
    /// # Errors
    /// `NoSuchResource`, `InvalidAnchor` (wrapped), or what crawling raises.
    pub(super) fn anchor(&mut self, uri: &str, name: &str, crawled: bool) -> R<AnchorLookup<'a>> {
        let key = (uri.to_owned(), name.to_owned());
        if let Some(a) = self.anchor_in(&key, crawled)? {
            return Ok(AnchorLookup::Found(a, crawled));
        }
        if let Some(a) = self.anchor_in(&key, true)? {
            return Ok(AnchorLookup::Found(a, true));
        }
        // `self[uri]` on the registry the lookup came from.
        let stripped = uri.trim_end_matches('#');
        let resource = if crawled { self.crawled_resource(stripped)? } else { self.initial_resource(stripped) };
        let Some(resource) = resource else {
            return Err(E::NoSuchResource(str_repr(uri)));
        };
        if let Some(canonical) = resource_id(resource.spec, resource.contents)?
            && let Some(a) = self.anchor_in(&(canonical, name.to_owned()), true)?
        {
            return Ok(AnchorLookup::Found(a, true));
        }
        if name.contains('/') {
            return Err(E::Referencing(format!(
                "InvalidAnchor: '#{name}' is not a valid anchor, neither as a plain name anchor nor as a JSON \
                 Pointer. You may have intended to use '#/{name}', as the slash is required *before each \
                 segment* of a JSON pointer."
            )));
        }
        Ok(AnchorLookup::NoSuchAnchor(E::Referencing(format!(
            "NoSuchAnchor: {} does not exist within {}",
            str_repr(name),
            repr(resource.contents)
        ))))
    }
}

/// What a failed retrieval of `uri` (for the reference `reference`) raises. `urlopen`
/// reads `file:` and `data:` URLs locally (not reproduced); anything else fails offline
/// and `get_or_retrieve` turns every failure into `Unresolvable(ref)`.
pub(super) fn retrieve_failure(reference: &str, uri: &str) -> E {
    match request_type(uri).as_deref() {
        Some(t @ ("file" | "data")) => E::Unsupported(format!(
            "$ref {} needs the {t}: URL {} read (Python's urlopen reads it locally)",
            str_repr(reference),
            str_repr(uri)
        )),
        // CATCH-ALL: unknown URL types, relative references and network URLs (offline).
        _ => E::Referencing(format!("Unresolvable: {reference}")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn bundled_registry_matches_jsonschema_specifications() {
        // `sorted(jsonschema_specifications.REGISTRY)` and its anchors (oracle).
        let t = bundled().unwrap();
        let mut keys: Vec<&str> = t.resources.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let expected = [
            "http://json-schema.org/draft-03/schema",
            "http://json-schema.org/draft-04/schema",
            "http://json-schema.org/draft-06/schema",
            "http://json-schema.org/draft-07/schema",
            "https://json-schema.org/draft/2019-09/meta/applicator",
            "https://json-schema.org/draft/2019-09/meta/content",
            "https://json-schema.org/draft/2019-09/meta/core",
            "https://json-schema.org/draft/2019-09/meta/format",
            "https://json-schema.org/draft/2019-09/meta/meta-data",
            "https://json-schema.org/draft/2019-09/meta/validation",
            "https://json-schema.org/draft/2019-09/schema",
            "https://json-schema.org/draft/2020-12/meta/applicator",
            "https://json-schema.org/draft/2020-12/meta/content",
            "https://json-schema.org/draft/2020-12/meta/core",
            "https://json-schema.org/draft/2020-12/meta/format-annotation",
            "https://json-schema.org/draft/2020-12/meta/format-assertion",
            "https://json-schema.org/draft/2020-12/meta/meta-data",
            "https://json-schema.org/draft/2020-12/meta/unevaluated",
            "https://json-schema.org/draft/2020-12/meta/validation",
            "https://json-schema.org/draft/2020-12/schema",
        ];
        assert_eq!(keys, expected);
        let mut anchors: Vec<(&str, &str)> = t.anchors.keys().map(|(u, n)| (u.as_str(), n.as_str())).collect();
        anchors.sort_unstable();
        assert_eq!(anchors.len(), 9);
        assert!(anchors.contains(&("https://json-schema.org/draft/2020-12/schema", "meta")));
    }
}
