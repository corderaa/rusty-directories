#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
    printf 'Usage: %s <Windows Documents directory>\n' "$0" >&2
    printf 'Example: %s /mnt/c/Users/<WindowsUser>/Documents\n' "$0" >&2
    exit 2
fi

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
destination_dir=$1/rusty-directories

mkdir -p -- "$destination_dir"/crates/{app,core,treemap}
cp -- "$repo_root/Cargo.toml" "$repo_root/Cargo.lock" "$destination_dir/"

for crate in app core treemap; do
    cp -- "$repo_root/crates/$crate/Cargo.toml" "$destination_dir/crates/$crate/"
    cp -R -- "$repo_root/crates/$crate/src" "$destination_dir/crates/$crate/"
done

printf 'Copied Windows build sources to %s\n' "$destination_dir"
