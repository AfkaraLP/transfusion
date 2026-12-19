// Embed the package store (pkg/) so the binary needs no files beside it, and, in release builds, the
// runtime as a static library: `blood build` links it with a program's native code through a C toolchain.
use std::io::Write;
use std::path::Path;

fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            walk(&p, root, out);
        } else {
            out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
        }
    }
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("pkg");
    println!("cargo:rerun-if-changed=pkg");
    let mut files = vec![];
    walk(&root, &root, &mut files);
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("pkg_store.rs");
    let mut f = std::fs::File::create(out).unwrap();
    writeln!(f, "pub static PKG_STORE: &[(&str, &[u8])] = &[").unwrap();
    for rel in &files {
        let abs = root.join(rel);
        println!("cargo:rerun-if-changed={}", abs.display());
        writeln!(f, "    ({:?}, include_bytes!({:?})),", rel, abs.to_string_lossy()).unwrap();
    }
    writeln!(f, "];").unwrap();
    let rt = Path::new(&std::env::var("OUT_DIR").unwrap()).join("runtime.rs");
    let archive = build_runtime();
    let text = match &archive {
        Some(a) => format!("pub static RUNTIME: &[u8] = include_bytes!({:?});\n", a.to_string_lossy()),
        None => "pub static RUNTIME: &[u8] = &[];\n".to_string(),
    };
    std::fs::write(rt, text).unwrap();
}

/// Builds this package's library as a static archive with a second cargo, then strips and gzips it.
/// TRANSFUSION_RUNTIME=0 skips it (as debug builds do unless it is 1).
fn build_runtime() -> Option<std::path::PathBuf> {
    println!("cargo:rerun-if-env-changed=TRANSFUSION_RUNTIME");
    if std::env::var_os("TRANSFUSION_INNER").is_some() {
        return None;
    }
    let profile = std::env::var("PROFILE").unwrap_or_default();
    match std::env::var("TRANSFUSION_RUNTIME").as_deref() {
        Ok("0") => return None,
        Ok("1") => {}
        _ if profile != "release" => return None,
        _ => {}
    }
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target = std::env::var("TARGET").unwrap();
    let dir = out.join("runtime");
    let mut cmd = std::process::Command::new(std::env::var("CARGO").unwrap_or("cargo".into()));
    cmd.args(["rustc", "--offline", "--lib", "--crate-type", "staticlib", "--target", &target, "--target-dir"]);
    cmd.arg(&dir).current_dir(env!("CARGO_MANIFEST_DIR")).env("TRANSFUSION_INNER", "1");
    if profile == "release" {
        cmd.arg("--release");
    }
    let st = cmd.status().ok()?;
    if !st.success() {
        println!("cargo:warning=building the static runtime failed; `blood build` will not link native code");
        return None;
    }
    let a = dir.join(&target).join(&profile).join("libtransfusion.a");
    let stripped = out.join("libblood_rt.a");
    std::fs::copy(&a, &stripped).ok()?;
    let strip = std::env::var("STRIP").unwrap_or("strip".into());
    let _ = std::process::Command::new(strip).arg("--strip-debug").arg(&stripped).status();
    let gz = out.join("libblood_rt.a.gz");
    let f = std::fs::File::create(&gz).ok()?;
    match std::process::Command::new("gzip").args(["-9", "-n", "-c"]).arg(&stripped).stdout(f).status() {
        Ok(s) if s.success() => Some(gz),
        _ => Some(stripped),
    }
}
