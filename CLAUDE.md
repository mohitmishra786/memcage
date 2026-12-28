@AGENTS.md

The rules in `AGENTS.md` are mandatory. In short: keep the zero-AI boundary, gate
macOS APIs and pair them with Linux stubs, respect the 16 GB memory budget, and
run the verification commands before every commit.

## Commands

Before every commit, without warnings:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo test --workspace
scripts/clippy-macos.sh    # on Linux, after: rustup target add aarch64-apple-darwin
```

Linux runs only the platform-independent tests. After a push to `feat/**`, wait
for CI on `macos-26` and `macos-15`, which runs the rest. A push that changes only
Markdown or `docs/` does not start CI; start it by hand (`workflow_dispatch`) if
it is needed. CI runs:

```sh
cargo test -p memcage-lease --test teardown             # process groups, orphans
cargo test -p memcage-lease --test stdio                # pipes, pseudo-terminals
cargo test -p memcage-seatbelt --test enforcement       # Seatbelt enforcement
cargo test -p memcage-seatbelt --test launcher          # confined launches
cargo test -p memcage-watchdog --test live_footprint    # ri_phys_footprint
cargo test -p memcage-microvm workspace                 # clonefile on APFS
cargo test -p memcage-cli --test cli                    # the binary, end to end
```

Booting a real virtual machine is a manual test, described in `README.md`.
