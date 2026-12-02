// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `rich.color` and `rich.style` (13.9.4): parsing style definitions, combining styles
//! and rendering them as SGR escape codes.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use cpact_pyshim::{py_fmt, py_str};

use super::RichError;
use super::tables::{ANSI_COLOR_NAMES, DEFAULT_STYLES, EIGHT_BIT_PALETTE, STANDARD_PALETTE};
use crate::tabulate::char_slice;

/// `rich.color.ColorSystem`
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColorSystem {
    /// `"standard"` (16 colors)
    Standard = 1,
    /// `"256"`
    EightBit = 2,
    /// `"truecolor"`
    TrueColor = 3,
    /// `"windows"` (legacy console)
    Windows = 4,
}

impl ColorSystem {
    /// `Console.color_system` name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            ColorSystem::Standard => "standard",
            ColorSystem::EightBit => "256",
            ColorSystem::TrueColor => "truecolor",
            ColorSystem::Windows => "windows",
        }
    }

    /// Parse a `color_system` argument name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "standard" => Some(ColorSystem::Standard),
            "256" => Some(ColorSystem::EightBit),
            "truecolor" => Some(ColorSystem::TrueColor),
            "windows" => Some(ColorSystem::Windows),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ColorType {
    Default,
    Standard,
    EightBit,
    TrueColor,
}

/// `rich.color.Color`
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Color {
    name: String,
    kind: ColorType,
    number: Option<u8>,
    triplet: Option<(u8, u8, u8)>,
}

/// Errors from `Color.parse`: `ColorParseError`, or a `ValueError` escaping from `int()`.
enum ColorErr {
    Parse(String),
    Value(String),
}

fn int_value_error(s: &str) -> String {
    let r = py_fmt::str_repr(s);
    format!("invalid literal for int() with base 10: {}", char_slice(&r, 0, 200))
}

/// `int(s)` for a color component: `None` on `ValueError`; values above `u16::MAX` clamp
/// (only compared with 255).
fn py_int_component(s: &str) -> Option<u32> {
    let digits = cpact_pyshim::py_ops::int_from_str(s)?.to_string();
    if digits.starts_with('-') {
        return Some(0);
    }
    Some(digits.parse::<u32>().unwrap_or(u32::MAX))
}

impl Color {
    /// `Color.parse(color)`
    fn parse(original: &str) -> Result<Color, ColorErr> {
        let lowered = py_str::lower(original);
        let color = py_str::strip(&lowered).to_owned();
        if color == "default" {
            return Ok(Color { name: color, kind: ColorType::Default, number: None, triplet: None });
        }
        if let Ok(i) = ANSI_COLOR_NAMES.binary_search_by(|(n, _)| (*n).cmp(color.as_str()))
            && let Some(&(_, number)) = ANSI_COLOR_NAMES.get(i)
        {
            let kind = if number < 16 { ColorType::Standard } else { ColorType::EightBit };
            return Ok(Color { name: color, kind, number: Some(number), triplet: None });
        }
        let not_valid = || ColorErr::Parse(format!("{} is not a valid color", py_fmt::str_repr(original)));
        // RE_COLOR: ^\#([0-9a-f]{6})$ | color\(([0-9]{1,3})\)$ | rgb\(([\d\s,]+)\)$
        if let Some(hex) = color.strip_prefix('#') {
            if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                let comp = |i: usize| hex.get(i..i.saturating_add(2)).and_then(|h| u8::from_str_radix(h, 16).ok());
                let (Some(r), Some(g), Some(b)) = (comp(0), comp(2), comp(4)) else { return Err(not_valid()) };
                return Ok(Color { name: color, kind: ColorType::TrueColor, number: None, triplet: Some((r, g, b)) });
            }
            return Err(not_valid());
        }
        if let Some(inner) = color.strip_prefix("color(").and_then(|r| r.strip_suffix(')')) {
            if (1..=3).contains(&inner.len()) && inner.bytes().all(|b| b.is_ascii_digit()) {
                let number: u32 = inner.parse().unwrap_or(u32::MAX);
                let Ok(number) = u8::try_from(number) else {
                    return Err(ColorErr::Parse(format!(
                        "color number must be <= 255 in {}",
                        py_fmt::str_repr(&color)
                    )));
                };
                let kind = if number < 16 { ColorType::Standard } else { ColorType::EightBit };
                return Ok(Color { name: color, kind, number: Some(number), triplet: None });
            }
            return Err(not_valid());
        }
        if let Some(inner) = color.strip_prefix("rgb(").and_then(|r| r.strip_suffix(')')) {
            let ok =
                !inner.is_empty() && inner.chars().all(|c| py_str::is_decimal(c) || py_str::is_space(c) || c == ',');
            if !ok {
                return Err(not_valid());
            }
            let components: Vec<&str> = inner.split(',').collect();
            let [red, green, blue] = components.as_slice() else {
                return Err(ColorErr::Parse(format!("expected three components in {}", py_fmt::str_repr(original))));
            };
            let mut values = [0u32; 3];
            for (slot, comp) in values.iter_mut().zip([red, green, blue]) {
                *slot = py_int_component(comp).ok_or_else(|| ColorErr::Value(int_value_error(comp)))?;
            }
            let [r, g, b] = values;
            let (Ok(r), Ok(g), Ok(b)) = (u8::try_from(r), u8::try_from(g), u8::try_from(b)) else {
                return Err(ColorErr::Parse(format!(
                    "color components must be <= 255 in {}",
                    py_fmt::str_repr(original)
                )));
            };
            return Ok(Color { name: color, kind: ColorType::TrueColor, number: None, triplet: Some((r, g, b)) });
        }
        Err(not_valid())
    }

    /// `Color.system`
    fn system(&self) -> ColorSystem {
        match self.kind {
            ColorType::Default | ColorType::Standard => ColorSystem::Standard,
            ColorType::EightBit => ColorSystem::EightBit,
            ColorType::TrueColor => ColorSystem::TrueColor,
        }
    }

    fn kind_matches(&self, system: ColorSystem) -> bool {
        matches!(
            (self.kind, system),
            (ColorType::Standard, ColorSystem::Standard)
                | (ColorType::EightBit, ColorSystem::EightBit)
                | (ColorType::TrueColor, ColorSystem::TrueColor)
        )
    }

    /// `Color.downgrade(system)` (Windows downgrades are not needed: the legacy console
    /// path writes plain text).
    fn downgrade(&self, system: ColorSystem) -> Color {
        if self.kind == ColorType::Default || self.kind_matches(system) {
            return self.clone();
        }
        if system == ColorSystem::EightBit
            && self.system() == ColorSystem::TrueColor
            && let Some((r, g, b)) = self.triplet
        {
            let (_h, l, s) = rgb_to_hls(f64::from(r) / 255.0, f64::from(g) / 255.0, f64::from(b) / 255.0);
            if s < 0.15 {
                let gray = round_half_even(l * 25.0);
                let number: i64 = if gray == 0 {
                    16
                } else if gray == 25 {
                    231
                } else {
                    231i64.saturating_add(gray)
                };
                return Color {
                    name: self.name.clone(),
                    kind: ColorType::EightBit,
                    number: u8::try_from(number).ok(),
                    triplet: None,
                };
            }
            let six = |v: u8| -> i64 {
                let v = f64::from(v);
                round_half_even(if v < 95.0 { v / 95.0 } else { 1.0 + (v - 95.0) / 40.0 })
            };
            let number = 16i64
                .saturating_add(36i64.saturating_mul(six(r)))
                .saturating_add(6i64.saturating_mul(six(g)))
                .saturating_add(six(b));
            return Color {
                name: self.name.clone(),
                kind: ColorType::EightBit,
                number: u8::try_from(number).ok(),
                triplet: None,
            };
        }
        if system == ColorSystem::Standard {
            let triplet = match self.system() {
                ColorSystem::TrueColor => self.triplet,
                // CATCH-ALL: an 8-bit color (the only other system above standard).
                _ => self.number.and_then(|n| EIGHT_BIT_PALETTE.get(usize::from(n)).copied()),
            };
            if let Some(t) = triplet {
                return Color {
                    name: self.name.clone(),
                    kind: ColorType::Standard,
                    number: u8::try_from(palette_match(STANDARD_PALETTE, t)).ok(),
                    triplet: None,
                };
            }
        }
        self.clone()
    }

    /// `Color.get_ansi_codes(foreground)`
    fn ansi_codes(&self, foreground: bool) -> Vec<String> {
        match self.kind {
            ColorType::Default => vec![if foreground { "39" } else { "49" }.to_owned()],
            ColorType::Standard => {
                let n = u32::from(self.number.unwrap_or(0));
                let (fore, back) = if n < 8 { (30u32, 40u32) } else { (82, 92) };
                vec![(if foreground { fore } else { back }).saturating_add(n).to_string()]
            }
            ColorType::EightBit => vec![
                if foreground { "38" } else { "48" }.to_owned(),
                "5".to_owned(),
                self.number.unwrap_or(0).to_string(),
            ],
            ColorType::TrueColor => {
                let (r, g, b) = self.triplet.unwrap_or((0, 0, 0));
                vec![
                    if foreground { "38" } else { "48" }.to_owned(),
                    "2".to_owned(),
                    r.to_string(),
                    g.to_string(),
                    b.to_string(),
                ]
            }
        }
    }
}

/// Python `round(x)` (ties to even).
fn round_half_even(x: f64) -> i64 {
    let r = x.round_ties_even();
    if r.is_finite() && r.abs() < 9.0e15 {
        #[expect(clippy::cast_possible_truncation, reason = "integral value well inside the i64 range")]
        let v = r as i64;
        v
    } else {
        0
    }
}

/// `colorsys.rgb_to_hls`
fn rgb_to_hls(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    let sumc = maxc + minc;
    let rangec = maxc - minc;
    let l = sumc / 2.0;
    if minc == maxc {
        return (0.0, l, 0.0);
    }
    let s = if l <= 0.5 { rangec / sumc } else { rangec / (2.0 - maxc - minc) };
    (0.0, l, s)
}

/// `Palette.match(color)`: weighted RGB distance, first minimum.
fn palette_match(palette: &[(u8, u8, u8)], color: (u8, u8, u8)) -> usize {
    let (r1, g1, b1) = (i64::from(color.0), i64::from(color.1), i64::from(color.2));
    let mut best: Option<(usize, f64)> = None;
    for (i, &(r2, g2, b2)) in palette.iter().enumerate() {
        let (r2, g2, b2) = (i64::from(r2), i64::from(g2), i64::from(b2));
        let red_mean = r1.saturating_add(r2).div_euclid(2);
        let red = r1.saturating_sub(r2);
        let green = g1.saturating_sub(g2);
        let blue = b1.saturating_sub(b2);
        let a = 512i64.saturating_add(red_mean).saturating_mul(red).saturating_mul(red) >> 8;
        let c = 767i64.saturating_sub(red_mean).saturating_mul(blue).saturating_mul(blue) >> 8;
        let total = a.saturating_add(4i64.saturating_mul(green).saturating_mul(green)).saturating_add(c);
        #[expect(clippy::cast_precision_loss, reason = "small integers, exact in f64")]
        let d = (total as f64).sqrt();
        if best.is_none_or(|(_, bd)| d < bd) {
            best = Some((i, d));
        }
    }
    best.map_or(0, |(i, _)| i)
}

/// `Style.STYLE_ATTRIBUTES`
// Python reference: rich/style.py:98
fn style_attribute(word: &str) -> Option<u16> {
    Some(match word {
        "dim" | "d" => 1,
        "bold" | "b" => 0,
        "italic" | "i" => 2,
        "underline" | "u" => 3,
        "blink" => 4,
        "blink2" => 5,
        "reverse" | "r" => 6,
        "conceal" | "c" => 7,
        "strike" | "s" => 8,
        "underline2" | "uu" => 9,
        "frame" => 10,
        "encircle" => 11,
        "overline" | "o" => 12,
        _ => return None,
    })
}

/// Attribute names by bit, for `Style.__str__`.
const ATTRIBUTE_NAMES: [&str; 13] = [
    "bold",
    "dim",
    "italic",
    "underline",
    "blink",
    "blink2",
    "reverse",
    "conceal",
    "strike",
    "underline2",
    "frame",
    "encircle",
    "overline",
];

/// SGR parameter per attribute bit (`Style._style_map`).
const STYLE_MAP: [&str; 13] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "21", "51", "52", "53"];

static LINK_IDS: AtomicU64 = AtomicU64::new(1);

/// rich uses `randint(0, 999999)`; any id works for terminals (accepted difference).
fn new_link_id() -> String {
    LINK_IDS.fetch_add(1, Ordering::Relaxed).to_string()
}

/// `rich.style.Style`
#[derive(Clone, Debug, Default)]
pub struct Style {
    color: Option<Color>,
    bgcolor: Option<Color>,
    attributes: u16,
    set_attributes: u16,
    link: Option<String>,
    link_id: String,
    /// Markup `@` meta tags (no visible effect).
    meta: bool,
    null: bool,
}

impl PartialEq for Style {
    /// `Style.__eq__` compares `(color, bgcolor, attributes, set_attributes, link, meta)`.
    fn eq(&self, other: &Self) -> bool {
        self.color == other.color
            && self.bgcolor == other.bgcolor
            && self.attributes == other.attributes
            && self.set_attributes == other.set_attributes
            && self.link == other.link
            && self.meta == other.meta
    }
}

/// `StyleSyntaxError` text, or a `ValueError` that escaped `Color.parse`.
pub(crate) enum StyleErr {
    Syntax(String),
    Value(String),
}

impl Style {
    /// `Style.null()`
    #[must_use]
    pub fn null() -> Style {
        Style { null: true, ..Style::default() }
    }

    /// `bool(style)`
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        !self.null
    }

    pub(crate) fn meta_only() -> Style {
        Style { meta: true, link_id: new_link_id(), ..Style::default() }
    }

    fn make_color(spec: &str) -> Result<Color, StyleErr> {
        Color::parse(spec).map_err(|e| match e {
            ColorErr::Parse(m) => StyleErr::Syntax(m),
            ColorErr::Value(m) => StyleErr::Value(m),
        })
    }

    /// `Style.parse(style_definition)`
    pub(crate) fn parse(definition: &str) -> Result<Style, StyleErr> {
        if py_str::strip(definition) == "none" || definition.is_empty() {
            return Ok(Style::null());
        }
        let mut color: Option<String> = None;
        let mut bgcolor: Option<String> = None;
        let mut attributes: Vec<(u16, bool)> = Vec::new();
        let mut link: Option<String> = None;
        let mut words = py_str::split_whitespace(definition).into_iter();
        while let Some(original) = words.next() {
            let word = py_str::lower(original);
            if word == "on" {
                let word = words.next().unwrap_or("");
                if word.is_empty() {
                    return Err(StyleErr::Syntax("color expected after 'on'".to_owned()));
                }
                match Color::parse(word) {
                    Ok(_) => {}
                    Err(ColorErr::Parse(e)) => {
                        return Err(StyleErr::Syntax(format!(
                            "unable to parse {} as background color; {e}",
                            py_fmt::str_repr(word)
                        )));
                    }
                    Err(ColorErr::Value(m)) => return Err(StyleErr::Value(m)),
                }
                bgcolor = Some(word.to_owned());
            } else if word == "not" {
                let word = words.next().unwrap_or("");
                let Some(bit) = style_attribute(word) else {
                    return Err(StyleErr::Syntax(format!(
                        "expected style attribute after 'not', found {}",
                        py_fmt::str_repr(word)
                    )));
                };
                attributes.push((bit, false));
            } else if word == "link" {
                let word = words.next().unwrap_or("");
                if word.is_empty() {
                    return Err(StyleErr::Syntax("URL expected after 'link'".to_owned()));
                }
                link = Some(word.to_owned());
            } else if let Some(bit) = style_attribute(&word) {
                attributes.push((bit, true));
            } else {
                match Color::parse(&word) {
                    Ok(_) => {}
                    Err(ColorErr::Parse(e)) => {
                        return Err(StyleErr::Syntax(format!(
                            "unable to parse {} as color; {e}",
                            py_fmt::str_repr(&word)
                        )));
                    }
                    Err(ColorErr::Value(m)) => return Err(StyleErr::Value(m)),
                }
                color = Some(word);
            }
        }
        // Style(color=..., bgcolor=..., link=..., **attributes): later keywords win.
        let mut set_attributes: u16 = 0;
        let mut attrs: u16 = 0;
        for (bit, on) in attributes {
            let mask = 1u16 << bit;
            set_attributes |= mask;
            if on {
                attrs |= mask;
            } else {
                attrs &= !mask;
            }
        }
        let color = color.as_deref().map(Style::make_color).transpose()?;
        let bgcolor = bgcolor.as_deref().map(Style::make_color).transpose()?;
        let null = set_attributes == 0 && color.is_none() && bgcolor.is_none() && link.is_none();
        let link_id = if link.is_some() { new_link_id() } else { String::new() };
        Ok(Style { color, bgcolor, attributes: attrs, set_attributes, link, link_id, meta: false, null })
    }

    /// `Style.normalize(style)`
    pub(crate) fn normalize(style: &str) -> Result<String, RichError> {
        match Style::parse(style) {
            Ok(s) => Ok(s.definition()),
            Err(StyleErr::Syntax(_)) => Ok(py_str::lower(py_str::strip(style))),
            Err(StyleErr::Value(m)) => Err(RichError::builtin("ValueError", m)),
        }
    }

    /// `str(style)`
    pub(crate) fn definition(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (bit, name) in ATTRIBUTE_NAMES.iter().enumerate() {
            let mask = 1u16 << bit;
            if self.set_attributes & mask != 0 {
                parts.push(if self.attributes & mask != 0 { (*name).to_owned() } else { format!("not {name}") });
            }
        }
        if let Some(c) = &self.color {
            parts.push(c.name.clone());
        }
        if let Some(c) = &self.bgcolor {
            parts.push("on".to_owned());
            parts.push(c.name.clone());
        }
        if let Some(l) = &self.link
            && !l.is_empty()
        {
            parts.push("link".to_owned());
            parts.push(l.clone());
        }
        if parts.is_empty() { "none".to_owned() } else { parts.join(" ") }
    }

    /// `style + other` (`Style.__add__`).
    #[must_use]
    pub fn add(&self, other: &Style) -> Style {
        if other.null {
            return self.clone();
        }
        if self.null {
            return other.clone();
        }
        let link = other.link.clone().filter(|l| !l.is_empty()).or_else(|| self.link.clone());
        let mut s = Style {
            color: other.color.clone().or_else(|| self.color.clone()),
            bgcolor: other.bgcolor.clone().or_else(|| self.bgcolor.clone()),
            attributes: (self.attributes & !other.set_attributes) | (other.attributes & other.set_attributes),
            set_attributes: self.set_attributes | other.set_attributes,
            link,
            link_id: if other.link_id.is_empty() { self.link_id.clone() } else { other.link_id.clone() },
            meta: self.meta || other.meta,
            null: false,
        };
        if s.link.as_ref().is_some_and(|l| !l.is_empty()) {
            // `combined.copy()` gives a linked style a fresh id.
            s.link_id = new_link_id();
        }
        s
    }

    /// `Style.background_style`
    pub(crate) fn background_style(&self) -> Style {
        match &self.bgcolor {
            Some(c) => Style { bgcolor: Some(c.clone()), ..Style::default() },
            None => Style::null(),
        }
    }

    /// `Style.without_color`
    pub(crate) fn without_color(&self) -> Style {
        if self.null {
            return Style::null();
        }
        Style {
            color: None,
            bgcolor: None,
            attributes: self.attributes,
            set_attributes: self.set_attributes,
            link: self.link.clone(),
            link_id: if self.link.is_some() { new_link_id() } else { String::new() },
            meta: false,
            null: false,
        }
    }

    /// `Style._make_ansi_codes(color_system)`
    fn ansi_codes(&self, color_system: ColorSystem) -> String {
        let mut sgr: Vec<String> = Vec::new();
        let attributes = self.attributes & self.set_attributes;
        for (bit, code) in STYLE_MAP.iter().enumerate() {
            if attributes & (1u16 << bit) != 0 {
                sgr.push((*code).to_owned());
            }
        }
        if let Some(c) = &self.color {
            sgr.extend(c.downgrade(color_system).ansi_codes(true));
        }
        if let Some(c) = &self.bgcolor {
            sgr.extend(c.downgrade(color_system).ansi_codes(false));
        }
        sgr.join(";")
    }

    /// `Style.render(text, color_system=..., legacy_windows=...)`
    pub(crate) fn render(&self, text: &str, color_system: Option<ColorSystem>, legacy_windows: bool) -> String {
        let Some(system) = color_system else { return text.to_owned() };
        if text.is_empty() {
            return String::new();
        }
        let attrs = self.ansi_codes(system);
        let mut rendered = if attrs.is_empty() { text.to_owned() } else { format!("\x1b[{attrs}m{text}\x1b[0m") };
        if let Some(link) = &self.link
            && !link.is_empty()
            && !legacy_windows
        {
            rendered = format!("\x1b]8;id={};{link}\x1b\\{rendered}\x1b]8;;\x1b\\", self.link_id);
        }
        rendered
    }
}

/// The default theme (`rich.themes.DEFAULT`), parsed once.
static THEME: LazyLock<HashMap<&'static str, Style>> = LazyLock::new(|| {
    DEFAULT_STYLES.iter().filter_map(|&(name, def)| Style::parse(def).ok().map(|s| (name, s))).collect()
});

/// A style given as a definition string or a `Style` (`StyleType`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StyleRef {
    Name(String),
    Style(Style),
}

impl StyleRef {
    pub(crate) fn empty() -> Self {
        StyleRef::Name(String::new())
    }

    /// `bool(style)`
    pub(crate) fn is_truthy(&self) -> bool {
        match self {
            StyleRef::Name(n) => !n.is_empty(),
            StyleRef::Style(s) => s.is_truthy(),
        }
    }
}

/// `Console.get_style(name)` (no default): a theme entry or a parsed definition;
/// `MissingStyle` on a syntax error.
pub(crate) fn get_style(name: &StyleRef) -> Result<Style, RichError> {
    match name {
        StyleRef::Style(s) => Ok(s.clone()),
        StyleRef::Name(n) => {
            if let Some(s) = THEME.get(n.as_str()) {
                return Ok(s.clone());
            }
            match Style::parse(n) {
                Ok(s) => Ok(s),
                Err(StyleErr::Syntax(e)) => {
                    Err(RichError::rich("MissingStyle", format!("Failed to get style {}; {e}", py_fmt::str_repr(n))))
                }
                Err(StyleErr::Value(m)) => Err(RichError::builtin("ValueError", m)),
            }
        }
    }
}

/// `Console.get_style(name, default=Style.null())`
pub(crate) fn get_style_or_null(name: &StyleRef) -> Result<Style, RichError> {
    match get_style(name) {
        Ok(s) => Ok(s),
        Err(e) if e.python_type == "MissingStyle" => Ok(Style::null()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_render() {
        let Ok(s) = Style::parse("bold cyan") else { panic!("parse") };
        assert_eq!(s.definition(), "bold cyan");
        assert_eq!(s.render("x", Some(ColorSystem::TrueColor), false), "\x1b[1;36mx\x1b[0m");
        let Ok(t) = Style::parse("not bold #ff0000 on blue") else { panic!("parse") };
        assert_eq!(t.definition(), "not bold #ff0000 on blue");
        assert_eq!(t.render("x", Some(ColorSystem::TrueColor), false), "\x1b[38;2;255;0;0;44mx\x1b[0m");
        assert!(matches!(Style::parse("on"), Err(StyleErr::Syntax(_))));
        assert!(matches!(Style::parse("rgb(,1,2)"), Err(StyleErr::Value(_))));
    }
}
