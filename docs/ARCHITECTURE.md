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

A `SandboxSpec` is compiled to a deny-by-default Seatbelt policy that grants only
the listed read-only and read-write directory trees. The child applies the policy
to itself before executing the command, and every descendant inherits it.

Policy compilation is pure string generation and is tested on every platform.
Paths are escaped, and relative or malformed paths are rejected, so that a path
can never inject policy rules. Seatbelt matches resolved paths, so symlinks must
be resolved before compilation.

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
  so one signal reaches all of them. A process that moves itself to another
  group escapes this mechanism.
- **RAII ownership.** The supervising process owns the lease, and dropping it
  terminates the group.
- **Persistence.** Destructors do not run after `SIGKILL` or a power loss, so
  leases are also recorded in SQLite. Each start sweeps records whose owner is
  gone. Because process IDs are reused, the sweep must confirm a process's
  identity before signalling it.
- **Idle TTL.** A lease left idle for longer than its TTL is reaped.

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

| Condition | Response |
| --- | --- |
| Footprint reaches the soft limit | `WatchdogCallback::on_soft_limit` |
| Footprint reaches the hard limit | Terminate the process group |
| System pressure changes | `WatchdogCallback::on_pressure` |

## Shared caches

Sandboxes mount host-side `cargo`, `uv`, and `pnpm` caches instead of keeping
private copies. A sweep evicts the least recently used entries until the total
fits under a disk cap. Selecting what to evict is a pure function, separate from
the code that deletes files.

## Platform support

macOS on Apple Silicon is the only runtime target. Code that calls macOS APIs is
gated with `#[cfg(target_os = "macos")]` and paired with a stub that returns
`MemcageError::UnsupportedPlatform`, which keeps the workspace building and its
pure logic tested on Linux.
