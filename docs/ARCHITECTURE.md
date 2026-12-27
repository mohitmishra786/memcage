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
