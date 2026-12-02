// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Python source: `main.py` (the launcher `python main.py ...` runs).
//!
//! ```python
//! from cpact.main import main
//! from cpact.utils.custom_exception_handler import CustomExceptionHandler
//!
//! if __name__ == "__main__":
//!     try:
//!         main()
//!         sys.exit(0)
//!     except Exception as e:
//!         CustomExceptionHandler.print_exception(e)
//!         sys.exit(1)
//! ```
//!
//! [`run`] returns the process exit status after interpreter finalization
//! (`py_sys::finalize`: `atexit` callbacks, then the standard-stream flush).

use cpact_pyshim::py_exception::PyException;
use cpact_pyshim::py_logging;
use cpact_pyshim::py_sys;
use cpact_utils::custom_exception_handler::CustomExceptionHandler;

use crate::cli::{self, MainExit};

/// `sys.argv[0]` as Python sees it for `python main.py ...`.
pub const SCRIPT_NAME: &str = "main.py";

/// The import-time effects of `from cpact.main import main` (D1 stream order): `logging`,
/// then `colorlog` (its `escape_codes` runs `colorama.init(strip=False)` on Windows), then
/// `cpact.utils.logger_utils`, then `cpact.result_builder` (`colorama.init(autoreset=True)`).
///
/// # Errors
/// What `colorama.init` raises in `result_builder` (an exception at import time).
pub fn import() -> Result<(), PyException> {
    py_logging::import();
    cpact_pylibs::colorlog::import();
    cpact_utils::logger_utils::import();
    cpact_results::result_builder::import()
}

/// `<root>/spec/input/score_weights.json` with `<root>` resolved as `Path.resolve()`
/// resolves it (symlinks/junctions, long names; the unresolved root if that fails).
#[must_use]
pub fn default_score_weights_path(root: &str) -> String {
    let resolved = cpact_pyshim::py_os_path::realpath(root).unwrap_or_else(|_| root.to_owned());
    cpact_pyshim::py_os_path::join(&resolved, &["spec", "input", "score_weights.json"])
}

/// `python main.py <args>`: returns the process exit status.
#[must_use]
pub fn run() -> i32 {
    // sys.argv as Python sees it: the script name, then the arguments.
    let mut argv = vec![SCRIPT_NAME.to_owned()];
    argv.extend(py_sys::argv().into_iter().skip(1));
    py_sys::set_argv(Some(argv));
    // `os.lstat` link classification (junctions are not links) for realpath/islink/walk.
    cpact_connections::reparse::register();
    // `__file__` of the cpact package (see `cli::resolve_package_root`).
    let root = cli::resolve_package_root();
    cpact_schema::utils::schema_utils::set_package_root(&root);
    // `score_manager._DEFAULT_CONFIG_PATH = Path(__file__).resolve().parent.parent.parent /
    // "spec/input/score_weights.json"`: the same package root (D13).
    // Python reference: cpact/scoring/score_manager.py:83-84
    cpact_scoring::score_manager::set_default_config_path(&default_score_weights_path(&root));

    if let Err(exc) = import() {
        // Raised by the import, outside main.py's try: the default excepthook reports it.
        py_sys::excepthook(&exc);
        return py_sys::finalize(1);
    }

    let status = match cli::main() {
        // sys.exit(0)
        Ok(()) => 0,
        // SystemExit is not an Exception: it passes main.py's handler.
        Err(MainExit::SystemExit(status)) => status,
        Err(MainExit::Exception(exc)) => {
            if let Err(handler_exc) = CustomExceptionHandler::print_exception(&exc) {
                // An exception inside the except block propagates (with the original as
                // its context) to the default excepthook.
                py_sys::excepthook(&handler_exc.with_context(exc));
            }
            1
        }
    };
    py_sys::finalize(status)
}
