// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Object construction. Python reference: `yaml/constructor.py` (`BaseConstructor`,
//! `SafeConstructor`) and `ruamel/yaml/constructor.py` (`RoundTripConstructor`).
//!
//! Python constructs collections with generators: the empty container is yielded
//! (and cached) first, and the body runs later (`state_generators`, breadth-first) or
//! immediately when `deep_construct` is set. That ordering decides which error is
//! reported first and what a ruamel merge sees, so it is replayed here with explicit
//! resumable tasks and an explicit stack (no Rust recursion).

use super::Flavor;
use super::compose::{Node, NodeId, NodeKind, recursion_error, recursion_error_while_str};
use super::error::{Mark, R, Raw, YamlErrorKind, YamlWarning};
use super::num::{BigUint, PyInt, py_float, py_int};
use super::resolve;
use crate::py_fmt::str_repr;
use crate::value::{PyDate, PyDateTime, PyDict, PyKey, PyValue, RuamelDateTime, RuamelTzName};
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};

type ObjId = usize;

/// Failure depth (eager generators on the stack) of PyYAML's eager construction
/// (`deep=True`, e.g. `!!omap` values). The value was measured for ruamel's 248 nested
/// mappings before ruamel got its own model ([`RT_FRAME_LIMIT`]); for PyYAML it is
/// UNVERIFIED.
const DEEP_LIMIT: usize = 248;
/// ruamel's eager (`deep=True`) construction under CPython 3.11's recursion limit
/// (1000): the generator frame of the eager level `k` (the generator run from
/// `construct_document` is level 1) is at modelled position
/// `caller_frames + 4 * (k - 1)`, where `caller_frames` is `len(inspect.stack(0))` in
/// the function that calls `YAML.load` (four frames per level: `construct_yaml_*`,
/// `construct_mapping`/`construct_rt_sequence`, `construct_object`,
/// `construct_non_recursive_object`). A call or `str()` that would take the position past
/// this value raises `RecursionError`. Measured with the oracle for nested flow mappings
/// and sequences at the document root, under one mapping and under two (the
/// `test_scenario` shape), from caller depths 2 to 16.
const RT_FRAME_LIMIT: usize = 996;
/// Modelled frames per eager ruamel level (see [`RT_FRAME_LIMIT`]).
const RT_FRAMES_PER_LEVEL: usize = 4;
/// Alias expansion budget: Python shares objects, the value model copies them.
const EXPANSION_BUDGET: usize = 10_000_000;

/// One step of CPython's recursion counter inside an excursion of ruamel's constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Inc {
    /// A Python frame (`RecursionError: maximum recursion depth exceeded`).
    Frame,
    /// `PyObject_Str` (`... while getting the str of an object`).
    Str,
}

/// From a ruamel collection generator: `construct_mapping`/`construct_rt_sequence` →
/// `construct_object(child)` → `construct_non_recursive_object` → `node.tag` →
/// `str(node.ctag)` → `Tag.__str__` → `Tag.trval` (→ `Tag.uri_decoded_suffix` the first
/// time the tag object's `trval` is computed, see [`Node::fresh_tag`]).
/// Python reference: ruamel/yaml/constructor.py, nodes.py (`Node.tag`), tag.py.
const RT_CHILD: [Inc; 7] = [Inc::Frame, Inc::Frame, Inc::Frame, Inc::Frame, Inc::Str, Inc::Frame, Inc::Frame];
/// `construct_object(child)` for a child already constructed (or being constructed):
/// the caller and `construct_object` only.
const RT_CHILD_CACHED: [Inc; 2] = [Inc::Frame, Inc::Frame];
/// `construct_mapping` → `flatten_mapping` → `key_node.tag` → `str()` → `Tag.__str__` →
/// `Tag.trval` (→ `uri_decoded_suffix` for a fresh key tag).
const RT_FLATTEN_KEY: [Inc; 6] = [Inc::Frame, Inc::Frame, Inc::Frame, Inc::Str, Inc::Frame, Inc::Frame];

#[derive(Debug, Clone, Default)]
struct MapObj {
    map: IndexMap<PyKey, ObjId>,
    /// Position of the shared `nan_value` key (Python compares it by identity).
    nan_slot: Option<usize>,
}

#[derive(Debug, Clone)]
enum Obj {
    Val(PyValue, &'static str),
    /// `SafeConstructor.nan_value`: one shared float object.
    Nan,
    Seq(Vec<ObjId>, &'static str),
    Map(MapObj, &'static str),
    Tuple(Vec<ObjId>),
    /// A Python object the value model cannot hold (set, bytes, TaggedScalar, ...).
    Other(&'static str, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairsKind {
    Omap,
    Pairs,
}

#[derive(Debug, Clone)]
enum Task {
    /// construct_yaml_seq (Safe + RT) / construct_unknown(seq).
    Seq { obj: ObjId, node: NodeId, idx: usize, started: bool, unknown: bool },
    /// SafeConstructor.construct_yaml_map / construct_yaml_set.
    SafeMap { obj: ObjId, node: NodeId, idx: usize, started: bool, pairs: Vec<(NodeId, NodeId)>, set: bool },
    /// omap / pairs producing a list of tuples (PyYAML, and ruamel `!!pairs`).
    Pairs { obj: ObjId, node: NodeId, kind: PairsKind, idx: usize, key: Option<ObjId>, started: bool },
    /// RoundTripConstructor.construct_yaml_map / construct_unknown(map).
    RtMap(Box<RtMap>),
    /// RoundTripConstructor.construct_yaml_omap.
    RtOmap { obj: ObjId, node: NodeId, idx: usize, key: Option<ObjId>, started: bool },
    /// RoundTripConstructor.construct_yaml_set (construct_setting).
    RtSet { node: NodeId, idx: usize, key: Option<ObjId>, started: bool },
}

#[derive(Debug, Clone)]
struct RtMap {
    obj: ObjId,
    node: NodeId,
    deep: bool,
    unknown: bool,
    phase: RtPhase,
    merge: Vec<ObjId>,
    merge_seen: bool,
    pairs: Vec<(NodeId, NodeId)>,
}

#[derive(Debug, Clone)]
enum RtPhase {
    Start,
    /// flatten_mapping: scanning `node.value` at `index`.
    Flatten { index: usize },
    /// flatten_mapping: walking a sequence merge value.
    FlattenSeq { index: usize, seq: NodeId, sub: usize },
    Pairs { idx: usize, key: Option<ObjId> },
}

struct Finish {
    node: NodeId,
    obj: ObjId,
    restore_deep: Option<bool>,
}

enum Begin {
    Ready(ObjId),
    Fill(ObjId, Task, Finish),
}

enum Step {
    Done,
    Call(Task, Finish),
}

enum Made {
    Value(ObjId),
    Gen(ObjId, Task),
}

fn cerr(context: Option<&str>, cmark: Option<Mark>, problem: impl Into<String>, pmark: Mark) -> Raw {
    Raw::marked(YamlErrorKind::ConstructorError, context, cmark, problem, Some(pmark))
}

/// `repr()` of a Python `timedelta` given whole seconds.
fn timedelta_repr(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    match (days, secs) {
        (0, 0) => "datetime.timedelta(0)".to_owned(),
        (0, s) => format!("datetime.timedelta(seconds={s})"),
        (d, 0) => format!("datetime.timedelta(days={d})"),
        (d, s) => format!("datetime.timedelta(days={d}, seconds={s})"),
    }
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
    }
}

fn verr(msg: impl Into<String>) -> Raw {
    Raw::plain(YamlErrorKind::ValueError, msg)
}

/// `int(s)` for the small numeric groups of a timestamp (already digit-only).
fn small_int(s: &str) -> i64 {
    s.parse::<i64>().unwrap_or(i64::MAX)
}

/// `datetime.date(year, month, day)` argument checks.
fn check_date(y: i64, m: i64, d: i64) -> R<PyDate> {
    if !(1..=9999).contains(&y) {
        return Err(verr(format!("year {y} is out of range")));
    }
    if !(1..=12).contains(&m) {
        return Err(verr("month must be in 1..12"));
    }
    if d < 1 || d > days_in_month(y, m) {
        return Err(verr("day is out of range for month"));
    }
    Ok(PyDate {
        year: i32::try_from(y).unwrap_or(1),
        month: u8::try_from(m).unwrap_or(1),
        day: u8::try_from(d).unwrap_or(1),
    })
}

fn check_time(h: i64, mi: i64, s: i64) -> R<()> {
    if !(0..=23).contains(&h) {
        return Err(verr("hour must be in 0..23"));
    }
    if !(0..=59).contains(&mi) {
        return Err(verr("minute must be in 0..59"));
    }
    if !(0..=59).contains(&s) {
        return Err(verr("second must be in 0..59"));
    }
    Ok(())
}

/// `datetime.timezone(delta)` range check.
fn check_offset(off: i64) -> R<i32> {
    if off.abs() >= 86_400 {
        return Err(verr(format!(
            "offset must be a timedelta strictly between -timedelta(hours=24) and timedelta(hours=24), not {}.",
            timedelta_repr(off)
        )));
    }
    Ok(i32::try_from(off).unwrap_or(0))
}

/// Add whole seconds to a naive/aware datetime (`data -= -timedelta(seconds=1)`).
fn add_one_second(dt: PyDateTime) -> R<PyDateTime> {
    let mut dt = dt;
    let (mut s, mut mi, mut h) = (i64::from(dt.second).saturating_add(1), i64::from(dt.minute), i64::from(dt.hour));
    let mut day = i64::from(dt.date.day);
    let mut month = i64::from(dt.date.month);
    let mut year = i64::from(dt.date.year);
    if s == 60 {
        s = 0;
        mi = mi.saturating_add(1);
    }
    if mi == 60 {
        mi = 0;
        h = h.saturating_add(1);
    }
    if h == 24 {
        h = 0;
        day = day.saturating_add(1);
    }
    if day > days_in_month(year, month) {
        day = 1;
        month = month.saturating_add(1);
    }
    if month == 13 {
        month = 1;
        year = year.saturating_add(1);
    }
    if year > 9999 {
        return Err(Raw::plain(YamlErrorKind::OverflowError, "date value out of range"));
    }
    dt.second = u8::try_from(s).unwrap_or(0);
    dt.minute = u8::try_from(mi).unwrap_or(0);
    dt.hour = u8::try_from(h).unwrap_or(0);
    dt.date = PyDate {
        year: i32::try_from(year).unwrap_or(1),
        month: u8::try_from(month).unwrap_or(1),
        day: u8::try_from(day).unwrap_or(1),
    };
    Ok(dt)
}

/// Python `str.lower()` (Unicode 14).
fn py_lower(s: &str) -> String {
    crate::py_str::lower(s)
}

/// `node.__repr__()` (ruamel nodes.py), used in one ruamel error message.
fn node_repr(nodes: &[Node], id: NodeId, depth: usize) -> String {
    let Some(n) = nodes.get(id) else { return String::new() };
    let cls = match n.kind {
        NodeKind::Scalar(_) => "ScalarNode",
        NodeKind::Seq(_) => "SequenceNode",
        NodeKind::Map(_) => "MappingNode",
    };
    let value = if depth > 50 { "...".to_owned() } else { node_value_repr(nodes, &n.kind, depth) };
    match &n.anchor {
        Some(a) => format!("{cls}(tag={}, anchor={}, value={value})", str_repr(&n.tag), str_repr(a)),
        None => format!("{cls}(tag={}, value={value})", str_repr(&n.tag)),
    }
}

fn node_value_repr(nodes: &[Node], kind: &NodeKind, depth: usize) -> String {
    let d = depth.saturating_add(1);
    match kind {
        NodeKind::Scalar(s) => str_repr(s),
        NodeKind::Seq(v) => format!("[{}]", v.iter().map(|c| node_repr(nodes, *c, d)).collect::<Vec<_>>().join(", ")),
        NodeKind::Map(v) => format!(
            "[{}]",
            v.iter()
                .map(|(k, x)| format!("({}, {})", node_repr(nodes, *k, d), node_repr(nodes, *x, d)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub(crate) struct Ctor<'a> {
    flavor: Flavor,
    nodes: &'a mut Vec<Node>,
    objs: Vec<Obj>,
    constructed: HashMap<NodeId, ObjId>,
    recursive: HashSet<NodeId>,
    state_generators: Vec<Task>,
    deep_construct: bool,
    version: (u64, u64),
    pub warnings: Vec<YamlWarning>,
    /// `len(inspect.stack(0))` in the function that called the loader (ruamel model).
    caller_frames: usize,
    /// Eager level of the generator being stepped (1 = run from `construct_document`).
    level: usize,
    /// Nodes whose `ctag.trval` has been computed (ruamel caches it on the tag object).
    trval_done: HashSet<NodeId>,
}

/// Result of [`Ctor::construct_document`]: the value and Python `type(data).__name__`.
pub(crate) struct Constructed {
    pub value: PyValue,
    pub root_type: &'static str,
}

impl<'a> Ctor<'a> {
    pub fn new(flavor: Flavor, nodes: &'a mut Vec<Node>, version: (u64, u64), caller_frames: usize) -> Self {
        Self {
            flavor,
            nodes,
            objs: Vec::new(),
            constructed: HashMap::new(),
            recursive: HashSet::new(),
            state_generators: Vec::new(),
            deep_construct: false,
            version,
            warnings: Vec::new(),
            caller_frames,
            level: 1,
            trval_done: HashSet::new(),
        }
    }

    fn rt(&self) -> bool {
        self.flavor == Flavor::Ruamel
    }

    /// ruamel: CPython's recursion counter along an excursion from the current eager
    /// level's generator frame (`steps`, then `Tag.uri_decoded_suffix` when `node`'s tag
    /// computes its `trval` for the first time). PyYAML: no check.
    fn rt_excursion(&mut self, steps: &[Inc], node: NodeId) -> R<()> {
        if !self.rt() {
            return Ok(());
        }
        let fresh = self.nodes.get(node).is_some_and(|n| n.fresh_tag) && self.trval_done.insert(node);
        let base = self
            .caller_frames
            .saturating_add(RT_FRAMES_PER_LEVEL.saturating_mul(self.level.saturating_sub(1)));
        let extra: &[Inc] = if fresh { &[Inc::Frame] } else { &[] };
        for (offset, inc) in (1_usize..).zip(steps.iter().chain(extra)) {
            if base.saturating_add(offset) > RT_FRAME_LIMIT {
                return Err(match inc {
                    Inc::Frame => recursion_error(),
                    Inc::Str => recursion_error_while_str(),
                });
            }
        }
        Ok(())
    }

    /// [`Self::rt_excursion`] for `construct_object(child)` from a collection generator.
    fn rt_child(&mut self, child: NodeId) -> R<()> {
        if self.constructed.contains_key(&child) || self.recursive.contains(&child) {
            // `if node in self.constructed_objects: return ...` (no tag access).
            return self.rt_excursion(&RT_CHILD_CACHED, usize::MAX);
        }
        self.rt_excursion(&RT_CHILD, child)
    }

    fn node(&self, id: NodeId) -> R<&Node> {
        self.nodes.get(id).ok_or_else(|| Raw::plain(YamlErrorKind::IndexError, "node index out of range"))
    }

    fn alloc(&mut self, o: Obj) -> ObjId {
        self.objs.push(o);
        self.objs.len().saturating_sub(1)
    }

    fn val(&mut self, v: PyValue, ty: &'static str) -> ObjId {
        self.alloc(Obj::Val(v, ty))
    }

    // ------------------------------------------------------------------ driver

    pub fn construct_document(&mut self, root: NodeId) -> R<Constructed> {
        let obj = match self.construct_object(root, false)? {
            Begin::Ready(o) => o,
            Begin::Fill(o, t, f) => {
                self.run(t, Some(f))?;
                o
            }
        };
        while !self.state_generators.is_empty() {
            let gens = std::mem::take(&mut self.state_generators);
            for g in gens {
                self.run(g, None)?;
            }
        }
        let root_type = self.type_name(obj);
        let mut budget = EXPANSION_BUDGET;
        let mut path = HashSet::new();
        let value = self.to_value(obj, &mut path, &mut budget, 0)?;
        Ok(Constructed { value, root_type })
    }

    /// Exhaust a generator, running nested eager fills on an explicit stack.
    fn run(&mut self, task: Task, fin: Option<Finish>) -> R<()> {
        let saved_level = self.level;
        let result = self.run_stack(task, fin);
        self.level = saved_level;
        result
    }

    fn run_stack(&mut self, task: Task, fin: Option<Finish>) -> R<()> {
        let mut stack: Vec<(Task, Option<Finish>)> = vec![(task, fin)];
        while let Some((mut t, f)) = stack.pop() {
            self.level = stack.len().saturating_add(1);
            match self.step(&mut t) {
                Ok(Step::Done) => {
                    if let Some(f) = f {
                        self.finish(f);
                    }
                }
                Ok(Step::Call(child, cf)) => {
                    stack.push((t, f));
                    let too_deep = if self.rt() {
                        // The child generator's own frame (the excursion checks of
                        // `construct_mapping`/`construct_rt_sequence` fire before this;
                        // it bounds the other ruamel generators).
                        self.caller_frames.saturating_add(RT_FRAMES_PER_LEVEL.saturating_mul(stack.len()))
                            > RT_FRAME_LIMIT
                    } else {
                        stack.len() >= DEEP_LIMIT
                    };
                    if too_deep {
                        return Err(recursion_error());
                    }
                    stack.push((child, Some(cf)));
                }
                Err(e) => {
                    // ruamel construct_unknown: `except: pass` then its own error,
                    // for every enclosing unknown-tag generator (outermost wins).
                    let mut e = e;
                    let mut frames: Vec<&Task> = vec![&t];
                    frames.extend(stack.iter().rev().map(|(x, _)| x));
                    for fr in frames {
                        if !e.is_unsupported()
                            && let Some(node) = self.unknown_node(fr)
                        {
                            e = self.undetermined(node);
                        }
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn unknown_node(&self, t: &Task) -> Option<NodeId> {
        match t {
            Task::Seq { node, unknown: true, .. } => Some(*node),
            Task::RtMap(m) if m.unknown => Some(m.node),
            _ => None, // CATCH-ALL: only construct_unknown generators swallow errors
        }
    }

    fn undetermined(&self, node: NodeId) -> Raw {
        match self.nodes.get(node) {
            Some(n) => cerr(
                None,
                None,
                format!("could not determine a constructor for the tag {}", str_repr(&n.tag)),
                n.start,
            ),
            None => recursion_error(),
        }
    }

    fn finish(&mut self, f: Finish) {
        self.constructed.insert(f.node, f.obj);
        self.recursive.remove(&f.node);
        if let Some(old) = f.restore_deep {
            self.deep_construct = old;
        }
    }

    /// `construct_object(node, deep)`.
    fn construct_object(&mut self, node: NodeId, deep: bool) -> R<Begin> {
        if let Some(o) = self.constructed.get(&node) {
            return Ok(Begin::Ready(*o));
        }
        let restore_deep = if deep {
            let old = self.deep_construct;
            self.deep_construct = true;
            Some(old)
        } else {
            None
        };
        if self.recursive.contains(&node) {
            if self.rt() {
                // ruamel returns `recursive_objects[node]` (None); deep is not restored.
                return Ok(Begin::Ready(self.val(PyValue::None, "NoneType")));
            }
            let start = self.node(node)?.start;
            return Err(cerr(None, None, "found unconstructable recursive node", start));
        }
        self.recursive.insert(node);
        let fin = |obj| Finish { node, obj, restore_deep };
        match self.dispatch(node)? {
            Made::Value(obj) => {
                self.finish(fin(obj));
                Ok(Begin::Ready(obj))
            }
            Made::Gen(obj, task) => {
                if self.deep_construct {
                    Ok(Begin::Fill(obj, task, fin(obj)))
                } else {
                    self.state_generators.push(task);
                    self.finish(fin(obj));
                    Ok(Begin::Ready(obj))
                }
            }
        }
    }

    // ------------------------------------------------------------------ dispatch

    fn dispatch(&mut self, id: NodeId) -> R<Made> {
        let n = self.node(id)?;
        let tag = n.tag.clone();
        let has_handle = n.has_handle;
        let rt = self.rt();
        let t = tag.strip_prefix("tag:yaml.org,2002:").unwrap_or("");
        let known = tag.starts_with("tag:yaml.org,2002:");
        let v = |o| Ok(Made::Value(o));
        match (known, t) {
            (true, "null") => {
                self.construct_scalar(id)?;
                v(self.val(PyValue::None, "NoneType"))
            }
            (true, "bool") => self.construct_bool(id).map(Made::Value),
            (true, "int") => self.construct_int(id).map(Made::Value),
            (true, "float") => self.construct_float(id).map(Made::Value),
            (true, "binary") => {
                self.construct_scalar(id)?;
                v(self.alloc(Obj::Other("bytes", "!!binary (bytes) value".to_owned())))
            }
            (true, "timestamp") => self.construct_timestamp(id).map(Made::Value),
            (true, "str") => {
                if rt && has_handle {
                    return self.construct_unknown(id);
                }
                let (s, ty) = self.construct_scalar_typed(id)?;
                v(self.val(PyValue::Str(s), ty))
            }
            (true, "seq") => {
                let obj = self.alloc(Obj::Seq(Vec::new(), if rt { "CommentedSeq" } else { "list" }));
                Ok(Made::Gen(obj, Task::Seq { obj, node: id, idx: 0, started: false, unknown: false }))
            }
            (true, "map") => {
                if rt {
                    let obj = self.alloc(Obj::Map(MapObj::default(), "CommentedMap"));
                    Ok(Made::Gen(obj, self.rt_map_task(obj, id, true, false)))
                } else {
                    let obj = self.alloc(Obj::Map(MapObj::default(), "dict"));
                    Ok(Made::Gen(obj, Task::SafeMap { obj, node: id, idx: 0, started: false, pairs: Vec::new(), set: false }))
                }
            }
            (true, "set") => {
                let obj = self.alloc(Obj::Other(if rt { "CommentedSet" } else { "set" }, "!!set (set) value".to_owned()));
                if rt {
                    Ok(Made::Gen(obj, Task::RtSet { node: id, idx: 0, key: None, started: false }))
                } else {
                    Ok(Made::Gen(obj, Task::SafeMap { obj, node: id, idx: 0, started: false, pairs: Vec::new(), set: true }))
                }
            }
            (true, "omap") if rt => {
                let obj = self.alloc(Obj::Map(MapObj::default(), "CommentedOrderedMap"));
                Ok(Made::Gen(obj, Task::RtOmap { obj, node: id, idx: 0, key: None, started: false }))
            }
            (true, "omap" | "pairs") => {
                let obj = self.alloc(Obj::Seq(Vec::new(), "list"));
                let kind = if t == "omap" { PairsKind::Omap } else { PairsKind::Pairs };
                Ok(Made::Gen(obj, Task::Pairs { obj, node: id, kind, idx: 0, key: None, started: false }))
            }
            _ => {
                // CATCH-ALL: `yaml_constructors[None]`.
                if rt {
                    return self.construct_unknown(id);
                }
                let start = self.node(id)?.start;
                Err(cerr(None, None, format!("could not determine a constructor for the tag {}", str_repr(&tag)), start))
            }
        }
    }

    fn rt_map_task(&self, obj: ObjId, node: NodeId, deep: bool, unknown: bool) -> Task {
        Task::RtMap(Box::new(RtMap {
            obj,
            node,
            deep,
            unknown,
            phase: RtPhase::Start,
            merge: Vec::new(),
            merge_seen: false,
            pairs: Vec::new(),
        }))
    }

    /// RoundTripConstructor.construct_unknown.
    fn construct_unknown(&mut self, id: NodeId) -> R<Made> {
        let n = self.node(id)?;
        match &n.kind {
            NodeKind::Map(_) => {
                let obj = self.alloc(Obj::Map(MapObj::default(), "CommentedMap"));
                Ok(Made::Gen(obj, self.rt_map_task(obj, id, false, true)))
            }
            NodeKind::Scalar(_) => {
                let desc = format!("TaggedScalar for tag {}", str_repr(&n.tag));
                Ok(Made::Value(self.alloc(Obj::Other("TaggedScalar", desc))))
            }
            NodeKind::Seq(_) => {
                let obj = self.alloc(Obj::Seq(Vec::new(), "CommentedSeq"));
                Ok(Made::Gen(obj, Task::Seq { obj, node: id, idx: 0, started: false, unknown: true }))
            }
        }
    }

    // ------------------------------------------------------------------ scalars

    /// `construct_scalar(node)` → (string, ruamel type name).
    fn construct_scalar_typed(&mut self, id: NodeId) -> R<(String, &'static str)> {
        if self.rt() {
            let n = self.node(id)?;
            let NodeKind::Scalar(s) = &n.kind else {
                return Err(cerr(None, None, format!("expected a scalar node, but found {}", n.id()), n.start));
            };
            return Ok(match n.style {
                Some('|') => (s.clone(), "LiteralScalarString"),
                Some('>') => (s.replace('\u{7}', ""), "FoldedScalarString"),
                _ if n.anchor.is_some() => (s.clone(), "PlainScalarString"),
                _ => (s.clone(), "str"),
            });
        }
        // SafeConstructor.construct_scalar: follow `=` keys of mappings.
        let mut cur = id;
        for _ in 0..crate::py_yaml::compose::COMPOSE_DEPTH_LIMIT {
            let n = self.node(cur)?;
            match &n.kind {
                NodeKind::Scalar(s) => return Ok((s.clone(), "str")),
                NodeKind::Map(pairs) => {
                    let next = pairs
                        .iter()
                        .find(|(k, _)| self.nodes.get(*k).is_some_and(|kn| kn.tag == resolve::VALUE))
                        .map(|(_, v)| *v);
                    match next {
                        Some(v) => cur = v,
                        None => {
                            return Err(cerr(None, None, format!("expected a scalar node, but found {}", n.id()), n.start));
                        }
                    }
                }
                NodeKind::Seq(_) => {
                    return Err(cerr(None, None, format!("expected a scalar node, but found {}", n.id()), n.start));
                }
            }
        }
        Err(recursion_error())
    }

    fn construct_scalar(&mut self, id: NodeId) -> R<String> {
        self.construct_scalar_typed(id).map(|(s, _)| s)
    }

    fn construct_bool(&mut self, id: NodeId) -> R<ObjId> {
        let value = self.construct_scalar(id)?;
        let lower = py_lower(&value);
        let rt = self.rt();
        let b = match lower.as_str() {
            "yes" | "true" | "on" => true,
            "no" | "false" | "off" => false,
            "y" if rt => true,
            "n" if rt => false,
            _ => return Err(Raw::plain(YamlErrorKind::KeyError, str_repr(&lower))),
        };
        if rt && self.node(id)?.anchor.is_some() {
            // ScalarBoolean is an `int` subclass: it behaves as 0/1, not as a bool.
            return Ok(self.val(PyValue::Int(i64::from(b)), "ScalarBoolean"));
        }
        Ok(self.val(PyValue::Bool(b), "bool"))
    }

    fn py_index_err() -> Raw {
        Raw::plain(YamlErrorKind::IndexError, "string index out of range")
    }

    fn sexagesimal_int(value: &str) -> R<PyInt> {
        let mut digits: Vec<PyInt> = Vec::new();
        for part in value.split(':') {
            digits.push(py_int(part, 10)?);
        }
        digits.reverse();
        if digits.iter().any(|d| d.negative) {
            // Only reachable through an explicit `!!int` (the resolver excludes signs
            // inside); evaluate `value += digit*base; base *= 60` in i128.
            let mut total: i128 = 0;
            let mut base: i128 = 1;
            for d in &digits {
                let v: i128 = match d.to_value() {
                    PyValue::Int(i) => i128::from(i),
                    _ => return Err(Raw::plain(YamlErrorKind::Unsupported, "sexagesimal component beyond i128")),
                };
                total = v
                    .checked_mul(base)
                    .and_then(|t| total.checked_add(t))
                    .ok_or_else(|| Raw::plain(YamlErrorKind::Unsupported, "sexagesimal value beyond i128"))?;
                base = base.checked_mul(60).unwrap_or(i128::MAX);
            }
            let negative = total < 0;
            let mut mag = BigUint::default();
            for ch in total.unsigned_abs().to_string().chars() {
                mag.mul_add_small(10, ch.to_digit(10).unwrap_or(0));
            }
            return Ok(PyInt { negative, mag });
        }
        let mut base = BigUint::from_u64(1);
        let mut total = PyInt::zero();
        let sixty = BigUint::from_u64(60);
        for d in digits {
            total.mag.add(&d.mag.mul(&base));
            base = base.mul(&sixty);
        }
        Ok(total)
    }

    fn construct_int(&mut self, id: NodeId) -> R<ObjId> {
        let value_su = self.construct_scalar(id)?;
        let value_s: String = value_su.chars().filter(|c| *c != '_').collect();
        let cs: Vec<char> = value_s.chars().collect();
        let first = cs.first().copied().ok_or_else(Self::py_index_err)?;
        let negative = first == '-';
        let body: String = if first == '+' || first == '-' { cs.iter().skip(1).collect() } else { value_s.clone() };
        if !self.rt() {
            // SafeConstructor.construct_yaml_int
            let r = if body == "0" {
                PyInt::zero()
            } else if let Some(b) = body.strip_prefix("0b") {
                py_int(b, 2)?.with_sign(negative)
            } else if let Some(h) = body.strip_prefix("0x") {
                py_int(h, 16)?.with_sign(negative)
            } else if body.starts_with('0') {
                py_int(&body, 8)?.with_sign(negative)
            } else if body.contains(':') {
                Self::sexagesimal_int(&body)?.with_sign(negative)
            } else {
                py_int(&body, 10)?.with_sign(negative)
            };
            return Ok(self.val(r.to_value(), "int"));
        }
        // RoundTripConstructor.construct_yaml_int
        let pv = self.version;
        let anchored = self.node(id)?.anchor.is_some();
        let su: Vec<char> = value_su.chars().collect();
        let underscore = {
            let sx = value_su.trim_end_matches('_');
            sx.contains('_')
        };
        let char_at = |s: &[char], i: usize| s.get(i).copied().ok_or_else(Self::py_index_err);
        let bchars: Vec<char> = body.chars().collect();
        for (prefix, base, ty) in [("0b", 2u32, "BinaryInt"), ("0x", 16, "HexInt"), ("0o", 8, "OctalInt")] {
            if let Some(rest) = body.strip_prefix(prefix) {
                if pv > (1, 1) {
                    char_at(&bchars, 2)?;
                }
                if underscore {
                    char_at(&su, 2)?;
                }
                let mut ty = ty;
                if base == 16 {
                    for ch in rest.chars() {
                        if "ABCDEF".contains(ch) {
                            ty = "HexCapsInt";
                            break;
                        }
                        if "abcdef".contains(ch) {
                            break;
                        }
                    }
                }
                let r = py_int(rest, base)?.with_sign(negative);
                return Ok(self.val(r.to_value(), ty));
            }
        }
        if pv != (1, 2) && bchars.len() > 1 && bchars.first() == Some(&'0') {
            let r = py_int(&body, 8)?.with_sign(negative);
            return Ok(self.val(r.to_value(), "OctalInt"));
        }
        if pv != (1, 2) && body.contains(':') {
            let r = Self::sexagesimal_int(&body)?.with_sign(negative);
            return Ok(self.val(r.to_value(), "int"));
        }
        if pv > (1, 1) && char_at(&bchars, 0)? == '0' {
            let r = py_int(&body, 10)?.with_sign(negative);
            return Ok(self.val(r.to_value(), "ScalarInt"));
        }
        let r = py_int(&body, 10)?.with_sign(negative);
        let ty = if underscore || anchored { "ScalarInt" } else { "int" };
        Ok(self.val(r.to_value(), ty))
    }

    fn sexagesimal_float(value: &str) -> R<f64> {
        let mut digits = Vec::new();
        for part in value.split(':') {
            digits.push(py_float(part)?);
        }
        digits.reverse();
        let mut base = BigUint::from_u64(1);
        let sixty = BigUint::from_u64(60);
        let mut total = 0.0f64;
        for d in digits {
            total += d * base.to_f64();
            base = base.mul(&sixty);
        }
        Ok(total)
    }

    fn construct_float(&mut self, id: NodeId) -> R<ObjId> {
        let value_so = self.construct_scalar(id)?;
        let value_s = py_lower(&value_so.replace('_', ""));
        let first = value_s.chars().next().ok_or_else(Self::py_index_err)?;
        let negative = first == '-';
        let body: &str = if first == '+' || first == '-' { value_s.get(1..).unwrap_or("") } else { &value_s };
        let signed = |f: f64| if negative { -f } else { f };
        if body == ".inf" {
            return Ok(self.val(PyValue::Float(signed(f64::INFINITY)), "float"));
        }
        if body == ".nan" {
            return Ok(self.alloc(Obj::Nan));
        }
        let rt = self.rt();
        if (!rt || self.version != (1, 2)) && body.contains(':') {
            let f = Self::sexagesimal_float(body)?;
            return Ok(self.val(PyValue::Float(signed(f)), "float"));
        }
        if !rt {
            let f = py_float(body)?;
            return Ok(self.val(PyValue::Float(signed(f)), "float"));
        }
        if value_s.contains('e') {
            let parts_e: Vec<&str> = value_so.split('e').collect();
            let (mantissa, exponent) = if parts_e.len() == 2 {
                (parts_e.first().copied().unwrap_or(""), parts_e.get(1).copied().unwrap_or(""))
            } else {
                let parts_ee: Vec<&str> = value_so.split('E').collect();
                if parts_ee.len() != 2 {
                    let msg = if parts_ee.len() > 2 {
                        "too many values to unpack (expected 2)".to_owned()
                    } else {
                        format!("not enough values to unpack (expected 2, got {})", parts_ee.len())
                    };
                    return Err(Raw::plain(YamlErrorKind::ValueError, msg));
                }
                (parts_ee.first().copied().unwrap_or(""), parts_ee.get(1).copied().unwrap_or(""))
            };
            if self.version != (1, 2) && !mantissa.contains('.') {
                let n = self.node(id)?;
                self.warnings.push(YamlWarning {
                    category: "MantissaNoDotYAML1_1Warning",
                    message: format!(
                        "\nIn YAML 1.1 floating point values should have a dot ('.') in their mantissa.\nSee the Floating-Point Language-Independent Type for YAML\u{2122} Version 1.1 specification\n( http://yaml.org/type/float.html ). This dot is not required for JSON nor for YAML 1.2\n\nCorrect your float: \"{value_so}\" on line: {}, column: {}\n\nor alternatively include the following in your code:\n\n  import warnings\n  warnings.simplefilter('ignore', ruamel.yaml.error.MantissaNoDotYAML1_1Warning)\n\n",
                        n.start.line, n.start.column
                    ),
                });
            }
            if exponent.is_empty() {
                return Err(Self::py_index_err());
            }
        }
        let f = py_float(body)?;
        Ok(self.val(PyValue::Float(signed(f)), "ScalarFloat"))
    }

    fn construct_timestamp(&mut self, id: NodeId) -> R<ObjId> {
        let rt = self.rt();
        let (raw, start, is_map) = {
            let n = self.node(id)?;
            match &n.kind {
                NodeKind::Scalar(s) => (Some(s.clone()), n.start, false),
                NodeKind::Map(_) => (None, n.start, true),
                NodeKind::Seq(_) => (None, n.start, false),
            }
        };
        if !rt {
            self.construct_scalar(id)?;
            if is_map {
                return Err(Raw::plain(YamlErrorKind::TypeError, "expected string or bytes-like object, got 'list'"));
            }
        }
        let groups = raw.as_deref().and_then(resolve::match_timestamp);
        let Some(g) = groups else {
            if rt {
                let shown = match &raw {
                    Some(s) => s.clone(),
                    None => node_value_repr(self.nodes, &self.node(id)?.kind, 0),
                };
                return Err(cerr(None, None, format!("failed to construct timestamp from \"{shown}\""), start));
            }
            return Err(Raw::plain(YamlErrorKind::AttributeError, "'NoneType' object has no attribute 'groupdict'"));
        };
        let year = small_int(&g.year);
        let month = small_int(&g.month);
        let day = small_int(&g.day);
        let Some(hour_s) = g.hour.clone() else {
            let d = check_date(year, month, day)?;
            return Ok(self.val(PyValue::Date(d), "date"));
        };
        let hour = small_int(&hour_s);
        let minute = small_int(&g.minute);
        let second = small_int(&g.second);
        let mut fraction: i64 = 0;
        let mut plus_one_second = false;
        if let Some(f) = g.fraction.as_deref().filter(|f| !f.is_empty()) {
            let mut six: String = f.chars().take(6).collect();
            while six.chars().count() < 6 {
                six.push('0');
            }
            fraction = small_int(&six);
            if rt {
                if f.chars().nth(6).and_then(|c| c.to_digit(10)).is_some_and(|d| d > 4) {
                    fraction = fraction.saturating_add(1);
                }
                if fraction > 999_999 {
                    fraction = 0;
                    plus_one_second = true;
                }
            }
        }
        let mut offset: Option<i32> = None;
        if let Some(sign) = g.tz_sign {
            let th = small_int(g.tz_hour.as_deref().unwrap_or("0"));
            let tm = g.tz_minute.as_deref().map_or(0, small_int);
            let mut secs = th.saturating_mul(3600).saturating_add(tm.saturating_mul(60));
            if sign == '-' {
                secs = secs.saturating_neg();
            }
            offset = Some(check_offset(secs)?);
        } else if g.tz.is_some() {
            offset = Some(0);
        }
        let d = check_date(year, month, day)?;
        check_time(hour, minute, second)?;
        let is_timestamp = rt && (g.t || g.tz_sign.is_some());
        // ruamel create_timestamp: tzinfo = datetime.timezone(td, name=tz) (also for 'Z');
        // RoundTripConstructor: TimeStamp when 't' or a numeric zone was given.
        let tz_name = if !rt {
            None
        } else if let Some(sign) = g.tz_sign {
            let hour_s = g.tz_hour.as_deref().unwrap_or("0");
            Some(RuamelTzName::Offset {
                negative: sign == '-',
                hour: u8::try_from(small_int(hour_s)).unwrap_or(0),
                two_digit_hour: hour_s.chars().count() == 2,
                minute: g.tz_minute.as_deref().map(|m| u8::try_from(small_int(m)).unwrap_or(0)),
            })
        } else if g.tz.is_some() {
            Some(RuamelTzName::Zulu)
        } else {
            None
        };
        let ruamel = (is_timestamp || tz_name.is_some()).then_some(RuamelDateTime { timestamp: is_timestamp, t: is_timestamp && g.t, tz_name });
        let mut dt = PyDateTime {
            date: d,
            hour: u8::try_from(hour).unwrap_or(0),
            minute: u8::try_from(minute).unwrap_or(0),
            second: u8::try_from(second).unwrap_or(0),
            microsecond: u32::try_from(fraction).unwrap_or(0),
            utc_offset_seconds: offset,
            ruamel,
        };
        if plus_one_second {
            dt = add_one_second(dt)?;
        }
        let ty = if is_timestamp { "TimeStamp" } else { "datetime" };
        Ok(self.val(PyValue::DateTime(dt), ty))
    }

    // ------------------------------------------------------------------ keys

    /// A hashable dict key for `obj`; `Err` carries Python's failure.
    fn key_of(&self, obj: ObjId) -> R<(PyKey, bool)> {
        match self.objs.get(obj) {
            Some(Obj::Val(v, _)) => Ok((PyKey(v.clone()), false)),
            Some(Obj::Nan) => Ok((PyKey(PyValue::Float(f64::NAN)), true)),
            Some(Obj::Seq(items, _)) if self.rt() => {
                // CommentedKeySeq(tuple): hashing hashes the elements.
                let mut out = Vec::new();
                for it in items {
                    match self.objs.get(*it) {
                        Some(Obj::Val(v, _)) => out.push(v.clone()),
                        Some(Obj::Nan) => out.push(PyValue::Float(f64::NAN)),
                        Some(Obj::Seq(_, ty) | Obj::Map(_, ty)) => {
                            return Err(Raw::plain(YamlErrorKind::TypeError, format!("unhashable type: '{ty}'")));
                        }
                        Some(Obj::Other(ty, _)) if *ty == "CommentedSet" => {
                            return Err(Raw::plain(YamlErrorKind::TypeError, "unhashable type: 'CommentedSet'"));
                        }
                        _ => return Err(Raw::plain(YamlErrorKind::Unsupported, "mapping key contains a value the model cannot hold")),
                    }
                }
                Ok((PyKey(PyValue::Tuple(out)), false))
            }
            Some(Obj::Map(m, _)) if self.rt() => {
                for v in m.map.values() {
                    if let Some(Obj::Seq(_, ty) | Obj::Map(_, ty)) = self.objs.get(*v) {
                        return Err(Raw::plain(YamlErrorKind::TypeError, format!("unhashable type: '{ty}'")));
                    }
                }
                Err(Raw::plain(YamlErrorKind::Unsupported, "mapping used as a mapping key (ruamel CommentedKeyMap)"))
            }
            Some(Obj::Other(ty, d)) => Err(Raw::plain(YamlErrorKind::Unsupported, format!("{ty} used as a mapping key: {d}"))),
            _ => Err(Raw::plain(YamlErrorKind::Unsupported, "unexpected mapping key")),
        }
    }

    /// `isinstance(key, Hashable)` after ruamel's list/dict-to-key conversion.
    fn is_hashable(&self, obj: ObjId) -> bool {
        match self.objs.get(obj) {
            Some(Obj::Seq(..) | Obj::Map(..)) => self.rt(),
            Some(Obj::Other(ty, _)) => !matches!(*ty, "set" | "CommentedSet"),
            _ => true,
        }
    }

    fn map_contains(&self, map: ObjId, key: &PyKey, nan: bool) -> bool {
        match self.objs.get(map) {
            Some(Obj::Map(m, _)) => if nan { m.nan_slot.is_some() } else { m.map.contains_key(key) },
            _ => false,
        }
    }

    /// `mapping[key] = value` (Python dict semantics, shared-NaN identity).
    fn map_set(&mut self, map: ObjId, key: PyKey, nan: bool, value: ObjId) {
        if let Some(Obj::Map(m, _)) = self.objs.get_mut(map) {
            if nan {
                if let Some(slot) = m.nan_slot
                    && let Some((_, v)) = m.map.get_index_mut(slot)
                {
                    *v = value;
                    return;
                }
                let (idx, _) = m.map.insert_full(key, value);
                m.nan_slot = Some(idx);
            } else {
                m.map.insert(key, value);
            }
        }
    }

    // ------------------------------------------------------------------ tasks

    fn node_kind_snapshot(&self, id: NodeId) -> R<(&'static str, Mark)> {
        let n = self.node(id)?;
        Ok((n.id(), n.start))
    }

    fn step(&mut self, t: &mut Task) -> R<Step> {
        match t {
            Task::Seq { obj, node, idx, started, unknown: _ } => {
                let children = match &self.node(*node)?.kind {
                    NodeKind::Seq(v) => v.clone(),
                    _ => {
                        let (id, start) = self.node_kind_snapshot(*node)?;
                        return Err(cerr(None, None, format!("expected a sequence node, but found {id}"), start));
                    }
                };
                *started = true;
                while let Some(child) = children.get(*idx).copied() {
                    *idx = idx.saturating_add(1);
                    self.rt_child(child)?;
                    let (o, call) = match self.construct_object(child, false)? {
                        Begin::Ready(o) => (o, None),
                        Begin::Fill(o, ct, cf) => (o, Some((ct, cf))),
                    };
                    if let Some(Obj::Seq(v, _)) = self.objs.get_mut(*obj) {
                        v.push(o);
                    }
                    if let Some((ct, cf)) = call {
                        return Ok(Step::Call(ct, cf));
                    }
                }
                Ok(Step::Done)
            }
            Task::SafeMap { obj, node, idx, started, pairs, set } => {
                if !*started {
                    *started = true;
                    if matches!(self.node(*node)?.kind, NodeKind::Map(_)) {
                        self.flatten_mapping_safe(*node, 0)?;
                    }
                    match &self.node(*node)?.kind {
                        NodeKind::Map(v) => *pairs = v.clone(),
                        _ => {
                            let (id, start) = self.node_kind_snapshot(*node)?;
                            return Err(cerr(None, None, format!("expected a mapping node, but found {id}"), start));
                        }
                    }
                }
                let target = *obj;
                let scratch = if *set { None } else { Some(target) };
                while let Some((kn, vn)) = pairs.get(*idx).copied() {
                    *idx = idx.saturating_add(1);
                    let key = self.ready(kn)?;
                    if !self.is_hashable(key) {
                        let start = self.node(*node)?.start;
                        let kstart = self.node(kn)?.start;
                        return Err(cerr(Some("while constructing a mapping"), Some(start), "found unhashable key", kstart));
                    }
                    let value = self.ready(vn)?;
                    if let Some(map) = scratch {
                        let (k, nan) = self.key_of(key)?;
                        self.map_set(map, k, nan, value);
                    }
                }
                Ok(Step::Done)
            }
            Task::Pairs { obj, node, kind, idx, key, started } => {
                let ctx = match kind {
                    PairsKind::Omap => "while constructing an ordered map",
                    PairsKind::Pairs => "while constructing pairs",
                };
                let n_start = self.node(*node)?.start;
                let subs = match &self.node(*node)?.kind {
                    NodeKind::Seq(v) => v.clone(),
                    _ => {
                        let id = self.node(*node)?.id();
                        return Err(cerr(Some(ctx), Some(n_start), format!("expected a sequence, but found {id}"), n_start));
                    }
                };
                *started = true;
                while let Some(sub) = subs.get(*idx).copied() {
                    let (kn, vn) = self.single_pair(sub, ctx, n_start)?;
                    if key.is_none() {
                        let (k, call) = self.begin_split(kn, false)?;
                        *key = Some(k);
                        if let Some(c) = call {
                            return Ok(c);
                        }
                    }
                    let (v, call) = self.begin_split(vn, false)?;
                    let k = key.take().unwrap_or(v);
                    let tup = self.alloc(Obj::Tuple(vec![k, v]));
                    if let Some(Obj::Seq(list, _)) = self.objs.get_mut(*obj) {
                        list.push(tup);
                    }
                    *idx = idx.saturating_add(1);
                    if let Some(c) = call {
                        return Ok(c);
                    }
                }
                Ok(Step::Done)
            }
            Task::RtOmap { obj, node, idx, key, started } => {
                let ctx = "while constructing an ordered map";
                let n_start = self.node(*node)?.start;
                let subs = match &self.node(*node)?.kind {
                    NodeKind::Seq(v) => v.clone(),
                    _ => {
                        let id = self.node(*node)?.id();
                        return Err(cerr(Some(ctx), Some(n_start), format!("expected a sequence, but found {id}"), n_start));
                    }
                };
                *started = true;
                while let Some(sub) = subs.get(*idx).copied() {
                    let (kn, vn) = self.single_pair(sub, ctx, n_start)?;
                    if key.is_none() {
                        let (k, call) = self.begin_split(kn, false)?;
                        *key = Some(k);
                        if let Some(c) = call {
                            return Ok(c);
                        }
                    }
                    let k = key.unwrap_or(0);
                    if let Some(Obj::Seq(_, ty) | Obj::Map(_, ty)) = self.objs.get(k) {
                        return Err(Raw::plain(YamlErrorKind::TypeError, format!("unhashable type: '{ty}'")));
                    }
                    let (pk, nan) = self.key_of(k)?;
                    if self.map_contains(*obj, &pk, nan) {
                        return Err(Raw::plain(YamlErrorKind::AssertionError, ""));
                    }
                    let (v, call) = self.begin_split(vn, false)?;
                    *key = None;
                    self.map_set(*obj, pk, nan, v);
                    *idx = idx.saturating_add(1);
                    if let Some(c) = call {
                        return Ok(c);
                    }
                }
                Ok(Step::Done)
            }
            Task::RtSet { node, idx, key, started } => {
                if !*started {
                    *started = true;
                    if !matches!(self.node(*node)?.kind, NodeKind::Map(_)) {
                        let (id, start) = self.node_kind_snapshot(*node)?;
                        return Err(cerr(None, None, format!("expected a mapping node, but found {id}"), start));
                    }
                }
                let pairs = match &self.node(*node)?.kind {
                    NodeKind::Map(v) => v.clone(),
                    _ => Vec::new(),
                };
                let mut seen = MapObj::default();
                while let Some((kn, vn)) = pairs.get(*idx).copied() {
                    if key.is_none() {
                        let (k, call) = self.begin_split(kn, true)?;
                        *key = Some(k);
                        if let Some(c) = call {
                            return Ok(c);
                        }
                    }
                    let k = key.unwrap_or(0);
                    if matches!(self.objs.get(k), Some(Obj::Map(..))) || !self.is_hashable(k) {
                        let start = self.node(*node)?.start;
                        let kstart = self.node(kn)?.start;
                        return Err(cerr(Some("while constructing a mapping"), Some(start), "found unhashable key", kstart));
                    }
                    let (_, call) = self.begin_split(vn, false)?;
                    *key = None;
                    *idx = idx.saturating_add(1);
                    let (pk, _) = self.key_of(k)?;
                    seen.map.insert(pk, 0);
                    if let Some(c) = call {
                        return Ok(c);
                    }
                }
                Ok(Step::Done)
            }
            Task::RtMap(m) => self.step_rt_map(m),
        }
    }

    /// The single `(key, value)` of an omap/pairs entry, with Python's checks.
    fn single_pair(&self, sub: NodeId, ctx: &str, n_start: Mark) -> R<(NodeId, NodeId)> {
        let sn = self.node(sub)?;
        match &sn.kind {
            NodeKind::Map(v) => {
                if v.len() != 1 {
                    return Err(cerr(
                        Some(ctx),
                        Some(n_start),
                        format!("expected a single mapping item, but found {} items", v.len()),
                        sn.start,
                    ));
                }
                v.first().copied().ok_or_else(recursion_error)
            }
            _ => Err(cerr(Some(ctx), Some(n_start), format!("expected a mapping of length 1, but found {}", sn.id()), sn.start)),
        }
    }

    /// construct_object that may need an eager fill: (obj, Some(call)) in that case.
    fn begin_split(&mut self, node: NodeId, deep: bool) -> R<(ObjId, Option<Step>)> {
        Ok(match self.construct_object(node, deep)? {
            Begin::Ready(o) => (o, None),
            Begin::Fill(o, t, f) => (o, Some(Step::Call(t, f))),
        })
    }

    /// construct_object where an eager fill can only happen in ruamel deep mode;
    /// used by the PyYAML map path where `deep` is always False.
    fn ready(&mut self, node: NodeId) -> R<ObjId> {
        match self.construct_object(node, false)? {
            Begin::Ready(o) => Ok(o),
            Begin::Fill(o, t, f) => {
                self.run(t, Some(f))?;
                Ok(o)
            }
        }
    }

    /// SafeConstructor.flatten_mapping (mutates the node graph like Python).
    fn flatten_mapping_safe(&mut self, node: NodeId, depth: usize) -> R<()> {
        if depth >= 980 {
            return Err(recursion_error());
        }
        let mut merge: Vec<(NodeId, NodeId)> = Vec::new();
        let mut index = 0usize;
        loop {
            let pair = match &self.node(node)?.kind {
                NodeKind::Map(v) => v.get(index).copied(),
                _ => None,
            };
            let Some((kn, vn)) = pair else { break };
            let ktag = self.node(kn)?.tag.clone();
            if ktag == resolve::MERGE {
                if let Some(Node { kind: NodeKind::Map(v), .. }) = self.nodes.get_mut(node)
                    && index < v.len()
                {
                    v.remove(index);
                }
                let vkind = self.node(vn)?.kind.clone();
                match vkind {
                    NodeKind::Map(_) => {
                        self.flatten_mapping_safe(vn, depth.saturating_add(1))?;
                        if let NodeKind::Map(v) = &self.node(vn)?.kind {
                            merge.extend(v.iter().copied());
                        }
                    }
                    NodeKind::Seq(subs) => {
                        let mut submerge: Vec<Vec<(NodeId, NodeId)>> = Vec::new();
                        for sub in subs {
                            if !matches!(self.node(sub)?.kind, NodeKind::Map(_)) {
                                let start = self.node(node)?.start;
                                let sn = self.node(sub)?;
                                return Err(cerr(
                                    Some("while constructing a mapping"),
                                    Some(start),
                                    format!("expected a mapping for merging, but found {}", sn.id()),
                                    sn.start,
                                ));
                            }
                            self.flatten_mapping_safe(sub, depth.saturating_add(1))?;
                            if let NodeKind::Map(v) = &self.node(sub)?.kind {
                                submerge.push(v.clone());
                            }
                        }
                        submerge.reverse();
                        for v in submerge {
                            merge.extend(v);
                        }
                    }
                    NodeKind::Scalar(_) => {
                        let start = self.node(node)?.start;
                        let vnode = self.node(vn)?;
                        return Err(cerr(
                            Some("while constructing a mapping"),
                            Some(start),
                            format!("expected a mapping or list of mappings for merging, but found {}", vnode.id()),
                            vnode.start,
                        ));
                    }
                }
            } else if ktag == resolve::VALUE {
                if let Some(k) = self.nodes.get_mut(kn) {
                    k.tag = resolve::STR.to_owned();
                }
                index = index.saturating_add(1);
            } else {
                index = index.saturating_add(1);
            }
        }
        if !merge.is_empty()
            && let Some(Node { kind: NodeKind::Map(v), .. }) = self.nodes.get_mut(node)
        {
            let mut all = merge;
            all.append(v);
            *v = all;
        }
        Ok(())
    }

    /// `constructed(value_node)` inside ruamel flatten_mapping.
    fn constructed(&mut self, node: NodeId) -> R<(ObjId, Option<Step>)> {
        if let Some(o) = self.constructed.get(&node) {
            return Ok((*o, None));
        }
        self.begin_split(node, true)
    }

    fn step_rt_map(&mut self, m: &mut RtMap) -> R<Step> {
        loop {
            match m.phase.clone() {
                RtPhase::Start => {
                    if !matches!(self.node(m.node)?.kind, NodeKind::Map(_)) {
                        let (id, start) = self.node_kind_snapshot(m.node)?;
                        return Err(cerr(None, None, format!("expected a mapping node, but found {id}"), start));
                    }
                    m.phase = RtPhase::Flatten { index: 0 };
                }
                RtPhase::Flatten { index } => {
                    let pair = match &self.node(m.node)?.kind {
                        NodeKind::Map(v) => v.get(index).copied(),
                        _ => None,
                    };
                    let Some((kn, vn)) = pair else {
                        m.pairs = match &self.node(m.node)?.kind {
                            NodeKind::Map(v) => v.clone(),
                            _ => Vec::new(),
                        };
                        m.phase = RtPhase::Pairs { idx: 0, key: None };
                        continue;
                    };
                    self.rt_excursion(&RT_FLATTEN_KEY, kn)?;
                    let ktag = self.node(kn)?.tag.clone();
                    if ktag == resolve::MERGE {
                        if m.merge_seen && !m.merge.is_empty() {
                            let start = self.node(m.node)?.start;
                            let kstart = self.node(kn)?.start;
                            return Err(Raw::marked(
                                YamlErrorKind::DuplicateKeyError,
                                Some("while constructing a mapping"),
                                Some(start),
                                "found duplicate merge key \"<<\"",
                                Some(kstart),
                            )
                            .with_note(
                                "Duplicate merge keys are never allowed, not even when\n`.allow_duplicate_keys` is set to True\n",
                            ));
                        }
                        m.merge_seen = true;
                        if let Some(Node { kind: NodeKind::Map(v), .. }) = self.nodes.get_mut(m.node)
                            && index < v.len()
                        {
                            v.remove(index);
                        }
                        let vkind = self.node(vn)?.kind.clone();
                        match vkind {
                            NodeKind::Map(_) => {
                                let (o, call) = self.constructed(vn)?;
                                m.merge.push(o);
                                m.phase = RtPhase::Flatten { index };
                                if let Some(c) = call {
                                    return Ok(c);
                                }
                            }
                            NodeKind::Seq(_) => {
                                let (_, call) = self.constructed(vn)?;
                                m.phase = RtPhase::FlattenSeq { index, seq: vn, sub: 0 };
                                if let Some(c) = call {
                                    return Ok(c);
                                }
                            }
                            NodeKind::Scalar(_) => {
                                let start = self.node(m.node)?.start;
                                let vnode = self.node(vn)?;
                                return Err(cerr(
                                    Some("while constructing a mapping"),
                                    Some(start),
                                    format!("expected a mapping or list of mappings for merging, but found {}", vnode.id()),
                                    vnode.start,
                                ));
                            }
                        }
                    } else {
                        if ktag == resolve::VALUE
                            && let Some(k) = self.nodes.get_mut(kn)
                        {
                            k.tag = resolve::STR.to_owned();
                        }
                        m.phase = RtPhase::Flatten { index: index.saturating_add(1) };
                    }
                }
                RtPhase::FlattenSeq { index, seq, sub } => {
                    let subs = match &self.node(seq)?.kind {
                        NodeKind::Seq(v) => v.clone(),
                        _ => Vec::new(),
                    };
                    let Some(sn) = subs.get(sub).copied() else {
                        m.phase = RtPhase::Flatten { index };
                        continue;
                    };
                    if !matches!(self.node(sn)?.kind, NodeKind::Map(_)) {
                        let start = self.node(m.node)?.start;
                        let snode = self.node(sn)?;
                        return Err(cerr(
                            Some("while constructing a mapping"),
                            Some(start),
                            format!("expected a mapping for merging, but found {}", snode.id()),
                            snode.start,
                        ));
                    }
                    let (o, call) = self.constructed(sn)?;
                    m.merge.push(o);
                    m.phase = RtPhase::FlattenSeq { index, seq, sub: sub.saturating_add(1) };
                    if let Some(c) = call {
                        return Ok(c);
                    }
                }
                RtPhase::Pairs { idx, key } => {
                    let Some((kn, vn)) = m.pairs.get(idx).copied() else {
                        self.add_yaml_merge(m.obj, &m.merge)?;
                        return Ok(Step::Done);
                    };
                    let k = match key {
                        Some(k) => k,
                        None => {
                            self.rt_child(kn)?;
                            let (k, call) = self.begin_split(kn, true)?;
                            m.phase = RtPhase::Pairs { idx, key: Some(k) };
                            if let Some(c) = call {
                                return Ok(c);
                            }
                            k
                        }
                    };
                    if !self.is_hashable(k) {
                        let start = self.node(m.node)?.start;
                        let kstart = self.node(kn)?.start;
                        return Err(cerr(Some("while constructing a mapping"), Some(start), "found unhashable key", kstart));
                    }
                    self.rt_child(vn)?;
                    let (v, call) = self.begin_split(vn, m.deep)?;
                    m.phase = RtPhase::Pairs { idx: idx.saturating_add(1), key: None };
                    // check_mapping_key: first occurrence wins (allow_duplicate_keys=True).
                    let (pk, nan) = self.key_of(k)?;
                    if !self.map_contains(m.obj, &pk, nan) {
                        self.map_set(m.obj, pk, nan, v);
                    }
                    if let Some(c) = call {
                        return Ok(c);
                    }
                }
            }
        }
    }

    /// CommentedMap.add_yaml_merge: append merged keys not already present.
    fn add_yaml_merge(&mut self, target: ObjId, merge: &[ObjId]) -> R<()> {
        for src in merge {
            let entries: Vec<(PyKey, ObjId, bool)> = match self.objs.get(*src) {
                Some(Obj::Map(mo, _)) => mo
                    .map
                    .iter()
                    .enumerate()
                    .map(|(i, (k, v))| (k.clone(), *v, mo.nan_slot == Some(i)))
                    .collect(),
                other => {
                    let ty = match other {
                        Some(Obj::Val(PyValue::None, _)) => "NoneType",
                        Some(Obj::Val(_, ty) | Obj::Seq(_, ty) | Obj::Other(ty, _)) => ty,
                        _ => "object",
                    };
                    return Err(Raw::plain(
                        YamlErrorKind::AttributeError,
                        format!("'{ty}' object has no attribute 'add_referent'"),
                    ));
                }
            };
            for (k, v, nan) in entries {
                if !self.map_contains(target, &k, nan) {
                    self.map_set(target, k, nan, v);
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ output

    fn type_name(&self, obj: ObjId) -> &'static str {
        match self.objs.get(obj) {
            Some(Obj::Val(_, ty) | Obj::Seq(_, ty) | Obj::Map(_, ty) | Obj::Other(ty, _)) => ty,
            Some(Obj::Nan) => "float",
            Some(Obj::Tuple(_)) => "tuple",
            None => "NoneType",
        }
    }

    fn to_value(&self, obj: ObjId, path: &mut HashSet<ObjId>, budget: &mut usize, depth: usize) -> R<PyValue> {
        *budget = budget.checked_sub(1).ok_or_else(|| {
            Raw::plain(YamlErrorKind::Unsupported, "alias expansion exceeds the value-model size budget")
        })?;
        if depth > 2048 {
            return Err(recursion_error());
        }
        let unsupported = |d: &str| Raw::plain(YamlErrorKind::Unsupported, d.to_owned());
        match self.objs.get(obj) {
            Some(Obj::Val(v, _)) => Ok(v.clone()),
            Some(Obj::Nan) => Ok(PyValue::Float(f64::NAN)),
            Some(Obj::Other(_, d)) => Err(unsupported(d)),
            None => Err(unsupported("dangling object")),
            Some(Obj::Seq(items, _) | Obj::Tuple(items)) => {
                if !path.insert(obj) {
                    return Err(unsupported("self-referencing (recursive) sequence"));
                }
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(self.to_value(*it, path, budget, depth.saturating_add(1))?);
                }
                path.remove(&obj);
                if matches!(self.objs.get(obj), Some(Obj::Tuple(_))) {
                    Ok(PyValue::Tuple(out))
                } else {
                    Ok(PyValue::List(out))
                }
            }
            Some(Obj::Map(m, _)) => {
                if !path.insert(obj) {
                    return Err(unsupported("self-referencing (recursive) mapping"));
                }
                let mut out = PyDict::with_capacity(m.map.len());
                for (k, v) in &m.map {
                    let val = self.to_value(*v, path, budget, depth.saturating_add(1))?;
                    // Keys are already distinct objects (shared NaN kept distinct by slot).
                    out.insert(k.clone(), val);
                }
                path.remove(&obj);
                Ok(PyValue::Dict(out))
            }
        }
    }
}
