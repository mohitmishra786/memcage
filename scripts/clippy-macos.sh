#!/bin/sh
# Lints the macOS code paths from another operating system.
#
# The bundled SQLite source needs the macOS SDK to compile. Clippy never links,
# so a stand-in compiler that writes empty objects is enough. Nothing built by
# this script can be run; a separate target directory keeps it apart.
set -eu
cd "$(dirname "$0")/.."

if [ "$(uname -s)" = Darwin ]; then
    exec cargo clippy --workspace --all-targets --locked -- -D warnings
fi

stub_dir=$(mktemp -d)
trap 'rm -f "$stub_dir/cc"; rmdir "$stub_dir"' EXIT
cat >"$stub_dir/cc" <<'STUB'
#!/bin/sh
previous=
for argument; do
    if [ "$previous" = -o ]; then : >"$argument"; fi
    previous=$argument
done
STUB
chmod +x "$stub_dir/cc"

CC_aarch64_apple_darwin="$stub_dir/cc" \
AR_aarch64_apple_darwin=true \
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/lint-macos" \
    cargo clippy --workspace --all-targets --locked \
        --target aarch64-apple-darwin -- -D warnings
