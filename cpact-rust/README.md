# cpact-rust — CPACT in Rust

A Rust port of CPACT (Cloud Processor Accessibility Compliance Tool) that reproduces the
Python tool's observable behaviour — stdout, stderr, exit status and files written — and
builds as one self-contained binary per platform.

## Layout

| Path | Contents |
|---|---|
| `crates/cpact-pyshim` | Python semantics: values, `repr`/`str`, `re`, YAML loaders, `json`, `logging`, Unicode tables, OS/path helpers |
| `crates/cpact-pylibs` | Ports of the third-party libraries CPACT uses (jsonschema, tabulate, rich, colorama, colorlog, ocptv) |
| `crates/cpact-utils` | Logging, path/regex guards, redaction and other utilities |
| `crates/cpact-scoring` | Scoring |
| `crates/cpact-results` | Result building |
| `crates/cpact-schema` | Schema validation |
| `crates/cpact-engine` | Scenario orchestration, step executors, analysis and expression evaluation |
| `crates/cpact-connections` | SSH, Redfish, tunnel, Docker and local-process connections (the only crate allowed `unsafe`) |
| `crates/cpact-cli` | The `cpact` binary (CLI surface, discovery, validation) |

## Build and run

Requires stable Rust (edition 2024, `rust-version` 1.89 or newer).

```bash
cd cpact-rust
cargo build -p cpact-cli                 # target/debug/cpact(.exe)
cargo run -p cpact-cli -- --help
cargo clippy --workspace --all-targets   # must report zero warnings
```

`cpact` takes the same arguments as `python main.py`. It needs the CPACT `spec/` folder
(schemas, `score_weights.json`): it uses `spec/` next to the executable when present,
otherwise the working directory. Run it from the repository root, for example:

```bash
cpact-rust/target/debug/cpact --schema_check scenario sample_workspace/0.8/sample_diagnostic_recipes/diag_sample_log_regex_5.yaml
```

## Connection configuration

Connections and credentials come from the JSON file given with `--conn_config`, in the
same format as the Python tool. SSH is password-only and unknown host keys are rejected:
add the host key to `~/.ssh/known_hosts` or to the section's `*_known_hosts_file`.
Keep configuration files that hold credentials outside the repository and never commit them.

## Contributor rules

- Output must match the Python tool; any intended difference must be documented.
- Shipped code is panic-free (deny lints in `Cargo.toml`); `unsafe` only in
  `cpact-connections`, with `#[expect(unsafe_code)]` and a `// SAFETY:` comment.
- Never copy credentials, hostnames or other lab details into test data or reports.
