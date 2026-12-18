// Embed the package store (pkg/) so the binary needs no files beside it.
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
}
