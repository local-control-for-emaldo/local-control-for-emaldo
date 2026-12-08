#!/bin/sh
# Publish the checked-out commit as a release the battery can update to.
#
#   app/deploy/release.sh
#
# The version comes from app/Cargo.toml; raise it before releasing. The release
# holds only the program and its checksum, never any settings file.
set -eu

REPO=klaparp/local-control-for-emaldo
TARGET=armv7-unknown-linux-gnueabihf

cd "$(dirname "$0")/.."
[ -z "$(git status --porcelain)" ] || { echo "commit your changes first" >&2; exit 1; }
git fetch --quiet origin
git branch -r --contains HEAD | grep -q 'origin/' || { echo "push this commit first" >&2; exit 1; }

VERSION=$(sed -n 's/^version = "\([0-9]*\.[0-9]*\.[0-9]*\)"$/\1/p' Cargo.toml | head -1)
[ -n "$VERSION" ] || { echo "no version in Cargo.toml" >&2; exit 1; }

cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
# The program is handed to others: keep the builder's home folder and user name
# out of the source paths inside it. Given with --config, which adds to the
# flags in .cargo/config.toml (RUSTFLAGS would replace them).
cargo build --release --locked --target "$TARGET" \
    --config "target.$TARGET.rustflags=['--remap-path-prefix=$HOME=/build']"
if grep -qa -F "$HOME" "target/$TARGET/release/local-control-for-emaldo"; then
    echo "the program still contains $HOME; not releasing" >&2
    exit 1
fi

OUT=$(mktemp -d)
trap 'rm -rf "$OUT"' EXIT
cp "target/$TARGET/release/local-control-for-emaldo" "$OUT/lce"
(cd "$OUT" && sha256sum lce > SHA256SUMS)

gh release create "v$VERSION" "$OUT/lce" "$OUT/SHA256SUMS" \
    --repo "$REPO" --target "$(git rev-parse HEAD)" --title "v$VERSION" \
    --notes "Built from $(git rev-parse --short HEAD)."
