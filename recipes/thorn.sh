#!/usr/bin/env bash
# Build Thorn with blood-rs. Follows thorn/build.sh, except that the native layer links against the system's
# libgit2, curl, libarchive and OpenSSL as one shared library, which blood-rs embeds (BLOOD_NATIVE).
# Usage: recipes/thorn.sh THORN_CHECKOUT [OUT]   (psychoscript and casket clones beside it, thorn-packages too)
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
blood=${BLOOD:-$here/target/release/blood-rs}
cd "${1:?expected a thorn checkout}"
out=${2:-bin/thorn}
cc=${CC:-cc}
registry=${THORN_REGISTRY:-"$PWD/../thorn-packages"}
[[ -s $registry/.index/node.json ]] || { echo "expected the thorn-packages registry at $registry" >&2; exit 1; }
mkdir -p .cache bin
checkout() {
  local name=$1 pin=$2 repo=$3
  shift 3
  if ! git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null; then
    repo=.cache/$name.git
    [[ -d $repo ]] || git init -q --bare "$repo"
    git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null ||
      git -C "$repo" fetch -q --depth=1 "https://github.com/anomalyco/$name.git" "$pin"
  fi
  git -C "$repo" archive "$pin" "$@"
}
# Pins from thorn/build.sh. psychoscript's pkg/regex comes from the blood-rs package store.
pin_ps=$(sed -n 's/.*checkout psychoscript \([0-9a-f]*\).*/\1/p' build.sh)
pin_casket=$(sed -n 's/.*checkout casket \([0-9a-f]*\).*/\1/p' build.sh)
checkout psychoscript "$pin_ps" "${PSYCHOSCRIPT_REPO:-../psychoscript}" blood/psychoscript | tar xf - --strip-components=1
mkdir -p pkg/casket
checkout casket "$pin_casket" ../casket lib | tar xf - -C pkg/casket --strip-components=1

# The embedded runtime: registry data, CA roots and a static shell and busybox, as build.sh stages them.
fetch() {
  if ! echo "$1  $2" | sha256sum -c --status; then
    curl -qfsSL --retry 3 "$3" -o "$2"
    echo "$1  $2" | sha256sum -c -
  fi
}
mkdir -p .cache/debs
while read -r name hash url; do
  case $name in bash-static|busybox-static) ;; *) continue ;; esac
  fetch "$hash" ".cache/debs/$name.deb" "https://deb.debian.org/debian/$url"
  mkdir -p .cache/debs/root
  bsdtar -xOf ".cache/debs/$name.deb" 'data.tar.*' | bsdtar -xf - -C .cache/debs/root
done < scripts/native.lock
stage=$(mktemp -d "$PWD/.cache/embedded.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage"/{registry,bin}
cp src/prelude.js src/bun-lock.js "$stage/"
registry_revision=dirty
if [[ -e $registry/.git && -z $(git -C "$registry" status --porcelain) ]]; then
  registry_revision=$(git -C "$registry" rev-parse HEAD)
  echo "$registry_revision" > "$stage/registry/.revision"
fi
for f in "$registry"/cache.json "$registry"/*/*.js "$registry"/*/delegate.json "$registry"/*/package.json "$registry"/.index/*.json; do
  [[ -f $f && $f != */resolve.js ]] || continue
  dest="$stage/registry/${f#"$registry"/}"
  mkdir -p "${dest%/*}"
  install -m644 "$f" "$dest"
done
cat /etc/ssl/certs/ca-certificates.crt > "$stage/ca.pem"
cp .cache/debs/root/bin/bash-static "$stage/bin/bash"
cp .cache/debs/root/bin/busybox "$stage/bin/busybox"
ln -s bash "$stage/bin/sh"
for cmd in awk basename cat chmod chown cmp cp cut date dd diff dirname echo env expr false find grep gzip head id ln ls mkdir mktemp mv od printf pwd readlink realpath rm rmdir sed seq sha256sum sleep sort tail tar tee test touch tr true uname uniq wc which xargs; do
  ln -s busybox "$stage/bin/$cmd"
done
tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 -cf - . | gzip -n -9 > .cache/runtime.tgz

if git rev-parse HEAD >/dev/null 2>&1; then commit=$(git rev-parse HEAD); else commit=unknown; fi
assets=$(sha256sum .cache/runtime.tgz | cut -d' ' -f1)
"$cc" -std=gnu11 -O2 -fPIC -shared -DTHORN_CLI -DTHORN_VERSION=\"$(<VERSION)\" -DTHORN_COMMIT=\"$commit\" \
  -DTHORN_ASSETS=\"$assets\" native/host.c native/assets.S -o .cache/libthorn-host.so \
  -lgit2 -lcurl -larchive -lssl -lcrypto -lm
BLOOD_NATIVE=$PWD/.cache/libthorn-host.so "$blood" build thorn_cli.main -o "$out"
echo "built $out"
