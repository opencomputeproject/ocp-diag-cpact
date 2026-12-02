// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Historical-count and map-file merging of `ResultCollector`
//! (`cpact/result_builder/result_builder.py:757-1237`).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use cpact_pyshim::py_exception::{PyException, ToPyException as _};
use cpact_pyshim::py_fmt;
use cpact_pyshim::py_io::{self, Encoding};
use cpact_pyshim::py_json::{self, DumpOptions};
use cpact_pyshim::py_os_path;
use cpact_pyshim::py_re::{self, Flags, ReError};
use cpact_pyshim::py_str;
use cpact_pyshim::value::{PyDict, PyKey, PyValue, StrKey};
use cpact_utils::custom_exception_handler::CustomExceptionHandler;
use cpact_utils::path_guard::{PathGuardError, resolve_allowed_path};

use super::{ResultCollector, key_of, re_exception};
use cpact_pyshim::py_ops::{PyInt, attribute_error, int_from_str, int_of_float_str, py_contains, py_int, type_error};

/// `_make_signature`'s `_IGNORED_KEYS`.
// Python reference: cpact/result_builder/result_builder.py:764
const IGNORED_KEYS: [&str; 5] = ["message", "component", "confidence", "actions", "DRC_count"];

/// Characters whose presence makes a map key a regex candidate.
// Python reference: cpact/result_builder/result_builder.py:1082
const REGEX_CHARS: &str = "^$[](){}+*?|\\";

/// "Map data is unavailable" (the default for entries without a map entry).
// Python reference: cpact/result_builder/result_builder.py:1160
const MAP_DATA_UNAVAILABLE: &str = "Map data is unavailable";

/// `frozenset((key, json.dumps(value, sort_keys=True, ensure_ascii=False)), ...)`: an
/// order-independent signature of a diagnostic entry (`_make_signature`).
#[derive(Clone, Debug)]
pub struct Signature {
    items: Vec<(PyKey, String)>,
}

impl Signature {
    /// The `(key, value-text)` pairs, in the entry's order.
    #[must_use]
    pub fn items(&self) -> &[(PyKey, String)] {
        &self.items
    }
}

impl PartialEq for Signature {
    fn eq(&self, other: &Self) -> bool {
        // frozenset equality; each signature holds distinct keys, so no duplicates.
        self.items.len() == other.items.len() && self.items.iter().all(|i| other.items.contains(i))
    }
}

impl Eq for Signature {}

impl Hash for Signature {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Order-independent, like frozenset's hash.
        let mut acc = 0_u64;
        for item in &self.items {
            let mut h = DefaultHasher::new();
            item.hash(&mut h);
            acc = acc.wrapping_add(h.finish());
        }
        state.write_u64(acc);
    }
}

/// `os.fspath(p)` for `os.path` functions: only `str` paths are accepted.
fn fspath(v: &PyValue) -> Result<&str, PyException> {
    match v {
        PyValue::Str(s) => Ok(s),
        // CATCH-ALL: bytes/PathLike do not occur in PyValue.
        other => Err(type_error(format!("expected str, bytes or os.PathLike object, not {}", other.tp_name()))),
    }
}

/// `x.get(name, default)` on a value that must be a dict (`AttributeError` otherwise).
fn dict_get<'a>(v: &'a PyValue, name: &str) -> Result<Option<&'a PyValue>, PyException> {
    match v {
        PyValue::Dict(d) => Ok(d.get(&StrKey(name))),
        other => Err(attribute_error(other, "get")),
    }
}

/// Python's `type(x)` repr: `<class 'str'>`.
fn class_repr(v: &PyValue) -> String {
    format!("<class '{}'>", v.tp_name())
}

/// A number `drc_value` can be compared with (int, bool or float).
enum Num {
    Int(PyInt),
    Float(f64),
}

impl Num {
    fn of(v: &PyValue) -> Option<Self> {
        match v {
            PyValue::Float(f) => Some(Self::Float(*f)),
            other => PyInt::of(other).map(Self::Int),
        }
    }

    /// `key OP self` as an ordering of `key` relative to `self` (`None` for NaN).
    fn key_cmp(&self, key: &PyInt) -> Option<Ordering> {
        match self {
            Self::Int(i) => Some(key.cmp(i)),
            Self::Float(f) => key.cmp_f64(*f),
        }
    }
}

impl ResultCollector {
    /// `_make_signature(entry)`: every key/value except the ignored keys and blank
    /// strings, values as `json.dumps(v, sort_keys=True, ensure_ascii=False)` (or `str(v)`
    /// after printing the exception when that fails).
    ///
    /// # Errors
    /// Only what printing the exception to `sys.stderr` raises.
    pub fn make_signature(&self, entry: &PyDict) -> Result<Signature, PyException> {
        let mut items = Vec::new();
        for (k, v) in entry {
            if matches!(&k.0, PyValue::Str(name) if IGNORED_KEYS.contains(&name.as_str())) {
                continue;
            }
            // skip empty-string values
            if let PyValue::Str(text) = v
                && py_str::strip(text).is_empty()
            {
                continue;
            }
            // convert to stable string representation
            let options = DumpOptions { sort_keys: true, ensure_ascii: false, ..DumpOptions::default() };
            let sval = match py_json::dumps(v, &options) {
                Ok(text) => text,
                Err(e) => {
                    CustomExceptionHandler::print_exception(&e.to_py_exception())?;
                    py_fmt::str(v)
                }
            };
            items.push((k.clone(), sval));
        }
        Ok(Signature { items })
    }

    /// `_safe_int(val)`: an `int` (or `bool`) as is, a non-blank `str` through `int()`
    /// then `int(float())`, else `None`.
    #[must_use]
    pub fn safe_int(&self, val: &PyValue) -> Option<PyValue> {
        match val {
            PyValue::Bool(_) | PyValue::Int(_) | PyValue::BigInt(_) => Some(val.clone()),
            PyValue::Str(s) if !py_str::strip(s).is_empty() => {
                int_from_str(s).or_else(|| int_of_float_str(s)).map(|i| i.to_value())
            }
            // CATCH-ALL: None, blank strings, floats and containers give None.
            _ => None,
        }
    }

    /// `filter_historical_data(historical_data_files, current_data)`: adds the number of
    /// matching entries in the historical result files to each entry's `DRC_count`.
    /// Returns `current_data`, updated.
    ///
    /// # Errors
    /// `ValueError` from `str()` of a count beyond 4300 digits, and what printing an
    /// exception to `sys.stderr` raises.
    pub fn filter_historical_data(&self, historical_data_files: &[String], mut current_data: PyDict) -> Result<PyDict, PyException> {
        // Build index: top_key -> diag_code -> signature -> count
        let mut hist_index: HashMap<PyKey, HashMap<PyKey, HashMap<Signature, usize>>> = HashMap::new();
        // Python reference: cpact/result_builder/result_builder.py:815
        self.logger.info("Building historical data index...");
        for hist_path in historical_data_files {
            let loaded = py_io::read_text(hist_path, Some(Encoding::Utf8))
                .ok()
                .and_then(|text| py_json::loads(&text).ok());
            let Some(hist_obj) = loaded else {
                // Python reference: cpact/result_builder/result_builder.py:821
                self.logger.warning(format!("Failed to read/parse historical data file: {hist_path}"));
                // skip unreadable/malformed files
                continue;
            };
            // Python reference: cpact/result_builder/result_builder.py:828
            self.logger.info(format!("Processing historical data file: {hist_path}"));
            let mut candidates: Vec<(PyKey, &PyDict)> = Vec::new();
            let mut fallback = PyDict::new();
            if let PyValue::Dict(obj) = &hist_obj {
                if let Some(PyValue::Dict(codes)) = obj.get(&StrKey("diagnostic_result_codes")) {
                    // a single block with diagnostic_result_codes at top: unnamed
                    candidates.push((PyKey::str(""), codes));
                } else {
                    // find nested blocks that have diagnostic_result_codes
                    for (top_key, top_val) in obj {
                        if let Some(PyValue::Dict(codes)) = top_val.get("diagnostic_result_codes") {
                            candidates.push((top_key.clone(), codes));
                        }
                    }
                    // fallback: maybe the file itself maps diag_code -> [..]
                    if candidates.is_empty() {
                        fallback.extend(
                            obj.iter()
                                .filter(|(_, v)| matches!(v, PyValue::List(_)))
                                .map(|(k, v)| (k.clone(), v.clone())),
                        );
                        if !fallback.is_empty() {
                            candidates.push((PyKey::str(""), &fallback));
                        }
                    }
                }
            }

            for (top_key, diag_map) in candidates {
                for (diag_code, entries) in diag_map {
                    let PyValue::List(entries) = entries else { continue };
                    for entry in entries {
                        let PyValue::Dict(entry) = entry else { continue };
                        let sig = self.make_signature(entry)?;
                        let count = hist_index
                            .entry(top_key.clone())
                            .or_default()
                            .entry(diag_code.clone())
                            .or_default()
                            .entry(sig)
                            .or_insert(0);
                        *count = count.saturating_add(1);
                    }
                }
            }
        }

        // Now process current_data and apply increments using hist_index
        let empty_sub: HashMap<PyKey, HashMap<Signature, usize>> = HashMap::new();
        let empty_code: HashMap<Signature, usize> = HashMap::new();
        for (top_key, current_block) in &mut current_data {
            let top = py_fmt::str(&top_key.0);
            let PyValue::Dict(block) = current_block else {
                // Python reference: cpact/result_builder/result_builder.py:894
                self.logger.debug(format!("Top-level key '{top}' is not a dict, skipping."));
                continue;
            };
            let named = matches!(block.get(&StrKey("diagnostic_result_codes")), Some(PyValue::Dict(_)));
            let hist_sub_index = if named {
                // use same top_key to match historical blocks
                hist_index.get(top_key).unwrap_or(&empty_sub)
            } else if block.values().any(|v| matches!(v, PyValue::List(_))) {
                // maybe current_block itself is diag_map (fallback): unnamed block index
                hist_index.get(&PyKey::str("")).unwrap_or(&empty_sub)
            } else {
                // Python reference: cpact/result_builder/result_builder.py:889
                self.logger.debug(format!("No diagnostic_result_codes found for top-level key '{top}', skipping."));
                continue;
            };
            // The diag map: the named block, or the block's own list values (the same
            // list objects in Python, so entries are updated in place either way).
            let diag_map: Vec<(&PyKey, &mut PyValue)> = if named {
                match block.get_mut(&StrKey("diagnostic_result_codes")) {
                    Some(PyValue::Dict(codes)) => codes.iter_mut().collect(),
                    // CATCH-ALL: `named` checked the type above.
                    _ => Vec::new(),
                }
            } else {
                block.iter_mut().filter(|(_, v)| matches!(v, PyValue::List(_))).collect()
            };

            for (diag_code, curr_entries) in diag_map {
                let PyValue::List(curr_entries) = curr_entries else { continue };
                // get hist mapping for this diag_code (may be empty dict)
                let hist_code_map = hist_sub_index.get(diag_code).unwrap_or(&empty_code);
                for entry in curr_entries {
                    let PyValue::Dict(entry) = entry else { continue };
                    let sig = self.make_signature(entry)?;
                    let hist_count = hist_code_map.get(&sig).copied().unwrap_or(0);
                    let existing = entry.get(&StrKey("DRC_count")).and_then(|v| self.safe_int(v));
                    let new_count = match existing.as_ref().and_then(PyInt::of) {
                        // increment existing by number of historical matches
                        Some(existing) => existing.add_count(hist_count).to_py_str()?,
                        // no existing count: hist_count + 1 when history matched, else 1
                        None if hist_count > 0 => hist_count.saturating_add(1).to_string(),
                        None => "1".to_owned(),
                    };
                    entry.insert(PyKey::str("DRC_count"), PyValue::Str(new_count));
                }
            }
        }

        Ok(current_data)
    }

    /// `get_action_for_drc(actions_obj, drc_value)`: the action for a DRC count from
    /// `{"1": ..., "5": ...}` or `[{"1": ...}, {"5": ...}]`: the exact key, else the
    /// largest key `<= drc_value`, else the smallest key. `None` stands for Python's
    /// `(None, None)`.
    ///
    /// # Errors
    /// `TypeError` when `drc_value` is not comparable with an int (never for the
    /// counts `filter_map_file` passes).
    pub fn get_action_for_drc(&self, actions_obj: &PyValue, drc_value: &PyValue) -> Result<Option<(PyValue, PyValue)>, PyException> {
        if !actions_obj.is_truthy() {
            // Python reference: cpact/result_builder/result_builder.py:938
            self.logger.debug("No actions object provided, returning (None, None)");
            return Ok(None);
        }

        // Build a normalized map: int -> value (Python's `action_map` dict; insertion of
        // an equal key keeps its position and replaces the value).
        let mut action_map: Vec<(PyInt, PyValue)> = Vec::new();
        let mut put = |k: PyInt, v: &PyValue| match action_map.iter_mut().find(|(key, _)| *key == k) {
            Some(slot) => slot.1 = v.clone(),
            None => action_map.push((k, v.clone())),
        };
        match actions_obj {
            PyValue::Dict(d) => {
                for (k, v) in d {
                    match py_int(&k.0) {
                        Some(i) => put(i, v),
                        None => {
                            // ignore non-numeric keys
                            // Python reference: cpact/result_builder/result_builder.py:950
                            self.logger.debug(format!("Ignoring non-numeric action key: {}", py_fmt::str(&k.0)));
                        }
                    }
                }
            }
            PyValue::List(items) => {
                for item in items {
                    let PyValue::Dict(d) = item else { continue };
                    // each item expected to have a single key
                    for (k, v) in d {
                        if let Some(i) = py_int(&k.0) {
                            put(i, v);
                        }
                    }
                }
            }
            other => {
                // Python reference: cpact/result_builder/result_builder.py:963
                self.logger.debug(format!(
                    "Unknown actions_obj type: {}, returning (None, None)",
                    class_repr(other)
                ));
                // unknown type
                return Ok(None);
            }
        }
        // Python's `except Exception` around this block (print_exception + debug) has no
        // reachable trigger: every int() failure is caught inside the loops.

        if action_map.is_empty() {
            // Python reference: cpact/result_builder/result_builder.py:976
            self.logger.debug("No valid actions found in actions_obj, returning (None, None)");
            return Ok(None);
        }

        let mut available_keys: Vec<&PyInt> = action_map.iter().map(|(k, _)| k).collect();
        available_keys.sort();
        let value_of = |k: &PyInt| action_map.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());

        // 1. exact match (`drc_value in action_map`)
        let num = Num::of(drc_value);
        if num.is_none() {
            // hashing an unhashable drc_value raises before the lookup
            key_of(drc_value)?;
        }
        let exact = num.as_ref().and_then(|n| action_map.iter().find(|(k, _)| n.key_cmp(k) == Some(Ordering::Equal)));
        if let Some((_, v)) = exact {
            // Python reference: cpact/result_builder/result_builder.py:985
            self.logger.debug(format!("Exact match found for DRC value {}", py_fmt::str(drc_value)));
            return Ok(Some((drc_value.clone(), v.clone())));
        }

        // 2. largest <= drc_value
        let Some(num) = num else {
            return Err(type_error(format!(
                "'<=' not supported between instances of 'int' and '{}'",
                drc_value.tp_name()
            )));
        };
        let best = available_keys
            .iter()
            .filter(|k| matches!(num.key_cmp(k), Some(Ordering::Less | Ordering::Equal)))
            .max();
        if let Some(best) = best {
            return Ok(value_of(best).map(|v| (best.to_value(), v)));
        }

        // 3. fallback: smallest key
        let Some(smallest) = available_keys.first() else { return Ok(None) };
        // Python reference: cpact/result_builder/result_builder.py:996
        self.logger.debug(format!(
            "Fallback to smallest action key {smallest} for DRC value {}",
            py_fmt::str(drc_value)
        ));
        Ok(value_of(smallest).map(|v| (smallest.to_value(), v)))
    }

    /// `filter_map_file(current_data)`: merges each block's map file entries (headers
    /// `map_file`, relative to `scenario_path`'s folder when it has no folder part) into
    /// its diagnostic entries. Returns `current_data`, updated.
    ///
    /// # Errors
    /// What Python lets escape: `OSError` from path resolution, `TypeError` for non-`str`
    /// paths or codes matched against regex keys, `AttributeError` for malformed blocks
    /// or entries, errors of a malformed map file's `DRCs`.
    pub fn filter_map_file(&self, mut current_data: PyDict) -> Result<PyDict, PyException> {
        // cache map file JSON by resolved path
        let mut map_cache: HashMap<String, Option<PyDict>> = HashMap::new();

        // iterate top-level blocks
        for (top_key, current_block) in &mut current_data {
            let PyValue::Dict(block) = current_block else { continue };
            let top = py_fmt::str(&top_key.0);

            let headers = match block.get(&StrKey("headers")) {
                Some(v) if v.is_truthy() => v.clone(),
                // CATCH-ALL: missing or falsy headers → {}
                _ => PyValue::Dict(PyDict::new()),
            };
            let map_file_path = dict_get(&headers, "map_file")?.cloned().unwrap_or_else(|| PyValue::Str(String::new()));
            let scenario_path = dict_get(&headers, "scenario_path")?.cloned().unwrap_or_else(|| PyValue::Str(String::new()));
            let diag_truthy = block.get(&StrKey("diagnostic_result_codes")).is_some_and(PyValue::is_truthy);

            let map_data = self.load_map_file(&mut map_cache, &scenario_path, &map_file_path)?;
            let Some(map_data) = map_data.filter(|m| !m.is_empty()) else {
                // no valid map file for this block
                // Python reference: cpact/result_builder/result_builder.py:1142
                self.logger.warning(format!(
                    "Skipping map merge for '{top}': no valid map file at '{}'",
                    py_fmt::str(&map_file_path)
                ));
                continue;
            };
            // Python reference: cpact/result_builder/result_builder.py:1146
            self.logger.info(format!(
                "Merging map data from '{}' into diagnostics for '{top}'",
                py_fmt::str(&map_file_path)
            ));
            if !diag_truthy {
                continue;
            }
            let diag_codes = match block.get_mut(&StrKey("diagnostic_result_codes")) {
                Some(PyValue::Dict(d)) => d,
                Some(other) => return Err(attribute_error(other, "items")),
                None => continue,
            };
            // iterate diag codes
            for (code_key, code_entries) in diag_codes.iter_mut() {
                let code = py_fmt::str(&code_key.0);
                let PyValue::List(code_entries) = code_entries else {
                    // Python reference: cpact/result_builder/result_builder.py:1152
                    self.logger.warning(format!("Skipping code '{code}' in '{top}': entries not a list"));
                    continue;
                };
                let map_entry_for_code = self.get_map_entry_for_code(&map_data, &code_key.0)?;
                let Some(map_entry_for_code) = map_entry_for_code.filter(PyValue::is_truthy) else {
                    for ent in code_entries.iter_mut() {
                        let PyValue::Dict(ent) = ent else { return Err(attribute_error(ent, "setdefault")) };
                        for field in ["message", "component", "confidence", "actions"] {
                            ent.entry(PyKey::str(field)).or_insert_with(|| PyValue::Str(MAP_DATA_UNAVAILABLE.to_owned()));
                        }
                    }
                    // Python reference: cpact/result_builder/result_builder.py:1164
                    self.logger.debug(format!("No map entry for code '{code}' in '{top}'"));
                    continue;
                };
                // normalize map entries into a list of dicts (so below logic is uniform)
                let map_entries_list: Vec<&PyDict> = match &map_entry_for_code {
                    PyValue::Dict(d) => vec![d],
                    PyValue::List(items) => {
                        let dicts: Vec<&PyDict> = items.iter().filter_map(PyValue::as_dict).collect();
                        if dicts.is_empty() {
                            continue;
                        }
                        dicts
                    }
                    // CATCH-ALL: other truthy map values are ignored.
                    _ => continue,
                };

                // process each diagnostic entry in-place
                for entry in code_entries.iter_mut() {
                    let PyValue::Dict(entry) = entry else { continue };
                    let drc_count = self.get_drc_count(entry);

                    // Search map entries for a match (stop at first matched map base that has actions)
                    let mut matched: Option<(&PyDict, PyValue)> = None;
                    for map_base in &map_entries_list {
                        let actions = map_base.get(&StrKey("actions")).cloned().unwrap_or(PyValue::None);
                        if let Some((key, val)) = self.get_action_for_drc(&actions, &drc_count)? {
                            // Python reference: cpact/result_builder/result_builder.py:1199
                            self.logger.debug(format!(
                                "Matched map entry for code '{code}' with DRC_count={} using action key={}",
                                py_fmt::str(&drc_count),
                                py_fmt::str(&key)
                            ));
                            matched = Some((map_base, val));
                            break;
                        }
                    }

                    // Merge: base map fields (except "actions"), then the matched action
                    // under "actions", then the entry's own fields (which win).
                    let mut merged_fields = PyDict::new();
                    if let Some((map_base, action)) = matched {
                        if !map_base.is_empty() {
                            for (k, v) in map_base.iter() {
                                if matches!(&k.0, PyValue::Str(name) if name == "actions") {
                                    continue;
                                }
                                merged_fields.insert(k.clone(), v.clone());
                            }
                        }
                        merged_fields.insert(PyKey::str("actions"), action);
                    }
                    for (k, v) in entry.iter() {
                        merged_fields.insert(k.clone(), v.clone());
                    }

                    // Replace entry content in-place (insertion order preserved)
                    *entry = merged_fields;
                    remove_code_key_from_entry(entry, &code_key.0);
                    // Python reference: cpact/result_builder/result_builder.py:1234
                    self.logger.debug(format!("Updated entry for code '{code}' in '{top}' with merged fields"));
                }
            }
        }
        Ok(current_data)
    }

    /// `filter_map_file._load_map_file(scenario_path, map_file_path)` with the call's
    /// `map_cache`: the map file's JSON object (`{}` for other JSON), `None` when it is
    /// not configured, not allowed, unreadable or malformed.
    fn load_map_file(
        &self,
        map_cache: &mut HashMap<String, Option<PyDict>>,
        scenario_path: &PyValue,
        map_file_path: &PyValue,
    ) -> Result<Option<PyDict>, PyException> {
        if !map_file_path.is_truthy() {
            return Ok(None);
        }
        let scenario = if scenario_path.is_truthy() { fspath(scenario_path)? } else { "" };
        let scenario_dir = py_os_path::abspath(&py_os_path::dirname(scenario))?;
        let map_file = fspath(map_file_path)?;
        let resolved_map_file = if py_os_path::dirname(map_file).is_empty() {
            py_os_path::join(&scenario_dir, &[map_file])
        } else {
            map_file.to_owned()
        };
        if let Some(cached) = map_cache.get(&resolved_map_file) {
            return Ok(cached.clone());
        }
        let recipe_path = (!scenario.is_empty()).then_some(scenario);
        let safe_map_file =
            match resolve_allowed_path(&PyValue::Str(resolved_map_file.clone()), "map_file", recipe_path, None) {
                Ok(p) => p,
                Err(PathGuardError::NotAllowed(msg)) => {
                    // Python reference: cpact/result_builder/result_builder.py:1027
                    self.logger.error(msg);
                    map_cache.insert(resolved_map_file, None);
                    return Ok(None);
                }
                Err(PathGuardError::Os(e)) => return Err(e),
            };
        let data = py_io::read_text(&safe_map_file, Some(Encoding::Utf8))
            .ok()
            .and_then(|text| py_json::loads(&text).ok())
            .map(|data| match data {
                PyValue::Dict(d) => d,
                // CATCH-ALL: a JSON value that is not an object counts as {}.
                _ => PyDict::new(),
            });
        map_cache.insert(resolved_map_file, data.clone());
        Ok(data)
    }

    /// `filter_map_file._get_drc_count(entry)`: `_safe_int(entry.get("DRC_count"))` or 1.
    ///
    /// Python first checks `hasattr(self, "_safe_int")`, which is always true; its
    /// fallback parse is unreachable and has no Rust counterpart.
    fn get_drc_count(&self, entry: &PyDict) -> PyValue {
        entry.get(&StrKey("DRC_count")).and_then(|v| self.safe_int(v)).unwrap_or(PyValue::Int(1))
    }

    /// `filter_map_file.get_map_entry_for_code(map_data, code_key)`: `map_data["DRCs"]`
    /// entry for the code: exact key first, then the first regex key that fully matches.
    fn get_map_entry_for_code(&self, map_data: &PyDict, code_key: &PyValue) -> Result<Option<PyValue>, PyException> {
        let empty = PyValue::Dict(PyDict::new());
        let drcs = map_data.get(&StrKey("DRCs")).unwrap_or(&empty);
        let code = py_fmt::str(code_key);

        // `if code_key in drcs:` → debug → `return drcs[code_key]`
        let found = match drcs {
            PyValue::Dict(d) => d.contains_key(&key_of(code_key)?),
            other => py_contains(other, code_key)?,
        };
        if found {
            // Python reference: cpact/result_builder/result_builder.py:1073
            self.logger.debug(format!("Exact match found for code_key '{code}'"));
            return match drcs {
                PyValue::Dict(d) => Ok(d.get(&key_of(code_key)?).cloned()),
                other => super::sequence_getitem(other, code_key).map(Some),
            };
        }

        let PyValue::Dict(drcs) = drcs else {
            return Err(attribute_error(drcs, "items"));
        };
        for (map_key, map_value) in drcs {
            // Skip obvious non-regex exact keys
            let PyValue::Str(pattern) = &map_key.0 else {
                // CATCH-ALL: map files are JSON, whose object keys are always str.
                continue;
            };
            if !pattern.chars().any(|ch| REGEX_CHARS.contains(ch)) {
                continue;
            }
            // Python reference: cpact/result_builder/result_builder.py:1087
            self.logger.debug(format!("Trying regex match: pattern='{pattern}' against code_key='{code}'"));
            // Python reference: cpact/result_builder/result_builder.py:1092 (`re.fullmatch`
            // compiles through `re._compile`: parser FutureWarnings attributed to this line)
            let filename = cpact_pyshim::py_warnings::module_file(&["cpact", "result_builder", "result_builder.py"]);
            let at = cpact_pyshim::py_warnings::WarningLocation {
                filename: &filename,
                lineno: 1092,
                line: "                    if re.fullmatch(map_key, code_key):",
            };
            let compiled = match py_re::compile_at(pattern, Flags::NONE, &at) {
                Ok(re) => re,
                Err(exc @ ReError::Error { .. }) => {
                    // Python reference: cpact/result_builder/result_builder.py:1100
                    self.logger.debug(format!("Invalid regex pattern '{pattern}': {exc}"));
                    continue;
                }
                Err(other) => return Err(re_exception(&other)),
            };
            let PyValue::Str(subject) = code_key else {
                return Err(type_error(format!("expected string or bytes-like object, got '{}'", code_key.tp_name())));
            };
            if compiled.fullmatch(subject).map_err(|e| re_exception(&e))?.is_some() {
                // Python reference: cpact/result_builder/result_builder.py:1093
                self.logger.debug(format!("Regex match found: '{pattern}' matched '{code}'"));
                return Ok(Some(map_value.clone()));
            }
        }

        // Python reference: cpact/result_builder/result_builder.py:1105
        self.logger.debug(format!("No exact or regex match found for code_key '{code}'"));
        Ok(None)
    }
}

/// `filter_map_file._remove_code_key_from_entry(entry, code_key)`: removes keys equal to
/// the code and keys whose `str` value equals it (in place, order preserved).
fn remove_code_key_from_entry(entry: &mut PyDict, code_key: &PyValue) {
    let keys_to_remove: Vec<PyKey> = entry
        .iter()
        .filter(|(k, v)| k.0 == *code_key || matches!(v, PyValue::Str(_) if *v == code_key))
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys_to_remove {
        entry.shift_remove(&k);
    }
}
