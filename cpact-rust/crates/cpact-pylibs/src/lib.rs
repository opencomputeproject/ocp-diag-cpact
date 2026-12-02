// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Ports of the third-party Python libraries whose behaviour reaches CPACT's output.
//! Each module mirrors exactly the subset CPACT uses, with the library's own text.

pub mod ocptv;
pub mod colorlog;
pub mod colorama;
pub mod tabulate;
pub mod rich;
pub mod jsonschema;
