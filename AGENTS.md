# Contributor rules

`memcage` is a general-purpose macOS execution sandbox and memory-pressure
supervisor written in Rust. See `docs/ARCHITECTURE.md` for the design.

## Zero-AI boundary

`memcage` is pure systems software. Code, comments, identifiers, documentation,
CLI output, and tests must never mention LLMs, AI models or vendors, agents, MCP,
prompts, or browsers, and must not contain features specific to them. Describe
workloads generically: "command", "process", "build", "tool". Only this file and
`CLAUDE.md` may name these terms, in order to state the rule.

Commits, pull requests, and files must carry no AI attribution: no
`Co-Authored-By` trailers, "Generated with" lines, or bot credits.

## Platform gating

- Put every macOS-only API (`proc_pid_rusage`, `kern.memorystatus_*`, Seatbelt,
  `clonefile`, `Hypervisor.framework`) behind `#[cfg(target_os = "macos")]`.
- Pair each one with a `#[cfg(not(target_os = "macos"))]` stub of the same
  signature that returns `Err(MemcageError::UnsupportedPlatform)`.
- Keep pure logic (policy compilation, budget math, lease transitions, eviction
  planning) ungated, separate from system calls, and unit tested.
- `cargo test --workspace` must pass on both Linux and macOS.

## 16 GB RAM discipline

- Assume a 16 GB machine that is already under memory pressure.
- No background daemon, and no memory reserved while idle.
- Bound every buffer, queue, and cache; stream instead of loading whole files.
- Justify each new dependency. Do not add native C/C++ crates such as `libkrun`
  before the work that needs them.

## Verification

Run all of these before committing. They must finish without warnings.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
```

From Linux, also lint the macOS code paths. The script supplies a stand-in C
compiler, because the bundled SQLite source otherwise needs the macOS SDK.

```sh
rustup target add aarch64-apple-darwin
scripts/clippy-macos.sh
```

Tests marked `#[cfg(target_os = "macos")]` run in CI on `macos-26` and
`macos-15`, for pull requests and for pushes to `main` and `feat/**`.

## Compatibility

Dependents import the types of `memcage-core`. Do not add fields, variants, or
required trait methods to them; `crates/memcage-core/tests/public_api.rs` must
keep compiling unchanged. New options belong in new types.
