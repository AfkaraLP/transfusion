// Calls into C for `extern service` methods (x86_64 / aarch64 SysV-style integer ABI).
use crate::ast::{ExprKind, FnDecl, Mode, TypeExpr};
use crate::interp::*;
use crate::program::*;
use crate::shared::Rc;
use crate::stdlib::*;
use crate::value::*;
use std::collections::HashMap;
use std::ffi::CString;

#[derive(Clone)]
pub struct Ffi {
    /// `dlopen` handles, as addresses: they are valid in every thread.
    pub libs: Vec<usize>,
    syms: HashMap<String, usize>,
}

impl Ffi {
    pub fn new() -> Ffi {
        Ffi { libs: vec![], syms: HashMap::new() }
    }
    pub fn load_lib(&mut self, path: &str) -> Result<(), String> {
        let c = CString::new(path).unwrap();
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        if h.is_null() {
            let e = unsafe { std::ffi::CStr::from_ptr(libc::dlerror()) }.to_string_lossy().into_owned();
            return Err(e);
        }
        self.libs.push(h as usize);
        Ok(())
    }
    pub fn lookup(&mut self, name: &str) -> Option<usize> {
        if let Some(p) = self.syms.get(name) {
            return Some(*p);
        }
        if let Some(p) = crate::LINKED.get().and_then(|l| l.syms.get(name)) {
            self.syms.insert(name.to_string(), *p);
            return Some(*p);
        }
        let c = CString::new(name).ok()?;
        let mut p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) };
        if p.is_null() {
            for h in &self.libs {
                p = unsafe { libc::dlsym(*h as *mut libc::c_void, c.as_ptr()) };
                if !p.is_null() {
                    break;
                }
            }
        }
        if p.is_null() {
            return None;
        }
        self.syms.insert(name.to_string(), p as usize);
        Some(p as usize)
    }
}

pub fn cstr_ptr(_it: &mut Interp, v: &Value) -> R<Value> {
    let b = v.as_bytes().unwrap_or(b"").to_vec();
    let c = CString::new(b.into_iter().filter(|c| *c != 0).collect::<Vec<u8>>()).unwrap();
    let p = c.into_raw();
    Ok(Value::u64(p as u64))
}

#[derive(Clone, Debug)]
enum CTy {
    Int(IntTy, usize),
    Bool,
    F64,
    F32,
    Ptr,
    Array(Box<CTy>, usize),
    Struct(u32, Vec<(CTy, usize)>, usize, usize), // fields with offsets, size, align
}

impl CTy {
    fn size(&self) -> usize {
        match self {
            CTy::Int(_, s) => *s,
            CTy::Bool => 1,
            CTy::F64 | CTy::Ptr => 8,
            CTy::F32 => 4,
            CTy::Array(e, n) => e.size() * n,
            CTy::Struct(_, _, s, _) => *s,
        }
    }
    fn align(&self) -> usize {
        match self {
            CTy::Array(e, _) => e.align(),
            CTy::Struct(_, _, _, a) => *a,
            other => other.size().max(1),
        }
    }
}

fn array_len(it: &mut Interp, ns: &[String], e: &crate::ast::Expr) -> usize {
    match &e.kind {
        ExprKind::Int(v, _) => *v as usize,
        _ => {
            let prog = it.prog.clone();
            let (node, n, _) = crate::compile::Compiler::compile_expr_standalone(&prog, ns, e, "<array len>");
            let _ = n;
            match it.eval(&node) {
                Ok(v) => v.as_int().unwrap_or(0) as usize,
                Err(_) => 0,
            }
        }
    }
}

fn cty(it: &mut Interp, ns: &[String], t: &TypeExpr) -> CTy {
    match t {
        TypeExpr::Array(inner, n) => {
            let e = cty(it, ns, inner);
            let n = array_len(it, ns, n);
            CTy::Array(Box::new(e), n)
        }
        TypeExpr::Named { path, .. } => {
            let last = path.last().unwrap().as_str();
            if path.len() == 1 {
                if let Some(t) = IntTy::from_name(last) {
                    return CTy::Int(t, (t.bits() / 8) as usize);
                }
                match last {
                    "bool" => return CTy::Bool,
                    "f64" => return CTy::F64,
                    "f32" => return CTy::F32,
                    _ => {}
                }
            }
            if last == "CNfds" {
                return CTy::Int(IntTy::U64, 8);
            }
            let prog = it.prog.clone();
            match prog.lookup(ns, path) {
                Some((ItemRef::Struct(sid), n)) if n == path.len() => struct_cty(it, sid),
                _ => CTy::Ptr,
            }
        }
        _ => CTy::Ptr,
    }
}

fn struct_cty(it: &mut Interp, sid: u32) -> CTy {
    let prog = it.prog.clone();
    let sd = &prog.structs[sid as usize];
    let mut off = 0usize;
    let mut align = 1usize;
    let mut fields = vec![];
    for f in &sd.ast.fields {
        let c = cty(it, &sd.ns, &f.ty);
        let a = c.align();
        off = (off + a - 1) / a * a;
        align = align.max(a);
        let sz = c.size();
        fields.push((c, off));
        off += sz;
    }
    let size = (off + align - 1) / align * align;
    CTy::Struct(sid, fields, size.max(1), align)
}

fn put_int(buf: &mut [u8], off: usize, size: usize, v: u64) {
    let b = v.to_le_bytes();
    buf[off..off + size].copy_from_slice(&b[..size]);
}

fn get_int(buf: &[u8], off: usize, size: usize) -> u64 {
    let mut b = [0u8; 8];
    b[..size].copy_from_slice(&buf[off..off + size]);
    u64::from_le_bytes(b)
}

fn encode(c: &CTy, v: &Value, buf: &mut [u8], off: usize, keep: &mut Vec<CString>) {
    match c {
        CTy::Int(_, s) => put_int(buf, off, *s, v.as_int().unwrap_or(0) as u64),
        CTy::Bool => buf[off] = matches!(v, Value::Bool(true)) as u8,
        CTy::F64 => put_int(
            buf,
            off,
            8,
            match v {
                Value::F64(f) => f.to_bits(),
                _ => 0,
            },
        ),
        CTy::F32 => put_int(
            buf,
            off,
            4,
            match v {
                Value::F32(f) => f.to_bits() as u64,
                _ => 0,
            },
        ),
        CTy::Ptr => {
            let p = match v {
                Value::Str(b) | Value::CStr(b) | Value::Bytes(b) => {
                    let c = CString::new(b.iter().copied().filter(|c| *c != 0).collect::<Vec<u8>>()).unwrap();
                    let p = c.as_ptr() as u64;
                    keep.push(c);
                    p
                }
                other => other.as_int().unwrap_or(0) as u64,
            };
            put_int(buf, off, 8, p)
        }
        CTy::Array(e, n) => {
            let es = e.size();
            match v {
                Value::List(l) => {
                    for (i, x) in l.iter().take(*n).enumerate() {
                        encode(e, x, buf, off + i * es, keep);
                    }
                }
                Value::Bytes(b) | Value::Str(b) => {
                    for (i, x) in b.iter().take(*n).enumerate() {
                        encode(e, &Value::u8(*x), buf, off + i * es, keep);
                    }
                }
                _ => {}
            }
        }
        CTy::Struct(_, fields, _, _) => {
            if let Value::Struct(o) = v {
                for ((fc, fo), x) in fields.iter().zip(o.fields.iter()) {
                    encode(fc, x, buf, off + fo, keep);
                }
            }
        }
    }
}

fn decode(c: &CTy, old: &Value, buf: &[u8], off: usize) -> Value {
    match c {
        CTy::Int(t, s) => {
            let raw = get_int(buf, off, *s);
            let iv = if t.signed() {
                let shift = 64 - 8 * *s as u32;
                ((raw << shift) as i64 >> shift) as i128
            } else {
                raw as i128
            };
            Value::Int(t.wrap(iv), *t)
        }
        CTy::Bool => Value::Bool(buf[off] != 0),
        CTy::F64 => Value::F64(f64::from_bits(get_int(buf, off, 8))),
        CTy::F32 => Value::F32(f32::from_bits(get_int(buf, off, 4) as u32)),
        CTy::Ptr => match old {
            Value::Str(_) | Value::CStr(_) | Value::Bytes(_) => old.clone(),
            _ => Value::u64(get_int(buf, off, 8)),
        },
        CTy::Array(e, n) => {
            let es = e.size();
            if let (CTy::Int(IntTy::U8, _), Value::Bytes(_)) = (&**e, old) {
                return Value::bytes(buf[off..off + n].to_vec());
            }
            let olds: Vec<Value> = match old {
                Value::List(l) => l.to_vec(),
                _ => vec![],
            };
            Value::list((0..*n).map(|i| decode(e, olds.get(i).unwrap_or(&Value::Unit), buf, off + i * es)).collect())
        }
        CTy::Struct(sid, fields, _, _) => {
            let olds: Vec<Value> = match old {
                Value::Struct(o) => o.fields.clone(),
                _ => vec![],
            };
            Value::Struct(Rc::new(Obj {
                ty: *sid,
                fields: fields
                    .iter()
                    .enumerate()
                    .map(|(i, (fc, fo))| decode(fc, olds.get(i).unwrap_or(&Value::Unit), buf, off + fo))
                    .collect(),
            }))
        }
    }
}

enum Back {
    Bytes(usize, Vec<u8>),
    Struct(usize, CTy, Vec<u8>),
}

fn is_named(t: &TypeExpr, names: &[&str]) -> bool {
    matches!(t, TypeExpr::Named { path, .. } if names.contains(&path.last().unwrap().as_str()))
}

fn is_u8_slice(t: &TypeExpr) -> bool {
    match t {
        TypeExpr::Slice(i) | TypeExpr::Array(i, _) => is_named(i, &["u8"]),
        TypeExpr::View(i) => is_u8_slice(i),
        _ => false,
    }
}

pub fn call_extern(it: &mut Interp, ns: &[String], decl: &FnDecl, sym: &str, args: &mut Vec<Value>) -> R<Value> {
    let fp = match it.ffi.lookup(sym) {
        Some(p) => p,
        None => return trap(format!("ffi symbol not found: {}", sym)),
    };
    let mut raw: Vec<u64> = vec![];
    let mut keep_c: Vec<CString> = vec![];
    let mut keep_b: Vec<Vec<u8>> = vec![];
    let mut keep_pp: Vec<Vec<*const libc::c_char>> = vec![];
    let mut backs: Vec<Back> = vec![];
    for (i, p) in decl.params.iter().enumerate() {
        let v = args.get(i).cloned().unwrap_or(Value::Unit);
        let ty = match &p.ty {
            Some(t) => t.clone(),
            None => TypeExpr::Infer,
        };
        let is_mut = p.mode == Mode::Mut;
        if is_u8_slice(&ty) || is_named(&ty, &["str"]) && !matches!(v, Value::CStr(_)) && is_u8_slice_like_param(&ty) {
            let b = v.as_bytes().map(|x| x.to_vec()).unwrap_or_else(|| match &v {
                Value::List(l) => l.iter().map(|x| x.as_int().unwrap_or(0) as u8).collect(),
                _ => vec![],
            });
            let mut b = b;
            b.push(0);
            raw.push(b.as_ptr() as u64);
            raw.push((b.len() - 1) as u64);
            if is_mut {
                backs.push(Back::Bytes(i, b.clone()));
                // pointer must refer to the buffer we read back: keep it in backs
                let last = raw.len();
                if let Some(Back::Bytes(_, bb)) = backs.last() {
                    raw[last - 2] = bb.as_ptr() as u64;
                }
            } else {
                keep_b.push(b);
            }
            continue;
        }
        if is_named(&ty, &["CStr", "str"]) {
            let b = v.as_bytes().unwrap_or(b"").to_vec();
            let c = CString::new(b.into_iter().filter(|c| *c != 0).collect::<Vec<u8>>()).unwrap();
            raw.push(c.as_ptr() as u64);
            keep_c.push(c);
            continue;
        }
        if let TypeExpr::Named { path, args: targs } = &ty {
            let last = path.last().unwrap().as_str();
            if last == "Vec" && targs.first().map(|t| is_named(t, &["str"])).unwrap_or(false) {
                let ss = strs(&[v.clone()], 0).unwrap_or_default();
                let cs: Vec<CString> =
                    ss.iter().map(|s| CString::new(s.bytes().filter(|c| *c != 0).collect::<Vec<u8>>()).unwrap()).collect();
                let mut ps: Vec<*const libc::c_char> = cs.iter().map(|c| c.as_ptr()).collect();
                ps.push(std::ptr::null());
                raw.push(ps.as_ptr() as u64);
                keep_c.extend(cs);
                keep_pp.push(ps);
                continue;
            }
            if last == "Option" {
                match v.as_option() {
                    Some(Some(inner)) => {
                        let inner = inner.clone();
                        let it_ty = targs.first().cloned().unwrap_or(TypeExpr::Infer);
                        let c = cty(it, ns, &it_ty);
                        let mut buf = vec![0u8; c.size()];
                        encode(&c, &inner, &mut buf, 0, &mut keep_c);
                        raw.push(buf.as_ptr() as u64);
                        keep_b.push(buf);
                    }
                    _ => raw.push(0),
                }
                continue;
            }
        }
        let c = cty(it, ns, &ty);
        match &c {
            CTy::Struct(..) | CTy::Array(..) => {
                let mut buf = vec![0u8; c.size().max(8)];
                encode(&c, &v, &mut buf, 0, &mut keep_c);
                raw.push(buf.as_ptr() as u64);
                if is_mut {
                    backs.push(Back::Struct(i, c.clone(), buf));
                    let last = raw.len();
                    if let Some(Back::Struct(_, _, bb)) = backs.last() {
                        raw[last - 1] = bb.as_ptr() as u64;
                    }
                } else {
                    keep_b.push(buf);
                }
            }
            CTy::F64 | CTy::F32 => return trap(format!("ffi: float arguments unsupported ({})", sym)),
            CTy::Bool => raw.push(matches!(v, Value::Bool(true)) as u64),
            CTy::Ptr => match &v {
                Value::Str(b) | Value::CStr(b) | Value::Bytes(b) => {
                    let c = CString::new(b.iter().copied().filter(|c| *c != 0).collect::<Vec<u8>>()).unwrap();
                    raw.push(c.as_ptr() as u64);
                    keep_c.push(c);
                }
                other => raw.push(other.as_int().unwrap_or(0) as u64),
            },
            CTy::Int(_, _) => {
                let x = match &v {
                    Value::Struct(o) if o.fields.len() == 1 => o.fields[0].as_int().unwrap_or(0),
                    other => other.as_int().unwrap_or(0),
                };
                raw.push(x as i64 as u64);
            }
        }
    }
    if raw.len() > 24 {
        return trap(format!("ffi: too many arguments for {}", sym));
    }
    raw.resize(24, 0);
    unsafe { *libc::__errno_location() = 0 };
    // extra integer arguments past the callee's arity are harmless in the SysV ABI
    type F24 = unsafe extern "C" fn(
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
    ) -> u64;
    let f: F24 = unsafe { std::mem::transmute(fp) };
    let r = unsafe {
        f(
            raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7], raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14],
            raw[15], raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23],
        )
    };
    let err = unsafe { *libc::__errno_location() };
    // write back mut params
    for b in backs {
        match b {
            Back::Bytes(i, buf) => {
                let n = buf.len() - 1;
                match &mut args[i] {
                    Value::Bytes(x) | Value::Str(x) => {
                        let x = Rc::make_mut(x);
                        let m = n.min(x.len());
                        x[..m].copy_from_slice(&buf[..m]);
                    }
                    Value::List(l) => {
                        let l = Rc::make_mut(l);
                        for k in 0..n.min(l.len()) {
                            l[k] = Value::u8(buf[k]);
                        }
                    }
                    _ => {}
                }
            }
            Back::Struct(i, c, buf) => {
                let old = args[i].clone();
                args[i] = decode(&c, &old, &buf, 0);
            }
        }
    }
    drop(keep_c);
    drop(keep_b);
    drop(keep_pp);
    // return value
    let ret = match &decl.ret {
        None => Value::Unit,
        Some(TypeExpr::Tuple(t)) if t.is_empty() => Value::Unit,
        Some(t) => {
            if let TypeExpr::Named { path, args: targs } = t {
                let last = path.last().unwrap().as_str();
                if last == "Option" && targs.first().map(|x| is_named(x, &["str"])).unwrap_or(false) {
                    if r == 0 {
                        return Ok(Value::none());
                    }
                    let s = unsafe { std::ffi::CStr::from_ptr(r as *const libc::c_char) }.to_bytes().to_vec();
                    return Ok(Value::some(Value::Str(Rc::new(s))));
                }
                if last == "str" {
                    if r == 0 {
                        return Ok(Value::str(""));
                    }
                    let s = unsafe { std::ffi::CStr::from_ptr(r as *const libc::c_char) }.to_bytes().to_vec();
                    return Ok(Value::Str(Rc::new(s)));
                }
            }
            match cty(it, ns, t) {
                CTy::Int(ty, size) => {
                    let shift = 64 - 8 * size as u32;
                    let iv = if ty.signed() { ((r << shift) as i64 >> shift) as i128 } else { ((r << shift) >> shift) as i128 };
                    Value::Int(ty.wrap(iv), ty)
                }
                CTy::Bool => Value::Bool(r & 0xff != 0),
                _ => Value::u64(r),
            }
        }
    };
    if !decl.fails.is_empty() {
        if let Some(iv) = ret.as_int() {
            if iv == -1 {
                return Err(it.errno_err(err));
            }
        }
    }
    Ok(ret)
}

fn is_u8_slice_like_param(_t: &TypeExpr) -> bool {
    // `str` parameters of user externs are passed as (ptr, len) like [u8]
    true
}

/// Compile and load C sources of a package (Ffi.common.c_sources) as a shared object.
pub fn build_c_sources(it: &mut Interp, pkg_dir: &std::path::Path, sources: &[String]) -> Result<std::path::PathBuf, String> {
    if sources.is_empty() {
        return Err("no sources".into());
    }
    let cache = std::env::var("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(std::env::var("HOME").unwrap_or("/tmp".into())).join(".cache"));
    let dir = cache.join("transfusion");
    let _ = std::fs::create_dir_all(&dir);
    let mut key = String::new();
    for s in sources {
        let p = pkg_dir.join(s);
        let data = std::fs::read(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
        key.push_str(&hex(&crate::codec::sha256(&data)[..8]));
    }
    key.push_str("v2");
    let tag = hex(&crate::codec::sha256(key.as_bytes())[..12]);
    let out = dir.join(format!("lib{}.so", &tag));
    if !out.exists() {
        let src_dir = dir.join(format!("src-{}", &tag));
        let _ = std::fs::create_dir_all(&src_dir);
        let mut cmd = std::process::Command::new(std::env::var("CC").unwrap_or("cc".into()));
        let tmp_out = dir.join(format!("lib{}.so.tmp{}", &tag, std::process::id()));
        cmd.arg("-shared").arg("-fPIC").arg("-O2").arg("-w").arg("-o").arg(&tmp_out);
        for s in sources {
            let p = pkg_dir.join(s);
            let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
            // the symbols must be visible to dlsym
            let text = text.replace("visibility(\"hidden\")", "visibility(\"default\")");
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            let dst = src_dir.join(&name);
            std::fs::write(&dst, text).map_err(|e| e.to_string())?;
            cmd.arg("-I").arg(p.parent().unwrap());
            cmd.arg(&dst);
        }
        cmd.arg("-lm").arg("-lpthread");
        let st = cmd.status().map_err(|e| format!("cc: {}", e))?;
        if !st.success() {
            return Err("C compilation failed".into());
        }
        std::fs::rename(&tmp_out, &out).map_err(|e| e.to_string())?;
    }
    it.ffi.load_lib(&out.to_string_lossy())?;
    Ok(out)
}
