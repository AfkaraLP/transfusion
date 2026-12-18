//! `build ENTRY --target wasm32-unknown-unknown --cdylib`: compiles the numeric subset of Blood that browser
//! libraries use (scalars, copy structs and enums, `Option`, fixed arrays and slices) straight to a
//! WebAssembly module with no imports. Slices cross the boundary as `(byte address, element count)`;
//! the module exports `memory`, `blood_alloc`, `blood_free`, `__wasm_call_ctors`,
//! `__blood_last_trap_ptr` and every `@export` function in the entry's root namespace.
//!
//! Values: scalars and payloadless enums live in wasm locals; a slice is two i32 locals; structs, arrays,
//! payload enums and options live in linear memory (a frame on a shadow stack) and are handled by address.
//! A `mut` parameter is passed by address and written in place.

use crate::ast::*;
use crate::interp::Interp;
use crate::program::*;
use crate::value::*;
use std::collections::HashMap;
use std::rc::Rc;

// ---------------------------------------------------------------- encoding

const I32: u8 = 0x7f;
const I64: u8 = 0x7e;
const F32: u8 = 0x7d;
const F64: u8 = 0x7c;

fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            return;
        }
    }
}

fn name_bytes(out: &mut Vec<u8>, s: &str) {
    uleb(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    uleb(out, body.len() as u64);
    out.extend_from_slice(body);
}

// ---------------------------------------------------------------- types

#[derive(Clone, Debug, PartialEq)]
pub enum Ty {
    Unit,
    Never,
    Bool,
    Int(IntTy),
    F32,
    F64,
    /// An integer or float literal whose type the context decides.
    IntLit,
    FloatLit,
    Struct(u32),
    Enum(u32),
    Opt(Rc<Ty>),
    Array(Rc<Ty>, u32),
    Slice(Rc<Ty>),
}

impl Ty {
    fn is_lit(&self) -> bool {
        matches!(self, Ty::IntLit | Ty::FloatLit)
    }
    fn is_float(&self) -> bool {
        matches!(self, Ty::F32 | Ty::F64 | Ty::FloatLit)
    }
    fn is_int(&self) -> bool {
        matches!(self, Ty::Int(_) | Ty::IntLit)
    }
    fn concrete(&self) -> Option<Ty> {
        if self.is_lit() || *self == Ty::Never {
            None
        } else {
            Some(self.clone())
        }
    }
}

/// How a value of a type is carried.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Class {
    Unit,
    Scalar(u8),
    Slice,
    Agg,
}

#[derive(Clone)]
struct StructLayout {
    names: Vec<String>,
    tys: Vec<Ty>,
    offs: Vec<u32>,
    defaults: Vec<Option<Expr>>,
    size: u32,
    align: u32,
}

#[derive(Clone)]
struct VariantLayout {
    name: String,
    names: Vec<String>,
    tys: Vec<Ty>,
    offs: Vec<u32>,
    tag: u32,
}

#[derive(Clone)]
struct EnumLayout {
    variants: Vec<VariantLayout>,
    /// No variant carries data: the value is its tag in an i32.
    plain: bool,
    size: u32,
    align: u32,
}

fn align_up(x: u32, a: u32) -> u32 {
    (x + a - 1) / a * a
}

type CResult<T> = Result<T, String>;

fn err<T>(line: u32, msg: impl Into<String>) -> CResult<T> {
    Err(format!("line {}: {}", line, msg.into()))
}

// ---------------------------------------------------------------- module

const DATA_BASE: u32 = 1024;
/// Free-list heads of the allocator, one per power-of-two size class.
const FREE_HEADS: u32 = 512;
const STACK_SIZE: u32 = 1 << 20;
const G_SP: u32 = 0;
const G_HEAP: u32 = 1;
const G_TRAP: u32 = 2;
const F_CTORS: u32 = 0;
const F_ALLOC: u32 = 1;
const F_FREE: u32 = 2;
const F_TRAP_PTR: u32 = 3;
const F_TRAP: u32 = 4;
const N_RUNTIME: u32 = 5;

struct Sig {
    params: Vec<(String, Ty, Mode)>,
    ret: Ty,
}

struct Func {
    ty: u32,
    locals: Vec<u8>,
    code: Vec<u8>,
}

pub struct Wasm {
    prog: Rc<Program>,
    it: Interp,
    structs: HashMap<u32, Rc<StructLayout>>,
    enums: HashMap<u32, Rc<EnumLayout>>,
    sigs: HashMap<u32, Rc<Sig>>,
    types: Vec<(Vec<u8>, Vec<u8>)>,
    funcs: Vec<Option<Func>>,
    fn_index: HashMap<u32, u32>,
    queue: Vec<u32>,
    data: Vec<u8>,
    strings: HashMap<String, u32>,
    const_addrs: HashMap<u32, u32>,
    exports: Vec<(String, u32)>,
}

fn prim(name: &str) -> Option<Ty> {
    Some(match name {
        "bool" => Ty::Bool,
        "f32" => Ty::F32,
        "f64" => Ty::F64,
        _ => Ty::Int(IntTy::from_name(name)?),
    })
}

impl Wasm {
    pub fn new(prog: Rc<Program>) -> Wasm {
        let it = Interp::new(prog.clone());
        Wasm {
            prog,
            it,
            structs: HashMap::new(),
            enums: HashMap::new(),
            sigs: HashMap::new(),
            types: vec![],
            funcs: (0..N_RUNTIME).map(|_| None).collect(),
            fn_index: HashMap::new(),
            queue: vec![],
            data: vec![],
            strings: HashMap::new(),
            const_addrs: HashMap::new(),
            exports: vec![],
        }
    }

    // ------------------------------------------------ types and layouts

    fn resolve_type(&mut self, ns: &[String], t: &TypeExpr, line: u32) -> CResult<Ty> {
        Ok(match t {
            TypeExpr::Named { path, args } => {
                if path.len() == 1 {
                    if let Some(p) = prim(&path[0]) {
                        return Ok(p);
                    }
                    if path[0] == "Option" && args.len() == 1 {
                        return Ok(Ty::Opt(Rc::new(self.resolve_type(ns, &args[0], line)?)));
                    }
                }
                match self.prog.lookup(ns, path) {
                    Some((ItemRef::Struct(s), n)) if n == path.len() => Ty::Struct(s),
                    Some((ItemRef::Enum(e), n)) if n == path.len() => Ty::Enum(e),
                    _ => return err(line, format!("unknown type {}", path.join("."))),
                }
            }
            TypeExpr::Slice(inner) | TypeExpr::View(inner) => match &**inner {
                TypeExpr::Slice(_) => return err(line, "nested slices are not supported"),
                _ => Ty::Slice(Rc::new(self.resolve_type(ns, inner, line)?)),
            },
            TypeExpr::Array(inner, n) => {
                let et = self.resolve_type(ns, inner, line)?;
                let n = self.const_u64(ns, n)?;
                Ty::Array(Rc::new(et), n as u32)
            }
            TypeExpr::Tuple(ts) if ts.is_empty() => Ty::Unit,
            _ => return err(line, format!("unsupported type {:?}", t)),
        })
    }

    /// The value of a constant integer expression (an array length).
    fn const_u64(&mut self, ns: &[String], e: &Expr) -> CResult<u64> {
        if let ExprKind::Int(v, _) = &e.kind {
            return Ok(*v as u64);
        }
        let (node, nslots, errs) = crate::compile::Compiler::compile_expr_standalone(&self.prog, ns, e, "<len>");
        if !errs.is_empty() {
            return err(e.line, errs.join("; "));
        }
        let v = self.it.eval_standalone(&node, nslots).map_err(|_| format!("line {}: cannot evaluate a length", e.line))?;
        v.as_int().map(|x| x as u64).ok_or_else(|| format!("line {}: a length must be an integer", e.line))
    }

    fn struct_layout(&mut self, id: u32) -> CResult<Rc<StructLayout>> {
        if let Some(l) = self.structs.get(&id) {
            return Ok(l.clone());
        }
        let prog = self.prog.clone();
        let sd = &prog.structs[id as usize];
        let mut l = StructLayout { names: vec![], tys: vec![], offs: vec![], defaults: vec![], size: 0, align: 1 };
        let mut off = 0;
        for f in &sd.ast.fields {
            let t = self.resolve_type(&sd.ns, &f.ty, 0).map_err(|e| format!("{}.{}: {}", sd.name, f.name, e))?;
            let (s, a) = self.size_align(&t)?;
            off = align_up(off, a);
            l.names.push(f.name.clone());
            l.tys.push(t);
            l.offs.push(off);
            l.defaults.push(f.default.clone());
            off += s;
            l.align = l.align.max(a);
        }
        l.size = align_up(off, l.align);
        let l = Rc::new(l);
        self.structs.insert(id, l.clone());
        Ok(l)
    }

    fn enum_layout(&mut self, id: u32) -> CResult<Rc<EnumLayout>> {
        if let Some(l) = self.enums.get(&id) {
            return Ok(l.clone());
        }
        let prog = self.prog.clone();
        let ed = &prog.enums[id as usize];
        let mut l = EnumLayout { variants: vec![], plain: true, size: 4, align: 4 };
        let mut next_tag: i128 = 0;
        for v in &ed.ast.variants {
            let mut vl = VariantLayout { name: v.name.clone(), names: vec![], tys: vec![], offs: vec![], tag: 0 };
            if let Some(val) = &v.value {
                next_tag = self.const_u64(&ed.ns, val)? as i128;
            }
            vl.tag = next_tag as u32;
            next_tag += 1;
            let fields: Vec<(String, TypeExpr)> = match &v.shape {
                VariantShape::Unit => vec![],
                VariantShape::Tuple(ts) => ts.iter().enumerate().map(|(i, t)| (i.to_string(), t.clone())).collect(),
                VariantShape::Struct(fs) => fs.iter().map(|f| (f.name.clone(), f.ty.clone())).collect(),
            };
            let mut off = 4;
            for (n, te) in fields {
                l.plain = false;
                let t = self.resolve_type(&ed.ns, &te, 0)?;
                let (s, a) = self.size_align(&t)?;
                off = align_up(off, a);
                vl.names.push(n);
                vl.tys.push(t);
                vl.offs.push(off);
                off += s;
                l.align = l.align.max(a);
            }
            l.size = l.size.max(off);
            l.variants.push(vl);
        }
        l.size = align_up(l.size, l.align);
        let l = Rc::new(l);
        self.enums.insert(id, l.clone());
        Ok(l)
    }

    fn size_align(&mut self, t: &Ty) -> CResult<(u32, u32)> {
        Ok(match t {
            Ty::Unit | Ty::Never => (0, 1),
            Ty::Bool => (1, 1),
            Ty::Int(it) => {
                let n = it.bits() / 8;
                (n, n)
            }
            Ty::IntLit => (8, 8),
            Ty::F32 => (4, 4),
            Ty::F64 | Ty::FloatLit => (8, 8),
            Ty::Slice(_) => (8, 4),
            Ty::Struct(s) => {
                let l = self.struct_layout(*s)?;
                (l.size, l.align)
            }
            Ty::Enum(e) => {
                let l = self.enum_layout(*e)?;
                (l.size, l.align)
            }
            Ty::Opt(inner) => {
                let (s, a) = self.size_align(inner)?;
                let a = a.max(4);
                (align_up(align_up(4, a) + s, a), a)
            }
            Ty::Array(et, n) => {
                let (s, a) = self.size_align(et)?;
                (align_up(s, a) * n, a)
            }
        })
    }

    fn class(&mut self, t: &Ty) -> Class {
        match t {
            Ty::Unit | Ty::Never => Class::Unit,
            Ty::Bool => Class::Scalar(I32),
            Ty::Int(it) => Class::Scalar(if it.bits() == 64 { I64 } else { I32 }),
            Ty::IntLit => Class::Scalar(I64),
            Ty::F32 => Class::Scalar(F32),
            Ty::F64 | Ty::FloatLit => Class::Scalar(F64),
            Ty::Slice(_) => Class::Slice,
            Ty::Enum(e) => match self.enum_layout(*e) {
                Ok(l) if l.plain => Class::Scalar(I32),
                _ => Class::Agg,
            },
            Ty::Struct(_) | Ty::Opt(_) | Ty::Array(..) => Class::Agg,
        }
    }

    fn valtypes(&mut self, t: &Ty) -> Vec<u8> {
        match self.class(t) {
            Class::Unit => vec![],
            Class::Scalar(v) => vec![v],
            Class::Slice => vec![I32, I32],
            Class::Agg => vec![I32],
        }
    }

    fn type_index(&mut self, params: Vec<u8>, results: Vec<u8>) -> u32 {
        if let Some(i) = self.types.iter().position(|t| t.0 == params && t.1 == results) {
            return i as u32;
        }
        self.types.push((params, results));
        (self.types.len() - 1) as u32
    }

    // ------------------------------------------------ functions

    fn sig(&mut self, fid: u32) -> CResult<Rc<Sig>> {
        if let Some(s) = self.sigs.get(&fid) {
            return Ok(s.clone());
        }
        let prog = self.prog.clone();
        let f = &prog.fns[fid as usize];
        let mut params = vec![];
        for p in &f.decl.params {
            let t = match &p.ty {
                Some(t) => self.resolve_type(&f.ns, t, f.decl.line).map_err(|e| format!("{}: {}", f.name, e))?,
                None => return err(f.decl.line, format!("{}: parameter {} needs a type", f.name, p.name)),
            };
            params.push((p.name.clone(), t, p.mode));
        }
        let ret = match &f.decl.ret {
            Some(t) => self.resolve_type(&f.ns, t, f.decl.line).map_err(|e| format!("{}: {}", f.name, e))?,
            None => Ty::Unit,
        };
        let s = Rc::new(Sig { params, ret });
        self.sigs.insert(fid, s.clone());
        Ok(s)
    }

    /// The wasm parameter and result types of a Blood function: an aggregate result comes back through a
    /// leading address parameter; `mut` parameters other than slices are addresses.
    fn abi(&mut self, sig: &Sig) -> (Vec<u8>, Vec<u8>) {
        let mut ps = vec![];
        let ret_agg = self.class(&sig.ret) == Class::Agg;
        if ret_agg {
            ps.push(I32);
        }
        for (_, t, m) in &sig.params {
            if *m == Mode::Mut && self.class(t) != Class::Slice {
                ps.push(I32);
            } else {
                ps.extend(self.valtypes(t));
            }
        }
        let rs = if ret_agg { vec![] } else { self.valtypes(&sig.ret) };
        (ps, rs)
    }

    fn fn_ref(&mut self, fid: u32) -> u32 {
        if let Some(i) = self.fn_index.get(&fid) {
            return *i;
        }
        let i = self.funcs.len() as u32;
        self.funcs.push(None);
        self.fn_index.insert(fid, i);
        self.queue.push(fid);
        i
    }

    fn string(&mut self, s: &str) -> u32 {
        if let Some(a) = self.strings.get(s) {
            return *a;
        }
        let a = DATA_BASE + self.data.len() as u32;
        self.data.extend_from_slice(s.as_bytes());
        self.data.push(0);
        self.strings.insert(s.to_string(), a);
        a
    }

    fn reserve_data(&mut self, size: u32, align: u32) -> u32 {
        while (DATA_BASE + self.data.len() as u32) % align.max(1) != 0 {
            self.data.push(0);
        }
        let a = DATA_BASE + self.data.len() as u32;
        self.data.resize(self.data.len() + size as usize, 0);
        a
    }

    fn write_data(&mut self, addr: u32, bytes: &[u8]) {
        let o = (addr - DATA_BASE) as usize;
        self.data[o..o + bytes.len()].copy_from_slice(bytes);
    }

    /// Lay an interpreted constant into the data segment as a value of type `t`.
    fn store_value(&mut self, addr: u32, t: &Ty, v: &Value) -> CResult<()> {
        match t {
            Ty::Unit | Ty::Never => {}
            Ty::Bool => self.write_data(addr, &[matches!(v, Value::Bool(true)) as u8]),
            Ty::Int(it) => {
                let x = match v {
                    Value::Int(b, _) => *b,
                    Value::Bool(b) => *b as u64,
                    Value::Tag(_, var) => *var as u64,
                    _ => return Err(format!("constant {:?} is not an integer", v)),
                };
                let n = (it.bits() / 8) as usize;
                self.write_data(addr, &x.to_le_bytes()[..n]);
            }
            Ty::F32 => {
                let x = match v {
                    Value::F32(f) => *f,
                    Value::F64(f) => *f as f32,
                    Value::Int(b, it) => crate::value::int_val(*b, *it) as f32,
                    _ => return Err(format!("constant {:?} is not a number", v)),
                };
                self.write_data(addr, &x.to_le_bytes());
            }
            Ty::F64 | Ty::FloatLit | Ty::IntLit => {
                let x = match v {
                    Value::F32(f) => *f as f64,
                    Value::F64(f) => *f,
                    Value::Int(b, it) => crate::value::int_val(*b, *it) as f64,
                    _ => return Err(format!("constant {:?} is not a number", v)),
                };
                self.write_data(addr, &x.to_le_bytes());
            }
            Ty::Array(et, n) => {
                let items: Vec<Value> = match v {
                    Value::List(l) => l.to_vec(),
                    Value::Bytes(b) => b.iter().map(|x| Value::u8(*x)).collect(),
                    _ => return Err(format!("constant {:?} is not an array", v)),
                };
                if items.len() as u32 != *n {
                    return Err(format!("constant array has {} items, its type {}", items.len(), n));
                }
                let (s, a) = self.size_align(et)?;
                let stride = align_up(s, a);
                for (i, x) in items.iter().enumerate() {
                    self.store_value(addr + i as u32 * stride, et, x)?;
                }
            }
            Ty::Slice(et) => {
                let items: Vec<Value> = match v {
                    Value::List(l) => l.to_vec(),
                    Value::Bytes(b) => b.iter().map(|x| Value::u8(*x)).collect(),
                    Value::Str(b) => b.iter().map(|x| Value::u8(*x)).collect(),
                    _ => return Err(format!("constant {:?} is not a slice", v)),
                };
                let at = Ty::Array(et.clone(), items.len() as u32);
                let (s, a) = self.size_align(&at)?;
                let body = self.reserve_data(s, a);
                self.store_value(body, &at, &Value::List(Rc::new(items.clone())))?;
                self.write_data(addr, &body.to_le_bytes());
                self.write_data(addr + 4, &(items.len() as u32).to_le_bytes());
            }
            Ty::Struct(sid) => {
                let l = self.struct_layout(*sid)?;
                let fields = match v {
                    Value::Struct(o) => o.fields.clone(),
                    _ => return Err(format!("constant {:?} is not a struct", v)),
                };
                for (i, ft) in l.tys.iter().enumerate() {
                    self.store_value(addr + l.offs[i], ft, &fields[i])?;
                }
            }
            Ty::Enum(eid) => {
                let l = self.enum_layout(*eid)?;
                let (var, fields) = match v {
                    Value::Tag(_, var) => (*var as usize, vec![]),
                    Value::Enum(e) => (e.var as usize, e.fields.clone()),
                    _ => return Err(format!("constant {:?} is not an enum", v)),
                };
                let vl = &l.variants[var];
                self.write_data(addr, &vl.tag.to_le_bytes());
                for (i, ft) in vl.tys.iter().enumerate() {
                    self.store_value(addr + vl.offs[i], ft, &fields[i])?;
                }
            }
            Ty::Opt(inner) => match v.as_option() {
                Some(Some(x)) => {
                    let x = x.clone();
                    self.write_data(addr, &1u32.to_le_bytes());
                    let (_, a) = self.size_align(inner)?;
                    self.store_value(addr + align_up(4, a.max(4)), inner, &x)?;
                }
                _ => self.write_data(addr, &0u32.to_le_bytes()),
            },
        }
        Ok(())
    }

    /// The address of an aggregate constant, laid out once.
    fn const_addr(&mut self, cid: u32, t: &Ty) -> CResult<u32> {
        if let Some(a) = self.const_addrs.get(&cid) {
            return Ok(*a);
        }
        let v = self.it.const_value(cid).map_err(|_| format!("cannot evaluate constant {}", self.prog.consts[cid as usize].name))?;
        let (s, a) = self.size_align(t)?;
        let addr = self.reserve_data(s.max(1), a);
        self.store_value(addr, t, &v)?;
        self.const_addrs.insert(cid, addr);
        Ok(addr)
    }
}
