// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Event parser. Python reference: `yaml/parser.py` (PyYAML) and
//! `ruamel/yaml/parser.py` (`Parser` + `RoundTripParser`). A state machine with an
//! explicit state stack, exactly like Python (no recursion).

use super::Flavor;
use super::error::{Mark, R, Raw, YamlErrorKind};
use super::scan::{DirValue, Scanner, TK, Tok, Token};
use crate::py_fmt::str_repr;
use indexmap::IndexMap;

/// A resolved node tag: `str(tag)` plus (ruamel) whether it carried a handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodeTag {
    pub value: String,
    pub has_handle: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum Ev {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias(String),
    Scalar { anchor: Option<String>, tag: Option<NodeTag>, implicit: (bool, bool), value: String, style: Option<char> },
    SequenceStart { anchor: Option<String>, tag: Option<NodeTag> },
    SequenceEnd,
    MappingStart { anchor: Option<String>, tag: Option<NodeTag> },
    MappingEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EK {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias,
    Scalar,
    SequenceStart,
    SequenceEnd,
    MappingStart,
    MappingEnd,
}

impl Ev {
    pub fn kind(&self) -> EK {
        match self {
            Self::StreamStart => EK::StreamStart,
            Self::StreamEnd => EK::StreamEnd,
            Self::DocumentStart => EK::DocumentStart,
            Self::DocumentEnd => EK::DocumentEnd,
            Self::Alias(_) => EK::Alias,
            Self::Scalar { .. } => EK::Scalar,
            Self::SequenceStart { .. } => EK::SequenceStart,
            Self::SequenceEnd => EK::SequenceEnd,
            Self::MappingStart { .. } => EK::MappingStart,
            Self::MappingEnd => EK::MappingEnd,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Event {
    pub ev: Ev,
    pub start: Mark,
    pub end: Mark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    StreamStart,
    ImplicitDocumentStart,
    DocumentStart,
    DocumentEnd,
    DocumentContent,
    BlockNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    IndentlessSequenceEntry,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingValue,
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingValue,
    FlowMappingEmptyValue,
}

fn default_tags() -> IndexMap<String, String> {
    let mut m = IndexMap::new();
    m.insert("!".to_owned(), "!".to_owned());
    m.insert("!!".to_owned(), "tag:yaml.org,2002:".to_owned());
    m
}

fn perr(context: Option<&str>, cmark: Option<Mark>, problem: impl Into<String>, pmark: Mark) -> Raw {
    Raw::marked(YamlErrorKind::ParserError, context, cmark, problem, Some(pmark))
}

/// ruamel `Tag.uri_decoded_suffix`: `%XX` → `chr(0xXX)` (no UTF-8 decoding).
fn uri_decoded(suffix: &str) -> String {
    let cs: Vec<char> = suffix.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while let Some(&ch) = cs.get(i) {
        i = i.saturating_add(1);
        if ch != '%' {
            out.push(ch);
        } else {
            let hex: String = cs.iter().skip(i).take(2).collect();
            if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                out.push(c);
            }
            i = i.saturating_add(2);
        }
    }
    out
}

pub(crate) struct Parser {
    pub s: Scanner,
    flavor: Flavor,
    current: Option<Event>,
    tag_handles: IndexMap<String, String>,
    states: Vec<State>,
    marks: Vec<Mark>,
    state: Option<State>,
}

impl Parser {
    pub fn new(s: Scanner, flavor: Flavor) -> Self {
        Self {
            s,
            flavor,
            current: None,
            tag_handles: IndexMap::new(),
            states: Vec::new(),
            marks: Vec::new(),
            state: Some(State::StreamStart),
        }
    }

    fn rt(&self) -> bool {
        self.flavor == Flavor::Ruamel
    }

    fn fill(&mut self) -> R<()> {
        if self.current.is_none()
            && let Some(st) = self.state
        {
            self.current = Some(self.run(st)?);
        }
        Ok(())
    }

    pub fn check_event(&mut self, choices: &[EK]) -> R<bool> {
        self.fill()?;
        Ok(self.current.as_ref().is_some_and(|e| choices.contains(&e.ev.kind())))
    }

    pub fn peek_event(&mut self) -> R<Option<&Event>> {
        self.fill()?;
        Ok(self.current.as_ref())
    }

    pub fn get_event(&mut self) -> R<Option<Event>> {
        self.fill()?;
        Ok(self.current.take())
    }

    // ---- scanner helpers ----

    fn check(&mut self, k: &[TK]) -> R<bool> {
        self.s.check_token(k)
    }
    fn peek_info(&mut self) -> R<(TK, Mark, Mark)> {
        match self.s.peek_token()? {
            Some(t) => Ok((t.tok.kind(), t.start, t.end)),
            None => Err(Raw::plain(YamlErrorKind::AttributeError, "'NoneType' object has no attribute 'start_mark'")),
        }
    }
    fn get(&mut self) -> R<Token> {
        self.s
            .get_token()?
            .ok_or_else(|| Raw::plain(YamlErrorKind::AttributeError, "'NoneType' object has no attribute 'start_mark'"))
    }
    fn pop_state(&mut self) -> R<State> {
        self.states.pop().ok_or_else(|| Raw::plain(YamlErrorKind::IndexError, "pop from empty list"))
    }
    fn last_mark(&self) -> Option<Mark> {
        self.marks.last().copied()
    }
    /// ruamel `RoundTripParser.move_token_comment` peeks the next token.
    fn move_comment(&mut self) -> R<()> {
        if self.rt() {
            self.s.peek_token()?;
        }
        Ok(())
    }
    /// ruamel `resolver.processing_version`.
    fn pv(&self) -> (u64, u64) {
        self.s.pv()
    }

    fn ev(ev: Ev, start: Mark, end: Mark) -> Event {
        Event { ev, start, end }
    }

    fn empty_scalar(mark: Mark) -> Event {
        Self::ev(
            Ev::Scalar { anchor: None, tag: None, implicit: (true, false), value: String::new(), style: None },
            mark,
            mark,
        )
    }

    fn run(&mut self, st: State) -> R<Event> {
        match st {
            State::StreamStart => {
                let t = self.get()?;
                self.move_comment()?;
                self.state = Some(State::ImplicitDocumentStart);
                Ok(Self::ev(Ev::StreamStart, t.start, t.end))
            }
            State::ImplicitDocumentStart => {
                if !self.check(&[TK::Directive, TK::DocumentStart, TK::StreamEnd])? {
                    self.tag_handles = default_tags();
                    let (_, m, _) = self.peek_info()?;
                    self.states.push(State::DocumentEnd);
                    self.state = Some(State::BlockNode);
                    Ok(Self::ev(Ev::DocumentStart, m, m))
                } else {
                    self.parse_document_start()
                }
            }
            State::DocumentStart => self.parse_document_start(),
            State::DocumentEnd => self.parse_document_end(),
            State::DocumentContent => {
                if self.check(&[TK::Directive, TK::DocumentStart, TK::DocumentEnd, TK::StreamEnd])? {
                    let (_, m, _) = self.peek_info()?;
                    self.state = Some(self.pop_state()?);
                    Ok(Self::empty_scalar(m))
                } else {
                    self.parse_node(true, false)
                }
            }
            State::BlockNode => self.parse_node(true, false),
            State::BlockSequenceFirstEntry => {
                let t = self.get()?;
                self.marks.push(t.start);
                self.parse_block_sequence_entry()
            }
            State::BlockSequenceEntry => self.parse_block_sequence_entry(),
            State::IndentlessSequenceEntry => {
                if self.check(&[TK::BlockEntry])? {
                    let t = self.get()?;
                    self.move_comment()?;
                    if !self.check(&[TK::BlockEntry, TK::Key, TK::Value, TK::BlockEnd])? {
                        self.states.push(State::IndentlessSequenceEntry);
                        return self.parse_node(true, false);
                    }
                    self.state = Some(State::IndentlessSequenceEntry);
                    return Ok(Self::empty_scalar(t.end));
                }
                let (_, m, _) = self.peek_info()?;
                self.state = Some(self.pop_state()?);
                Ok(Self::ev(Ev::SequenceEnd, m, m))
            }
            State::BlockMappingFirstKey => {
                let t = self.get()?;
                self.marks.push(t.start);
                self.parse_block_mapping_key()
            }
            State::BlockMappingKey => self.parse_block_mapping_key(),
            State::BlockMappingValue => {
                if self.check(&[TK::Value])? {
                    let t = self.get()?;
                    if self.rt() {
                        // move_token_comment(token) / (token, empty=True): both peek.
                        self.check(&[TK::Value])?;
                        self.s.peek_token()?;
                    }
                    if !self.check(&[TK::Key, TK::Value, TK::BlockEnd])? {
                        self.states.push(State::BlockMappingKey);
                        return self.parse_node(true, true);
                    }
                    self.state = Some(State::BlockMappingKey);
                    return Ok(Self::empty_scalar(t.end));
                }
                self.state = Some(State::BlockMappingKey);
                let (_, m, _) = self.peek_info()?;
                Ok(Self::empty_scalar(m))
            }
            State::FlowSequenceFirstEntry => {
                let t = self.get()?;
                self.marks.push(t.start);
                self.parse_flow_sequence_entry(true)
            }
            State::FlowSequenceEntry => self.parse_flow_sequence_entry(false),
            State::FlowSequenceEntryMappingKey => {
                let t = self.get()?;
                if !self.check(&[TK::Value, TK::FlowEntry, TK::FlowSequenceEnd])? {
                    self.states.push(State::FlowSequenceEntryMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = Some(State::FlowSequenceEntryMappingValue);
                Ok(Self::empty_scalar(t.end))
            }
            State::FlowSequenceEntryMappingValue => {
                if self.check(&[TK::Value])? {
                    let t = self.get()?;
                    if !self.check(&[TK::FlowEntry, TK::FlowSequenceEnd])? {
                        self.states.push(State::FlowSequenceEntryMappingEnd);
                        return self.parse_node(false, false);
                    }
                    self.state = Some(State::FlowSequenceEntryMappingEnd);
                    return Ok(Self::empty_scalar(t.end));
                }
                self.state = Some(State::FlowSequenceEntryMappingEnd);
                let (_, m, _) = self.peek_info()?;
                Ok(Self::empty_scalar(m))
            }
            State::FlowSequenceEntryMappingEnd => {
                self.state = Some(State::FlowSequenceEntry);
                let (_, m, _) = self.peek_info()?;
                Ok(Self::ev(Ev::MappingEnd, m, m))
            }
            State::FlowMappingFirstKey => {
                let t = self.get()?;
                self.marks.push(t.start);
                self.parse_flow_mapping_key(true)
            }
            State::FlowMappingKey => self.parse_flow_mapping_key(false),
            State::FlowMappingValue => {
                if self.check(&[TK::Value])? {
                    let t = self.get()?;
                    if !self.check(&[TK::FlowEntry, TK::FlowMappingEnd])? {
                        self.states.push(State::FlowMappingKey);
                        return self.parse_node(false, false);
                    }
                    self.state = Some(State::FlowMappingKey);
                    return Ok(Self::empty_scalar(t.end));
                }
                self.state = Some(State::FlowMappingKey);
                let (_, m, _) = self.peek_info()?;
                Ok(Self::empty_scalar(m))
            }
            State::FlowMappingEmptyValue => {
                self.state = Some(State::FlowMappingKey);
                let (_, m, _) = self.peek_info()?;
                Ok(Self::empty_scalar(m))
            }
        }
    }

    fn found_repr(&self, id: &str) -> String {
        // ruamel formats `{token.id,!r}`: the repr of a 1-tuple.
        if self.rt() { format!("({},)", str_repr(id)) } else { str_repr(id) }
    }

    fn parse_document_start(&mut self) -> R<Event> {
        while self.check(&[TK::DocumentEnd])? {
            self.get()?;
        }
        if !self.check(&[TK::StreamEnd])? {
            let pre_start = if self.rt() { None } else { Some(self.peek_info()?.1) };
            self.process_directives()?;
            if !self.check(&[TK::DocumentStart])? {
                let (k, m, _) = self.peek_info()?;
                return Err(perr(None, None, format!("expected '<document start>', but found {}", self.found_repr(k.id())), m));
            }
            let t = self.get()?;
            let start = pre_start.unwrap_or(t.start);
            self.states.push(State::DocumentEnd);
            self.state = Some(State::DocumentContent);
            Ok(Self::ev(Ev::DocumentStart, start, t.end))
        } else {
            let t = self.get()?;
            self.state = None;
            Ok(Self::ev(Ev::StreamEnd, t.start, t.end))
        }
    }

    fn parse_document_end(&mut self) -> R<Event> {
        let (_, start, _) = self.peek_info()?;
        let mut end = start;
        let mut explicit = false;
        if self.check(&[TK::DocumentEnd])? {
            let t = self.get()?;
            if self.rt() {
                let (pk, pm, _) = self.peek_info()?;
                if pk != TK::StreamEnd && t.end.line == pm.line {
                    return Err(perr(
                        None,
                        None,
                        format!("found non-comment content after document end marker, {}", self.found_repr(pk.id())),
                        pm,
                    ));
                }
            }
            end = t.end;
            explicit = true;
        }
        self.state = Some(if self.rt() && self.pv() != (1, 1) && explicit {
            State::ImplicitDocumentStart
        } else {
            State::DocumentStart
        });
        Ok(Self::ev(Ev::DocumentEnd, start, end))
    }

    fn process_directives(&mut self) -> R<()> {
        let mut yaml_version: Option<(u64, u64)> = None;
        self.tag_handles = IndexMap::new();
        while self.check(&[TK::Directive])? {
            let t = self.get()?;
            if let Tok::Directive { name, value } = t.tok {
                if name == "YAML" {
                    if yaml_version.is_some() {
                        return Err(perr(None, None, "found duplicate YAML directive", t.start));
                    }
                    if let DirValue::Yaml(major, minor) = value {
                        if major != 1 {
                            return Err(perr(
                                None,
                                None,
                                "found incompatible YAML document (version 1.* is required)",
                                t.start,
                            ));
                        }
                        yaml_version = Some((major, minor));
                    }
                } else if name == "TAG"
                    && let DirValue::Tag(handle, prefix) = value
                {
                    if self.tag_handles.contains_key(&handle) {
                        return Err(perr(None, None, format!("duplicate tag handle {}", str_repr(&handle)), t.start));
                    }
                    self.tag_handles.insert(handle, prefix);
                }
            }
        }
        if self.rt()
            && let Some((major, minor)) = yaml_version
        {
            // ruamel: `self.loader.version = yaml_version` (YAML.version setter asserts).
            if major != 1 {
                return Err(Raw::plain(
                    YamlErrorKind::AssertionError,
                    format!("version major part can only be 1, got ({major}, {minor})"),
                ));
            }
            if minor != 1 && minor != 2 {
                return Err(Raw::plain(
                    YamlErrorKind::AssertionError,
                    format!("version minor part can only be 2 or 1, got ({major}, {minor})"),
                ));
            }
        }
        for (k, v) in default_tags() {
            self.tag_handles.entry(k).or_insert(v);
        }
        Ok(())
    }

    fn parse_node(&mut self, block: bool, indentless_sequence: bool) -> R<Event> {
        if self.check(&[TK::Alias])? {
            let t = self.get()?;
            self.state = Some(self.pop_state()?);
            let Tok::Alias(name) = t.tok else { return Err(Raw::plain(YamlErrorKind::Unsupported, "alias")) };
            return Ok(Self::ev(Ev::Alias(name), t.start, t.end));
        }
        let mut anchor: Option<String> = None;
        let mut tag: Option<(Option<String>, String)> = None;
        let mut start: Option<Mark> = None;
        let mut end: Option<Mark> = None;
        let mut tag_mark: Option<Mark> = None;
        if self.check(&[TK::Anchor])? {
            let t = self.get()?;
            self.move_comment()?;
            start = Some(t.start);
            end = Some(t.end);
            if let Tok::Anchor(a) = t.tok {
                anchor = Some(a);
            }
            if self.check(&[TK::Tag])? {
                let t = self.get()?;
                tag_mark = Some(t.start);
                end = Some(t.end);
                if let Tok::Tag(h, s) = t.tok {
                    tag = Some((h, s));
                }
            }
        } else if self.check(&[TK::Tag])? {
            let t = self.get()?;
            self.move_comment()?;
            start = Some(t.start);
            tag_mark = Some(t.start);
            end = Some(t.end);
            if let Tok::Tag(h, s) = t.tok {
                tag = Some((h, s));
            }
            if self.check(&[TK::Anchor])? {
                let t = self.get()?;
                if self.rt() {
                    // ruamel: `start_mark = tag_mark = token.start_mark`
                    start = Some(t.start);
                    tag_mark = Some(t.start);
                }
                end = Some(t.end);
                if let Tok::Anchor(a) = t.tok {
                    anchor = Some(a);
                }
            }
        }
        let mut node_tag: Option<NodeTag> = None;
        if let Some((handle, suffix)) = tag {
            match handle {
                Some(h) => {
                    let Some(prefix) = self.tag_handles.get(&h).cloned() else {
                        return Err(perr(
                            Some("while parsing a node"),
                            start,
                            format!("found undefined tag handle {}", str_repr(&h)),
                            tag_mark.unwrap_or(Mark { index: 0, line: 0, column: 0 }),
                        ));
                    };
                    let suffix = if self.rt() { uri_decoded(&suffix) } else { suffix };
                    node_tag = Some(NodeTag { value: format!("{prefix}{suffix}"), has_handle: true });
                }
                None => {
                    let suffix = if self.rt() { uri_decoded(&suffix) } else { suffix };
                    node_tag = Some(NodeTag { value: suffix, has_handle: false });
                }
            }
        }
        let (start, end_init) = match start {
            Some(s) => (s, end.unwrap_or(s)),
            None => {
                let (_, m, _) = self.peek_info()?;
                (m, m)
            }
        };
        let mut end = end_init;
        let implicit = node_tag.as_ref().is_none_or(|t| t.value == "!");
        if indentless_sequence && self.check(&[TK::BlockEntry])? {
            let (_, _, e) = self.peek_info()?;
            self.state = Some(State::IndentlessSequenceEntry);
            return Ok(Self::ev(Ev::SequenceStart { anchor, tag: node_tag }, start, e));
        }
        if self.check(&[TK::Scalar])? {
            let t = self.get()?;
            end = t.end;
            let Tok::Scalar { value, plain, style } = t.tok else {
                return Err(Raw::plain(YamlErrorKind::Unsupported, "scalar"));
            };
            let is_bang = node_tag.as_ref().is_some_and(|t| t.value == "!");
            let imp = if (plain && node_tag.is_none()) || is_bang {
                (true, false)
            } else if node_tag.is_none() {
                (false, true)
            } else {
                (false, false)
            };
            self.state = Some(self.pop_state()?);
            return Ok(Self::ev(Ev::Scalar { anchor, tag: node_tag, implicit: imp, value, style }, start, end));
        }
        if self.check(&[TK::FlowSequenceStart])? {
            let (_, _, e) = self.peek_info()?;
            self.state = Some(State::FlowSequenceFirstEntry);
            return Ok(Self::ev(Ev::SequenceStart { anchor, tag: node_tag }, start, e));
        }
        if self.check(&[TK::FlowMappingStart])? {
            let (_, _, e) = self.peek_info()?;
            self.state = Some(State::FlowMappingFirstKey);
            return Ok(Self::ev(Ev::MappingStart { anchor, tag: node_tag }, start, e));
        }
        if block && self.check(&[TK::BlockSequenceStart])? {
            let (_, s, _) = self.peek_info()?;
            self.state = Some(State::BlockSequenceFirstEntry);
            return Ok(Self::ev(Ev::SequenceStart { anchor, tag: node_tag }, start, s));
        }
        if block && self.check(&[TK::BlockMappingStart])? {
            let (_, s, _) = self.peek_info()?;
            self.state = Some(State::BlockMappingFirstKey);
            return Ok(Self::ev(Ev::MappingStart { anchor, tag: node_tag }, start, s));
        }
        if anchor.is_some() || node_tag.is_some() {
            self.state = Some(self.pop_state()?);
            return Ok(Self::ev(
                Ev::Scalar { anchor, tag: node_tag, implicit: (implicit, false), value: String::new(), style: None },
                start,
                end,
            ));
        }
        let node = if block { "block" } else { "flow" };
        let (k, m, _) = self.peek_info()?;
        Err(perr(
            Some(&format!("while parsing a {node} node")),
            Some(start),
            format!("expected the node content, but found {}", str_repr(k.id())),
            m,
        ))
    }

    fn parse_block_sequence_entry(&mut self) -> R<Event> {
        if self.check(&[TK::BlockEntry])? {
            let t = self.get()?;
            self.move_comment()?;
            if !self.check(&[TK::BlockEntry, TK::BlockEnd])? {
                self.states.push(State::BlockSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = Some(State::BlockSequenceEntry);
            return Ok(Self::empty_scalar(t.end));
        }
        if !self.check(&[TK::BlockEnd])? {
            let (k, m, _) = self.peek_info()?;
            return Err(perr(
                Some("while parsing a block collection"),
                self.last_mark(),
                format!("expected <block end>, but found {}", str_repr(k.id())),
                m,
            ));
        }
        let t = self.get()?;
        self.state = Some(self.pop_state()?);
        self.marks.pop();
        Ok(Self::ev(Ev::SequenceEnd, t.start, t.end))
    }

    fn parse_block_mapping_key(&mut self) -> R<Event> {
        if self.check(&[TK::Key])? {
            let t = self.get()?;
            self.move_comment()?;
            if !self.check(&[TK::Key, TK::Value, TK::BlockEnd])? {
                self.states.push(State::BlockMappingValue);
                return self.parse_node(true, true);
            }
            self.state = Some(State::BlockMappingValue);
            return Ok(Self::empty_scalar(t.end));
        }
        if self.rt() && self.pv() > (1, 1) && self.check(&[TK::Value])? {
            self.state = Some(State::BlockMappingValue);
            let (_, m, _) = self.peek_info()?;
            return Ok(Self::empty_scalar(m));
        }
        if !self.check(&[TK::BlockEnd])? {
            let (k, m, _) = self.peek_info()?;
            return Err(perr(
                Some("while parsing a block mapping"),
                self.last_mark(),
                format!("expected <block end>, but found {}", str_repr(k.id())),
                m,
            ));
        }
        let t = self.get()?;
        self.move_comment()?;
        self.state = Some(self.pop_state()?);
        self.marks.pop();
        Ok(Self::ev(Ev::MappingEnd, t.start, t.end))
    }

    fn parse_flow_sequence_entry(&mut self, first: bool) -> R<Event> {
        if !self.check(&[TK::FlowSequenceEnd])? {
            if !first {
                if self.check(&[TK::FlowEntry])? {
                    self.get()?;
                } else {
                    let (k, m, _) = self.peek_info()?;
                    return Err(perr(
                        Some("while parsing a flow sequence"),
                        self.last_mark(),
                        format!("expected ',' or ']', but got {}", str_repr(k.id())),
                        m,
                    ));
                }
            }
            if self.check(&[TK::Key])? {
                let (_, s, e) = self.peek_info()?;
                self.state = Some(State::FlowSequenceEntryMappingKey);
                return Ok(Self::ev(Ev::MappingStart { anchor: None, tag: None }, s, e));
            } else if !self.check(&[TK::FlowSequenceEnd])? {
                self.states.push(State::FlowSequenceEntry);
                return self.parse_node(false, false);
            }
        }
        let t = self.get()?;
        self.state = Some(self.pop_state()?);
        self.marks.pop();
        Ok(Self::ev(Ev::SequenceEnd, t.start, t.end))
    }

    fn parse_flow_mapping_key(&mut self, first: bool) -> R<Event> {
        if !self.check(&[TK::FlowMappingEnd])? {
            if !first {
                if self.check(&[TK::FlowEntry])? {
                    self.get()?;
                } else {
                    let (k, m, _) = self.peek_info()?;
                    return Err(perr(
                        Some("while parsing a flow mapping"),
                        self.last_mark(),
                        format!("expected ',' or '}}', but got {}", str_repr(k.id())),
                        m,
                    ));
                }
            }
            if self.check(&[TK::Key])? {
                let t = self.get()?;
                if !self.check(&[TK::Value, TK::FlowEntry, TK::FlowMappingEnd])? {
                    self.states.push(State::FlowMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = Some(State::FlowMappingValue);
                return Ok(Self::empty_scalar(t.end));
            } else if self.rt() && self.pv() > (1, 1) && self.check(&[TK::Value])? {
                self.state = Some(State::FlowMappingValue);
                let (_, _, e) = self.peek_info()?;
                return Ok(Self::empty_scalar(e));
            } else if !self.check(&[TK::FlowMappingEnd])? {
                self.states.push(State::FlowMappingEmptyValue);
                return self.parse_node(false, false);
            }
        }
        let t = self.get()?;
        self.state = Some(self.pop_state()?);
        self.marks.pop();
        Ok(Self::ev(Ev::MappingEnd, t.start, t.end))
    }
}
