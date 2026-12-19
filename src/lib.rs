//! transfusion: an interpreter for the Blood language, and the runtime of the programs it builds.
pub mod ast;
pub mod cli;
pub mod codec;
pub mod compile;
pub mod ffi;
pub mod gil;
pub mod interp;
pub mod ir;
pub mod json;
pub mod lexer;
pub mod methods;
pub mod net;
pub mod parser;
pub mod prelude;
pub mod program;
pub mod shared;
pub mod simd;
pub mod stdlib;
pub mod sys;
pub mod value;
pub mod wasm;

use std::sync::OnceLock;

/// A program linked into an executable by `blood build` with a C toolchain: its source bundle, and
/// the addresses of the native functions its `extern` declarations name.
pub struct Linked {
    pub bundle: &'static [u8],
    pub syms: std::collections::HashMap<String, usize>,
}

pub static LINKED: OnceLock<Linked> = OnceLock::new();

#[repr(C)]
pub struct BloodSym {
    name: *const std::ffi::c_char,
    addr: *const std::ffi::c_void,
}

/// The entry point of a linked executable: its generated `main` passes the bundle and symbol table.
///
/// # Safety
/// `bundle` must point to `len` bytes, and `syms` to `n` entries whose names are C strings, all
/// living for the rest of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn blood_rt_main(bundle: *const u8, len: usize, syms: *const BloodSym, n: usize) -> i32 {
    let bundle = unsafe { std::slice::from_raw_parts(bundle, len) };
    let mut map = std::collections::HashMap::new();
    for s in unsafe { std::slice::from_raw_parts(syms, n) } {
        if !s.addr.is_null() {
            let name = unsafe { std::ffi::CStr::from_ptr(s.name) }.to_string_lossy().into_owned();
            map.insert(name, s.addr as usize);
        }
    }
    let _ = LINKED.set(Linked { bundle, syms: map });
    cli::main();
    0
}
