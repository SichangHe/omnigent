#!/bin/sh
# Build our Rust programs into the Python package, for a wheel or a checkout.
set -eu
cd "$(dirname "$0")/.."
mkdir -p omnigent/_bin
# Static on Linux, so that an older glibc than the build machine's cannot break every terminal.
[ "$(uname -s)" != Linux ] || export RUSTFLAGS="-C target-feature=+crt-static ${RUSTFLAGS:-}"
for name in omnigent-mcp omnigent-status-relay; do
  cargo build --release --locked --manifest-path "rust/$name/Cargo.toml"
  install -m 755 "rust/$name/target/release/$name" "omnigent/_bin/$name"
done
