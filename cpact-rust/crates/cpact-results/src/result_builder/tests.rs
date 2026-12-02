// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Unit tests of `ResultCollector` (shapes, error paths and Python edge semantics);
//! the oracle comparison is `tests/results_cases.rs`.

use super::*;

fn s(x: &str) -> PyValue {
    PyValue::Str(x.to_owned())
}

fn dict(items: &[(&str, PyValue)]) -> PyValue {
    PyValue::Dict(items.iter().map(|(k, v)| (PyKey::str(*k), v.clone())).collect())
}

fn rc() -> ResultCollector {
    // Initialize the TestLogger singleton in a scratch folder before first use (the real
    // TestLogger creates its log folder on first use).
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("cpact-results-unit-{}", std::process::id()));
        let _ = TestLogger::new(Some(&dir.to_string_lossy()), true);
    });
    ResultCollector::new().expect("collector")
}

#[test]
fn failed_status() {
    assert!(is_failed_status(&s(" Failed ")));
    assert!(is_failed_status(&s("TIMEOUT")));
    assert!(!is_failed_status(&s("Success")));
    assert!(!is_failed_status(&PyValue::None));
    assert!(!is_failed_status(&PyValue::Int(0)));
}

#[test]
fn singleton_is_shared() {
    drop(rc());
    let a = ResultCollector::get_instance().unwrap();
    let b = ResultCollector::get_instance().unwrap();
    assert!(Arc::ptr_eq(&a, &b));
}

#[test]
fn step_results_and_scenario_output() {
    let mut rc = rc();
    let kw: PyDict = [(PyKey::str("details"), dict(&[("a", PyValue::Int(1))]))].into_iter().collect();
    rc.add_step_result(&s("Scn"), &s("ID1"), &s("step_001"), &s("Run"), &s("command"), &s("Success"), &PyValue::Float(1.23456), &s("ok"), &kw)
        .unwrap();
    let step = rc.step_results.first().unwrap();
    let keys: Vec<String> = step.keys().map(|k| py_fmt::str(&k.0)).collect();
    assert_eq!(keys, ["scenario_id", "step_id", "step_name", "step_type", "status", "duration", "message", "details"]);
    assert!(matches!(step.get(&StrKey("duration")), Some(PyValue::Float(f)) if *f == 1.235));
    let block = rc.scenario_output.get(&StrKey("Scn")).unwrap();
    let block_keys: Vec<String> = block.as_dict().unwrap().keys().map(|k| py_fmt::str(&k.0)).collect();
    assert_eq!(block_keys, ["headers", "results", "diagnostic_result_codes"]);

    let upd: PyDict = [(PyKey::str("status"), s("fail"))].into_iter().collect();
    rc.update_step_result(&s("step_001"), &upd).unwrap();
    assert_eq!(rc.step_results.first().unwrap().get(&StrKey("status")), Some(&s("fail")));
    let err = rc.update_step_result(&s("nope"), &upd).unwrap_err();
    assert_eq!(err.final_line(), "ValueError: No result found for step 'nope'");

    // round(None, 3) raises before anything is recorded
    let err = rc
        .add_step_result(&s("Scn"), &s("ID1"), &s("x"), &s("x"), &s("x"), &s("x"), &PyValue::None, &s(""), &PyDict::new())
        .unwrap_err();
    assert_eq!(err.final_line(), "TypeError: type NoneType doesn't define __round__ method");
    assert_eq!(rc.step_results.len(), 1);
}

#[test]
fn diagnostics_merge() {
    let mut rc = rc();
    let codes = dict(&[("E1", PyValue::List(vec![s("a")]))]);
    rc.add_diagnostic(&s("T"), &s("st"), &codes, &s("Found codes: "), &s("P")).unwrap();
    let more = dict(&[("E1", PyValue::List(vec![s("b")])), ("E2", s("x"))]);
    rc.add_diagnostic(&s("T"), &s("st"), &more, &s("ignored"), &s("P")).unwrap();
    assert_eq!(rc.diagnostics.len(), 1);
    let stored = rc.diagnostics.first().unwrap().get(&StrKey("codes")).unwrap();
    assert_eq!(stored, &dict(&[("E1", PyValue::List(vec![s("a"), s("b")])), ("E2", dict(&[("Message", s("x"))]))]));
    assert_eq!(rc.diagnostics_codes, vec![s("E1"), s("E1"), s("E2")]);
    let err = rc.add_diagnostic(&s("T"), &s("st"), &PyValue::List(vec![]), &s(""), &s("P")).unwrap_err();
    assert_eq!(err.final_line(), "AttributeError: 'list' object has no attribute 'items'");
}

#[test]
fn extend_or_set_dedupe() {
    let rc = rc();
    let mut target = PyDict::new();
    let key = PyKey::str("k");
    rc.extend_or_set(&mut target, &key, &PyValue::List(vec![s("a")]), true).unwrap();
    rc.extend_or_set(&mut target, &key, &PyValue::List(vec![s("a"), s("b"), s("b")]), true).unwrap();
    assert_eq!(target.get(&key), Some(&PyValue::List(vec![s("a"), s("b")])));
    let mut target = PyDict::new();
    target.insert(key.clone(), PyValue::List(vec![dict(&[("x", PyValue::Int(1))])]));
    let err = rc.extend_or_set(&mut target, &key, &PyValue::List(vec![]), true).unwrap_err();
    assert_eq!(err.final_line(), "TypeError: unhashable type: 'dict'");
}

#[test]
fn drc_actions() {
    let rc = rc();
    let actions = dict(&[("1", s("one")), ("5", s("five")), ("x", s("bad"))]);
    let pick = |v: i64| rc.get_action_for_drc(&actions, &PyValue::Int(v)).unwrap();
    assert_eq!(pick(5), Some((PyValue::Int(5), s("five"))));
    assert_eq!(pick(3), Some((PyValue::Int(1), s("one"))));
    assert_eq!(pick(0), Some((PyValue::Int(1), s("one"))));
    assert_eq!(rc.get_action_for_drc(&PyValue::None, &PyValue::Int(1)).unwrap(), None);
    assert_eq!(rc.get_action_for_drc(&s("text"), &PyValue::Int(1)).unwrap(), None);
    let listed = PyValue::List(vec![dict(&[("2", s("two"))]), s("skip")]);
    assert_eq!(rc.get_action_for_drc(&listed, &PyValue::Bool(true)).unwrap(), Some((PyValue::Int(2), s("two"))));
    let err = rc.get_action_for_drc(&actions, &s("3")).unwrap_err();
    assert_eq!(err.final_line(), "TypeError: '<=' not supported between instances of 'int' and 'str'");
}

#[test]
fn safe_int_cases() {
    let rc = rc();
    assert_eq!(rc.safe_int(&s(" 7 ")), Some(PyValue::Int(7)));
    assert_eq!(rc.safe_int(&s("2.9")), Some(PyValue::Int(2)));
    assert_eq!(rc.safe_int(&s("x")), None);
    assert_eq!(rc.safe_int(&s("  ")), None);
    assert_eq!(rc.safe_int(&PyValue::Float(3.0)), None);
    assert_eq!(rc.safe_int(&PyValue::Bool(true)), Some(PyValue::Bool(true)));
}

#[test]
fn drc_summary_and_first_key() {
    let rc = rc();
    let report = dict(&[(
        "A",
        dict(&[("diagnostic_result_codes", dict(&[("C1", PyValue::List(vec![dict(&[("x", s("1"))]), s("skip")])), ("C2", dict(&[("y", s("2"))]))]))]),
    )]);
    let summary = rc.build_drc_summary(&report);
    assert_eq!(
        PyValue::Dict(summary),
        dict(&[("C1", PyValue::List(vec![dict(&[("x", s("1"))])])), ("C2", PyValue::List(vec![dict(&[("y", s("2"))])]))])
    );
    assert!(rc.find_first_key(&PyValue::List(vec![dict(&[("k", PyValue::None)]), dict(&[("k", s("v"))])]), "k").is_some());
}

#[test]
fn shorten_and_color() {
    let rc = rc();
    assert_eq!(rc.shorten_string(&s("abcdefghij"), 8).unwrap(), s("abcde..."));
    assert_eq!(rc.shorten_string(&s("abc"), 8).unwrap(), s("abc"));
    assert_eq!(rc.shorten_string(&PyValue::Int(3), 8).unwrap_err().final_line(), "TypeError: object of type 'int' has no len()");
    set_enable_color(true);
    assert_eq!(rc.color_severity(&s("fail")), s("\x1b[31mfail\x1b[0m"));
    assert_eq!(rc.color_severity(&s("skip")), s("skip"));
    set_enable_color(false);
    assert_eq!(rc.color_severity(&s("fail")), s("fail"));
    assert_eq!(rc.clean_ansi(&s("\x1b[31mfail\x1b[0m")).unwrap(), s("fail"));
}
