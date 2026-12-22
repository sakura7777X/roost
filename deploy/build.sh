#!/bin/sh
# Builds the programs for Linux (glibc 2.28 and later) and Windows into dist/.
# Needs Zig and cargo-zigbuild: pip install ziglang && cargo install cargo-zigbuild
set -eu
cd "$(dirname "$0")/.."
linux=x86_64-unknown-linux-gnu windows=x86_64-pc-windows-gnu
rustup target add $linux $windows
cargo zigbuild --locked --release --target $linux.2.28 --bins --examples
cargo zigbuild --locked --release --target $windows --bins --examples
mkdir -p dist
for name in roost roost-server examples/discord_probe examples/tg_probe; do
    install -m 0755 "target/$linux/release/$name" dist/
    install -m 0755 "target/$windows/release/$name.exe" dist/
done
(cd dist && sha256sum roost* discord_probe* tg_probe* >SHA256SUMS)
