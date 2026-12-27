# memcage

Zero-daemon execution sandbox and memory-pressure supervisor for Apple Silicon
Macs, designed around machines with 16 GB of RAM.

`memcage` runs builds and command-line tools inside a sandbox with an enforced
memory budget, so that a runaway process is stopped before it freezes the
machine. It is meant to replace a permanently running container VM for local
development work.

> **Status:** scaffold. The workspace compiles and the platform-independent
> logic is tested, but every CLI subcommand still prints `not yet implemented`.

## Design goals

- **No daemon.** Nothing runs, and no memory is reserved, while no command is
  being supervised.
- **Measured limits.** Budgets are compared with physical footprint, the number
  Activity Monitor reports as "Memory", rather than resident size.
- **No orphans.** Each command runs in its own process group, tracked by a
  persisted lease that is cleaned up even after a crash.
- **Pay for isolation only when needed.** Native processes by default, a
  microVM when a separate kernel is required.
- **One copy of each build cache**, shared by all sandboxes under a disk cap.

## Architecture

| Tier | Mechanism | Intended for |
| --- | --- | --- |
| 0 | macOS Seatbelt policy on a native process | Everyday builds and tools |
| 1 | `libkrun` microVM on `Hypervisor.framework` | Linux binaries and stronger isolation |

A watchdog covers both tiers. It samples `ri_phys_footprint` through the
`proc_pid_rusage` interface and follows the kernel's VM pressure level, then
notifies at the soft limit and terminates the process group at the hard limit.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for details.

## Workspace

| Crate | Responsibility |
| --- | --- |
| [`memcage-core`](crates/memcage-core) | Shared types, traits, errors, and budget math |
| [`memcage-lease`](crates/memcage-lease) | Process groups, lease lifecycle and storage, idle reaping, orphan sweep |
| [`memcage-watchdog`](crates/memcage-watchdog) | Physical footprint and VM pressure monitoring |
| [`memcage-seatbelt`](crates/memcage-seatbelt) | Tier 0 policy compiler and Seatbelt wrapper |
| [`memcage-microvm`](crates/memcage-microvm) | Tier 1 microVM backend and APFS copy-on-write workspaces |
| [`memcage-cache`](crates/memcage-cache) | Shared `cargo`, `uv`, and `pnpm` caches with LRU eviction |
| [`memcage-cli`](crates/memcage-cli) | The `memcage` binary: `run`, `cap`, `ps`, `gc` |

## Development

Requires Rust 1.89 or newer. The workspace also builds and tests on Linux, where
macOS-only operations return `MemcageError::UnsupportedPlatform`.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

Licensed under either the [Apache License 2.0](LICENSE) or the
[MIT license](LICENSE-MIT), at your option.
