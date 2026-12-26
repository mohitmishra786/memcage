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

From Linux, also check the macOS code paths:

```sh
rustup target add aarch64-apple-darwin
cargo clippy --workspace --all-targets --target aarch64-apple-darwin -- -D warnings
```
