# Architecture

`memcage` runs a command in a sandbox, supervises its memory use, and cleans up
after it. This document describes how, and where the limits of the design are.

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

1. Leases of supervisors that crashed are swept.
2. The budget comes from the command line, saved defaults, or the size of the
   physical memory, in this order, and is validated against that size.
3. The shared caches are locked, and the workspace is cloned if requested.
4. The CLI builds a `SandboxSpec`, and the selected tier builds the command. A
   helper that will become this command starts in a new process group (see
   [Launching](#launching)). The group
   gets the terminal, so Ctrl-C and Ctrl-Z reach the command and not `memcage`.
5. A lease recording the process group is persisted, and the helper executes the
   command.
6. The watchdog samples the group until its leader exits or a limit is reached.
7. Every process that is left is terminated. The lease record, the scratch
   directory, and the clone are deleted.

`memcage` returns the exit status of the command. It returns 125 when it fails
itself, 126 when the command cannot be executed, and 127 when it is not found.
`memcage cap` follows the same steps without a sandbox, caches, and clone.

## Tier 0: Seatbelt

A `SandboxSpec` is compiled to a deny-by-default Seatbelt policy. The last
matching rule decides, so a policy goes from general to specific:

1. Deny everything, then grant what every program needs: system trees, terminals,
   and a short list of system services.
2. Deny the home directory.
3. Grant the listed trees. When two are nested, the inner one decides.
4. Deny `~/.ssh`, `~/.aws`, `~/.gnupg`, and `~/Library/Keychains`. Nothing can
   override this step, not even a grant of the whole home directory. The lease
   database is denied as well, because its contents decide what gets killed.

| Profile | Default network | Temporary files |
| --- | --- | --- |
| `workspace` | none | `/private/tmp` and `$TMPDIR` |
| `build` | loopback | `/private/tmp` and `$TMPDIR` |
| `gui-tier4` | loopback | a private directory, deleted afterwards |

`gui-tier4` also has a private directory for application data, which commands
find in `$MEMCAGE_PROFILE_DIR`.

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
in a process with several threads. A [helper process](#launching) therefore
applies the policy and then executes the command. Every descendant inherits the
policy, and none can remove it.

Tier 0 adds no memory overhead, but the command shares the host kernel.

## Launching

`memcage_seatbelt::launcher` starts every command through a helper process, for
the CLI and for any other program. The helper is the calling program itself, once
its `main` calls `launcher::dispatch`, another program that cooperates, or an
installed `memcage`.

1. The helper starts with two pipes and greets with its process ID.
2. The launcher answers with the policy. That is also the permission to run, so
   the caller can record the process first.
3. The helper applies the policy and executes the command. If either fails, it
   reports the reason and exits with 125, 126, or 127.

- **Threads.** Between `fork` and `exec`, only two `fcntl` calls are added to what
  the standard library does. They make the pipes inheritable in the new process
  alone, so a process that another thread starts at the same time gets neither.
- **Failing closed.** If the launcher ends, sends an incomplete policy, or never
  allows the start, the helper exits without executing anything. A helper of
  another version refuses before the command could run.
- **Success.** On macOS the kernel announces the `exec`. The end of a pipe is not
  enough there, because macOS cannot create a pipe that is close-on-exec from the
  start, and an unrelated new process may hold a copy of it.
- **Privacy.** The policy names private directories, and does not appear in the
  process list.

## Tier 1: microVMs

Commands that need a Linux userland or a separate kernel run in a microVM on
`Hypervisor.framework`. `memcage` does not contain a hypervisor. It runs `msb`,
the command of microsandbox, which embeds `libkrun`. That keeps a C toolchain out
of the build, and `MicroVmBackend` is the place for another backend.

- **No daemon.** `msb run` stays in the foreground, and the machine is its child.
  Both belong to the lease and end with it.
- **Memory.** The hard limit is the most memory the guest can have
  (`--max-memory`). It also starts with that much, unless `--initial-mem` is
  lower. The watchdog compares the footprint of the hypervisor with the limit of
  the guest plus 512 MiB for the hypervisor itself. `memcage cap --lease` changes
  only the limit of the watchdog, not the size of a running guest.
- **Freed memory.** The guest reports free pages, and `libkrun` returns them to
  the host with `MADV_FREE`. This is part of the runtime of `msb`, which has no
  option for it, so `memcage` neither configures nor verifies it.
- **Files.** The workspace, allowed paths, and shared caches are mounted with
  virtiofs. A guest sees a mounted directory as a whole, so a directory that
  contains credentials is refused instead of being mounted.
- **Network.** None, unless `--net allow` is given. The guest has a loopback
  interface of its own in any case.

CI checks the command line that `msb` receives with a stand-in. Its runners have
no nested virtualisation, so booting a real machine is a manual test. It passed on
Apple Silicon with `msb` 0.8.7.

## Workspace clones

With `--clone`, the command works on a copy-on-write clone, which is deleted with
the lease. `clonefile` clones a tree in one call, and the clone uses no space
until files change. A file system that cannot clone, or a clone on another
volume, needs an ordinary copy, and `memcage` says so.

Clones and private directories are in the scratch directory of the lease. The
supervisor holds a file lock on it. After a crash the lock is gone, and
`memcage gc` deletes the directory.

## Leases

A lease ties a process group to a budget and a persisted record.

- **Process groups.** `setpgid` puts a command and its descendants in one group,
  so one signal reaches all of them. A process that moves to another group is
  still followed through its parent and start time. A process that moves *and*
  loses its parent between two samples of the process table is missed, because
  macOS offers unprivileged programs nothing that closes this window.
- **Termination.** `SIGTERM`, a grace period of 100 ms unless configured, then
  `SIGKILL`, which is repeated for up to 5 s. Processes that survive even that, for
  example because a system call does not return, are reported as an error and stay
  recorded. The tests expect every process to be gone within 200 ms with the
  default grace period, but the kernel guarantees no such limit.
- **RAII ownership.** The supervising process owns the lease, and dropping it
  terminates the group. The group leader is not reaped before the group is gone,
  so that the group ID cannot be reused in between. The sweep has no such hold on
  the groups it terminates, so it stops signalling a group once that is empty or
  has a new leader.
- **Start.** The helper waits until the lease is recorded. If the supervisor is
  killed before that, the helper exits without executing the command.
- **Streams.** `Lease::take_stdio` hands out the pipes of a command.
  `Lease::spawn_on_terminal` starts it on a pseudo-terminal that the caller
  opened. The command then leads a session, and with it the process group of the
  lease.
- **Persistence.** Destructors do not run after `SIGKILL` or a power loss, so
  leases are also recorded in SQLite, in a directory only its owner can read.
  Each start sweeps records whose supervisor is gone. Process IDs are reused, so
  the sweep signals a group only when the boot matches and a recorded member is
  still alive with the same start time. Other groups are reported, not signalled.
- **Idle TTL.** A lease is idle while its processes use no CPU time at all. After
  its TTL it is reaped. A supervisor can ask for a warning before that, see
  [Watchdog](#watchdog).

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
| Idle TTL is about to run out | `on_idle_warning`, if a warning window was set |
| Supervision is over, for any reason | `on_ended` |

- **Hysteresis.** A limit counts as left once the footprint is 5 % below it, and
  soft-limit notices are at least 30 s apart. Rising pressure is reported at
  once, falling pressure after it stayed lower for 2 s. None of this delays the
  hard limit.
- **Callbacks** run on their own thread behind a short queue. Enforcement never
  waits for one, so a callback that hangs costs notices, not protection. One that
  panics misses only the notice it panicked in.
- **End of a lease.** `on_ended` does not go through the queue, so a full queue
  cannot drop it. It is called once, after everything else, also when the
  supervision fails. A callback that never returns cannot be told anything; the
  `Outcome` that `Supervisor::run` returns does not depend on callbacks.
- **Idle warning.** With `Supervisor::with_idle_warning`, the warning comes one
  window before the TTL, which stays the longest idle time. The window is at most
  half the TTL, so that short pauses do not cause a warning each. Activity cancels
  the countdown. An announced end is never moved forward: if the TTL is lowered
  below the current idle time, the lease is warned first and gets the window. A
  supervisor that is held up past the TTL ends the lease without a warning.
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
