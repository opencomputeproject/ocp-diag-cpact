// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `cpact/schema_checker/models/validation_request.py`.

use cpact_pyshim::value::PyValue;

/// A `ValidationRequest.source`: `str | Path | dict[str, Any] | list[...]`.
///
/// The validator accepts only `str` and `Path` items; any other object raises
/// `TypeError(f"Unsupported source type: {type(source)}")`.
#[derive(Debug, Clone, PartialEq)]
pub enum ValidationSource {
    /// A `str` path.
    Str(String),
    /// A `pathlib.Path` built from this string (`Path(s)`); `str(source)` is `pathlib`'s
    /// normalised form.
    Path(String),
    /// Any other Python object (a `dict`, ...).
    Value(PyValue),
    /// A `list` of sources.
    List(Vec<ValidationSource>),
}

impl ValidationSource {
    /// `type(source)` as `repr()` prints it (`<class 'dict'>`).
    #[must_use]
    pub fn class_repr(&self) -> String {
        let name = match self {
            Self::Str(_) => "str",
            Self::Path(_) => {
                if cfg!(windows) {
                    "pathlib.WindowsPath"
                } else {
                    "pathlib.PosixPath"
                }
            }
            Self::Value(v) => v.type_name(),
            Self::List(_) => "list",
        };
        format!("<class '{name}'>")
    }
}

/// `ValidationRequest`: the input of a schema validation.
// Python reference: cpact/schema_checker/models/validation_request.py:50
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationRequest {
    /// The file(s) to validate.
    pub source: ValidationSource,
    /// `"config"` or `"scenario"`.
    pub schema_type: String,
    /// `schema_file: str | None = None`: an explicit schema definition file.
    pub schema_file: Option<String>,
}

impl ValidationRequest {
    /// `ValidationRequest(source=..., schema_type=..., schema_file=...)`.
    #[must_use]
    pub fn new(source: ValidationSource, schema_type: &str, schema_file: Option<String>) -> Self {
        Self { source, schema_type: schema_type.to_owned(), schema_file }
    }
}
