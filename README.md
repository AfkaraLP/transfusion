# blood-rs

A single binary that runs, tests and builds every public Blood project.
Blood's own compiler is private; blood-rs is a reimplementation: an
interpreter for native programs, plus a WebAssembly code generator for the
browser modules.

The binary reports itself as `blood 0.0.2`, so the projects' own scripts
(which call `blood` or `$BLOOD`) can use it in place of the real compiler.

## Build

    cargo build --release --offline
    # target/release/blood-rs is self-contained: the package store (pkg/)
    # is embedded and unpacked once into ~/.cache/blood-rs on first use.

## Commands

    blood check                       # parse and resolve the workspace
    blood test [-k NAME] [FILE]       # run the workspace's tests
    blood run [ENTRY] [ARGS...]       # run an entry point (package `entry` by default)
    blood build ENTRY -o OUT          # a standalone executable: this binary plus the
                                      # program's sources, appended
    blood build ENTRY --target wasm32-unknown-unknown -o OUT.wasm
                                      # an import-free wasm module of the entry
                                      # namespace's @export functions
    blood --db STORE load DIR         # record DIR; later --db STORE commands use it

Environment:

- `BLOOD_NATIVE=a.so:b.so` loads C libraries for `extern` functions (`run`,
  `test`); `build` embeds them in the executable.
- `BLOOD_PKG_PATH=dir:dir` adds package stores.
- `BLOOD_VERBOSE=1` prints each test's name; `BLOOD_TEST_SKIP=a|b` leaves out tests whose
  names contain a or b; `BLOOD_TIME=1` prints startup timings; `BLOOD_PROF=1` prints the
  Blood call stack every 50 ms.
- `BLOOD_WASM_ABI=FILE` writes the exported wasm signatures, for test harnesses.

## The projects

| Project | How | Status |
|---|---|---|
| thermite (`thermite/blood`) | `blood test` | all 219 tests pass |
| psychoscript (`psychoscript/blood`) | `blood test` | 213 of 214 tests pass. `sync_dev #406` passes but takes about 47 minutes: it compiles a JS module with 65,535 locals and its duplicate-name check is quadratic. `ps.run_direct runs process.exec in true parallel` fails its 380 ms wall-clock bound, because fork workers share one interpreter lock and each spends about 200 ms building a JS runtime |
| bpack | `blood test`; `blood build assembly.main -o bpack` | 6/6 tests; builds and runs real images |
| casket | `blood test` | passes |
| thorn | `recipes/thorn.sh` builds `bin/thorn`; `tests/all.sh` | offline suite passes except the three tests that need clang and the maintainer's static native libraries (library, upgrade, cache-trust) |
| hex (`site/scripts/annotate`) | `bun scripts/annotate/wasm.ts` with `BLOOD=blood-rs`, or the two `build --target wasm32-unknown-unknown` commands | both modules build; every export agrees bit for bit with the shipped `studio.wasm` and `annotate-sfx.wasm` on random inputs, and the page's own audio and studio code produce identical output |

## Wasm target

The generator covers the language hex uses: integer and float scalars with
checked or `@overflow(wrap)` arithmetic, structs with defaults, enums with
payloads, `Option`, tuples, fixed arrays, slices, `mut` parameters, closures
(through a function table), `match`, loops and constants. Slices pass as
(address, length); aggregates by address; an aggregate result through a
leading address parameter. The runtime exports `memory`, `blood_alloc`,
`blood_free`, `__blood_last_trap_ptr` and `__wasm_call_ctors`, and the module
has no imports.

Float functions are ports of the algorithms in the shipped modules
(`src/wasm_math.blood`), so results match the real compiler's output exactly:
every export of both hex modules agrees bit for bit with the shipped one on
random inputs. One path is not ported: f64 `sin`/`cos` of arguments of
2^26 (about 67 million) or more use fdlibm's reduction, which can differ in the last bit.
