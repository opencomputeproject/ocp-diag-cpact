// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `cpact` executable: the full-cutover replacement for `python main.py`.
//!
//! Python sources: `main.py`, `cpact/main.py`, `cpact/connection_checks.py`,
//! `cpact/recipe_validation.py`, `cpact/test_discovery.py`, `cpact/versions.py`
//! (library crate `cpact_cli`; the launcher is [`cpact_cli::launcher::run`]).

use std::process::ExitCode;

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|info| {
        // Python printed a traceback to stderr for an uncaught exception. A panic is a
        // port bug (the backstop below maps it to exit 1); the hook writes to the raw
        // stderr because `py_sys`'s stream lock may be held by the panicking thread.
        log::error!("internal error: {info}");
        eprintln!("internal error: {info}");
    }));
    // The program runs on a thread with a stack large enough for Python-depth nesting
    // (cpact_pyshim::MIN_STACK_BYTES); `join` doubles as the panic backstop
    // (panic-freedom.md §6).
    let worker = std::thread::Builder::new()
        .name("cpact-main".to_owned())
        .stack_size(cpact_pyshim::MIN_STACK_BYTES)
        .spawn(cpact_cli::launcher::run);
    match worker.map(std::thread::JoinHandle::join) {
        Ok(Ok(status)) => exit_code(status),
        Ok(Err(_panic)) => {
            log::logger().flush();
            ExitCode::from(1)
        }
        Err(spawn) => {
            eprintln!("internal error: cannot start the main thread: {spawn}");
            ExitCode::from(1)
        }
    }
}

/// The process exit status. CPACT exits with 0, 1, 2 or 120; anything else keeps the
/// low 8 bits as a POSIX `exit()` does.
fn exit_code(status: i32) -> ExitCode {
    ExitCode::from(u8::try_from(status & 0xff).unwrap_or(1))
}
