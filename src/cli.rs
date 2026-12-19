//! The `blood` command line: loading workspaces, `check`, `test`, `run`, and `build` (bundled, linked
//! through a C toolchain, or wasm), and the start of a built program.
use crate::interp::*;
use crate::program::*;
use crate::shared::Rc;
use crate::value::*;
use crate::{compile, ffi, interp, program, wasm};
use std::path::{Path, PathBuf};

const VERSION: &str = "blood 0.0.2 (transfusion)";
const MAGIC: &[u8; 16] = b"BLOODRS-BUNDLE01";

fn find_root(start: &Path) -> Option<PathBuf> {
    let mut d = std::fs::canonicalize(start).ok()?;
    let mut pkg: Option<PathBuf> = None;
    loop {
        if d.join("workspace.blood").exists() {
            return Some(d);
        }
        if pkg.is_none() && d.join("package.blood").exists() {
            pkg = Some(d.clone());
        }
        if !d.pop() {
            return pkg;
        }
    }
}

// ---------------- bundles ----------------

struct Bundle {
    entry: String,
    files: Vec<(String, String, Vec<u8>)>, // (package, path, source)
    c_libs: Vec<(String, Vec<u8>)>,        // name, shared object bytes
}

fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u64).to_le_bytes());
    out.extend_from_slice(s);
}

fn get_str<'a>(d: &'a [u8], p: &mut usize) -> Option<&'a [u8]> {
    let n = u64::from_le_bytes(d.get(*p..*p + 8)?.try_into().ok()?) as usize;
    *p += 8;
    let s = d.get(*p..*p + n)?;
    *p += n;
    Some(s)
}

fn encode_bundle(b: &Bundle) -> Vec<u8> {
    let mut out = vec![];
    put_str(&mut out, b.entry.as_bytes());
    out.extend_from_slice(&(b.files.len() as u64).to_le_bytes());
    for (pkg, path, src) in &b.files {
        put_str(&mut out, pkg.as_bytes());
        put_str(&mut out, path.as_bytes());
        put_str(&mut out, src);
    }
    out.extend_from_slice(&(b.c_libs.len() as u64).to_le_bytes());
    for (n, d) in &b.c_libs {
        put_str(&mut out, n.as_bytes());
        put_str(&mut out, d);
    }
    out
}

fn decode_bundle(d: &[u8]) -> Option<Bundle> {
    let mut p = 0;
    let entry = String::from_utf8_lossy(get_str(d, &mut p)?).into_owned();
    let n = u64::from_le_bytes(d.get(p..p + 8)?.try_into().ok()?) as usize;
    p += 8;
    let mut files = vec![];
    for _ in 0..n {
        let pkg = String::from_utf8_lossy(get_str(d, &mut p)?).into_owned();
        let path = String::from_utf8_lossy(get_str(d, &mut p)?).into_owned();
        let src = get_str(d, &mut p)?.to_vec();
        files.push((pkg, path, src));
    }
    let mut c_libs = vec![];
    if p + 8 <= d.len() {
        let n = u64::from_le_bytes(d.get(p..p + 8)?.try_into().ok()?) as usize;
        p += 8;
        for _ in 0..n {
            let name = String::from_utf8_lossy(get_str(d, &mut p)?).into_owned();
            let data = get_str(d, &mut p)?.to_vec();
            c_libs.push((name, data));
        }
    }
    Some(Bundle { entry, files, c_libs })
}

fn read_own_bundle() -> Option<Bundle> {
    if let Some(l) = crate::LINKED.get() {
        return decode_bundle(l.bundle);
    }
    let exe = std::env::current_exe().ok()?;
    let data = std::fs::read(&exe).ok()?;
    if data.len() < 24 || &data[data.len() - 16..] != MAGIC {
        return None;
    }
    let n = u64::from_le_bytes(data[data.len() - 24..data.len() - 16].try_into().ok()?) as usize;
    let start = data.len() - 24 - n;
    decode_bundle(&data[start..data.len() - 24])
}

// ---------------- loading ----------------

fn load_program(root: &Path) -> Result<Program, String> {
    let mut prog = Program::new();
    prog.load_workspace(root)?;
    load_deps(&mut prog)?;
    if !prog.errors.is_empty() {
        return Err(prog.errors.join("\n"));
    }
    Ok(prog)
}

/// Load path dependencies of loaded packages that are not loaded yet.
mod pkg_store {
    include!(concat!(env!("OUT_DIR"), "/pkg_store.rs"));
}

/// The package store: pkg/ beside the binary, else the copy built into it, unpacked once into the
/// user's cache.
fn store_dir() -> PathBuf {
    let beside = exe_dir().join("pkg");
    if beside.is_dir() {
        return beside;
    }
    let mut h: u64 = 0xcbf29ce484222325;
    for (name, data) in pkg_store::PKG_STORE {
        for b in name.as_bytes().iter().chain(data.iter()) {
            h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
        }
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = cache.join("transfusion").join(format!("pkg-{:016x}", h));
    if dir.is_dir() {
        return dir;
    }
    // unpack beside the final name, then rename: a concurrent run sees all or nothing
    let tmp = cache.join("transfusion").join(format!("pkg-{:016x}.{}", h, std::process::id()));
    let ok = (|| -> std::io::Result<()> {
        for (name, data) in pkg_store::PKG_STORE {
            let p = tmp.join(name);
            std::fs::create_dir_all(p.parent().unwrap())?;
            std::fs::write(&p, data)?;
        }
        std::fs::rename(&tmp, &dir)
    })();
    if ok.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    dir
}

fn load_deps(prog: &mut Program) -> Result<(), String> {
    let mut i = 0;
    while i < prog.packages.len() {
        let dir = prog.packages[i].dir.clone();
        let deps = program::package_deps(&dir);
        for (name, path) in deps {
            if prog.packages.iter().any(|p| p.name == name) {
                continue;
            }
            let mut cands = vec![];
            if let Some(p) = path {
                cands.push(dir.join(p));
            }
            if let Ok(store) = std::env::var("BLOOD_PKG_PATH") {
                for s in store.split(':') {
                    cands.push(PathBuf::from(s).join(&name));
                }
            }
            cands.push(store_dir().join(&name));
            for c in cands {
                if c.join("package.blood").exists() {
                    prog.load_package(&c)?;
                    break;
                }
            }
        }
        i += 1;
        if i == prog.packages.len() {
            // packages from the store that sources name without declaring them
            let store = store_dir();
            let names: Vec<String> = std::fs::read_dir(&store)
                .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
                .unwrap_or_default();
            let mut added = false;
            for n in names {
                if prog.packages.iter().any(|p| p.name == n) || !store.join(&n).join("package.blood").exists() {
                    continue;
                }
                let needle = format!("{}.", n);
                let used = prog
                    .packages
                    .iter()
                    .any(|p| p.files.iter().any(|f| std::fs::read_to_string(f).map(|t| mentions(&t, &needle)).unwrap_or(false)));
                if used {
                    prog.load_package(&store.join(&n))?;
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
    }
    prog.finish();
    Ok(())
}

/// Whether `text` uses `needle` (like "cli.") as a qualified name outside comments.
fn mentions(text: &str, needle: &str) -> bool {
    for line in text.lines() {
        let code = line.split("//").next().unwrap_or("");
        let mut from = 0;
        while let Some(p) = code[from..].find(needle) {
            let at = from + p;
            let prev = code[..at].chars().last();
            if !prev.map(|c| c.is_alphanumeric() || c == '_' || c == '.').unwrap_or(false) {
                return true;
            }
            from = at + needle.len();
        }
    }
    false
}

fn exe_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let d = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    // <checkout>/target/release/transfusion -> <checkout>
    for anc in d.ancestors() {
        if anc.join("pkg").is_dir() {
            return anc.to_path_buf();
        }
    }
    d
}

/// Extra native libraries named by `BLOOD_NATIVE` (colon-separated shared objects): the stand-in for
/// objects a build script hands Blood's linker. `run` and `test` load them; `build` embeds them.
fn extra_native() -> Vec<PathBuf> {
    match std::env::var_os("BLOOD_NATIVE") {
        Some(v) => std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()).collect(),
        None => vec![],
    }
}

fn build_c(it: &mut Interp) {
    for lib in extra_native() {
        if let Err(e) = it.ffi.load_lib(&lib.to_string_lossy()) {
            eprintln!("warning: BLOOD_NATIVE {}: {}", lib.display(), e);
        }
    }
    let pkgs = it.prog.packages.clone();
    for p in &pkgs {
        if !p.c_sources.is_empty() {
            if let Err(e) = ffi::build_c_sources(it, &p.dir, &p.c_sources) {
                eprintln!("warning: {}: {}", p.name, e);
            }
        }
    }
}

fn report_ctrl(it: &Interp, e: &Ctrl) -> String {
    match e {
        Ctrl::Trap(m) => format!("trap: {}", m),
        Ctrl::Fail(v) => format!("uncaught failure: {}", it.debug_value(v)),
        Ctrl::Exit(c) => format!("exit {}", c),
        Ctrl::Return(_) => "return".into(),
        Ctrl::Break(_) | Ctrl::Continue | Ctrl::Recur(_) => "loop control escaped".into(),
    }
}

fn run_entry(prog: Program, entry: &str, args: Vec<String>, c_libs: &[(String, Vec<u8>)]) -> i32 {
    let prog = Rc::new(prog);
    let mut it = Interp::new(prog.clone());
    it.args = args;
    for (name, data) in c_libs {
        let p = std::env::temp_dir().join(format!("transfusion-{}-{}.so", std::process::id(), name));
        if std::fs::write(&p, data).is_ok() {
            let _ = it.ffi.load_lib(&p.to_string_lossy());
            let _ = std::fs::remove_file(&p);
        }
    }
    if c_libs.is_empty() {
        build_c(&mut it);
    }
    let fid = match prog.fn_by_name(entry) {
        Some(f) => f,
        None => {
            eprintln!("blood: entry function {} not found", entry);
            return 2;
        }
    };
    let r = run_guarded(|| it.call_fn(fid, vec![]).map(|x| x.0));
    use std::io::Write;
    let _ = std::io::stdout().flush();
    match r {
        Ok(v) => match v.as_int() {
            Some(c) => c as i32,
            None => 0,
        },
        Err(Ctrl::Exit(c)) => c,
        Err(e) => {
            eprintln!("blood: {}", report_ctrl(&it, &e));
            101
        }
    }
}

/// Run on a big stack: the interpreter recurses deeply.
fn run_guarded<T>(f: impl FnOnce() -> T) -> T {
    f()
}

// ---------------- commands ----------------

fn cmd_test(root: &Path, filter: Option<String>, files: Vec<String>) -> i32 {
    let prog = match load_program(root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    let prog = Rc::new(prog);
    let mut it = Interp::new(prog.clone());
    build_c(&mut it);
    let verbose = std::env::var("BLOOD_VERBOSE").is_ok();
    let files: Vec<PathBuf> = files.iter().filter_map(|f| std::fs::canonicalize(f).ok()).collect();
    let (mut passed, mut failed) = (0, 0);
    for (ti, t) in prog.tests.iter().enumerate() {
        if t.package == "std" || !std::path::Path::new(&*t.file).starts_with(root) {
            continue;
        }
        if let Some(k) = &filter {
            if !t.name.contains(k.as_str()) {
                continue;
            }
        }
        if let Ok(skip) = std::env::var("BLOOD_TEST_SKIP") {
            if skip.split('|').any(|k| !k.is_empty() && t.name.contains(k)) {
                continue;
            }
        }
        if !files.is_empty() {
            let tf = std::fs::canonicalize(&*t.file).unwrap_or_default();
            if !files.iter().any(|f| tf.starts_with(f)) {
                continue;
            }
        }
        let (cf, errs) = compile::Compiler::compile_test(&prog, ti);
        if verbose {
            for e in &errs {
                eprintln!("  compile: {}", e);
            }
        }
        let seeds: Vec<Vec<Value>> = if cf.params.is_empty() {
            vec![vec![]]
        } else {
            (0..3u64).map(|s| cf.params.iter().map(|_| Value::u64(s)).collect()).collect()
        };
        let mut ok = true;
        let mut msg = String::new();
        let t0 = std::time::Instant::now();
        if verbose {
            eprintln!("RUN {}", t.name);
        }
        for args in seeds {
            let mut frame = vec![Value::Unit; cf.nslots as usize];
            for ((slot, _, ty), a) in cf.params.iter().zip(args) {
                frame[*slot as usize] = it.coerce(a, ty).unwrap_or(Value::Unit);
            }
            it.frames.push(frame);
            let saved = it.cur;
            it.cur = it.frames.len() - 1;
            it.handlers = None;
            it.cur_layer = None;
            it.depth = 0;
            let r = it.eval(&cf.body);
            it.cur = saved;
            it.frames.pop();
            match r {
                Ok(_) | Err(Ctrl::Return(_)) => {}
                Err(e) => {
                    ok = false;
                    msg = report_ctrl(&it, &e);
                    break;
                }
            }
        }
        if ok {
            passed += 1;
            if verbose {
                println!("PASS {} ({}) {:.2}s", t.name, t.file, t0.elapsed().as_secs_f64());
            }
        } else {
            failed += 1;
            println!("FAIL {} ({}): {}", t.name, t.file, msg);
        }
    }
    if failed == 0 {
        println!("ok passed={} failed=0", passed);
        0
    } else {
        println!("FAILED passed={} failed={}", passed, failed);
        1
    }
}

fn cmd_build_wasm(root: &Path, entry: &str, out: &str) -> i32 {
    let mut prog = match load_program(root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    prog.load_source("<wasm-math>", wasm::WASM_MATH.as_bytes(), "std");
    if !prog.errors.is_empty() {
        eprintln!("{}", prog.errors.join("\n"));
        return 1;
    }
    match wasm::build(crate::shared::Rc::new(prog), entry) {
        Ok(bytes) => match std::fs::write(out, bytes) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("blood: cannot write {}: {}", out, e);
                1
            }
        },
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

fn cmd_check(root: &Path) -> i32 {
    let prog = match load_program(root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    match check_program(&prog) {
        Ok(n) => {
            println!("ok: {} definitions checked", n);
            0
        }
        Err(_) => 1,
    }
}

/// Compiles every function, reporting errors: the number checked, or the number of errors.
fn check_program(prog: &Program) -> Result<usize, usize> {
    let mut errors = 0;
    let mut n = 0;
    for fid in 0..prog.fns.len() {
        let f = &prog.fns[fid];
        if f.file.starts_with('<') || f.decl.body.is_none() {
            continue;
        }
        n += 1;
        let (_, errs) = compile::Compiler::compile_fn(prog, fid as u32);
        for e in errs {
            errors += 1;
            if std::env::var("BLOOD_QUIET").is_err() {
                eprintln!("{}: {}", f.file, e);
            }
        }
    }
    if errors > 0 {
        eprintln!("{} errors", errors);
        return Err(errors);
    }
    Ok(n)
}

fn cmd_build(root: &Path, entry: &str, out: &str) -> i32 {
    let prog = match load_program(root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    if prog.fn_by_name(entry).is_none() {
        eprintln!("blood: entry function {} not found", entry);
        return 1;
    }
    if check_program(&prog).is_err() {
        return 1;
    }
    let mut files = vec![];
    for p in &prog.packages {
        let mut fl = p.files.clone();
        fl.push(p.dir.join("package.blood"));
        for f in &p.files {
            if let Ok(src) = std::fs::read(f) {
                files.push((p.name.clone(), f.to_string_lossy().into_owned(), src));
            }
        }
    }
    let mut it = Interp::new(Rc::new(prog));
    let mut c_libs = vec![];
    let pkgs = it.prog.packages.clone();
    for p in &pkgs {
        if !p.c_sources.is_empty() && !link_with_cc() {
            match ffi::build_c_sources(&mut it, &p.dir, &p.c_sources) {
                Ok(so) => {
                    if let Ok(d) = std::fs::read(&so) {
                        c_libs.push((p.name.clone(), d));
                    }
                }
                Err(e) => eprintln!("warning: {}: {}", p.name, e),
            }
        }
    }
    for (k, lib) in extra_native().iter().enumerate() {
        match std::fs::read(lib) {
            Ok(d) => c_libs.push((format!("native{}", k), d)),
            Err(e) => {
                eprintln!("blood: BLOOD_NATIVE {}: {}", lib.display(), e);
                return 1;
            }
        }
    }
    let bundle = Bundle { entry: entry.to_string(), files, c_libs };
    if link_with_cc() {
        return match link_native(&it.prog, Bundle { c_libs: vec![], ..bundle }, out) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("blood: {}", e);
                1
            }
        };
    }
    let exe = match std::env::current_exe().and_then(std::fs::read) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("blood: cannot read own executable: {}", e);
            return 1;
        }
    };
    // strip an existing bundle from ourselves
    let base: &[u8] = if exe.len() >= 24 && &exe[exe.len() - 16..] == MAGIC {
        let n = u64::from_le_bytes(exe[exe.len() - 24..exe.len() - 16].try_into().unwrap()) as usize;
        &exe[..exe.len() - 24 - n]
    } else {
        &exe
    };
    let payload = encode_bundle(&bundle);
    let mut data = base.to_vec();
    data.extend_from_slice(&payload);
    data.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    data.extend_from_slice(MAGIC);
    if let Some(parent) = Path::new(out).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = format!("{}.tmp{}", out, std::process::id());
    if let Err(e) = std::fs::write(&tmp, &data) {
        eprintln!("blood: {}: {}", out, e);
        return 1;
    }
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    if let Err(e) = std::fs::rename(&tmp, out) {
        eprintln!("blood: {}: {}", out, e);
        return 1;
    }
    0
}

mod runtime {
    include!(concat!(env!("OUT_DIR"), "/runtime.rs"));
}

/// `B2_DIRECT_LD=0` asks Blood to link with the C compiler driver (a `clang` on PATH) rather than
/// directly: build scripts use it to wrap the final link and add their own objects and libraries.
fn link_with_cc() -> bool {
    std::env::var("B2_DIRECT_LD").as_deref() == Ok("0") || std::env::var("BLOOD_LINK").as_deref() == Ok("cc")
}

/// The C compiler driver: `$BLOOD_CC`, else the first `clang` or versioned clang on PATH, as Blood probes.
fn find_cc() -> Option<PathBuf> {
    if let Some(cc) = std::env::var_os("BLOOD_CC") {
        return Some(PathBuf::from(cc));
    }
    let path = std::env::var_os("PATH")?;
    let mut names = vec!["clang".to_string()];
    names.extend((16..=26).rev().map(|v| format!("clang-{}", v)));
    for name in &names {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// The runtime built into this binary, unpacked once into the user's cache.
fn runtime_archive() -> Result<PathBuf, String> {
    let data = runtime::RUNTIME;
    if data.is_empty() {
        return Err("this transfusion was built without its static runtime (build it with --release)".into());
    }
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("transfusion");
    let path = cache.join(format!("libblood_rt-{:016x}.a", h));
    if path.is_file() {
        return Ok(path);
    }
    let bytes = if data.starts_with(&[0x1f, 0x8b]) {
        crate::codec::gunzip_all(data, 1 << 32).map_err(|e| format!("runtime archive: {}", e))?.0
    } else {
        data.to_vec()
    };
    std::fs::create_dir_all(&cache).map_err(|e| format!("{}: {}", cache.display(), e))?;
    let tmp = cache.join(format!("libblood_rt-{:016x}.a.{}", h, std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("{}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {}", path.display(), e))?;
    Ok(path)
}

/// The native symbols a program's `extern` declarations name.
fn extern_symbols(prog: &Program) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for sd in &prog.services {
        if !(sd.is_extern || sd.is_std) {
            continue;
        }
        for (m, decl) in &sd.methods {
            let sym = match (&decl.symbol, sd.is_extern) {
                (Some(s), _) => s.clone(),
                (None, true) => sym_str(*m).to_string(),
                (None, false) => continue,
            };
            if !out.contains(&sym) {
                out.push(sym);
            }
        }
    }
    out.sort();
    out
}

/// The generated C entry point: the bundle, the table of extern symbols (weak ones may be absent),
/// and a `main` that hands both to the runtime.
fn link_stub(syms: &[String], weak: &std::collections::HashSet<String>, bundle: &Path) -> String {
    let mut c = String::from("typedef struct { const char *name; void *addr; } blood_sym;\n");
    c.push_str("extern int blood_rt_main(const unsigned char *, unsigned long, const blood_sym *, unsigned long);\n");
    for (i, s) in syms.iter().enumerate() {
        let w = if weak.contains(s) { "__attribute__((weak)) " } else { "" };
        c.push_str(&format!("{}extern char blood_sym_{}[] __asm__(\"{}\");\n", w, i, s));
    }
    c.push_str("static const blood_sym blood_syms[] = {\n");
    for (i, s) in syms.iter().enumerate() {
        c.push_str(&format!("    {{\"{}\", (void *)blood_sym_{}}},\n", s, i));
    }
    c.push_str("    {0, 0}\n};\n");
    let quoted = bundle.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    c.push_str(&format!(
        "__asm__(\".section .rodata.blood_bundle,\\\"a\\\"\\n.balign 16\\nblood_bundle_start:\\n.incbin \\\"{}\\\"\\nblood_bundle_end:\\n.previous\\n\");\n",
        quoted.replace('\\', "\\\\").replace('"', "\\\"")
    ));
    c.push_str("extern const unsigned char blood_bundle_start[] __asm__(\"blood_bundle_start\");\n");
    c.push_str("extern const unsigned char blood_bundle_end[] __asm__(\"blood_bundle_end\");\n");
    c.push_str(&format!(
        "int main(void) {{ return blood_rt_main(blood_bundle_start, (unsigned long)(blood_bundle_end - blood_bundle_start), blood_syms, {}); }}\n",
        syms.len()
    ));
    c
}

/// Names the linker reports as undefined, in GNU ld's or lld's words.
fn undefined_symbols(log: &str) -> Vec<String> {
    let mut out = vec![];
    for line in log.lines() {
        let name = if let Some(i) = line.find("undefined reference to `") {
            line[i + 24..].split('\'').next()
        } else if let Some(i) = line.find("undefined symbol: ") {
            Some(line[i + 18..].trim())
        } else {
            None
        };
        if let Some(n) = name {
            out.push(n.to_string());
        }
    }
    out
}

/// Links the program into an executable with the C compiler driver: the runtime archive, the
/// program's bundle, and the packages' C sources. A wrapper driver can add objects and libraries
/// to the final link, as with Blood.
fn link_native(prog: &Program, bundle: Bundle, out: &str) -> Result<(), String> {
    let cc = find_cc().ok_or("B2_DIRECT_LD=0 needs a clang on PATH")?;
    let rt = runtime_archive()?;
    let work = std::env::temp_dir().join(format!("blood-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {}", work.display(), e))?;
    let result = (|| -> Result<(), String> {
        let bundle_path = work.join("bundle.bin");
        std::fs::write(&bundle_path, encode_bundle(&bundle)).map_err(|e| e.to_string())?;
        let run = |cmd: &mut std::process::Command| -> Result<String, String> {
            let o = cmd.output().map_err(|e| format!("{}: {}", cc.display(), e))?;
            let log = String::from_utf8_lossy(&o.stderr).into_owned() + &String::from_utf8_lossy(&o.stdout);
            if o.status.success() { Ok(log) } else { Err(log) }
        };
        let mut objs = vec![];
        for p in &prog.packages {
            for (k, src) in p.c_sources.iter().enumerate() {
                let o = work.join(format!("{}-{}.o", p.name.replace(['/', '.'], "_"), k));
                let path = p.dir.join(src);
                let mut cmd = std::process::Command::new(&cc);
                cmd.args(["-c", "-O2", "-w", "-I"]).arg(path.parent().unwrap_or(&p.dir)).arg(&path).arg("-o").arg(&o);
                run(&mut cmd).map_err(|log| format!("{}: C compilation failed\n{}", path.display(), log))?;
                objs.push(o);
            }
        }
        let syms = extern_symbols(prog);
        let mut weak = std::collections::HashSet::new();
        for _ in 0..3 {
            let stub = work.join("main.c");
            std::fs::write(&stub, link_stub(&syms, &weak, &bundle_path)).map_err(|e| e.to_string())?;
            let stub_o = work.join("main.o");
            let mut cmd = std::process::Command::new(&cc);
            cmd.args(["-c", "-O1", "-w"]).arg(&stub).arg("-o").arg(&stub_o);
            run(&mut cmd).map_err(|log| format!("compiling the entry stub failed\n{}", log))?;
            let mut cmd = std::process::Command::new(&cc);
            cmd.arg(&stub_o).args(&objs).arg(&rt).arg("-o").arg(out);
            cmd.args(["-lpthread", "-ldl", "-lrt", "-lutil", "-lm"]);
            match run(&mut cmd) {
                Ok(_) => return Ok(()),
                Err(log) => {
                    // extern declarations nothing defines stay unresolved, as unused ones are in Blood
                    let missing: Vec<String> =
                        undefined_symbols(&log).into_iter().filter(|s| syms.contains(s) && !weak.contains(s)).collect();
                    if missing.is_empty() {
                        return Err(format!("linking {} failed\n{}", out, log));
                    }
                    weak.extend(missing);
                }
            }
        }
        Err(format!("linking {} failed", out))
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn main_inner() -> i32 {
    let t0 = std::time::Instant::now();
    if let Some(b) = read_own_bundle() {
        let timing = std::env::var_os("BLOOD_TIME").is_some();
        if timing {
            eprintln!("bundle read {:?}", t0.elapsed());
        }
        let mut prog = Program::new();
        if timing {
            eprintln!("prelude {:?}", t0.elapsed());
        }
        for (pkg, path, src) in &b.files {
            prog.load_source(path, src, pkg);
        }
        if timing {
            eprintln!("parsed {:?}", t0.elapsed());
        }
        prog.finish();
        if timing {
            eprintln!("finished {:?}", t0.elapsed());
        }
        if !prog.errors.is_empty() {
            eprintln!("{}", prog.errors.join("\n"));
            return 1;
        }
        let args: Vec<String> = std::env::args().skip(1).collect();
        return run_entry(prog, &b.entry.clone(), args, &b.c_libs);
    }
    let mut args: Vec<String> = std::env::args().collect();
    // `--db STORE`: where `load DIR` records the workspace later commands use
    let mut db: Option<PathBuf> = None;
    if let Some(k) = args.iter().position(|a| a == "--db") {
        if k + 1 < args.len() {
            db = Some(PathBuf::from(&args[k + 1]));
            args.drain(k..k + 2);
        }
    }
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("help");
    if cmd == "__bench-parse" {
        let srcs: Vec<(String, Vec<u8>)> = args[2..].iter().map(|f| (f.clone(), std::fs::read(f).unwrap())).collect();
        let t = std::time::Instant::now();
        let mut n = 0;
        for (_, s) in &srcs {
            n += crate::lexer::lex(s).map(|t| t.len()).unwrap_or(0);
        }
        let lex = t.elapsed();
        let t = std::time::Instant::now();
        for (p, s) in &srcs {
            let _ = crate::parser::parse_source(p, s);
        }
        let both = t.elapsed();
        let t = std::time::Instant::now();
        let mut prog = Program::new();
        for (p, s) in &srcs {
            prog.load_source(p, s, "x");
        }
        eprintln!("{} tokens; lex {:?}; lex+parse {:?}; load {:?}", n, lex, both, t.elapsed());
        return 0;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let loaded = db.as_ref().and_then(|d| std::fs::read_to_string(d.join("workspace")).ok()).map(|s| PathBuf::from(s.trim()));
    let root = || match find_root(&cwd).or_else(|| loaded.clone()) {
        Some(r) => r,
        None => {
            eprintln!("blood: no workspace.blood or package.blood found");
            std::process::exit(1);
        }
    };
    match cmd {
        "--version" | "version" | "-V" => {
            println!("{}", VERSION);
            0
        }
        "load" | "fetch" => {
            let r = match args.get(2) {
                Some(d) => match find_root(Path::new(d)) {
                    Some(r) => std::fs::canonicalize(&r).unwrap_or(r),
                    None => {
                        eprintln!("blood: no workspace.blood or package.blood in {}", d);
                        return 1;
                    }
                },
                None => root(),
            };
            if let Some(d) = &db {
                let _ = std::fs::create_dir_all(d);
                let _ = std::fs::write(d.join("workspace"), r.to_string_lossy().as_bytes());
            }
            match load_program(&r) {
                Ok(p) => {
                    println!("loaded {} packages", p.packages.len());
                    0
                }
                Err(e) => {
                    eprintln!("{}", e);
                    1
                }
            }
        }
        "check" => cmd_check(&root()),
        "test" => {
            let mut filter = None;
            let mut files = vec![];
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "-k" => {
                        filter = args.get(i + 1).cloned();
                        i += 1;
                    }
                    a if a.starts_with("--") => {}
                    a => files.push(a.to_string()),
                }
                i += 1;
            }
            cmd_test(&root(), filter, files)
        }
        "build" => {
            let mut entry = None;
            let mut out = None;
            let mut target = String::new();
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "-o" => {
                        out = args.get(i + 1).cloned();
                        i += 1;
                    }
                    "--target" => {
                        target = args.get(i + 1).cloned().unwrap_or_default();
                        i += 1;
                    }
                    "--emit-header" | "--std-store" => i += 1,
                    a if a.starts_with("--") => {}
                    a => entry = Some(a.to_string()),
                }
                i += 1;
            }
            let r = root();
            let entry = entry.or_else(|| {
                let p = load_program(&r).ok()?;
                p.packages.iter().find_map(|p| p.entry.clone())
            });
            match (entry, out) {
                (Some(e), Some(o)) if target.starts_with("wasm32") => cmd_build_wasm(&r, &e, &o),
                (Some(e), Some(o)) => cmd_build(&r, &e, &o),
                (Some(_), None) => 0,
                _ => {
                    eprintln!("usage: blood build ENTRY -o OUT");
                    2
                }
            }
        }
        "run" => {
            let r = root();
            let prog = match load_program(&r) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("{}", e);
                    return 1;
                }
            };
            let mut rest: Vec<String> = args[2..].to_vec();
            let entry = if rest.first().map(|e| prog.fn_by_name(e).is_some()).unwrap_or(false) {
                rest.remove(0)
            } else {
                match prog.packages.iter().find_map(|p| p.entry.clone()) {
                    Some(e) => e,
                    None => {
                        eprintln!("blood: no entry");
                        return 2;
                    }
                }
            };
            if rest.first().map(|s| s == "--").unwrap_or(false) {
                rest.remove(0);
            }
            run_entry(prog, &entry, rest, &[])
        }
        _ => {
            eprintln!(
                "usage: blood [--db STORE] [--version|load [DIR]|check|test [-k NAME] [FILE]|build ENTRY [--target wasm32-unknown-unknown] -o OUT|run [ENTRY] [ARGS]]"
            );
            2
        }
    }
}

const STACK: u64 = 1 << 30;

/// The interpreter recurses deeply, so it needs a big stack. Running it on a helper thread would make the
/// process multithreaded, which breaks unshare(CLONE_NEWUSER) and fork-heavy programs, so the main thread's
/// stack limit is raised and the program re-executes itself once.
fn ensure_stack() -> bool {
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_STACK, &mut rl) != 0 {
            return false;
        }
        if rl.rlim_cur == libc::RLIM_INFINITY || rl.rlim_cur as u64 >= STACK {
            return true;
        }
        if std::env::var_os("TRANSFUSION_REEXEC").is_some() {
            return false;
        }
        let want = if rl.rlim_max == libc::RLIM_INFINITY || rl.rlim_max as u64 >= STACK { STACK as libc::rlim_t } else { rl.rlim_max };
        let old = rl.rlim_cur;
        rl.rlim_cur = want;
        if libc::setrlimit(libc::RLIMIT_STACK, &rl) != 0 || (want as u64) < STACK {
            return false;
        }
        use std::os::unix::process::CommandExt;
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(_) => return false,
        };
        let mut args = std::env::args_os();
        let argv0 = args.next().unwrap_or_default();
        let err = std::process::Command::new(exe).arg0(argv0).args(args).env("TRANSFUSION_REEXEC", old.to_string()).exec();
        let _ = err;
        false
    }
}

/// The `blood` command line, and the start of a built program.
pub fn main() {
    interp::start_profiler();
    if ensure_stack() {
        if std::env::var_os("TRANSFUSION_REEXEC").is_some() {
            unsafe { std::env::remove_var("TRANSFUSION_REEXEC") };
        }
        let code = main_inner();
        std::process::exit(code);
    }
    let child = std::thread::Builder::new().stack_size(STACK as usize).spawn(main_inner).unwrap();
    let code = child.join().unwrap_or(101);
    std::process::exit(code);
}
