// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Node graph composition. Python reference: `yaml/composer.py` (PyYAML) and
//! `ruamel/yaml/composer.py`. Iterative (explicit stack) so deep nesting cannot
//! overflow the Rust stack; CPython's recursion limit is emulated instead.

use super::Flavor;
use super::error::{Mark, R, Raw, YamlErrorKind, YamlWarning};
use super::parse::{EK, Ev, Parser};
use super::resolve;
use std::collections::HashMap;

pub(crate) type NodeId = usize;

#[derive(Debug, Clone)]
pub(crate) enum NodeKind {
    Scalar(String),
    Seq(Vec<NodeId>),
    Map(Vec<(NodeId, NodeId)>),
}

#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub kind: NodeKind,
    pub tag: String,
    /// ruamel `node.ctag.handle is not None`.
    pub has_handle: bool,
    /// ruamel: `node.ctag` is a new `Tag` from an implicit resolver match (int, float,
    /// bool, null, timestamp, ...), whose `trval` is first computed during construction
    /// (one extra frame, `Tag.uri_decoded_suffix`). Explicit tags are stringified by the
    /// composer (`str(tag) == '!'`) and the default str/seq/map tags are shared class
    /// attributes, so their `trval` is already cached.
    pub fresh_tag: bool,
    pub start: Mark,
    pub end: Mark,
    pub anchor: Option<String>,
    pub style: Option<char>,
}

impl Node {
    /// `node.id`.
    pub fn id(&self) -> &'static str {
        match self.kind {
            NodeKind::Scalar(_) => "scalar",
            NodeKind::Seq(_) => "sequence",
            NodeKind::Map(_) => "mapping",
        }
    }
}

/// Nesting depth at which CPython raises `RecursionError` in
/// `compose_node` → `compose_*_node` (two frames per level; measured with the oracle
/// from a shallow call stack: 490–494 depending on the node kinds).
pub(crate) const COMPOSE_DEPTH_LIMIT: usize = 490;

pub(crate) fn recursion_error() -> Raw {
    Raw::plain(YamlErrorKind::RecursionError, "maximum recursion depth exceeded")
}

/// `RecursionError` raised by `PyObject_Str` (`str(x)`) at the limit.
pub(crate) fn recursion_error_while_str() -> Raw {
    Raw::plain(YamlErrorKind::RecursionError, "maximum recursion depth exceeded while getting the str of an object")
}

pub(crate) struct Composer {
    pub p: Parser,
    flavor: Flavor,
    pub nodes: Vec<Node>,
    anchors: HashMap<String, NodeId>,
    pub warnings: Vec<YamlWarning>,
}

struct Frame {
    id: NodeId,
    is_map: bool,
    key: Option<NodeId>,
}

impl Composer {
    pub fn new(p: Parser, flavor: Flavor) -> Self {
        Self { p, flavor, nodes: Vec::new(), anchors: HashMap::new(), warnings: Vec::new() }
    }

    fn get_event(&mut self) -> R<super::parse::Event> {
        self.p
            .get_event()?
            .ok_or_else(|| Raw::plain(YamlErrorKind::AttributeError, "'NoneType' object has no attribute 'start_mark'"))
    }

    /// `get_single_node()`.
    pub fn get_single_node(&mut self) -> R<Option<NodeId>> {
        self.get_event()?;
        let mut document = None;
        if !self.p.check_event(&[EK::StreamEnd])? {
            document = Some(self.compose_document()?);
        }
        if !self.p.check_event(&[EK::StreamEnd])? {
            let ev = self.get_event()?;
            let start = document.and_then(|d| self.nodes.get(d)).map(|n| n.start);
            return Err(Raw::marked(
                YamlErrorKind::ComposerError,
                Some("expected a single document in the stream"),
                start,
                "but found another document",
                Some(ev.start),
            ));
        }
        self.get_event()?;
        Ok(document)
    }

    fn compose_document(&mut self) -> R<NodeId> {
        if self.flavor == Flavor::Ruamel {
            self.anchors.clear();
        }
        self.get_event()?;
        let node = self.compose_node()?;
        self.get_event()?;
        self.anchors.clear();
        Ok(node)
    }

    fn version(&self) -> (u64, u64) {
        self.p.s.pv()
    }

    /// Begin one `compose_node`: a finished node, or an opened collection.
    fn begin(&mut self, depth: usize) -> R<(NodeId, bool)> {
        if self.p.check_event(&[EK::Alias])? {
            let ev = self.get_event()?;
            let Ev::Alias(name) = ev.ev else { return Err(recursion_error()) };
            return match self.anchors.get(&name) {
                Some(id) => Ok((*id, true)),
                None => Err(Raw::marked(
                    YamlErrorKind::ComposerError,
                    None,
                    None,
                    format!("found undefined alias {}", crate::py_fmt::str_repr(&name)),
                    Some(ev.start),
                )),
            };
        }
        if depth >= COMPOSE_DEPTH_LIMIT {
            return Err(recursion_error());
        }
        let (anchor, start) = match self.p.peek_event()? {
            Some(e) => (
                match &e.ev {
                    Ev::Scalar { anchor, .. } | Ev::SequenceStart { anchor, .. } | Ev::MappingStart { anchor, .. } => anchor.clone(),
                    _ => None, // CATCH-ALL: other events carry no anchor
                },
                e.start,
            ),
            None => (None, Mark { index: 0, line: 0, column: 0 }),
        };
        if let Some(a) = &anchor
            && let Some(first) = self.anchors.get(a).and_then(|id| self.nodes.get(*id)).map(|n| n.start)
        {
            match self.flavor {
                Flavor::PyYaml => {
                    return Err(Raw::marked(
                        YamlErrorKind::ComposerError,
                        Some(&format!("found duplicate anchor {}; first occurrence", crate::py_fmt::str_repr(a))),
                        Some(first),
                        "second occurrence",
                        Some(start),
                    ));
                }
                Flavor::Ruamel => {
                    // Rendered by the caller (marks need the stream name).
                    self.warnings.push(YamlWarning {
                        category: "ReusedAnchorWarning",
                        message: format!("\u{0}{}\u{0}{}\u{0}{}", a, encode_mark(first), encode_mark(start)),
                    });
                }
            }
        }
        let ev = self.get_event()?;
        let version = self.version();
        let (kind, tag, has_handle, style, is_leaf, fresh_tag) = match ev.ev {
            Ev::Scalar { tag, implicit, value, style, .. } => {
                let (t, h, fresh) = match tag {
                    Some(t) if t.value != "!" => (t.value, t.has_handle, false),
                    _ => {
                        let t = resolve::resolve_scalar(self.flavor, version, &value, implicit)?;
                        // `Tag(suffix=tag)` for a resolver match, else DEFAULT_SCALAR_TAG.
                        let fresh = t != resolve::STR;
                        (t, false, fresh)
                    }
                };
                (NodeKind::Scalar(value), t, h, style, true, fresh)
            }
            Ev::SequenceStart { tag, .. } => {
                let (t, h) = match tag {
                    Some(t) if t.value != "!" => (t.value, t.has_handle),
                    _ => (resolve::SEQ.to_owned(), false),
                };
                (NodeKind::Seq(Vec::new()), t, h, None, false, false)
            }
            Ev::MappingStart { tag, .. } => {
                let (t, h) = match tag {
                    Some(t) if t.value != "!" => (t.value, t.has_handle),
                    _ => (resolve::MAP.to_owned(), false),
                };
                (NodeKind::Map(Vec::new()), t, h, None, false, false)
            }
            _ => return Err(Raw::plain(YamlErrorKind::Unsupported, "unexpected event while composing")), // CATCH-ALL: parser guarantees a node event here
        };
        let id = self.nodes.len();
        self.nodes.push(Node { kind, tag, has_handle, fresh_tag, start: ev.start, end: ev.end, anchor: anchor.clone(), style });
        if let Some(a) = anchor {
            self.anchors.insert(a, id);
        }
        Ok((id, is_leaf))
    }

    /// `compose_node(None, None)`, iteratively.
    fn compose_node(&mut self) -> R<NodeId> {
        let mut stack: Vec<Frame> = Vec::new();
        loop {
            let (id, leaf) = self.begin(stack.len())?;
            let mut completed = if leaf {
                Some(id)
            } else {
                let is_map = matches!(self.nodes.get(id).map(|n| &n.kind), Some(NodeKind::Map(_)));
                stack.push(Frame { id, is_map, key: None });
                None
            };
            loop {
                if let Some(c) = completed.take() {
                    let Some(top) = stack.last_mut() else { return Ok(c) };
                    let parent = top.id;
                    if top.is_map {
                        match top.key.take() {
                            None => top.key = Some(c),
                            Some(k) => {
                                if let Some(Node { kind: NodeKind::Map(v), .. }) = self.nodes.get_mut(parent) {
                                    v.push((k, c));
                                }
                            }
                        }
                    } else if let Some(Node { kind: NodeKind::Seq(v), .. }) = self.nodes.get_mut(parent) {
                        v.push(c);
                    }
                }
                let Some(top) = stack.last() else { return Err(recursion_error()) };
                let end_kind = if top.is_map { EK::MappingEnd } else { EK::SequenceEnd };
                if self.p.check_event(&[end_kind])? {
                    let ev = self.get_event()?;
                    let id = top.id;
                    if let Some(n) = self.nodes.get_mut(id) {
                        n.end = ev.end;
                    }
                    stack.pop();
                    completed = Some(id);
                    continue;
                }
                break;
            }
        }
    }
}

/// Marks inside a warning are rendered later; encode them compactly.
fn encode_mark(m: Mark) -> String {
    format!("{},{},{}", m.index, m.line, m.column)
}

/// Inverse of [`encode_mark`].
pub(crate) fn decode_mark(s: &str) -> Mark {
    let mut it = s.split(',').map(|p| p.parse::<usize>().unwrap_or(0));
    Mark { index: it.next().unwrap_or(0), line: it.next().unwrap_or(0), column: it.next().unwrap_or(0) }
}
