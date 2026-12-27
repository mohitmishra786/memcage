# Architecture

`memcage` runs a command in a sandbox, supervises its memory use, and cleans up
after it. This document describes the target design. Most of the system-facing
parts are currently stubs; the crate documentation states what exists.

## Crate dependencies

```text
memcage-cli
├── memcage-watchdog ── memcage-lease ── memcage-core
├── memcage-lease ───── memcage-core
├── memcage-seatbelt ── memcage-core
├── memcage-microvm ─── memcage-core
└── memcage-cache ───── memcage-core
```

`memcage-core` holds shared types and performs no I/O. The two sandbox tiers do
not depend on each other, on leases, or on the watchdog; the CLI composes them.

## Lifecycle of a command

1. The CLI builds a `SandboxSpec`: tier, command, paths, and `MemoryBudget`.
2. The budget is validated against the machine's physical memory.
3. The selected tier starts the command in a new process group.
4. A lease recording the process group is persisted.
5. The watchdog samples the group until it exits or reaches a limit.
6. The process group is terminated if still running, and the lease released.

## Tier 0: Seatbelt

A `SandboxSpec` is compiled to a deny-by-default Seatbelt policy. The last
matching rule decides, so a policy goes from general to specific:

1. Deny everything, then grant what every program needs: system trees, terminals,
   and a short list of system services.
2. Deny the home directory.
3. Grant the listed trees. When two are nested, the inner one decides.
4. Deny `~/.ssh`, `~/.aws`, `~/.gnupg`, and `~/Library/Keychains`. Nothing can
   override this step, not even a grant of the whole home directory.

| Profile | Default network | Temporary files |
| --- | --- | --- |
| `workspace` | none | `/private/tmp` and `$TMPDIR` |
| `build` | loopback | `/private/tmp` and `$TMPDIR` |
| `gui-tier4` | loopback | a private directory, deleted afterwards |

**Limit of the loopback mode.** Outgoing connections, and datagrams in both
directions, cannot leave the machine. TCP listeners are different. A policy can
name only `*` and `localhost` as hosts, `localhost` matches every address of the
machine when it describes the local end, and the kernel checks a listener in
`listen` but not in `accept`. A sandboxed server that listens on `0.0.0.0`, `::`,
or a LAN address is therefore reachable from other machines, exactly as without
a sandbox. This was measured on macOS 15.8 and 26.7 with a peer behind a `utun`
interface: it completed the handshake and exchanged data with a `0.0.0.0`
listener, but got a reset from a `127.0.0.1` listener. Every variant of the rules
either left this open or also refused listeners on `127.0.0.1`. Use the network
mode `deny`, which refuses all listeners, for commands that are not trusted to
choose their address; the macOS application firewall is a second line of defence.

Policy compilation is pure string generation and is tested on every platform.
Paths are escaped, and relative or malformed paths are rejected, so that a path
can never inject policy rules. Seatbelt matches resolved paths, so symlinks are
resolved first, and `/var`, `/tmp`, and `/etc` are rewritten to `/private`.

`sandbox_init` allocates memory, which is not allowed between `fork` and `exec`
in a process with several threads. The CLI therefore starts itself again as a
small single-threaded helper that applies the policy and then executes the
command. Every descendant inherits the policy, and none can remove it.

Tier 0 adds no memory overhead, but the command shares the host kernel.

## Tier 1: microVMs

Commands that need a Linux userland or a separate kernel run in a microVM using
`libkrun`, embedded as a library on top of `Hypervisor.framework`. The VM lives
only as long as the command.

Workspaces are created with APFS `clonefile`, which makes a copy-on-write clone
that uses no additional space until files are modified.

`libkrun` is not linked yet. The `MicroVmBackend` trait marks where it goes.

## Leases

A lease ties a process group to a budget and a persisted record.

- **Process groups.** `setpgid` puts a command and its descendants in one group,
  so one signal reaches all of them. A process that moves to another group is
  still followed through its parent and start time. A process that moves *and*
  loses its parent between two samples of the process table is missed, because
  macOS offers unprivileged programs nothing that closes this window.
- **Termination.** `SIGTERM`, a grace period of 100 ms unless configured, then
  `SIGKILL`. With the default, no process is left after 200 ms.
- **RAII ownership.** The supervising process owns the lease, and dropping it
  terminates the group. The group leader is not reaped before the group is gone,
  so that the group ID cannot be reused in between.
- **Persistence.** Destructors do not run after `SIGKILL` or a power loss, so
  leases are also recorded in SQLite, in a directory only its owner can read.
  Each start sweeps records whose supervisor is gone. Process IDs are reused, so
  the sweep signals a group only when the boot matches and a recorded member is
  still alive with the same start time. Other groups are reported, not signalled.
- **Idle TTL.** A lease is idle while its processes use no CPU time at all. After
  its TTL it is reaped.

```text
Active ⇄ Idle
   │       │
   └───┬───┘
       ▼
    Reaping ──▶ Released
```

A group that exits by itself goes directly from `Active` or `Idle` to `Released`.

## Watchdog

The watchdog combines two signals:

- **Physical footprint.** `ri_phys_footprint` from `proc_pid_rusage` includes
  compressed and swapped memory, which resident size leaves out. That matters on
  a machine under pressure, where resident size can shrink as real use grows.
- **VM pressure.** `kern.memorystatus_vm_pressure_level` reports the state of the
  whole system as normal, warning, or critical.

The supervisor samples both every 100 ms, in the process that started the
command. The footprint is summed over every process of the lease.

| Condition | Response |
| --- | --- |
| Footprint reaches the soft limit | `WatchdogCallback::on_soft_limit` |
| Footprint reaches the hard limit | `on_hard_limit`, then terminate the group, or suspend it if configured |
| System pressure changes | `WatchdogCallback::on_pressure` |
| System pressure becomes critical | Nothing further, or suspend or terminate the group if configured |

- **Hysteresis.** A limit counts as left once the footprint is 5 % below it, and
  soft-limit notices are at least 30 s apart. Rising pressure is reported at
  once, falling pressure after it stayed lower for 2 s. None of this delays the
  hard limit.
- **Callbacks** run on their own thread behind a short queue. Enforcement never
  waits for one, so a callback that hangs costs notices, not protection.
- **Suspended groups** resume when the reason is gone: the budget was raised, or
  the pressure is no longer critical. The budget is read from the lease database
  every 500 ms, so another process can change it.
- **Failure.** If the footprint can no longer be measured, the group is
  terminated instead of running on without a limit.

Memory that a process allocates and fills within one interval can exceed the hard
limit before the next sample. The limit bounds how long that lasts, not how much.

## Shared caches

Commands share host-side caches instead of keeping private copies. They live in
`~/.cache/memcage`, and environment variables point the tools at them.

| Directory | Variables | Evicted |
| --- | --- | --- |
| `cargo-target/<workspace>` | `CARGO_TARGET_DIR` | per workspace |
| `sccache` | `SCCACHE_DIR` | as a whole |
| `uv` | `UV_CACHE_DIR` | as a whole |
| `pnpm` | `PNPM_CONFIG_STORE_DIR`, `npm_config_store_dir`, `PNPM_STORE_DIR` | as a whole |
| `app-bundles/<bundle>` | none | per bundle |

Workspaces do not share a Cargo target directory, because Cargo locks it for the
length of a build. Caches with an internal index are evicted as a whole, because
only their tool can remove parts of them safely.

A sweep evicts the least recently used entries until the total fits under a cap
of 10 GiB, unless configured. Selecting what to evict is a pure function,
separate from the code that deletes files.

- **Last use** is the latest time a file in the entry was read, written, or
  linked to. APFS updates read times lazily, so it is approximate.
- **Running commands** hold a shared file lock on their caches, and a sweep skips
  entries that it cannot lock exclusively. The kernel drops the lock with the
  process, so a crash never leaves one behind.
- **Atomicity.** An entry is renamed into a trash directory and then deleted. An
  interrupted deletion is finished by the next sweep.
- **Sizes** are allocated blocks. Space shared with clones or outside links counts
  fully, so a sweep may free less than it reports.

## Platform support

macOS on Apple Silicon is the only runtime target. Code that calls macOS APIs is
gated with `#[cfg(target_os = "macos")]` and paired with a stub that returns
`MemcageError::UnsupportedPlatform`, which keeps the workspace building and its
pure logic tested on Linux.
