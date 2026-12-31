#!/usr/bin/env bash
# Run before any other Cargo command in a fresh Gateway and Runtime source pair.
set -Eeuo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
unset CARGO_TARGET_DIR

python3 -I -B scripts/release-tools/verify.py --product aw-gateway
cargo build --locked --release --bins --target-dir "$PWD/target"
for executable in aw-gateway aw-container-agent aw-container-bootstrap aw-ssh-command-filter; do
    path="target/release/$executable"
    [[ -f $path && -x $path && ! -L $path ]] || {
        printf 'expected a newly built executable at %s\n' "$path" >&2
        exit 1
    }
done

printf '%s\n' "access-runtime-pin-reproduction=passed"
