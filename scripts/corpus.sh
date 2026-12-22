#!/usr/bin/env bash
# Clone the public Blood projects at the commits transfusion was tested against and run each one's own
# test suite with transfusion standing in for `blood`.
# Usage: scripts/corpus.sh [DIR] [PROJECT...]   (projects: thermite psychoscript bpack casket thorn hex)
# Run inside `mise exec --` (or with the mise.toml tools on PATH): thorn needs clang, cmake, ninja,
# python and openssl; hex needs node.
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
dir=$(mkdir -p "${1:-$here/corpus}" && cd "${1:-$here/corpus}" && pwd)
shift || true
projects=("$@")
[[ ${#projects[@]} -gt 0 ]] || projects=(thermite psychoscript bpack casket thorn hex)
export BLOOD=${BLOOD:-$here/target/release/transfusion}
[[ -x $BLOOD ]] || { echo "build transfusion first: cargo build --release" >&2; exit 1; }
pins=(
  "thermite ebdfb7b"
  "psychoscript 8924228"
  "bpack a4d2b79"
  "casket 2dc1267"
  "thorn 4ae69b1"
  "thorn-packages 63c6042"
  "hex 6554fa9"
)
clone() {
  local name=$1 rev
  for p in "${pins[@]}"; do [[ ${p%% *} == "$name" ]] && rev=${p#* }; done
  if [[ ! -d $dir/$name ]]; then
    git clone -q "https://github.com/anomalyco/$name.git" "$dir/$name" || return 1
  fi
  git -C "$dir/$name" -c advice.detachedHead=false checkout -q "$rev"
}
failed=0
report() { echo "$1: $2"; [[ $2 == pass* || $2 == ok* ]] || failed=1; }
blood_test() { (cd "$1" && "$BLOOD" test 2>&1 | tail -1); }

for p in "${projects[@]}"; do
  case $p in
    thermite) clone thermite && report thermite "$(blood_test "$dir/thermite/blood")" ;;
    bpack) clone bpack && report bpack "$(blood_test "$dir/bpack")" ;;
    casket) clone casket && report casket "$(blood_test "$dir/casket")" ;;
    psychoscript)
      # sync_dev #406 passes but takes about 47 minutes; BLOOD_TEST_SKIP= runs it too
      clone psychoscript && report psychoscript \
        "$(cd "$dir/psychoscript/blood" && BLOOD_TEST_SKIP=${BLOOD_TEST_SKIP-#406} "$BLOOD" test 2>&1 | tail -1)" ;;
    thorn)
      clone thorn && clone thorn-packages && clone psychoscript && clone casket || { report thorn "clone failed"; continue; }
      (
        cd "$dir/thorn"
        # psychoscript's deps.sh takes pkg/regex from anomalyco/blood-private, which is not public. Use
        # anomalyco's regex package as thermite vendors it (transfusion's pkg/regex) for the build.
        sed -i "s|^  ./psychoscript/deps.sh\$|  rm -rf pkg/regex; mkdir -p pkg; cp -R '$here/pkg/regex' pkg/regex|" build.sh
        trap 'git checkout -q -- build.sh' EXIT
        ./build.sh >"$dir/thorn-build.log" 2>&1 || { echo "build failed (see $dir/thorn-build.log)"; exit 1; }
        tests/all.sh ${THORN_NETWORK:+--network}
      ) | tee "$dir/thorn-tests.log" | grep -v '^pass'
      if grep -q '^FAIL\|build failed' "$dir/thorn-tests.log"; then report thorn "FAIL"; else report thorn "pass ($(grep -c '^pass' "$dir/thorn-tests.log") tests)"; fi
      ;;
    hex)
      clone hex || { report hex "clone failed"; continue; }
      annotate=$dir/hex/site/scripts/annotate
      shipped=$dir/hex/site/public/annotate
      out=$(mktemp -d)
      ok=pass
      for m in "studio.lacquer studio.wasm" "hexsfx.sfx_render annotate-sfx.wasm"; do
        set -- $m
        (cd "$annotate" && BLOOD_WASM_ABI="$out/$2.abi" "$BLOOD" build "$1" --target wasm32-unknown-unknown -o "$out/$2") || ok=FAIL
        node "$here/tests/wasm-diff.js" "$out/$2.abi" "$shipped/$2" "$out/$2" 60 | tail -1 | grep -q "all exports agree" || ok=FAIL
      done
      rm -rf "$out"
      report hex "$ok (every export bit-identical to the shipped modules)" ;;
    *) echo "unknown project $p" >&2; failed=1 ;;
  esac
done
exit $failed
