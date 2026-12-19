# transfusion 🩸

> Blood, sweat & Rust.

[Blood](https://github.com/anomalyco/blood) is the language Anomaly writes its
projects in. Its compiler isn't public, so if you want to run those projects
you need a donor. **transfusion** is that donor: one Rust binary that checks,
tests, runs and builds every public Blood project, no original compiler
required. Universal donor, type O-negative, cash only.

It answers to `blood 0.0.2`, so the projects' own scripts (which call `blood`
or `$BLOOD`) take the transfusion without noticing who's on the other end of
the tube.

What's in the bag:

- a tree-walking **interpreter** with the standard library implemented
  natively,
- a **native linker** mode that links programs and their C code into static
  executables through clang, as Blood does,
- a **WebAssembly code generator** whose output matches the shipped modules
  bit for bit. Not "close". Not "within epsilon". Bit for bit.

> transfusion is an independent, unofficial reimplementation. It is not made,
> endorsed or supported by Anomaly; please don't send them its bugs.

## Blood test results

Every project's own test suite, run by `scripts/corpus.sh`:

| Project | What runs | Result |
|---|---|---|
| [thermite](https://github.com/anomalyco/thermite) | `blood test` in `blood/` | 219 / 219 |
| [psychoscript](https://github.com/anomalyco/psychoscript) | `blood test` in `blood/` | 214 / 214; one takes 47 minutes and one needs an idle machine, see [Side effects](#side-effects) |
| [bpack](https://github.com/anomalyco/bpack) | `blood test`; `blood build` | 6 / 6; the built `bpack` runs real images |
| [casket](https://github.com/anomalyco/casket) | `blood test` | passes |
| [thorn](https://github.com/anomalyco/thorn) | the maintainer `build.sh` (a static executable linked through clang), then `tests/all.sh` | 19 / 19 offline tests; for the network tests see [Side effects](#side-effects) |
| [hex](https://github.com/anomalyco/hex) | `build --target wasm32-unknown-unknown` of `studio.wasm` and `annotate-sfx.wasm` | every export bit-identical to the shipped modules on random inputs |

Results are normal. You may return to your daily activities.

## Drawing blood (quick start)

The toolchain is pinned in `mise.toml` (Rust; clang, CMake and Ninja for native
builds; node, bun and python for the projects' test scripts):

    mise install
    mise run build            # = cargo build --release
    ln -s "$PWD/target/release/transfusion" ~/.local/bin/blood

`target/release/transfusion` is self-contained: the standard packages (`pkg/`)
and the static runtime are embedded and unpacked once into
`~/.cache/transfusion`.

To reproduce the table above (clones the projects into `./corpus`):

    mise run corpus           # or: scripts/corpus.sh [DIR] [PROJECT...]

## Commands

    blood check                       # resolve and compile every function in the workspace
    blood test [-k NAME] [FILE]       # run the workspace's tests
    blood run [ENTRY] [ARGS...]       # run an entry point (the package's `entry` by default)
    blood build ENTRY -o OUT          # a standalone executable (see below)
    blood build ENTRY --target wasm32-unknown-unknown -o OUT.wasm
    blood --db STORE load DIR         # record DIR; later commands with --db STORE use it
    blood --version

### Building executables

`blood build` checks the whole program first, as a compiler would, then
writes an executable in one of two ways:

- **Bundled** (the default): a copy of transfusion with the program's sources
  appended, like a blood bag with a label on it. C sources that packages
  declare are compiled to shared libraries and carried inside.
- **Linked**, when `B2_DIRECT_LD=0` (or `BLOOD_LINK=cc`) is set: the embedded
  static runtime, the program's sources, its packages' C sources and a table
  of its `extern` symbols are linked by the first `clang` on PATH (or
  `$BLOOD_CC`). As with Blood, that clang may be a wrapper that adds objects
  and libraries to the final link. thorn's build scripts use this to produce
  a fully static `thorn`.

### WebAssembly

`--target wasm32-unknown-unknown` compiles the numeric subset of Blood that
hex uses: integer and float scalars with checked or `@overflow(wrap)`
arithmetic, structs with defaults, enums with payloads, `Option`, tuples,
fixed arrays, slices, `mut` parameters, closures, `match`, loops and
constants. The module has no imports and exports `memory`, `blood_alloc`,
`blood_free`, `__blood_last_trap_ptr`, `__wasm_call_ctors` and the entry
namespace's `@export` functions.

wasm has no libm, so the float functions are ports of the algorithms in the
shipped modules (`src/wasm_math.blood`): fdlibm where they use it, their own
code elsewhere (`pow`, Payne–Hanek reduction for large `sin`/`cos`). Results
are bit-identical; `tests/wasm-diff.js` checks every export against a
reference module. Yes, even `sin(1e300)`.

## Environment

| Variable | Effect |
|---|---|
| `B2_DIRECT_LD=0`, `BLOOD_LINK=cc` | `build` links through clang (above) |
| `BLOOD_CC` | the C compiler driver for linked builds |
| `BLOOD_NATIVE=a.so:b.so` | shared libraries for `extern` functions (`run`, `test`); bundled builds embed them |
| `BLOOD_PKG_PATH=dir:dir` | extra package stores |
| `BLOOD_VERBOSE=1` | print each test's name and time |
| `BLOOD_TEST_SKIP='a\|b'` | skip tests whose names contain `a` or `b` |
| `BLOOD_TIME=1` | startup timings |
| `BLOOD_PROF=1` | print the Blood call stack every 50 ms (a pulse, if you will) |
| `BLOOD_WASM_ABI=FILE` | write the exported wasm signatures (for `tests/wasm-diff.js`) |

## Anatomy

| Source | Role |
|---|---|
| `lexer.rs`, `parser.rs`, `ast.rs` | Blood source to AST |
| `program.rs` | workspaces, packages, the item tables, type resolution |
| `compile.rs`, `ir.rs` | AST to a resolved tree IR, with compile errors |
| `interp.rs`, `methods.rs`, `value.rs` | the interpreter, built-in methods, runtime values |
| `stdlib.rs`, `sys.rs`, `json.rs`, `codec.rs`, `simd.rs`, `net.rs`, `prelude.rs` | the standard library: natives in Rust plus Blood declarations |
| `ffi.rs` | calls to C for `extern service` methods (SysV integer ABI, structs, buffers) |
| `shared.rs`, `gil.rs` | circulation: `fork` tasks run in parallel on OS threads; values are copy-on-write behind atomic counts, the little that tasks share mutably sits behind locks, and waiting (join, channels, flags) is a generation counter and a condition variable |
| `wasm.rs`, `wasm_math.blood` | the wasm32 code generator and its float library |
| `cli.rs`, `lib.rs`, `build.rs` | the command line, the linked-program entry point, embedding `pkg/` and the static runtime |

`pkg/` holds the packages Blood ships beside its standard library (`regex`,
`cli`, `http`, `tls`, `tar`, `zip`, `xml`, ...). `regex` is Anomaly's, as
vendored by thermite (MIT, `pkg/regex/LICENSE`); the others are written for
transfusion.

## Side effects

Consult your doctor if any of these last longer than four hours. One of them
does, nearly.

- **Speed.** transfusion interprets a tree, so CPU-bound Blood code runs far
  slower than compiled Blood. Two psychoscript tests show it:
  - `sync_dev #406` passes but takes about 47 minutes. It compiles a JS
    module with 65,535 locals, and the compiler's duplicate-name check is
    quadratic. `scripts/corpus.sh` skips it unless `BLOOD_TEST_SKIP=` is set.
  - `ps.run_direct runs process.exec in true parallel across fork workers`
    needs four fork workers, two of which sleep 200 ms in a child process, to
    finish in under 380 ms. Tasks run in parallel, so it passes on an idle
    machine (19 of 20 runs on a 4-core laptop, at 340-380 ms), but each worker
    spends 110-160 ms building a JS runtime first, so it fails under load.
    CI skips it.
- **thorn's build** fetches `pkg/regex` from `anomalyco/blood-private`, which
  is not public. `scripts/corpus.sh` builds thorn with the vendored regex
  instead.
- **thorn's network tests** (`THORN_NETWORK=1`) build toolchains from source
  and take hours. `bun.sh` passes. `acceptance.sh` gets through the
  five-tool environment (git, ripgrep, node, python, postgres built and
  working) and then fails on `thorn run node@24`: thorn-packages' node recipe
  passes `--without-lief`, which Node 24's `configure` does not have.
  `smoke.sh`, `portable.sh`, `embed-example.sh` and `global-cache.sh` were
  still compiling after 25 minutes each and have not been run to the end.
  thorn evaluates each recipe in psychoscript with a 5-second budget;
  transfusion takes 3-4 s, so a heavily loaded machine can exceed it.
- `check` resolves names and compiles every function, but it does not check
  types the way Blood does: programs Blood rejects may still run.
- Linux x86-64 is the tested platform.

## Development

    cargo test --release --lib        # unit tests
    TRANSFUSION_RUNTIME=0 cargo build --release
                                      # skip building the static runtime (faster)
    cargo fmt

Release builds compile the library twice: once into the binary and once as
the static archive that linked builds use.

## License

MIT, see `LICENSE`. `pkg/regex` is Anomaly's, also MIT (`pkg/regex/LICENSE`).
No needles were harmed in the making of this interpreter.
