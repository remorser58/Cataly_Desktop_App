#!/bin/sh
set -eu

die() { printf '%s\n' "$*" >&2; exit 1; }
[ "$#" -eq 1 ] && [ -n "$1" ] || die "Usage: $0 NEW_DIRECTORY"
case $1 in
    /*) dest=$1 ;;
    *) dest=$PWD/$1 ;;
esac
while [ "$dest" != "${dest%/}" ]; do dest=${dest%/}; done
[ -n "$dest" ] && [ ! -e "$dest" ] && [ ! -L "$dest" ] ||
    die 'Destination must be an unused path.'
[ -d "${dest%/*}/" ] || die 'Destination parent must exist.'

# Resolve relative destinations before switching to the workspace for Cargo.
unset CDPATH
cd -P "$(dirname -- "$0")/.."
target=$PWD/target
for name in cataly-host cataly-desktop; do
    cargo build --locked --release --target-dir "$target" -p "$name" --bin "$name"
done

stage=
trap '[ -z "$stage" ] || rm -rf -- "$stage"' 0
trap 'exit 1' HUP INT TERM
stage=$(mktemp -d -- "${dest%/*}/.cataly.XXXXXXXXXX")
for name in cataly-host cataly-desktop; do
    bin=$target/release/$name
    [ -f "$bin" ] && [ -x "$bin" ] && [ ! -L "$bin" ] ||
        die "Expected a regular executable at $bin"
    cp -- "$bin" "$stage/$name"
    chmod -- 0755 "$stage/$name"
done

mv -T --no-clobber -- "$stage" "$dest" || die "Could not publish $dest"
[ ! -e "$stage" ] && [ ! -L "$stage" ] || die "Could not publish $dest"
stage=
