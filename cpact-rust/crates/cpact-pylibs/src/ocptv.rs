// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Port of the `ocptv` 0.1.7 package subset CPACT uses (`ocptv.output`: config/Writer, TestRun, Dut, TestStep, enums), byte-identical JSON-lines output (OCP Test & Validation schema 2.0).
//!
//! CPACT call sites (the whole surface ported here):
//! * `tv.config(writer=OCPTVFileWriter(...), enable_runtime_checks=True)`
//!   (cpact/core/orchestrator.py:85, cpact/core/scenario_runner.py:96) → [`config`];
//!   `class OCPTVFileWriter(tv.Writer)` (cpact/utils/logger_utils.py:252) → [`Writer`].
//! * `tv.TestRun(name=..., version="1.0")`, `tv.Dut(id=..., name=...)`, `run.start(dut=...)`,
//!   `run.add_log(message=..., severity=...)`, `run.add_step(name=...)`,
//!   `run.end(status=..., result=...)` (orchestrator.py:160-268, scenario_runner.py:102-183).
//! * `with scenario_step.scope():` → [`TestStep::scope`]; `scenario_step.add_diagnosis(
//!   diagnosis_type=..., message=..., verdict=...)`, `scenario_step.add_log(severity, message)`
//!   (core/step_executor.py, executor/command_executor.py, executor/log_analyzer.py).
//! * `f"... {scenario_step}"` (executor/base_executor.py:60, decision D4) → [`TestStep::py_repr`];
//!   `scenario_step.add_warning(...)` (executor/command_executor.py:297, an `AttributeError`
//!   in Python: `TestStep` has no such method) → [`TestStep::attribute_error`].
//!
//! Not ported (no CPACT call site): `TestRun.scope`/`add_error`, `TestRunError`,
//! `TestStepError`, `TestStep.add_measurement`/`start_measurement_series`/`add_error`/
//! `add_file`/`add_extension`, `Dut.add_*_info`, `Subcomponent`, `Validator`, `Metadata`,
//! `SourceLocation` arguments, `config(timezone=...)` (the library default, UTC, is used).
//!
//! `sourceLocation` is the Rust caller's `file`/`line` via `#[track_caller]` (decision D3).

use cpact_pyshim::py_json::{self, DumpOptions, EncodeError};
use cpact_pyshim::{PyDict, PyKey, PyValue, py_fmt};
use std::fmt;
use std::io::Write as _;
use std::panic::Location;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};

// Python reference: CPython v3.11.9 `time.time()`, `_PyTime_RoundHalfEven`.
use cpact_pyshim::py_datetime::{civil_from_days, round_half_even, time_time};

// ------------------------------------------------------------------------------ config

/// Output channel for the serialized JSON lines (Python: `ocptv.output.config.Writer`,
/// `write(self, buffer: str)`). Implementations must be thread safe, as in Python.
pub trait Writer: Send + Sync {
    /// Write one serialized artifact (no trailing newline).
    ///
    /// # Errors
    /// The exception the Python writer would raise; it propagates out of the emitting call.
    fn write(&self, buffer: &str) -> Result<(), WriteError>;
}

/// An exception raised by a [`Writer`]: Python type name and `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct WriteError {
    pub type_name: String,
    pub message: String,
}

/// `ocptv.output.config.StdoutWriter`: `print(buffer)` under a lock. The library default
/// writer; CPACT always configures its own writer before creating a `TestRun`.
#[derive(Debug, Default)]
pub struct StdoutWriter {
    lock: Mutex<()>,
}

impl StdoutWriter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Writer for StdoutWriter {
    fn write(&self, buffer: &str) -> Result<(), WriteError> {
        let _guard = lock(&self.lock);
        // Python reference: ocptv/output/config.py:36 `print(buffer)`. The buffer is ASCII
        // (`json.dumps` default `ensure_ascii=True`), so no stream-encoding question arises;
        // `sys.stdout` translates the `\n` to `\r\n` on Windows.
        let newline = if cfg!(windows) { "\r\n" } else { "\n" };
        let mut out = std::io::stdout().lock();
        write!(out, "{buffer}{newline}").and_then(|()| out.flush()).map_err(|e| WriteError {
            type_name: "OSError".to_owned(),
            message: e.to_string(),
        })
    }
}

struct ConfigState {
    writer: Arc<dyn Writer>,
    enable_runtime_checks: bool,
}

/// Python reference: ocptv/output/config.py:39 `Config` (module scoped `_config`).
static CONFIG: LazyLock<Mutex<ConfigState>> = LazyLock::new(|| {
    Mutex::new(ConfigState { writer: Arc::new(StdoutWriter::new()), enable_runtime_checks: true })
});

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `ocptv.output.config(*, writer=None, enable_runtime_checks=None)`: each argument that
/// is not `None` replaces the module configuration. A `TestRun` keeps the writer that
/// was configured when it was created.
pub fn config(writer: Option<Arc<dyn Writer>>, enable_runtime_checks: Option<bool>) {
    let mut cfg = lock(&CONFIG);
    if let Some(w) = writer {
        cfg.writer = w;
    }
    if let Some(enable) = enable_runtime_checks {
        cfg.enable_runtime_checks = enable;
    }
}

fn configured_writer() -> Arc<dyn Writer> {
    Arc::clone(&lock(&CONFIG).writer)
}

fn runtime_checks_enabled() -> bool {
    lock(&CONFIG).enable_runtime_checks
}

// ------------------------------------------------------------------------------- enums

macro_rules! py_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident = $value:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            /// The enum member's `.value` (what `format_enum` writes).
            #[must_use]
            pub const fn value(self) -> &'static str {
                match self {
                    $(Self::$variant => $value),+
                }
            }
        }
    };
}

py_enum! {
    /// Python reference: ocptv/output/objects.py:121 `LogSeverity`.
    LogSeverity { Info = "INFO", Debug = "DEBUG", Warning = "WARNING", Error = "ERROR", Fatal = "FATAL" }
}
py_enum! {
    /// Python reference: ocptv/output/objects.py:265 `DiagnosisType`.
    DiagnosisType { Pass = "PASS", Fail = "FAIL", Unknown = "UNKNOWN" }
}
py_enum! {
    /// Python reference: ocptv/output/objects.py:840 `TestStatus`.
    TestStatus { Complete = "COMPLETE", Error = "ERROR", Skip = "SKIP" }
}
py_enum! {
    /// Python reference: ocptv/output/objects.py:857 `TestResult`.
    TestResult { Pass = "PASS", Fail = "FAIL", NotApplicable = "NOT_APPLICABLE" }
}

// ------------------------------------------------------------------------------ errors

/// Which `ocptv.output.runtime_checks` exception class was raised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeCheckKind {
    /// `TypeCheckError(TypeError)`.
    Plain,
    /// `UnionCheckError(TypeCheckError)`.
    Union,
}

/// `TypeCheckError` / `UnionCheckError`; `Display` equals Python's `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct TypeCheckError {
    pub kind: TypeCheckKind,
    pub message: String,
}

/// Every exception the ported calls can raise. `Display` equals Python's `str(exc)`;
/// [`OcptvError::py_type_name`] equals `type(exc).__name__`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OcptvError {
    /// Runtime type check failure (`enable_runtime_checks=True`).
    #[error("{0}")]
    TypeCheck(TypeCheckError),
    /// `RuntimeError` raised by the serializer (`ocptv/output/emit.py`).
    #[error("{0}")]
    Runtime(String),
    /// `json.dumps` failure (`TypeError`/`ValueError`/`RecursionError`).
    #[error("{0}")]
    Json(EncodeError),
    /// The writer raised.
    #[error("{0}")]
    Write(WriteError),
    /// `datetime.fromtimestamp` rejected the timestamp (`ValueError`/`OverflowError`).
    #[error("{message}")]
    Timestamp { type_name: &'static str, message: String },
}

impl OcptvError {
    /// Python's `type(exc).__name__`.
    #[must_use]
    pub fn py_type_name(&self) -> &str {
        match self {
            Self::TypeCheck(TypeCheckError { kind: TypeCheckKind::Plain, .. }) => "TypeCheckError",
            Self::TypeCheck(TypeCheckError { kind: TypeCheckKind::Union, .. }) => "UnionCheckError",
            Self::Runtime(_) => "RuntimeError",
            Self::Json(EncodeError::Type(_)) => "TypeError",
            Self::Json(EncodeError::Value(_)) => "ValueError",
            Self::Json(EncodeError::Recursion) => "RecursionError",
            Self::Write(w) => &w.type_name,
            Self::Timestamp { type_name, .. } => type_name,
        }
    }
}

impl From<TypeCheckError> for OcptvError {
    fn from(e: TypeCheckError) -> Self {
        Self::TypeCheck(e)
    }
}

// ----------------------------------------------------------------------- argument values

/// A Python argument value. CPACT passes YAML-derived values (`scenario.get("test_name")`,
/// `scenario["test_id"]`) and executor messages whose type is not guaranteed to be `str`;
/// the runtime checks decide, exactly as in Python.
pub trait PyArg {
    fn into_py_value(self) -> PyValue;
}

impl PyArg for PyValue {
    fn into_py_value(self) -> PyValue {
        self
    }
}

impl PyArg for &PyValue {
    fn into_py_value(self) -> PyValue {
        self.clone()
    }
}

impl PyArg for &str {
    fn into_py_value(self) -> PyValue {
        PyValue::Str(self.to_owned())
    }
}

impl PyArg for String {
    fn into_py_value(self) -> PyValue {
        PyValue::Str(self)
    }
}

impl PyArg for &String {
    fn into_py_value(self) -> PyValue {
        PyValue::Str(self.clone())
    }
}

/// `None` is Python's `None`.
impl<T: PyArg> PyArg for Option<T> {
    fn into_py_value(self) -> PyValue {
        self.map_or(PyValue::None, PyArg::into_py_value)
    }
}

// ----------------------------------------------------------------------- runtime checks

/// Python reference: ocptv/output/runtime_checks.py:45 `ellipsis(value, max_length=64)`.
fn ellipsis(value: &PyValue) -> String {
    let s = py_fmt::str(value);
    match s.char_indices().nth(64) {
        Some((cut, _)) => format!("{}...", s.get(..cut).unwrap_or_default()),
        None => s,
    }
}

fn plain_check_message(value: &PyValue, expected: &str, trace: &str) -> String {
    // Python reference: ocptv/output/runtime_checks.py:64-69 (`TypeCheckError.__init__`).
    format!(
        "Cannot use type '{}'\n  Expected type '{expected}'\n  Path to offending field is '{trace}'",
        value.type_name()
    )
}

/// `_check_type_any(value, str, [trace])`.
fn check_str(value: &PyValue, trace: &str) -> Result<(), TypeCheckError> {
    if matches!(value, PyValue::Str(_)) {
        return Ok(());
    }
    Err(TypeCheckError { kind: TypeCheckKind::Plain, message: plain_check_message(value, "str", trace) })
}

/// `_check_type_any(value, ty.Optional[str], [trace])`: the `ty.Union` branch tries
/// `str`, then `NoneType`, and raises `UnionCheckError` listing both failures.
fn check_optional_str(value: &PyValue, trace: &str) -> Result<(), TypeCheckError> {
    if matches!(value, PyValue::Str(_) | PyValue::None) {
        return Ok(());
    }
    // Python reference: ocptv/output/runtime_checks.py:99-115 (`UnionCheckError.__init__`).
    let shown = ellipsis(value);
    let message = format!(
        "Cannot use type '{ty}' for field value\n  Expected type 'Union[(<class 'str'>, <class 'NoneType'>)]'\n  \
         Path to offending field is '{trace}'\n  Tried checks:\n  \
         Value '{shown}' did not match expected type 'str'\n  Path to field is '{trace}'\n  \
         Value '{shown}' did not match expected type 'NoneType'\n  Path to field is '{trace}'",
        ty = value.type_name()
    );
    Err(TypeCheckError { kind: TypeCheckKind::Union, message })
}

/// `check_field_types(obj)`: a no-op when runtime checks are disabled.
fn check_fields(checks: &[(&PyValue, &str, bool)]) -> Result<(), TypeCheckError> {
    if !runtime_checks_enabled() {
        return Ok(());
    }
    for &(value, trace, optional) in checks {
        if optional {
            check_optional_str(value, trace)?;
        } else {
            check_str(value, trace)?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------- low-level objects

/// `objects.SourceLocation` (spec object).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceLocationSpec {
    file: String,
    line: u32,
}

impl SourceLocationSpec {
    /// `get_caller_source()` (decision D3: the Rust caller's location).
    fn caller(loc: &Location<'_>) -> Self {
        Self { file: loc.file().to_owned(), line: loc.line() }
    }
}

/// `objects.DutInfo` as CPACT builds it: no platform/software/hardware infos, no metadata.
#[derive(Debug, Clone)]
struct DutInfoSpec {
    id: PyValue,
    name: PyValue,
}

impl DutInfoSpec {
    /// `DutInfo(...)` + `__post_init__` (ocptv/output/objects.py:429).
    fn new(id: PyValue, name: PyValue) -> Result<Self, TypeCheckError> {
        check_fields(&[(&id, "DutInfo.id", false), (&name, "DutInfo.name", true)])?;
        Ok(Self { id, name })
    }
}

#[derive(Debug, Clone)]
struct LogSpec {
    severity: LogSeverity,
    message: PyValue,
    source_location: SourceLocationSpec,
}

impl LogSpec {
    /// `Log(...)` + `__post_init__` (ocptv/output/objects.py:138).
    fn new(severity: LogSeverity, message: PyValue, loc: &Location<'_>) -> Result<Self, TypeCheckError> {
        check_fields(&[(&message, "Log.message", false)])?;
        Ok(Self { severity, message, source_location: SourceLocationSpec::caller(loc) })
    }
}

/// `RunStart` (ocptv/output/objects.py:806).
#[derive(Debug, Clone)]
struct RunStartSpec {
    name: PyValue,
    version: String,
    command_line: String,
    parameters: PyDict,
    dut_info: DutInfoSpec,
}

#[derive(Debug, Clone)]
enum RunImpl {
    Start(Box<RunStartSpec>),
    /// `RunEnd`.
    End { status: TestStatus, result: TestResult },
    Log(LogSpec),
}

#[derive(Debug, Clone)]
enum StepImpl {
    /// `StepStart`.
    Start { name: PyValue },
    /// `StepEnd`.
    End { status: TestStatus },
    /// `Diagnosis` (ocptv/output/objects.py:468); hardware info/subcomponent always `None`.
    Diagnosis { verdict: PyValue, diagnosis_type: DiagnosisType, message: PyValue, source_location: SourceLocationSpec },
    Log(LogSpec),
}

#[derive(Debug, Clone)]
enum RootImpl {
    SchemaVersion,
    Run(RunImpl),
    Step { id: String, artifact: StepImpl },
}

// ------------------------------------------------------------------------- serializer

fn key(k: &str) -> PyKey {
    PyKey::str(k)
}

/// `visit(value)` for a non-dataclass value (ocptv/output/emit.py:44).
fn visit(value: &PyValue) -> Result<PyValue, OcptvError> {
    match value {
        PyValue::List(items) | PyValue::Tuple(items) => Ok(PyValue::List(items.iter().map(visit).collect::<Result<_, _>>()?)),
        PyValue::Dict(d) => {
            let mut out = PyDict::with_capacity(d.len());
            for (k, v) in d {
                out.insert(k.clone(), visit(v)?);
            }
            Ok(PyValue::Dict(out))
        }
        PyValue::Str(_) | PyValue::Float(_) | PyValue::Int(_) | PyValue::BigInt(_) | PyValue::Bool(_) => Ok(value.clone()),
        PyValue::None | PyValue::Date(_) | PyValue::DateTime(_) => {
            // Python reference: ocptv/output/emit.py:92
            // `raise RuntimeError("dont know how to serialize {}", value)`; str() of a
            // two-argument exception is the repr of its args tuple.
            let args = PyValue::Tuple(vec![PyValue::Str("dont know how to serialize {}".to_owned()), value.clone()]);
            Err(OcptvError::Runtime(py_fmt::repr(&args)))
        }
    }
}

/// One dataclass field: a `None` value is skipped when the field is `Optional`, else
/// the serializer raises (reachable only with runtime checks disabled).
fn field(obj: &mut PyDict, name: &str, value: &PyValue, optional: bool) -> Result<(), OcptvError> {
    if matches!(value, PyValue::None) {
        if optional {
            return Ok(());
        }
        // Python reference: ocptv/output/emit.py:61
        return Err(OcptvError::Runtime("unacceptable none where not optional".to_owned()));
    }
    obj.insert(key(name), visit(value)?);
    Ok(())
}

fn str_value(s: &str) -> PyValue {
    PyValue::Str(s.to_owned())
}

fn source_location_value(loc: &SourceLocationSpec) -> PyValue {
    let mut obj = PyDict::new();
    obj.insert(key("file"), str_value(&loc.file));
    obj.insert(key("line"), PyValue::Int(i64::from(loc.line)));
    PyValue::Dict(obj)
}

fn log_value(log: &LogSpec) -> Result<PyValue, OcptvError> {
    let mut obj = PyDict::new();
    obj.insert(key("severity"), str_value(log.severity.value()));
    field(&mut obj, "message", &log.message, false)?;
    obj.insert(key("sourceLocation"), source_location_value(&log.source_location));
    Ok(PyValue::Dict(obj))
}

fn dut_info_value(dut: &DutInfoSpec) -> Result<PyValue, OcptvError> {
    let mut obj = PyDict::new();
    field(&mut obj, "dutInfoId", &dut.id, false)?;
    field(&mut obj, "name", &dut.name, true)?;
    obj.insert(key("platformInfos"), PyValue::List(Vec::new()));
    obj.insert(key("softwareInfos"), PyValue::List(Vec::new()));
    obj.insert(key("hardwareInfos"), PyValue::List(Vec::new()));
    Ok(PyValue::Dict(obj))
}

fn single(name: &str, value: PyValue) -> PyValue {
    let mut obj = PyDict::new();
    obj.insert(key(name), value);
    PyValue::Dict(obj)
}

fn run_value(artifact: &RunImpl) -> Result<PyValue, OcptvError> {
    Ok(match artifact {
        RunImpl::Start(start) => {
            let RunStartSpec { name, version, command_line, parameters, dut_info } = start.as_ref();
            let mut obj = PyDict::new();
            field(&mut obj, "name", name, false)?;
            obj.insert(key("version"), str_value(version));
            obj.insert(key("commandLine"), str_value(command_line));
            obj.insert(key("parameters"), visit(&PyValue::Dict(parameters.clone()))?);
            obj.insert(key("dutInfo"), dut_info_value(dut_info)?);
            single("testRunStart", PyValue::Dict(obj))
        }
        RunImpl::End { status, result } => {
            let mut obj = PyDict::new();
            obj.insert(key("status"), str_value(status.value()));
            obj.insert(key("result"), str_value(result.value()));
            single("testRunEnd", PyValue::Dict(obj))
        }
        RunImpl::Log(log) => single("log", log_value(log)?),
    })
}

fn step_value(id: &str, artifact: &StepImpl) -> Result<PyValue, OcptvError> {
    let mut obj = PyDict::new();
    obj.insert(key("testStepId"), str_value(id));
    match artifact {
        StepImpl::Start { name } => {
            let mut start = PyDict::new();
            field(&mut start, "name", name, false)?;
            obj.insert(key("testStepStart"), PyValue::Dict(start));
        }
        StepImpl::End { status } => {
            obj.insert(key("testStepEnd"), single("status", str_value(status.value())));
        }
        StepImpl::Diagnosis { verdict, diagnosis_type, message, source_location } => {
            let mut diag = PyDict::new();
            field(&mut diag, "verdict", verdict, false)?;
            diag.insert(key("type"), str_value(diagnosis_type.value()));
            field(&mut diag, "message", message, true)?;
            diag.insert(key("sourceLocation"), source_location_value(source_location));
            obj.insert(key("diagnosis"), PyValue::Dict(diag));
        }
        StepImpl::Log(log) => {
            obj.insert(key("log"), log_value(log)?);
        }
    }
    Ok(PyValue::Dict(obj))
}

/// `ArtifactEmitter._serialize(Root(impl, sequence_number, timestamp))`.
fn serialize(artifact: &RootImpl, sequence_number: u64, timestamp: f64) -> Result<String, OcptvError> {
    let mut root = PyDict::new();
    match artifact {
        RootImpl::SchemaVersion => {
            // Python reference: ocptv/output/objects.py:53 `OCPVersion.VERSION_2_0 = (2, 0)`.
            let mut version = PyDict::new();
            version.insert(key("major"), PyValue::Int(2));
            version.insert(key("minor"), PyValue::Int(0));
            root.insert(key("schemaVersion"), PyValue::Dict(version));
        }
        RootImpl::Run(run) => {
            root.insert(key("testRunArtifact"), run_value(run)?);
        }
        RootImpl::Step { id, artifact } => {
            root.insert(key("testStepArtifact"), step_value(id, artifact)?);
        }
    }
    let seq = i64::try_from(sequence_number).map_or_else(|_| PyValue::BigInt(sequence_number.to_string()), PyValue::Int);
    root.insert(key("sequenceNumber"), seq);
    root.insert(key("timestamp"), PyValue::Str(format_timestamp(timestamp)?));
    // Python reference: ocptv/output/emit.py:94 `json.dumps(visit(artifact))` (defaults).
    py_json::dumps(&PyValue::Dict(root), &DumpOptions::default()).map_err(OcptvError::Json)
}

// -------------------------------------------------------------------------- timestamps

/// `ocptv.formatter.format_timestamp(ts)` with the default `timezone.utc`:
/// `datetime.fromtimestamp(ts).astimezone(utc).isoformat()` with `+00:00` → `Z`.
/// Microseconds are rounded half-even (`_PyTime_ROUND_HALF_EVEN`) and omitted by
/// `isoformat` when zero.
///
/// # Errors
/// `ValueError` for NaN and `OverflowError` outside the `time_t` range, as Python raises.
pub fn format_timestamp(ts: f64) -> Result<String, OcptvError> {
    if ts.is_nan() {
        return Err(OcptvError::Timestamp { type_name: "ValueError", message: "Invalid value NaN (not a number)".to_owned() });
    }
    // `_PyTime_DoubleToDenominator(d, &sec, &us, 1e6, HALF_EVEN)`: modf + round + carry.
    let mut intpart = ts.trunc();
    let mut frac = round_half_even((ts - intpart) * 1e6);
    if frac >= 1e6 {
        frac -= 1e6;
        intpart += 1.0;
    } else if frac < 0.0 {
        frac += 1e6;
        intpart -= 1.0;
    }
    // `_PyTime_DoubleToTimet`: PY_TIME_T_MIN <= intpart < PY_TIME_T_MAX (64-bit time_t).
    // The bounds are compared as doubles, as in CPython.
    let in_range = (i64::MIN as f64) <= intpart && intpart < (i64::MAX as f64);
    if !in_range {
        return Err(OcptvError::Timestamp {
            type_name: "OverflowError",
            message: "timestamp out of range for platform time_t".to_owned(),
        });
    }
    #[expect(clippy::cast_possible_truncation, reason = "integral and range-checked above; exact")]
    let secs = intpart as i64;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "integral in [0, 1e6) after the carry above; exact")]
    let micros = frac as u32;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let mut out = format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}");
    if micros != 0 {
        out.push_str(&format!(".{micros:06}"));
    }
    out.push('Z');
    Ok(out)
}

// ----------------------------------------------------------------------------- emitter

/// `threading.Event`.
#[derive(Debug, Default)]
struct Event {
    flag: Mutex<bool>,
    cond: Condvar,
}

impl Event {
    fn set(&self) {
        *lock(&self.flag) = true;
        self.cond.notify_all();
    }

    fn wait(&self) {
        let mut flag = lock(&self.flag);
        while !*flag {
            flag = self.cond.wait(flag).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// `ocptv.output.emit.ArtifactEmitter`.
struct ArtifactEmitter {
    seq: Mutex<u64>,
    writer: Arc<dyn Writer>,
    version_emitted: Event,
}

impl ArtifactEmitter {
    fn new(writer: Arc<dyn Writer>) -> Self {
        Self { seq: Mutex::new(0), writer, version_emitted: Event::default() }
    }

    /// `emit(artifact)`. As in Python, the schema version line takes sequence number 0
    /// and every other emitter waits until it was written; if writing it raised, the
    /// event is never set and later emits block (unreachable with CPACT's writer, which
    /// swallows every exception).
    fn emit(&self, artifact: &RootImpl) -> Result<(), OcptvError> {
        let mut seq = self.next_seq_no();
        if seq == 0 {
            self.emit_version()?;
            seq = self.next_seq_no();
        }
        self.version_emitted.wait();
        let line = serialize(artifact, seq, time_time())?;
        self.writer.write(&line).map_err(OcptvError::Write)
    }

    fn emit_version(&self) -> Result<(), OcptvError> {
        let line = serialize(&RootImpl::SchemaVersion, 0, time_time())?;
        self.writer.write(&line).map_err(OcptvError::Write)?;
        self.version_emitted.set();
        Ok(())
    }

    fn next_seq_no(&self) -> u64 {
        let mut seq = lock(&self.seq);
        let current = *seq;
        *seq = current.saturating_add(1);
        current
    }
}

// --------------------------------------------------------------------------------- dut

/// `ocptv.output.Dut(id, name=None)`. CPACT never adds platform/software/hardware infos
/// or metadata, so `dutInfo` always carries three empty lists.
#[derive(Debug, Clone)]
pub struct Dut {
    id: PyValue,
    name: PyValue,
}

impl Dut {
    /// `tv.Dut(id=..., name=...)`; pass `None` (or `PyValue::None`) for no name.
    #[must_use]
    pub fn new(id: impl PyArg, name: impl PyArg) -> Self {
        Self { id: id.into_py_value(), name: name.into_py_value() }
    }

    /// `Dut.to_spec()`.
    fn to_spec(&self) -> Result<DutInfoSpec, TypeCheckError> {
        DutInfoSpec::new(self.id.clone(), self.name.clone())
    }
}

// ----------------------------------------------------------------------------- testrun

struct RunInner {
    name: PyValue,
    version: String,
    command_line: String,
    parameters: PyDict,
    emitter: Arc<ArtifactEmitter>,
    step_id: Mutex<u64>,
}

/// `ocptv.output.TestRun`. Cloning shares the same run (a Python reference); all methods
/// are thread safe.
#[derive(Clone)]
pub struct TestRun {
    inner: Arc<RunInner>,
}

impl fmt::Debug for TestRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestRun").field("name", &self.inner.name).field("version", &self.inner.version).finish_non_exhaustive()
    }
}

impl TestRun {
    /// `tv.TestRun(name, version, *, command_line=None)`. Without a command line the
    /// process arguments after the program are joined with spaces (`" ".join(sys.argv[1:])`).
    /// The currently configured writer is captured for the run's lifetime.
    #[must_use]
    pub fn new(name: impl PyArg, version: &str, command_line: Option<&str>) -> Self {
        let command_line = command_line.map_or_else(Self::get_cmdline, str::to_owned);
        Self {
            inner: Arc::new(RunInner {
                name: name.into_py_value(),
                version: version.to_owned(),
                command_line,
                parameters: PyDict::new(),
                emitter: Arc::new(ArtifactEmitter::new(configured_writer())),
                step_id: Mutex::new(0),
            }),
        }
    }

    /// `TestRun._get_cmdline()`: `" ".join(sys.argv[1:])` (`cpact_pyshim::py_sys::argv`).
    fn get_cmdline() -> String {
        cpact_pyshim::py_sys::argv().into_iter().skip(1).collect::<Vec<_>>().join(" ")
    }

    /// `run.start(dut=dut)`.
    ///
    /// # Errors
    /// `DutInfo` then `RunStart` runtime type checks; serializer/writer exceptions.
    pub fn start(&self, dut: &Dut) -> Result<(), OcptvError> {
        let dut_info = dut.to_spec()?;
        let run = &self.inner;
        // `RunStart.__post_init__`: name, version, command_line (str), parameters, dut_info
        // (already checked); only `name` can fail here.
        check_fields(&[(&run.name, "RunStart.name", false)])?;
        let start = RunImpl::Start(Box::new(RunStartSpec {
            name: run.name.clone(),
            version: run.version.clone(),
            command_line: run.command_line.clone(),
            parameters: run.parameters.clone(),
            dut_info,
        }));
        run.emitter.emit(&RootImpl::Run(start))
    }

    /// `run.end(status=..., result=...)`.
    ///
    /// # Errors
    /// Serializer/writer exceptions.
    pub fn end(&self, status: TestStatus, result: TestResult) -> Result<(), OcptvError> {
        self.inner.emitter.emit(&RootImpl::Run(RunImpl::End { status, result }))
    }

    /// `run.add_step(name)`: step ids are assigned in creation order from 0; the step is
    /// not started.
    #[must_use]
    pub fn add_step(&self, name: impl PyArg) -> TestStep {
        let step_id = {
            let mut next = lock(&self.inner.step_id);
            let id = *next;
            *next = id.saturating_add(1);
            id
        };
        TestStep {
            inner: Arc::new(StepInner {
                name: name.into_py_value(),
                id: step_id,
                idstr: step_id.to_string(),
                emitter: Arc::clone(&self.inner.emitter),
            }),
        }
    }

    /// `run.add_log(severity, message)` with `sourceLocation` = the caller (D3).
    ///
    /// # Errors
    /// `Log` runtime type check (`message` must be a `str`); serializer/writer exceptions.
    #[track_caller]
    pub fn add_log(&self, severity: LogSeverity, message: impl PyArg) -> Result<(), OcptvError> {
        let log = LogSpec::new(severity, message.into_py_value(), Location::caller())?;
        self.inner.emitter.emit(&RootImpl::Run(RunImpl::Log(log)))
    }

    /// `run.name`.
    #[must_use]
    pub fn name(&self) -> &PyValue {
        &self.inner.name
    }

    /// `run.version`.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.inner.version
    }

    /// `run.command_line`.
    #[must_use]
    pub fn command_line(&self) -> &str {
        &self.inner.command_line
    }

    /// `run.parameters` (always `{}` in CPACT).
    #[must_use]
    pub fn parameters(&self) -> &PyDict {
        &self.inner.parameters
    }
}

// ---------------------------------------------------------------------------- teststep

struct StepInner {
    name: PyValue,
    id: u64,
    idstr: String,
    emitter: Arc<ArtifactEmitter>,
}

/// `ocptv.output.TestStep`, created by [`TestRun::add_step`]. Cloning shares the same
/// step (a Python reference, same [`TestStep::py_repr`] address); all methods are thread safe.
#[derive(Clone)]
pub struct TestStep {
    inner: Arc<StepInner>,
}

impl fmt::Debug for TestStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestStep").field("name", &self.inner.name).field("id", &self.inner.id).finish_non_exhaustive()
    }
}

/// `str(step)` / `repr(step)`.
impl fmt::Display for TestStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.py_repr())
    }
}

impl TestStep {
    /// `step.start()`.
    ///
    /// # Errors
    /// `StepStart` runtime type check (`name` must be a `str`); serializer/writer exceptions.
    pub fn start(&self) -> Result<(), OcptvError> {
        check_fields(&[(&self.inner.name, "StepStart.name", false)])?;
        self.emit(StepImpl::Start { name: self.inner.name.clone() })
    }

    /// `step.end(status=...)`.
    ///
    /// # Errors
    /// Serializer/writer exceptions.
    pub fn end(&self, status: TestStatus) -> Result<(), OcptvError> {
        self.emit(StepImpl::End { status })
    }

    /// `with step.scope(): body`. Emits the start, runs `body`, and on success emits the
    /// end with `COMPLETE`. An error from `body` propagates without an end artifact (Python
    /// passes every exception other than `TestStepError` through; CPACT never raises
    /// `TestStepError`). A `break` inside the Python `with` block is a normal exit.
    ///
    /// # Errors
    /// The start/end errors (converted) or the body's error.
    pub fn scope<T, E: From<OcptvError>>(&self, body: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        self.start()?;
        let value = body()?;
        self.end(TestStatus::Complete)?;
        Ok(value)
    }

    /// `step.add_diagnosis(diagnosis_type, *, verdict, message=None)` with
    /// `sourceLocation` = the caller (D3).
    ///
    /// # Errors
    /// `Diagnosis` runtime type checks (`verdict`: `str`, `message`: `Optional[str]`);
    /// serializer/writer exceptions.
    #[track_caller]
    pub fn add_diagnosis(&self, diagnosis_type: DiagnosisType, verdict: impl PyArg, message: impl PyArg) -> Result<(), OcptvError> {
        let loc = Location::caller();
        let verdict = verdict.into_py_value();
        let message = message.into_py_value();
        check_fields(&[(&verdict, "Diagnosis.verdict", false), (&message, "Diagnosis.message", true)])?;
        self.emit(StepImpl::Diagnosis { verdict, diagnosis_type, message, source_location: SourceLocationSpec::caller(loc) })
    }

    /// `step.add_log(severity, message)` with `sourceLocation` = the caller (D3).
    ///
    /// # Errors
    /// `Log` runtime type check (`message` must be a `str`); serializer/writer exceptions.
    #[track_caller]
    pub fn add_log(&self, severity: LogSeverity, message: impl PyArg) -> Result<(), OcptvError> {
        let log = LogSpec::new(severity, message.into_py_value(), Location::caller())?;
        self.emit(StepImpl::Log(log))
    }

    fn emit(&self, artifact: StepImpl) -> Result<(), OcptvError> {
        self.inner.emitter.emit(&RootImpl::Step { id: self.inner.idstr.clone(), artifact })
    }

    /// `step.name`.
    #[must_use]
    pub fn name(&self) -> &PyValue {
        &self.inner.name
    }

    /// `step.id`.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// `repr(step)` (decision D4): `<ocptv.output.step.TestStep object at 0x...>` with
    /// this step's address in CPython's `%p` form (16 upper-case hex digits on Windows,
    /// `0x` + lower-case hex elsewhere). Stable across clones and moves.
    #[must_use]
    pub fn py_repr(&self) -> String {
        let addr = Arc::as_ptr(&self.inner).addr();
        let shown = if cfg!(windows) { format!("0x{addr:016X}") } else { format!("{addr:#x}") };
        format!("<ocptv.output.step.TestStep object at {shown}>")
    }

    /// `str(AttributeError)` for a missing attribute, e.g. `step.add_warning(...)`
    /// (cpact/executor/command_executor.py:297): `'TestStep' object has no attribute 'add_warning'`.
    #[must_use]
    pub fn attribute_error(attr: &str) -> String {
        format!("'TestStep' object has no attribute '{attr}'")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsis_cuts_at_64_code_points() {
        assert_eq!(ellipsis(&PyValue::Str("é".repeat(64))), "é".repeat(64));
        assert_eq!(ellipsis(&PyValue::Str("é".repeat(65))), format!("{}...", "é".repeat(64)));
        assert_eq!(ellipsis(&PyValue::Int(5)), "5");
    }

    #[test]
    fn timestamp_edges() {
        assert_eq!(format_timestamp(1_700_000_000.0).unwrap(), "2023-11-14T22:13:20Z");
        assert_eq!(format_timestamp(1_700_000_000.5).unwrap(), "2023-11-14T22:13:20.500000Z");
        assert_eq!(format_timestamp(f64::NAN).unwrap_err().py_type_name(), "ValueError");
        assert_eq!(format_timestamp(1e300).unwrap_err().py_type_name(), "OverflowError");
    }

    #[test]
    fn half_even() {
        assert!((round_half_even(0.5) - 0.0).abs() < f64::EPSILON);
        assert!((round_half_even(1.5) - 2.0).abs() < f64::EPSILON);
        assert!((round_half_even(2.5) - 2.0).abs() < f64::EPSILON);
        assert!((round_half_even(2.4) - 2.0).abs() < f64::EPSILON);
    }
}
