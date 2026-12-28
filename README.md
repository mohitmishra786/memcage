# memcage

Zero-daemon execution sandbox and memory-pressure supervisor for Apple Silicon
Macs, designed around machines with 16 GB of RAM.

`memcage` runs builds and command-line tools inside a sandbox with an enforced
memory budget, so that a runaway process is stopped before it freezes the
machine. It is meant to replace a permanently running container VM for local
development work.

> **Status:** early. Tier 0, the watchdog, the leases, and the caches are tested on
> macOS 15 and 26. Tier 1 (`run --sandbox`) was verified by hand with a real
> virtual machine on Apple Silicon with `msb` 0.8.7. CI runners have no nested
> virtualization, so CI tests it against a stand-in for `msb`.

## Usage

```sh
# Run in a sandbox. The command can write to the current directory, the shared
# caches, and temporary files. The rest of the home directory is hidden, and
# there is no network.
memcage run -- make

# Loopback for tests, a hard limit of 4 GB, and a toolchain in the home directory.
memcage run --profile build --mem 4g \
    --allow-read ~/.rustup --allow-read ~/.cargo -- cargo test --offline

# Work on a throwaway copy-on-write clone of the current directory.
memcage run --clone -- ./risky-script.sh

# Run in a Linux virtual machine. Needs microsandbox.
memcage run --sandbox --image alpine --mem 2g -- uname -a

# Only limit memory, without a sandbox.
memcage cap --mem 2g -- ./build.sh

# List leases, raise the limit of one, and terminate it.
memcage ps
memcage cap --lease 0123456789ab --mem 6g
memcage kill 0123456789ab

# Save defaults for later commands.
memcage cap --save-defaults --profile 16g --mem 6g --idle-ttl 10m

# Clean up after crashes and trim the shared caches.
memcage gc --dry-run
memcage gc --max-bytes 5g
```

`memcage run --help` lists every option. Things worth knowing:

- A command that uses no CPU time for 30 minutes is terminated. Use
  `--idle-ttl 0` for servers that wait for connections.
- With `--net localhost`, a server that listens on `0.0.0.0` is reachable from
  other machines. macOS has no rule that prevents this; `--net deny` refuses all
  servers. See [Tier 0](docs/ARCHITECTURE.md#tier-0-seatbelt).
- `git` stops if it finds a `~/.gitconfig` that it cannot read. Pass
  `--allow-read ~/.gitconfig` to commands that use it.
- `~/.ssh`, `~/.aws`, `~/.gnupg`, and `~/Library/Keychains` stay hidden, whatever
  is allowed. Other secrets, such as `~/.cargo/credentials.toml`, are visible if a
  directory that contains them is allowed.
- State is in `~/.local/state/memcage` and caches are in `~/.cache/memcage`. Set
  `MEMCAGE_STATE_DIR` and `MEMCAGE_CACHE_DIR` to move them.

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
| 1 | `libkrun` microVM on `Hypervisor.framework`, run by `msb` | Linux binaries and stronger isolation |

A watchdog covers both tiers. It samples `ri_phys_footprint` through the
`proc_pid_rusage` interface and follows the kernel's VM pressure level, then
notifies at the soft limit and terminates the process group at the hard limit.
Memory is sampled every 100 ms, so a fast allocation can briefly exceed the limit.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for details.

## Workspace

| Crate | Responsibility |
| --- | --- |
| [`memcage-core`](crates/memcage-core) | Shared types, traits, errors, and budget math |
| [`memcage-lease`](crates/memcage-lease) | Process groups, their pipes and terminals, lease lifecycle and storage, orphan sweep |
| [`memcage-watchdog`](crates/memcage-watchdog) | Physical footprint and VM pressure monitoring, limits, idle TTL, notifications |
| [`memcage-seatbelt`](crates/memcage-seatbelt) | Tier 0 policy compiler, Seatbelt wrapper, and launcher for multi-threaded programs |
| [`memcage-microvm`](crates/memcage-microvm) | Tier 1 microVM backend and APFS copy-on-write workspaces |
| [`memcage-cache`](crates/memcage-cache) | Shared Cargo, `sccache`, `uv`, and `pnpm` caches with LRU eviction |
| [`memcage-cli`](crates/memcage-cli) | The `memcage` binary: `run`, `cap`, `ps`, `kill`, `gc` |

The crates can be used as libraries. A program with several threads, such as one
with an asynchronous runtime, starts confined commands with
`memcage_seatbelt::launcher`; its documentation has a complete example.

## Development

Requires Rust 1.89 or newer. The workspace also builds and tests on Linux, where
macOS-only operations return `MemcageError::UnsupportedPlatform`.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
scripts/clippy-macos.sh   # on Linux: lints the macOS code paths
```

Tests of the kernel interfaces only run on macOS. To run them by themselves:

```sh
cargo test -p memcage-lease --test teardown             # process groups, orphans
cargo test -p memcage-lease --test stdio                # pipes, pseudo-terminals
cargo test -p memcage-seatbelt --test enforcement       # Seatbelt enforcement
cargo test -p memcage-seatbelt --test launcher          # confined launches
cargo test -p memcage-watchdog --test live_footprint    # ri_phys_footprint
cargo test -p memcage-microvm workspace                 # clonefile on APFS
cargo test -p memcage-cli --test cli                    # the binary, end to end
```

CI runs all of these on `macos-26` and `macos-15`. Its runners have no nested
virtualization, so booting a real virtual machine is the one test to do by hand,
on Apple Silicon with microsandbox installed. It last passed with `msb` 0.8.7:

```sh
cargo build --release
target/release/memcage run --sandbox --image alpine --mem 1g -- \
    sh -c 'uname -sm; grep MemTotal /proc/meminfo; echo ok > from-guest'
cat from-guest && rm from-guest    # prints "ok"
target/release/memcage ps          # lists nothing
```

## License

Licensed under either the [Apache License 2.0](LICENSE) or the
[MIT license](LICENSE-MIT), at your option.
