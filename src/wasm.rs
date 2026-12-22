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
use crate::shared::Rc;
use crate::value::*;
use std::collections::HashMap;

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
    Tuple(Rc<Vec<Ty>>),
    /// A closure: a function table index and an environment address.
    Fn(Rc<Vec<Ty>>, Rc<Ty>),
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
    fn same_element_layout(&self, other: &Ty) -> bool {
        match (self, other) {
            (Ty::Int(a), Ty::Int(b)) => a.bits() == b.bits(),
            (Ty::Array(a, n), Ty::Array(b, m)) => n == m && a.same_element_layout(b),
            (Ty::Tuple(a), Ty::Tuple(b)) => a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.same_element_layout(y)),
            _ => self == other,
        }
    }
    fn check_mutable_layout(&self, param: &Ty, line: u32) -> CResult<()> {
        if self.same_element_layout(param) {
            return Ok(());
        }
        err(line, format!("mutable argument has layout {:?}, expected {:?}; specify the parameter type on the binding", self, param))
    }
    fn concrete(&self) -> Option<Ty> {
        if self.is_lit() || *self == Ty::Never { None } else { Some(self.clone()) }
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
    /// Functions closures call through, by table index.
    table: Vec<u32>,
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
            table: vec![],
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
            TypeExpr::Tuple(ts) => {
                let mut v = vec![];
                for t in ts {
                    v.push(self.resolve_type(ns, t, line)?);
                }
                Ty::Tuple(Rc::new(v))
            }
            TypeExpr::Fn(ps, r) => {
                let mut v = vec![];
                for t in ps {
                    v.push(self.resolve_type(ns, t, line)?);
                }
                let r = match r {
                    Some(r) => self.resolve_type(ns, r, line)?,
                    None => Ty::Unit,
                };
                Ty::Fn(Rc::new(v), Rc::new(r))
            }
            _ => return err(line, format!("unsupported type {:?}", t)),
        })
    }

    /// The value of a constant integer expression (an array length).
    fn const_u64(&mut self, ns: &[String], e: &Expr) -> CResult<u64> {
        if let ExprKind::Int(v, _) = &e.kind {
            return Ok(*v as u64);
        }
        self.const_integer(ns, e).map(|v| v as u64)
    }

    fn const_integer(&mut self, ns: &[String], e: &Expr) -> CResult<i128> {
        let (node, nslots, errs) = crate::compile::Compiler::compile_expr_standalone(&self.prog, ns, e, "<len>");
        if !errs.is_empty() {
            return err(e.line, errs.join("; "));
        }
        let v = self.it.eval_standalone(&node, nslots).map_err(|_| format!("line {}: cannot evaluate a length", e.line))?;
        v.as_int().ok_or_else(|| format!("line {}: a length must be an integer", e.line))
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

    fn tuple_layout(&mut self, ts: &[Ty]) -> CResult<(Vec<u32>, u32, u32)> {
        let mut offs = vec![];
        let mut off = 0;
        let mut al = 1;
        for t in ts {
            let (s, a) = self.size_align(t)?;
            off = align_up(off, a);
            offs.push(off);
            off += s;
            al = al.max(a);
        }
        Ok((offs, align_up(off, al), al))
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
            Ty::Slice(_) | Ty::Fn(..) => (8, 4),
            Ty::Tuple(ts) => {
                let (_, s, a) = self.tuple_layout(ts)?;
                (s, a)
            }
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
            Ty::Slice(_) | Ty::Fn(..) => Class::Slice,
            Ty::Enum(e) => match self.enum_layout(*e) {
                Ok(l) if l.plain => Class::Scalar(I32),
                _ => Class::Agg,
            },
            Ty::Struct(_) | Ty::Opt(_) | Ty::Array(..) | Ty::Tuple(_) => Class::Agg,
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

    /// The wasm signature of a function; a closure takes its environment after the result address.
    fn abi_of(&mut self, params: &[(String, Ty, Mode)], ret: &Ty, env: bool) -> (Vec<u8>, Vec<u8>) {
        let mut ps = vec![];
        let ret_agg = self.class(ret) == Class::Agg;
        if ret_agg {
            ps.push(I32);
        }
        if env {
            ps.push(I32);
        }
        for (_, t, m) in params {
            if *m == Mode::Mut && self.class(t) != Class::Slice {
                ps.push(I32);
            } else {
                ps.extend(self.valtypes(t));
            }
        }
        let rs = if ret_agg { vec![] } else { self.valtypes(ret) };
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

    fn bytes(&mut self, b: &[u8]) -> u32 {
        let key = format!("\u{0}b{}", b.iter().map(|x| format!("{:02x}", x)).collect::<String>());
        if let Some(a) = self.strings.get(&key) {
            return *a;
        }
        let a = DATA_BASE + self.data.len() as u32;
        self.data.extend_from_slice(b);
        self.strings.insert(key, a);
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
            Ty::Tuple(ts) => {
                let items: Vec<Value> = match v {
                    Value::List(l) => l.to_vec(),
                    _ => return Err(format!("constant {:?} is not a tuple", v)),
                };
                let (offs, _, _) = self.tuple_layout(ts)?;
                for (k, t) in ts.iter().enumerate() {
                    self.store_value(addr + offs[k], t, &items[k])?;
                }
            }
            Ty::Fn(..) => return Err("a closure cannot be a constant".into()),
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

// ---------------------------------------------------------------- function compiler

/// A memory location: the address held by a wasm local, plus a constant offset.
#[derive(Clone, Copy, Debug)]
struct Dest {
    base: u32,
    off: u32,
}

#[derive(Clone, Debug)]
enum Store {
    /// A scalar in one wasm local, or a slice in two.
    Reg(u32),
    Mem(Dest),
}

#[derive(Clone)]
struct Local {
    name: String,
    ty: Ty,
    store: Store,
}

struct LoopCx {
    label: Option<String>,
    brk: u32,
    cont: u32,
    result: Option<(Ty, Store)>,
}

struct Snap {
    code: usize,
    wtypes: usize,
    frame: u32,
    locals: usize,
    scopes: Vec<Vec<usize>>,
    depth: u32,
    loops: usize,
    wrap: bool,
}

struct Fx<'w> {
    w: &'w mut Wasm,
    ns: Vec<String>,
    wrap: bool,
    locals: Vec<Local>,
    scopes: Vec<Vec<usize>>,
    wtypes: Vec<u8>,
    nparams: u32,
    code: Vec<u8>,
    frame: u32,
    fp: u32,
    old_sp: u32,
    depth: u32,
    loops: Vec<LoopCx>,
    ret: Ty,
    sret: Option<u32>,
    inferring_uses: bool,
    memo: HashMap<(usize, String), Ty>,
}

fn int_bits(t: &Ty) -> u32 {
    match t {
        Ty::Int(it) => it.bits(),
        Ty::IntLit => 64,
        _ => 32,
    }
}

fn signed(t: &Ty) -> bool {
    match t {
        Ty::Int(it) => it.signed(),
        Ty::IntLit => true,
        _ => false,
    }
}

/// A concrete type for a literal no context typed.
fn settle(t: Ty) -> Ty {
    match t {
        Ty::IntLit => Ty::Int(IntTy::I64),
        Ty::FloatLit => Ty::F64,
        t => t,
    }
}

fn operation_type(left: &Ty, right: &Ty) -> (Ty, bool) {
    if let (Ty::Int(a), Ty::Int(b)) = (left, right) {
        if a.signed() != b.signed() {
            let mixed_u64 = *a == IntTy::U64 || *b == IntTy::U64;
            return (Ty::Int(if *a == IntTy::U64 { IntTy::U64 } else { IntTy::I64 }), mixed_u64);
        }
        if b.bits() == 64 {
            return (right.clone(), false);
        }
    }
    (left.clone(), false)
}

fn is_arith(op: &str) -> bool {
    matches!(op, "+" | "-" | "*" | "/" | "%" | "&" | "|" | "^")
}

fn integer_arithmetic(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(n, None) => *n <= u64::MAX as u128,
        ExprKind::Unary("-", x) => integer_arithmetic(x),
        ExprKind::Binary(op, a, b) if is_arith(op) || matches!(*op, "<<" | ">>") => integer_arithmetic(a) && integer_arithmetic(b),
        ExprKind::Block(b) => matches!(&b.stmts[..], [Stmt::Expr(x)] if integer_arithmetic(x)),
        _ => false,
    }
}

fn literals_fit(e: &Expr, it: IntTy) -> bool {
    let fits_block = |b: &Block| matches!(&b.stmts[..], [Stmt::Expr(x)] if literals_fit(x, it));
    match &e.kind {
        ExprKind::Int(n, None) => *n <= it.max() as u128,
        ExprKind::Char(c) => *c as u128 <= it.max() as u128,
        ExprKind::Unary("-", x) => match &x.kind {
            ExprKind::Int(n, None) => *n <= (-it.min()) as u128,
            _ => it.signed() && literals_fit(x, it),
        },
        ExprKind::Binary(op, a, b) => literals_fit(a, it) && (matches!(*op, "<<" | ">>") || literals_fit(b, it)),
        ExprKind::If(_, t, Some(f)) => fits_block(t) && literals_fit(f, it),
        ExprKind::Block(b) => fits_block(b),
        _ => true,
    }
}

fn is_cmp(op: &str) -> bool {
    matches!(op, "==" | "!=" | "<" | ">" | "<=" | ">=")
}

fn mentions(e: &Expr, name: &str) -> bool {
    match &e.kind {
        ExprKind::Ident(n) => n == name,
        ExprKind::Unary(_, x) => mentions(x, name),
        ExprKind::Binary(_, a, b) => mentions(a, name) || mentions(b, name),
        _ => false,
    }
}

fn attr_string(a: &Attr) -> Option<String> {
    match &a.args.first()?.1.kind {
        ExprKind::Str(segs) => {
            let mut s = vec![];
            for seg in segs {
                if let StrSeg::Lit(b) = seg {
                    s.extend_from_slice(b);
                }
            }
            Some(String::from_utf8_lossy(&s).into_owned())
        }
        ExprKind::Ident(n) => Some(n.clone()),
        _ => None,
    }
}

/// The segments of a dotted path expression (`a.b.c`).
fn path_of(e: &Expr) -> Option<Vec<String>> {
    match &e.kind {
        ExprKind::Ident(n) => Some(vec![n.clone()]),
        ExprKind::Field(b, f) => {
            let mut p = path_of(b)?;
            p.push(f.clone());
            Some(p)
        }
        ExprKind::Generic(b, _) => path_of(b),
        _ => None,
    }
}

impl<'w> Fx<'w> {
    // ------------------------------------------------ emission

    fn op(&mut self, b: u8) {
        self.code.push(b);
    }
    fn imm(&mut self, v: u32) {
        uleb(&mut self.code, v as u64);
    }
    fn get(&mut self, l: u32) {
        self.op(0x20);
        self.imm(l);
    }
    fn set(&mut self, l: u32) {
        self.op(0x21);
        self.imm(l);
    }
    fn tee(&mut self, l: u32) {
        self.op(0x22);
        self.imm(l);
    }
    fn i32c(&mut self, v: i32) {
        self.op(0x41);
        sleb(&mut self.code, v as i64);
    }
    fn i64c(&mut self, v: i64) {
        self.op(0x42);
        sleb(&mut self.code, v);
    }
    fn f32c(&mut self, v: f32) {
        self.op(0x43);
        self.code.extend_from_slice(&v.to_le_bytes());
    }
    fn f64c(&mut self, v: f64) {
        self.op(0x44);
        self.code.extend_from_slice(&v.to_le_bytes());
    }
    fn fc(&mut self, sub: u32) {
        self.op(0xfc);
        self.imm(sub);
    }
    fn local(&mut self, vt: u8) -> u32 {
        self.wtypes.push(vt);
        (self.wtypes.len() - 1) as u32
    }
    fn slot(&mut self, size: u32, align: u32) -> u32 {
        self.frame = align_up(self.frame, align.max(1));
        let o = self.frame;
        self.frame += size.max(1);
        o
    }
    fn open(&mut self, kind: u8) {
        self.op(kind);
        self.op(0x40);
        self.depth += 1;
    }
    fn open_t(&mut self, kind: u8, vt: u8) {
        self.op(kind);
        self.op(vt);
        self.depth += 1;
    }
    fn else_(&mut self) {
        self.op(0x05);
    }
    fn end(&mut self) {
        self.op(0x0b);
        self.depth -= 1;
    }
    fn br(&mut self, target: u32) {
        self.op(0x0c);
        let d = self.depth - target;
        self.imm(d);
    }
    fn br_if(&mut self, target: u32) {
        self.op(0x0d);
        let d = self.depth - target;
        self.imm(d);
    }
    fn trap(&mut self, msg: &str) {
        let a = self.w.string(msg);
        self.i32c(a as i32);
        self.op(0x10);
        self.imm(F_TRAP);
        self.op(0x00);
    }
    fn addr(&mut self, d: Dest) {
        self.get(d.base);
        if d.off != 0 {
            self.i32c(d.off as i32);
            self.op(0x6a);
        }
    }
    /// dst and src addresses on the stack.
    fn memcpy(&mut self, n: u32) {
        self.i32c(n as i32);
        self.fc(10);
        self.op(0);
        self.op(0);
    }
    fn copy(&mut self, dst: Dest, src: Dest, n: u32) {
        self.addr(dst);
        self.addr(src);
        self.memcpy(n);
    }
    fn fp_dest(&self, off: u32) -> Dest {
        Dest { base: self.fp, off }
    }

    fn mem_op(&mut self, t: &Ty, store: bool) -> CResult<(u8, u32)> {
        let plain_enum = matches!(t, Ty::Enum(_)) && self.w.class(t) == Class::Scalar(I32);
        Ok(match t {
            Ty::Bool | Ty::Int(IntTy::U8) => (if store { 0x3a } else { 0x2d }, 0),
            Ty::Int(IntTy::I8) => (if store { 0x3a } else { 0x2c }, 0),
            Ty::Int(IntTy::U16) => (if store { 0x3b } else { 0x2f }, 1),
            Ty::Int(IntTy::I16) => (if store { 0x3b } else { 0x2e }, 1),
            Ty::Int(IntTy::U32) | Ty::Int(IntTy::I32) => (if store { 0x36 } else { 0x28 }, 2),
            Ty::Int(_) => (if store { 0x37 } else { 0x29 }, 3),
            Ty::F32 => (if store { 0x38 } else { 0x2a }, 2),
            Ty::F64 => (if store { 0x39 } else { 0x2b }, 3),
            _ if plain_enum => (if store { 0x36 } else { 0x28 }, 2),
            _ => return Err(format!("no scalar memory access for {:?}", t)),
        })
    }
    fn load(&mut self, t: &Ty, off: u32) -> CResult<()> {
        let (o, a) = self.mem_op(t, false)?;
        self.op(o);
        self.imm(a);
        self.imm(off);
        Ok(())
    }
    fn store(&mut self, t: &Ty, off: u32) -> CResult<()> {
        let (o, a) = self.mem_op(t, true)?;
        self.op(o);
        self.imm(a);
        self.imm(off);
        Ok(())
    }
    fn load_i32(&mut self, off: u32) {
        self.op(0x28);
        self.imm(2);
        self.imm(off);
    }
    fn store_i32(&mut self, off: u32) {
        self.op(0x36);
        self.imm(2);
        self.imm(off);
    }

    /// Push the value of type `t` held at `d`.
    fn load_from(&mut self, t: &Ty, d: Dest) -> CResult<()> {
        match self.w.class(t) {
            Class::Unit => {}
            Class::Scalar(_) => {
                self.get(d.base);
                self.load(t, d.off)?;
            }
            Class::Slice => {
                self.get(d.base);
                self.load_i32(d.off);
                self.get(d.base);
                self.load_i32(d.off + 4);
            }
            Class::Agg => self.addr(d),
        }
        Ok(())
    }

    /// Pop a value of type `t` into `d`.
    fn store_to(&mut self, t: &Ty, d: Dest) -> CResult<()> {
        match self.w.class(t) {
            Class::Unit => {}
            Class::Scalar(vt) => {
                let tmp = self.local(vt);
                self.set(tmp);
                self.get(d.base);
                self.get(tmp);
                self.store(t, d.off)?;
            }
            Class::Slice => {
                let len = self.local(I32);
                let ptr = self.local(I32);
                self.set(len);
                self.set(ptr);
                self.get(d.base);
                self.get(ptr);
                self.store_i32(d.off);
                self.get(d.base);
                self.get(len);
                self.store_i32(d.off + 4);
            }
            Class::Agg => {
                let tmp = self.local(I32);
                self.set(tmp);
                let (size, _) = self.w.size_align(t)?;
                self.addr(d);
                self.get(tmp);
                self.memcpy(size);
            }
        }
        Ok(())
    }

    fn drop_value(&mut self, t: &Ty) {
        let n = match self.w.class(t) {
            Class::Unit => 0,
            Class::Scalar(_) | Class::Agg => 1,
            Class::Slice => 2,
        };
        for _ in 0..n {
            self.op(0x1a);
        }
    }

    // ------------------------------------------------ scopes and locals

    fn find(&self, name: &str) -> Option<usize> {
        for sc in self.scopes.iter().rev() {
            for &i in sc.iter().rev() {
                if self.locals[i].name == name {
                    return Some(i);
                }
            }
        }
        None
    }

    fn declare(&mut self, name: &str, ty: Ty, store: Store) -> usize {
        self.locals.push(Local { name: name.to_string(), ty, store });
        let i = self.locals.len() - 1;
        self.scopes.last_mut().unwrap().push(i);
        i
    }

    /// Storage for a new variable of type `t`.
    fn storage(&mut self, t: &Ty) -> CResult<Store> {
        Ok(match self.w.class(t) {
            Class::Unit => Store::Reg(u32::MAX),
            Class::Scalar(vt) => Store::Reg(self.local(vt)),
            Class::Slice => {
                let p = self.local(I32);
                self.local(I32);
                Store::Reg(p)
            }
            Class::Agg => {
                let (s, a) = self.w.size_align(t)?;
                let o = self.slot(s, a);
                Store::Mem(self.fp_dest(o))
            }
        })
    }

    fn read_local(&mut self, i: usize) -> CResult<Ty> {
        let l = self.locals[i].clone();
        match l.store {
            Store::Reg(r) => match self.w.class(&l.ty) {
                Class::Unit => {}
                Class::Slice => {
                    self.get(r);
                    self.get(r + 1);
                }
                _ => self.get(r),
            },
            Store::Mem(d) => self.load_from(&l.ty, d)?,
        }
        Ok(l.ty)
    }

    fn write_reg(&mut self, r: u32, t: &Ty) {
        match self.w.class(t) {
            Class::Unit => {}
            Class::Slice => {
                self.set(r + 1);
                self.set(r);
            }
            _ => self.set(r),
        }
    }

    // ------------------------------------------------ typing

    fn snapshot(&self) -> Snap {
        Snap {
            code: self.code.len(),
            wtypes: self.wtypes.len(),
            frame: self.frame,
            locals: self.locals.len(),
            scopes: self.scopes.clone(),
            depth: self.depth,
            loops: self.loops.len(),
            wrap: self.wrap,
        }
    }

    fn restore(&mut self, s: Snap) {
        self.code.truncate(s.code);
        self.wtypes.truncate(s.wtypes);
        self.frame = s.frame;
        self.locals.truncate(s.locals);
        self.scopes = s.scopes;
        self.depth = s.depth;
        self.loops.truncate(s.loops);
        self.wrap = s.wrap;
    }

    /// The type `e` has where `want` is expected, found by generating it and throwing the code away.
    fn ty(&mut self, e: &Expr, want: Option<&Ty>) -> CResult<Ty> {
        let key = (e as *const Expr as usize, format!("{:?}", want));
        if let Some(t) = self.memo.get(&key) {
            return Ok(t.clone());
        }
        let s = self.snapshot();
        let r = self.expr(e, want);
        self.restore(s);
        let t = r?;
        // literal-only expressions keep their literal type so callers can retype them
        let t = if (self.is_literal(e) || self.untyped_arithmetic(e)) && want.and_then(|w| w.concrete()).is_none() {
            if t.is_float() {
                Ty::FloatLit
            } else if t.is_int() {
                Ty::IntLit
            } else {
                t
            }
        } else {
            t
        };
        self.memo.insert(key, t.clone());
        Ok(t)
    }

    fn try_ty(&mut self, e: &Expr) -> Option<Ty> {
        self.ty(e, None).ok()
    }

    /// Whether `e` is made of untyped literals only, so its type comes from context.
    fn is_literal(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Int(_, None) | ExprKind::Float(_, None) | ExprKind::Char(_) => true,
            ExprKind::Unary("-", x) => self.is_literal(x),
            ExprKind::Binary(op, a, b) if is_arith(op) || *op == "<<" || *op == ">>" => self.is_literal(a) && self.is_literal(b),
            ExprKind::Block(b) => b.stmts.len() == 1 && matches!(&b.stmts[0], Stmt::Expr(x) if self.is_literal(x)),
            ExprKind::If(_, t, Some(e)) => {
                t.stmts.len() == 1 && matches!(&t.stmts[0], Stmt::Expr(x) if self.is_literal(x)) && self.is_literal(e)
            }
            _ => false,
        }
    }

    /// A type for the operands of a binary operator.
    fn operand_type(&mut self, a: &Expr, b: &Expr, want: Option<&Ty>) -> CResult<Ty> {
        let ta = if self.is_literal(a) { None } else { Some(self.ty(a, None)?) };
        if let Some(t) = ta.as_ref().and_then(|t| t.concrete()) {
            return Ok(t);
        }
        let tb = if self.is_literal(b) { None } else { Some(self.ty(b, None)?) };
        if let Some(t) = tb.as_ref().and_then(|t| t.concrete()) {
            return Ok(t);
        }
        if let Some(w) = want.and_then(|w| w.concrete()) {
            if matches!(w, Ty::Int(_) | Ty::F32 | Ty::F64) {
                return Ok(w);
            }
        }
        let fa = self.ty(a, None)?;
        let fb = self.ty(b, None)?;
        Ok(if fa.is_float() || fb.is_float() { Ty::F64 } else { Ty::Int(IntTy::I64) })
    }

    fn untyped_arithmetic(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Int(_, None) | ExprKind::Float(_, None) => true,
            ExprKind::Ident(n) => self.find(n).is_some_and(|i| self.locals[i].ty.is_lit()),
            ExprKind::Unary("-", x) => self.untyped_arithmetic(x),
            ExprKind::Binary(op, a, b) if is_arith(op) => self.untyped_arithmetic(a) && self.untyped_arithmetic(b),
            _ => false,
        }
    }

    fn bare(&self, e: &Expr, name: &str) -> bool {
        self.untyped_arithmetic(e) && mentions(e, name)
    }

    /// The type a variable initialised by a bare literal takes, from its first use in `rest`.
    fn infer_from_uses(&mut self, name: &str, literal: &Ty, rest: &[Stmt]) -> Option<Ty> {
        // later statements are typed with their own variables declared: in a snapshot
        let snap = self.snapshot();
        let previous = std::mem::replace(&mut self.inferring_uses, true);
        let saved = std::mem::take(&mut self.memo);
        self.scopes.push(vec![]);
        if let Ok(store) = self.storage(literal) {
            self.declare(name, literal.clone(), store);
        }
        let r = self.infer_stmts(name, rest);
        self.restore(snap);
        self.memo = saved;
        self.inferring_uses = previous;
        r
    }

    fn infer_stmts(&mut self, name: &str, rest: &[Stmt]) -> Option<Ty> {
        for s in rest {
            match s {
                Stmt::Let { pat, ty, init, .. } => {
                    if let Some(init) = init {
                        if let Some(t) = self.use_in(name, init) {
                            return Some(t);
                        }
                        if self.bare(init, name) {
                            if let Some(te) = ty {
                                let ns = self.ns.clone();
                                if let Ok(t) = self.w.resolve_type(&ns, te, init.line) {
                                    return Some(t);
                                }
                            }
                        }
                    }
                    if matches!(pat, Pat::Bind(n) | Pat::BindMode(n, _) if n == name) {
                        return None;
                    }
                    if let Pat::Bind(n) | Pat::BindMode(n, _) = pat {
                        let ns = self.ns.clone();
                        let t = match (ty, init) {
                            (Some(te), _) => self.w.resolve_type(&ns, te, 0).ok(),
                            (None, Some(e)) => self.ty(e, None).ok(),
                            _ => None,
                        };
                        if let Some(t) = t {
                            if let Ok(st) = self.storage(&t) {
                                self.declare(n, t, st);
                            }
                        }
                    }
                }
                Stmt::Expr(e) => {
                    if let Some(t) = self.use_in(name, e) {
                        return Some(t);
                    }
                }
                Stmt::Item(_) => {}
            }
        }
        None
    }

    fn use_in_block(&mut self, name: &str, b: &Block) -> Option<Ty> {
        self.scopes.push(vec![]);
        let r = self.infer_stmts(name, &b.stmts);
        self.scopes.pop();
        r
    }

    fn numeric_peer(&mut self, e: &Expr) -> Option<Ty> {
        match self.try_ty(e)? {
            Ty::FloatLit => Some(Ty::F64),
            t => t.concrete(),
        }
    }

    fn use_in(&mut self, name: &str, e: &Expr) -> Option<Ty> {
        match &e.kind {
            ExprKind::Binary(op, a, b) => {
                if *op != "<<" && *op != ">>" && *op != "&&" && *op != "||" {
                    if self.bare(a, name) && !self.is_literal(b) {
                        if let Some(t) = self.numeric_peer(b) {
                            return Some(t);
                        }
                    }
                    if self.bare(b, name) && !self.is_literal(a) {
                        if let Some(t) = self.numeric_peer(a) {
                            return Some(t);
                        }
                    }
                }
                self.use_in(name, a).or_else(|| self.use_in(name, b))
            }
            ExprKind::Assign(op, l, r) => {
                if *op != "<<=" && *op != ">>=" {
                    if self.bare(r, name) {
                        if let Some(t) = self.try_ty(l).and_then(|t| t.concrete()) {
                            return Some(t);
                        }
                    }
                    if self.bare(l, name) && !self.is_literal(r) {
                        if let Some(t) = self.try_ty(r).and_then(|t| t.concrete()) {
                            return Some(t);
                        }
                    }
                }
                self.use_in(name, l).or_else(|| self.use_in(name, r))
            }
            ExprKind::Index(b, i) => {
                if self.bare(i, name) {
                    return Some(Ty::Int(IntTy::U64));
                }
                if let ExprKind::Range(lo, hi, _) = &i.kind {
                    if lo.as_ref().map(|x| self.bare(x, name)).unwrap_or(false) || hi.as_ref().map(|x| self.bare(x, name)).unwrap_or(false)
                    {
                        return Some(Ty::Int(IntTy::U64));
                    }
                }
                self.use_in(name, b).or_else(|| self.use_in(name, i))
            }
            ExprKind::Call(callee, args) => {
                if let Some(ps) = self.param_types(callee) {
                    for (k, a) in args.iter().enumerate() {
                        if self.bare(&a.expr, name) {
                            if let Some(t) = ps.get(k) {
                                return Some(t.clone());
                            }
                        }
                    }
                }
                if let ExprKind::Field(recv, m) = &callee.kind {
                    if matches!(m.as_str(), "min" | "max" | "clamp" | "pow" | "atan2" | "hypot") {
                        if self.bare(recv, name) {
                            for a in args {
                                if let Some(t) = self.try_ty(&a.expr).and_then(|t| t.concrete()) {
                                    return Some(t);
                                }
                            }
                        }
                    }
                    if let Some(t) = self.use_in(name, recv) {
                        return Some(t);
                    }
                }
                for a in args {
                    if let Some(t) = self.use_in(name, &a.expr) {
                        return Some(t);
                    }
                }
                None
            }
            ExprKind::Return(Some(x)) => {
                if self.bare(x, name) {
                    return self.ret.concrete();
                }
                self.use_in(name, x)
            }
            ExprKind::Unary(_, x) | ExprKind::Field(x, _) | ExprKind::Move(x) | ExprKind::Attributed(_, x) => self.use_in(name, x),
            ExprKind::Block(b) | ExprKind::Loop(b, _) => self.use_in_block(name, b),
            ExprKind::If(c, t, els) => {
                self.use_in(name, c).or_else(|| self.use_in_block(name, t)).or_else(|| els.as_ref().and_then(|x| self.use_in(name, x)))
            }
            ExprKind::While(c, b, _) => self.use_in(name, c).or_else(|| self.use_in_block(name, b)),
            ExprKind::For(pat, _, it, b, _) => {
                if let Some(t) = self.use_in(name, it) {
                    return Some(t);
                }
                self.scopes.push(vec![]);
                if let Pat::Bind(v) | Pat::BindMode(v, _) = &**pat {
                    if v == name {
                        self.scopes.pop();
                        return None;
                    }
                    let et = match &it.kind {
                        ExprKind::Range(Some(lo), Some(hi), _) => {
                            let a = self.ty(lo, None).ok().and_then(|t| t.concrete());
                            let b = self.ty(hi, None).ok().and_then(|t| t.concrete());
                            Some(a.or(b).unwrap_or(Ty::Int(IntTy::I64)))
                        }
                        _ => match self.ty(it, None) {
                            Ok(Ty::Array(et, _)) | Ok(Ty::Slice(et)) => Some((*et).clone()),
                            _ => None,
                        },
                    };
                    if let Some(et) = et {
                        if let Ok(st) = self.storage(&et) {
                            self.declare(v, et, st);
                        }
                    }
                }
                let r = self.use_in_block(name, b);
                self.scopes.pop();
                r
            }
            ExprKind::Match(sc, arms) => {
                if let Some(t) = self.use_in(name, sc) {
                    return Some(t);
                }
                let st = self.ty(sc, None).ok().map(settle);
                let scrut = st.as_ref().and_then(|st| self.scrutinee(sc, st).ok());
                for a in arms {
                    self.scopes.push(vec![]);
                    if let (Some(st), Some(scrut)) = (&st, &scrut) {
                        let _ = self.pat_bind(&a.pat, scrut, st, 0);
                    }
                    let r = self.use_in(name, &a.body);
                    self.scopes.pop();
                    if r.is_some() {
                        return r;
                    }
                }
                None
            }
            ExprKind::StructLit(_, fields, _) => {
                for (_, x) in fields {
                    if let Some(t) = self.use_in(name, x) {
                        return Some(t);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Parameter types of the function a call expression names, when it is a plain function path.
    fn param_types(&mut self, callee: &Expr) -> Option<Vec<Ty>> {
        let segs = path_of(callee)?;
        if self.find(&segs[0]).is_some() {
            return None;
        }
        match self.w.prog.lookup(&self.ns, &segs) {
            Some((ItemRef::Fn(fid), n)) if n == segs.len() => {
                let sig = self.w.sig(fid).ok()?;
                Some(sig.params.iter().map(|p| p.1.clone()).collect())
            }
            _ => None,
        }
    }
}

impl<'w> Fx<'w> {
    // ------------------------------------------------ constants and paths

    fn emit_const(&mut self, t: &Ty, v: &Value, line: u32) -> CResult<()> {
        let num = |v: &Value| -> Option<f64> {
            match v {
                Value::F64(f) => Some(*f),
                Value::F32(f) => Some(*f as f64),
                Value::Int(b, it) => Some(crate::value::int_val(*b, *it) as f64),
                _ => None,
            }
        };
        match t {
            Ty::Bool => self.i32c(matches!(v, Value::Bool(true)) as i32),
            Ty::Int(it) => {
                let bits = match v {
                    Value::Int(b, _) => *b,
                    Value::Bool(b) => *b as u64,
                    Value::Tag(_, var) => *var as u64,
                    _ => return err(line, format!("constant {:?} is not an integer", v)),
                };
                if it.bits() == 64 { self.i64c(bits as i64) } else { self.i32c(bits as u32 as i32) }
            }
            Ty::F32 => {
                let f = match v {
                    Value::F32(f) => *f,
                    _ => num(v).ok_or_else(|| format!("line {}: constant {:?} is not a number", line, v))? as f32,
                };
                self.f32c(f)
            }
            Ty::F64 => self.f64c(num(v).ok_or_else(|| format!("line {}: constant {:?} is not a number", line, v))?),
            Ty::Enum(e) => {
                let l = self.w.enum_layout(*e)?;
                let var = match v {
                    Value::Tag(_, var) => *var as usize,
                    Value::Enum(x) => x.var as usize,
                    _ => return err(line, "constant is not an enum"),
                };
                self.i32c(l.variants[var].tag as i32)
            }
            _ => return err(line, format!("constant of type {:?} in a scalar position", t)),
        }
        Ok(())
    }

    /// A named constant, native constant or enum variant reached by a path.
    fn gen_path(&mut self, segs: &[String], line: u32, want: Option<&Ty>) -> CResult<Ty> {
        let prog = self.w.prog.clone();
        let (mut item, mut n) = match prog.lookup(&self.ns, segs) {
            Some(x) => x,
            None => return err(line, format!("unknown name {}", segs.join("."))),
        };
        if let ItemRef::Fn(_) = item {
            // a file's private constant shares its name with a function elsewhere
            let full = format!("{}.{}", self.ns.join("."), segs[0]);
            if let Some(cid) = prog.consts.iter().position(|c| c.name == full) {
                item = ItemRef::Const(cid as u32);
                n = 1;
            }
        }
        match item {
            ItemRef::Const(cid) => {
                let c = &prog.consts[cid as usize];
                let t = match &c.decl.ty {
                    Some(te) => self.w.resolve_type(&c.ns, te, line)?,
                    None => {
                        let v = self.w.it.const_value(cid).map_err(|_| format!("line {}: cannot evaluate {}", line, c.name))?;
                        match v {
                            Value::F64(_) => want.filter(|w| w.is_float()).cloned().unwrap_or(Ty::F64),
                            Value::F32(_) => Ty::F32,
                            Value::Bool(_) => Ty::Bool,
                            Value::Int(_, it) if it != IntTy::Lit => Ty::Int(it),
                            Value::Int(..) => want.filter(|w| w.is_int() || w.is_float()).cloned().unwrap_or(Ty::Int(IntTy::I64)),
                            _ => return err(line, format!("constant {} needs a type", c.name)),
                        }
                    }
                };
                let mut t = t;
                let mut d;
                match self.w.class(&t) {
                    Class::Agg | Class::Slice => {
                        let a = self.w.const_addr(cid, &t)?;
                        let base = self.local(I32);
                        self.i32c(a as i32);
                        self.set(base);
                        d = Dest { base, off: 0 };
                    }
                    _ => {
                        if n != segs.len() {
                            return err(line, format!("{} has no fields", c.name));
                        }
                        let v = self.w.it.const_value(cid).map_err(|_| format!("line {}: cannot evaluate {}", line, c.name))?;
                        self.emit_const(&t, &v, line)?;
                        return Ok(t);
                    }
                }
                for (k, f) in segs[n..].iter().enumerate() {
                    if f == "len" && n + k + 1 == segs.len() {
                        match &t {
                            Ty::Array(_, len) => {
                                self.i64c(*len as i64);
                                return Ok(Ty::Int(IntTy::U64));
                            }
                            Ty::Slice(_) => {
                                self.get(d.base);
                                self.load_i32(d.off + 4);
                                self.op(0xad);
                                return Ok(Ty::Int(IntTy::U64));
                            }
                            _ => {}
                        }
                    }
                    let (ft, fd) = self.field_of(&t, d, f, line)?;
                    t = ft;
                    d = fd;
                }
                self.load_from(&t, d)?;
                Ok(t)
            }
            ItemRef::Native(id) if n == segs.len() => {
                let name = prog.natives[id as usize];
                self.native_const(name, line, want)
            }
            ItemRef::Enum(eid) if n + 1 == segs.len() => self.variant_value(eid, &segs[n], line, None),
            _ => err(line, format!("{} is not a value", segs.join("."))),
        }
    }

    fn native_const(&mut self, name: &str, line: u32, want: Option<&Ty>) -> CResult<Ty> {
        let (ty, v) = match name {
            "std.f64.PI" => (Ty::F64, std::f64::consts::PI),
            "std.f64.TAU" => (Ty::F64, std::f64::consts::TAU),
            "std.f64.E" => (Ty::F64, std::f64::consts::E),
            "std.f64.INFINITY" => (Ty::F64, f64::INFINITY),
            "std.f64.NEG_INFINITY" => (Ty::F64, f64::NEG_INFINITY),
            "std.f64.NAN" => (Ty::F64, f64::NAN),
            "std.f64.EPSILON" => (Ty::F64, f64::EPSILON),
            "std.f64.MAX" => (Ty::F64, f64::MAX),
            "std.f64.MIN_POSITIVE" => (Ty::F64, f64::MIN_POSITIVE),
            "std.f32.PI" => (Ty::F32, std::f32::consts::PI as f64),
            "std.f32.TAU" => (Ty::F32, std::f32::consts::TAU as f64),
            "std.f32.INFINITY" => (Ty::F32, f64::INFINITY),
            "std.f32.NEG_INFINITY" => (Ty::F32, f64::NEG_INFINITY),
            "std.f32.NAN" => (Ty::F32, f64::NAN),
            "std.f32.EPSILON" => (Ty::F32, f32::EPSILON as f64),
            "std.f32.MAX" => (Ty::F32, f32::MAX as f64),
            _ => return err(line, format!("{} is not supported in wasm", name)),
        };
        let _ = want;
        if ty == Ty::F32 {
            self.f32c(v as f32)
        } else {
            self.f64c(v)
        }
        Ok(ty)
    }

    /// A payloadless variant: its tag, or (for an enum with data) a value in a frame slot.
    fn variant_value(&mut self, eid: u32, name: &str, line: u32, dest: Option<Dest>) -> CResult<Ty> {
        let l = self.w.enum_layout(eid)?;
        let v = match l.variants.iter().find(|v| v.name == name) {
            Some(v) => v.clone(),
            None => return err(line, format!("no variant {}", name)),
        };
        let t = Ty::Enum(eid);
        if l.plain {
            self.i32c(v.tag as i32);
            if let Some(d) = dest {
                self.store_to(&t, d)?;
            }
            return Ok(t);
        }
        let d = match dest {
            Some(d) => d,
            None => {
                let o = self.slot(l.size, l.align);
                self.fp_dest(o)
            }
        };
        self.get(d.base);
        self.i32c(v.tag as i32);
        self.store_i32(d.off);
        if dest.is_none() {
            self.addr(d);
        }
        Ok(t)
    }

    // ------------------------------------------------ places

    /// The type and location of field `f` of a value of type `t` at `d`.
    fn field_of(&mut self, t: &Ty, d: Dest, f: &str, line: u32) -> CResult<(Ty, Dest)> {
        match t {
            Ty::Struct(sid) => {
                let l = self.w.struct_layout(*sid)?;
                match l.names.iter().position(|n| n == f) {
                    Some(i) => Ok((l.tys[i].clone(), Dest { base: d.base, off: d.off + l.offs[i] })),
                    None => err(line, format!("no field {} on {}", f, self.w.prog.structs[*sid as usize].name)),
                }
            }
            Ty::Tuple(ts) => {
                let k: usize = f.parse().map_err(|_| format!("line {}: no field {} on a tuple", line, f))?;
                let ts = ts.clone();
                let (offs, _, _) = self.w.tuple_layout(&ts)?;
                match ts.get(k) {
                    Some(t) => Ok((t.clone(), Dest { base: d.base, off: d.off + offs[k] })),
                    None => err(line, format!("no field {} on a tuple", f)),
                }
            }
            _ => err(line, format!("no field {} on {:?}", f, t)),
        }
    }

    /// The location of `e`'s value in memory, materialising it in a frame slot when it is not a place.
    fn mem_of(&mut self, e: &Expr, want: Option<&Ty>) -> CResult<(Ty, Dest)> {
        match &e.kind {
            ExprKind::Ident(n) => {
                if let Some(i) = self.find(n) {
                    let l = self.locals[i].clone();
                    if let Store::Mem(d) = l.store {
                        return Ok((l.ty, d));
                    }
                }
            }
            ExprKind::Move(x) => return self.mem_of(x, want),
            ExprKind::Field(b, f) => {
                if self.value_root(b) {
                    let bt = self.ty(b, None)?;
                    if let Ty::Struct(_) | Ty::Tuple(_) = bt {
                        let (bt, bd) = self.mem_of(b, None)?;
                        return self.field_of(&bt, bd, f, e.line);
                    }
                }
            }
            ExprKind::Index(b, i) if !matches!(i.kind, ExprKind::Range(..)) => {
                let bt = self.ty(b, None)?;
                match bt {
                    Ty::Array(et, n) => {
                        let (_, bd) = self.mem_of(b, None)?;
                        let (s, a) = self.w.size_align(&et)?;
                        let stride = align_up(s, a);
                        let idx = self.index_value(i, n as i64)?;
                        let at = self.local(I32);
                        self.addr(bd);
                        self.get(idx);
                        self.i32c(stride as i32);
                        self.op(0x6c);
                        self.op(0x6a);
                        self.set(at);
                        return Ok(((*et).clone(), Dest { base: at, off: 0 }));
                    }
                    Ty::Slice(et) => {
                        self.expr(b, None)?;
                        let len = self.local(I32);
                        let ptr = self.local(I32);
                        self.set(len);
                        self.set(ptr);
                        let (s, a) = self.w.size_align(&et)?;
                        let stride = align_up(s, a);
                        let idx = self.index_value(i, -(len as i64) - 1)?;
                        let at = self.local(I32);
                        self.get(ptr);
                        self.get(idx);
                        self.i32c(stride as i32);
                        self.op(0x6c);
                        self.op(0x6a);
                        self.set(at);
                        return Ok(((*et).clone(), Dest { base: at, off: 0 }));
                    }
                    _ => return err(e.line, format!("cannot index {:?}", bt)),
                }
            }
            _ => {}
        }
        // a path to an aggregate constant, or any other expression: materialise it
        let t = self.ty(e, want)?;
        let t = settle(t);
        if let (Some(segs), false) = (path_of(e), self.value_root(e)) {
            if let Some((ItemRef::Const(cid), n)) = self.w.prog.clone().lookup(&self.ns, &segs) {
                let c = &self.w.prog.clone().consts[cid as usize];
                if let Some(te) = &c.decl.ty {
                    let ct = self.w.resolve_type(&c.ns.clone(), te, e.line)?;
                    if self.w.class(&ct) == Class::Agg {
                        let a = self.w.const_addr(cid, &ct)?;
                        let base = self.local(I32);
                        self.i32c(a as i32);
                        self.set(base);
                        let mut d = Dest { base, off: 0 };
                        let mut ft = ct;
                        for f in &segs[n..] {
                            let (t2, d2) = self.field_of(&ft, d, f, e.line)?;
                            ft = t2;
                            d = d2;
                        }
                        return Ok((ft, d));
                    }
                }
            }
        }
        let (s, a) = self.w.size_align(&t)?;
        let o = self.slot(s, a);
        let d = self.fp_dest(o);
        self.gen_into(e, &t, d)?;
        Ok((t, d))
    }

    fn index_operand(&mut self, i: &Expr) -> CResult<()> {
        let it = self.ty(i, Some(&Ty::Int(IntTy::U64)))?;
        let it = if it.is_lit() { Ty::Int(IntTy::U64) } else { it };
        let got = self.expr(i, Some(&it))?;
        if !got.is_int() && got != Ty::Never {
            return err(i.line, format!("expected integer index, found {:?}", got));
        }
        if int_bits(&got) == 64 {
            // an index beyond u32 is out of bounds
            let wide = self.local(I64);
            self.tee(wide);
            self.i64c(0xffff_ffff);
            self.op(0x56);
            self.open(0x04);
            self.trap("index out of bounds");
            self.end();
            self.get(wide);
            self.op(0xa7);
        }
        Ok(())
    }

    /// Evaluate an index into an i32 local, checking it against `bound` (a constant length when
    /// non-negative, else -(local)-1 holding the length).
    fn index_value(&mut self, i: &Expr, bound: i64) -> CResult<u32> {
        self.index_operand(i)?;
        let idx = self.local(I32);
        self.tee(idx);
        if bound >= 0 {
            self.i32c(bound as i32);
        } else {
            self.get((-bound - 1) as u32);
        }
        self.op(0x4f);
        self.open(0x04);
        self.trap("index out of bounds");
        self.end();
        Ok(idx)
    }

    /// Whether a dotted expression starts at a value (a local), not at a namespace or type.
    fn value_root(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Ident(n) => self.find(n).is_some(),
            ExprKind::Field(b, _) => self.value_root(b),
            ExprKind::Generic(..) => false,
            _ => true,
        }
    }

    // ------------------------------------------------ expressions

    fn expr(&mut self, e: &Expr, want: Option<&Ty>) -> CResult<Ty> {
        let line = e.line;
        match &e.kind {
            ExprKind::Int(v, sfx) => {
                let t = match sfx.as_deref() {
                    Some(s) => prim(s).ok_or_else(|| format!("line {}: bad suffix {}", line, s))?,
                    None => match want {
                        Some(t) if matches!(t, Ty::Int(_) | Ty::F32 | Ty::F64) => t.clone(),
                        _ => Ty::Int(IntTy::I64),
                    },
                };
                match &t {
                    Ty::F32 => self.f32c(*v as f32),
                    Ty::F64 => self.f64c(*v as f64),
                    t if int_bits(t) == 64 => self.i64c(*v as u64 as i64),
                    _ => self.i32c(*v as u32 as i32),
                }
                Ok(t)
            }
            ExprKind::Float(v, sfx) => {
                let t = match sfx.as_deref() {
                    Some("f32") => Ty::F32,
                    Some(_) => Ty::F64,
                    None => match want {
                        Some(Ty::F32) => Ty::F32,
                        _ => Ty::F64,
                    },
                };
                if t == Ty::F32 {
                    self.f32c(*v as f32)
                } else {
                    self.f64c(*v)
                }
                Ok(t)
            }
            ExprKind::Bool(b) => {
                self.i32c(*b as i32);
                Ok(Ty::Bool)
            }
            ExprKind::Char(c) => {
                let e2 = Expr::new(ExprKind::Int(*c as u128, None), line);
                self.expr(&e2, want)
            }
            ExprKind::BStr(bytes) => {
                let a = self.w.bytes(bytes);
                self.i32c(a as i32);
                self.i32c(bytes.len() as i32);
                Ok(Ty::Slice(Rc::new(Ty::Int(IntTy::U8))))
            }
            ExprKind::Closure(c) => self.closure(c, want, line),
            ExprKind::Unit => Ok(Ty::Unit),
            ExprKind::Ident(n) => match self.find(n) {
                Some(i) => self.read_local(i),
                None => self.gen_path(&[n.clone()], line, want),
            },
            ExprKind::Move(x) => self.expr(x, want),
            ExprKind::Attributed(attrs, x) => {
                let saved = self.wrap;
                for a in attrs {
                    if a.path.last().map(|s| s == "overflow").unwrap_or(false) {
                        self.wrap = attr_string(a).as_deref() == Some("wrap");
                    }
                }
                let r = self.expr(x, want);
                self.wrap = saved;
                r
            }
            ExprKind::DotVariant(name) => match want {
                Some(Ty::Enum(eid)) => self.variant_value(*eid, name, line, None),
                Some(t @ Ty::Opt(_)) if name == "None" => {
                    let t = t.clone();
                    let (s, a) = self.w.size_align(&t)?;
                    let o = self.slot(s, a);
                    let d = self.fp_dest(o);
                    self.get(d.base);
                    self.i32c(0);
                    self.store_i32(d.off);
                    self.addr(d);
                    Ok(t)
                }
                _ => err(line, format!(".{} needs a known enum type", name)),
            },
            ExprKind::Field(b, f) => {
                if !self.value_root(b) {
                    if let Some(segs) = path_of(e) {
                        return self.gen_path(&segs, line, want);
                    }
                }
                let bt = self.ty(b, None)?;
                match (&bt, f.as_str()) {
                    (Ty::Slice(_), "len") => {
                        self.expr(b, None)?;
                        let len = self.local(I32);
                        self.set(len);
                        self.op(0x1a);
                        self.get(len);
                        self.op(0xad);
                        Ok(Ty::Int(IntTy::U64))
                    }
                    (Ty::Array(_, n), "len") => {
                        self.i64c(*n as i64);
                        Ok(Ty::Int(IntTy::U64))
                    }
                    _ => {
                        let (bt, bd) = self.mem_of(b, None)?;
                        let (ft, d) = self.field_of(&bt, bd, f, line)?;
                        self.load_from(&ft, d)?;
                        Ok(ft)
                    }
                }
            }
            ExprKind::Index(b, i) => {
                if let ExprKind::Range(lo, hi, incl) = &i.kind {
                    return self.gen_slice(b, lo.as_deref(), hi.as_deref(), *incl, line);
                }
                let (t, d) = self.mem_of(e, want)?;
                self.load_from(&t, d)?;
                Ok(t)
            }
            ExprKind::Unary(op, x) => self.gen_unary(op, x, want, line),
            ExprKind::Binary(op, a, b) => self.gen_binary(op, a, b, want, line),
            ExprKind::Assign(op, l, r) => {
                self.gen_assign(op, l, r, line)?;
                Ok(Ty::Unit)
            }
            ExprKind::Call(callee, args) => self.gen_call(callee, args, want, None, line),
            ExprKind::StructLit(..) | ExprKind::DotStructLit(..) | ExprKind::Array(_) | ExprKind::Repeat(..) | ExprKind::Tuple(_) => {
                let t = self.agg_type(e, want)?;
                let (s, a) = self.w.size_align(&t)?;
                let o = self.slot(s, a);
                let d = self.fp_dest(o);
                self.gen_into(e, &t, d)?;
                self.addr(d);
                Ok(t)
            }
            ExprKind::Block(b) => self.gen_block(b, want, None),
            ExprKind::If(c, t, els) => self.gen_if(c, t, els.as_deref(), want, None),
            ExprKind::Match(s, arms) => self.gen_match(s, arms, want, None, line),
            ExprKind::While(c, b, label) => {
                self.gen_while(c, b, label)?;
                Ok(Ty::Unit)
            }
            ExprKind::Loop(b, label) => self.gen_loop(b, label, want),
            ExprKind::For(pat, te, it, b, label) => {
                self.gen_for(pat, te.as_ref(), it, b, label, line)?;
                Ok(Ty::Unit)
            }
            ExprKind::Break(label, value) => {
                let k = self.loop_index(label.as_deref(), line)?;
                if let Some(v) = value {
                    let res = self.loops[k].result.clone();
                    match res {
                        Some((t, Store::Reg(r))) => {
                            let got = self.expr(v, Some(&t))?;
                            self.coerce_top(&got, &t, v.line)?;
                            self.write_reg(r, &t);
                        }
                        Some((t, Store::Mem(d))) => {
                            self.gen_into(v, &t, d)?;
                        }
                        None => return err(line, "break with a value outside a loop expression"),
                    }
                }
                let target = self.loops[k].brk;
                self.br(target);
                Ok(Ty::Never)
            }
            ExprKind::Continue(label) => {
                let k = self.loop_index(label.as_deref(), line)?;
                let target = self.loops[k].cont;
                self.br(target);
                Ok(Ty::Never)
            }
            ExprKind::Return(v) => {
                let ret = self.ret.clone();
                if let Some(v) = v {
                    match self.sret {
                        Some(s) => {
                            self.gen_into(v, &ret, Dest { base: s, off: 0 })?;
                        }
                        None => {
                            let got = self.expr(v, Some(&ret))?;
                            self.coerce_top(&got, &ret, v.line)?;
                        }
                    }
                }
                self.get(self.old_sp);
                self.op(0x24);
                self.imm(G_SP);
                self.op(0x0f);
                Ok(Ty::Never)
            }
            ExprKind::Assert(c, _) => {
                self.expr(c, Some(&Ty::Bool))?;
                self.op(0x45);
                self.open(0x04);
                self.trap("assertion failed");
                self.end();
                Ok(Ty::Unit)
            }
            ExprKind::Cast(x, te) => {
                let ns = self.ns.clone();
                let to = self.w.resolve_type(&ns, te, line)?;
                let from = settle(self.ty(x, None)?);
                self.expr(x, Some(&from))?;
                self.convert(&from, &to, line)?;
                Ok(to)
            }
            ExprKind::Is(x, pat) => {
                let st = settle(self.ty(x, None)?);
                let scrut = self.scrutinee(x, &st)?;
                self.pat_test(pat, &scrut, &st, line)?;
                let flag = self.local(I32);
                self.tee(flag);
                self.open(0x04);
                self.pat_bind(pat, &scrut, &st, line)?;
                self.end();
                self.get(flag);
                Ok(Ty::Bool)
            }
            _ => err(line, format!("{} is not supported in wasm", expr_name(e))),
        }
    }

    fn loop_index(&self, label: Option<&str>, line: u32) -> CResult<usize> {
        for (k, l) in self.loops.iter().enumerate().rev() {
            if label.is_none() || l.label.as_deref() == label {
                return Ok(k);
            }
        }
        err(line, "break or continue outside a loop")
    }

    /// `base[lo..hi]` as a slice.
    fn gen_slice(&mut self, b: &Expr, lo: Option<&Expr>, hi: Option<&Expr>, incl: bool, line: u32) -> CResult<Ty> {
        let bt = self.ty(b, None)?;
        let (et, ptr, len) = match &bt {
            Ty::Array(et, n) => {
                let (_, d) = self.mem_of(b, None)?;
                let ptr = self.local(I32);
                self.addr(d);
                self.set(ptr);
                let len = self.local(I32);
                self.i32c(*n as i32);
                self.set(len);
                (et.clone(), ptr, len)
            }
            Ty::Slice(et) => {
                self.expr(b, None)?;
                let len = self.local(I32);
                let ptr = self.local(I32);
                self.set(len);
                self.set(ptr);
                (et.clone(), ptr, len)
            }
            _ => return err(line, format!("cannot slice {:?}", bt)),
        };
        let a = self.local(I32);
        let z = self.local(I32);
        match lo {
            Some(x) => {
                self.index_operand(x)?;
            }
            None => self.i32c(0),
        }
        self.set(a);
        match hi {
            Some(x) => {
                self.index_operand(x)?;
                if incl {
                    self.i32c(1);
                    self.op(0x6a);
                }
            }
            None => self.get(len),
        }
        self.set(z);
        // a <= z <= len
        self.get(a);
        self.get(z);
        self.op(0x4b);
        self.get(z);
        self.get(len);
        self.op(0x4b);
        self.op(0x72);
        if incl && hi.is_some() {
            self.get(z);
            self.op(0x45);
            self.op(0x72);
        }
        self.open(0x04);
        self.trap("slice out of bounds");
        self.end();
        let (s, al) = self.w.size_align(&et)?;
        self.get(ptr);
        self.get(a);
        self.i32c(align_up(s, al) as i32);
        self.op(0x6c);
        self.op(0x6a);
        self.get(z);
        self.get(a);
        self.op(0x6b);
        Ok(Ty::Slice(et))
    }

    fn gen_unary(&mut self, op: &str, x: &Expr, want: Option<&Ty>, line: u32) -> CResult<Ty> {
        match op {
            "-" => {
                if let ExprKind::Int(v, sfx) = &x.kind {
                    let t = match sfx.as_deref() {
                        Some(s) => prim(s).ok_or_else(|| format!("line {}: bad suffix", line))?,
                        None => want.filter(|t| matches!(t, Ty::Int(_) | Ty::F32 | Ty::F64)).cloned().unwrap_or(Ty::Int(IntTy::I64)),
                    };
                    match &t {
                        Ty::F32 => self.f32c(-(*v as f32)),
                        Ty::F64 => self.f64c(-(*v as f64)),
                        t if int_bits(t) == 64 => self.i64c((*v as i64).wrapping_neg()),
                        _ => self.i32c((*v as i64).wrapping_neg() as i32),
                    }
                    return Ok(t);
                }
                if let ExprKind::Float(v, sfx) = &x.kind {
                    let t = if sfx.as_deref() == Some("f32") || want == Some(&Ty::F32) { Ty::F32 } else { Ty::F64 };
                    if t == Ty::F32 {
                        self.f32c(-(*v as f32))
                    } else {
                        self.f64c(-*v)
                    }
                    return Ok(t);
                }
                let t = self.expr(x, want)?;
                match &t {
                    Ty::F32 => self.op(0x8c),
                    Ty::F64 => self.op(0x9a),
                    Ty::Int(_) => {
                        let vt = if int_bits(&t) == 64 { I64 } else { I32 };
                        let tmp = self.local(vt);
                        self.set(tmp);
                        if vt == I64 {
                            self.i64c(0);
                        } else {
                            self.i32c(0);
                        }
                        self.get(tmp);
                        self.arith("-", &t, line)?;
                    }
                    _ => return err(line, format!("cannot negate {:?}", t)),
                }
                Ok(t)
            }
            "!" | "~" => {
                let t = self.expr(x, want)?;
                match &t {
                    Ty::Bool => self.op(0x45),
                    Ty::Int(_) => {
                        if int_bits(&t) == 64 {
                            self.i64c(-1);
                            self.op(0x85);
                        } else {
                            self.i32c(-1);
                            self.op(0x73);
                            self.normalize(&t);
                        }
                    }
                    _ => return err(line, format!("cannot apply ! to {:?}", t)),
                }
                Ok(t)
            }
            _ => err(line, format!("unary {} is not supported", op)),
        }
    }

    /// Bring an i32 holding a narrow integer back into its type's range (wrapping).
    fn normalize(&mut self, t: &Ty) {
        match t {
            Ty::Int(IntTy::U8) => {
                self.i32c(0xff);
                self.op(0x71);
            }
            Ty::Int(IntTy::U16) => {
                self.i32c(0xffff);
                self.op(0x71);
            }
            Ty::Int(IntTy::I8) => self.op(0xc0),
            Ty::Int(IntTy::I16) => self.op(0xc1),
            _ => {}
        }
    }

    fn gen_binary(&mut self, op: &str, a: &Expr, b: &Expr, want: Option<&Ty>, line: u32) -> CResult<Ty> {
        let result = match op {
            "&&" => {
                self.expr(a, Some(&Ty::Bool))?;
                self.open_t(0x04, I32);
                self.expr(b, Some(&Ty::Bool))?;
                self.else_();
                self.i32c(0);
                self.end();
                return Ok(Ty::Bool);
            }
            "||" => {
                self.expr(a, Some(&Ty::Bool))?;
                self.open_t(0x04, I32);
                self.i32c(1);
                self.else_();
                self.expr(b, Some(&Ty::Bool))?;
                self.end();
                return Ok(Ty::Bool);
            }
            "<<" | ">>" => {
                if self.is_literal(a) {
                    want.filter(|t| t.is_int()).cloned().unwrap_or(Ty::Int(IntTy::I64))
                } else {
                    settle(self.ty(a, want)?)
                }
            }
            _ => self.operand_type(a, b, if is_cmp(op) { None } else { want })?,
        };
        let context = self.literal_context(a, &result)?;
        let got = self.expr(a, Some(&context))?;
        self.binary_rhs(op, &context, &got, b, line)?;
        if is_cmp(op) {
            return Ok(Ty::Bool);
        }
        if context != result && !self.is_literal(b) {
            self.finish_binary(op, &context, &result, line)?;
            return Ok(result);
        }
        Ok(context)
    }

    fn literal_context(&self, operand: &Expr, context: &Ty) -> CResult<Ty> {
        if let Ty::Int(it) = context
            && self.is_literal(operand)
            && !literals_fit(operand, *it)
        {
            for wide in [IntTy::I64, IntTy::U64] {
                if literals_fit(operand, wide) {
                    return Ok(Ty::Int(wide));
                }
            }
            return err(operand.line, "integer literal out of range");
        }
        Ok(context.clone())
    }

    fn coerce_operand(&mut self, got: &Ty, operation: &Ty, line: u32) -> CResult<()> {
        if got.is_lit() && (operation.is_float() || (operation.is_int() && got.is_int())) {
            return Ok(());
        }
        if got.is_int() && operation.is_int() && self.w.class(got) == self.w.class(operation) {
            return Ok(());
        }
        self.coerce_top(got, operation, line)
    }

    fn shift_count(&mut self, r: &Expr, result: &Ty) -> CResult<()> {
        if !result.is_int() {
            return err(r.line, "shift needs an integer operand");
        }
        let bits = int_bits(result);
        if let ExprKind::Int(n, None) = &r.kind {
            if *n < bits as u128 || self.wrap {
                let amount = (*n % bits as u128) as i32;
                if bits == 64 {
                    self.i64c(amount as i64);
                } else {
                    self.i32c(amount);
                }
            } else {
                self.trap("shift count out of range");
            }
            return Ok(());
        }
        let count = self.expr(r, None)?;
        if count == Ty::Never {
            return Ok(());
        }
        if !count.is_int() {
            return err(r.line, "shift count must be an integer");
        }
        let wide = int_bits(&count) == 64;
        if !self.wrap {
            let amount = self.local(if wide { I64 } else { I32 });
            self.tee(amount);
            if wide {
                self.i64c(bits as i64);
                self.op(0x5a);
            } else {
                self.i32c(bits as i32);
                self.op(0x4f);
            }
            self.open(0x04);
            self.trap("shift count out of range");
            self.end();
            self.get(amount);
        }
        if bits == 64 && !wide {
            self.op(0xad);
        } else if bits != 64 && wide {
            self.op(0xa7);
        }
        if self.wrap && bits < 32 {
            self.i32c(bits as i32 - 1);
            self.op(0x71);
        }
        Ok(())
    }

    /// With the left operand on the stack, apply `op` with `r`.
    fn binary_rhs(&mut self, op: &str, result: &Ty, left: &Ty, r: &Expr, line: u32) -> CResult<()> {
        if op == "<<" || op == ">>" {
            self.coerce_operand(left, result, line)?;
            self.shift_count(r, result)?;
            let lw = int_bits(result) == 64;
            let code = match (op, lw, signed(result)) {
                ("<<", false, _) => 0x74,
                (">>", false, true) => 0x75,
                (">>", false, false) => 0x76,
                ("<<", true, _) => 0x86,
                (">>", true, true) => 0x87,
                _ => 0x88,
            };
            self.op(code);
            if op == "<<" {
                self.normalize(result);
            }
            return Ok(());
        }
        let context = self.literal_context(r, result)?;
        let (operation, mixed_u64) = if result.is_int() && !self.is_literal(r) {
            operation_type(result, &self.ty(r, Some(result))?)
        } else {
            operation_type(result, &context)
        };
        self.coerce_operand(left, &operation, line)?;
        let right = self.expr(r, Some(&context))?;
        self.coerce_operand(&right, &operation, r.line)?;
        if mixed_u64 && !matches!(op, "&" | "|" | "^") {
            self.mixed_u64(op, signed(result), line)?;
        } else if is_cmp(op) {
            self.compare(op, &operation, line)?;
        } else {
            self.arith(op, &operation, line)?;
        }
        if is_cmp(op) {
            return Ok(());
        }
        self.finish_binary(op, &operation, result, line)
    }

    fn finish_binary(&mut self, op: &str, operation: &Ty, result: &Ty, line: u32) -> CResult<()> {
        if let Ty::Int(it) = result
            && result != operation
        {
            if !self.wrap && matches!(op, "+" | "-" | "*" | "/" | "%") {
                if it.bits() == 64 {
                    return err(line, "integer literal needs an explicit signed or unsigned type");
                }
                self.checked_narrow(*it);
            } else {
                self.convert(operation, result, line)?;
            }
        }
        Ok(())
    }

    fn mixed_u64(&mut self, op: &str, left_signed: bool, line: u32) -> CResult<()> {
        let unsigned = Ty::Int(IntTy::U64);
        if self.wrap && matches!(op, "+" | "-" | "*") {
            return self.arith(op, &unsigned, line);
        }
        let b = self.local(I64);
        let a = self.local(I64);
        self.set(b);
        self.set(a);
        let signed_arg = if left_signed { a } else { b };
        let negative = self.local(I32);
        self.get(signed_arg);
        self.i64c(0);
        self.op(0x53);
        self.set(negative);
        if is_cmp(op) {
            self.get(negative);
            self.open_t(0x04, I32);
            let below = matches!(op, "<" | "<=");
            let above = matches!(op, ">" | ">=");
            self.i32c((op == "!=" || (left_signed && below) || (!left_signed && above)) as i32);
            self.else_();
            self.get(a);
            self.get(b);
            self.compare(op, &unsigned, line)?;
            self.end();
            return Ok(());
        }
        let r = self.local(I64);
        if matches!(op, "+" | "-") {
            self.get(a);
            self.get(b);
            self.op(if op == "+" { 0x7c } else { 0x7d });
            self.tee(r);
            self.get(a);
            let domain = if left_signed { Ty::Int(IntTy::I64) } else { unsigned };
            self.compare(if op == "+" { "<" } else { ">" }, &domain, line)?;
            if !left_signed {
                self.get(negative);
                self.op(0x73);
            }
            self.open(0x04);
            self.trap("arithmetic overflow");
            self.end();
            self.get(r);
            return Ok(());
        }
        self.negate_if(signed_arg, negative);
        self.get(a);
        self.get(b);
        self.arith(op, &unsigned, line)?;
        self.set(r);
        if !self.wrap && (op == "*" || (!left_signed && op == "/")) {
            self.get(r);
            if left_signed {
                self.i64c(i64::MAX);
                self.get(negative);
                self.op(0xad);
                self.op(0x7c);
                self.op(0x56);
            } else {
                self.op(0x50);
                self.op(0x45);
                self.get(negative);
                self.op(0x71);
            }
            self.open(0x04);
            self.trap("arithmetic overflow");
            self.end();
        }
        if left_signed || op != "%" {
            self.negate_if(r, negative);
        }
        self.get(r);
        Ok(())
    }

    fn negate_if(&mut self, value: u32, negative: u32) {
        self.get(negative);
        self.open(0x04);
        self.i64c(0);
        self.get(value);
        self.op(0x7d);
        self.set(value);
        self.end();
    }

    fn compare_pair(&mut self, op: &str, left: &Ty, right: &Ty, line: u32) -> CResult<()> {
        if !left.is_int() || !right.is_int() {
            self.coerce_top(right, left, line)?;
            return self.compare(op, left, line);
        }
        let (domain, mixed_u64) = operation_type(left, right);
        if int_bits(&domain) == 64 {
            if int_bits(right) < 64 {
                self.convert(right, &domain, line)?;
            }
            if int_bits(left) < 64 {
                let b = self.local(I64);
                self.set(b);
                self.convert(left, &domain, line)?;
                self.get(b);
            }
        }
        if mixed_u64 { self.mixed_u64(op, signed(left), line) } else { self.compare(op, &domain, line) }
    }

    fn compare(&mut self, op: &str, t: &Ty, line: u32) -> CResult<()> {
        let idx = ["==", "!=", "<", ">", "<=", ">="].iter().position(|o| *o == op).unwrap();
        let code = match t {
            Ty::F32 => [0x5b, 0x5c, 0x5d, 0x5e, 0x5f, 0x60][idx],
            Ty::F64 => [0x61, 0x62, 0x63, 0x64, 0x65, 0x66][idx],
            Ty::Int(_) if int_bits(t) == 64 => {
                if signed(t) {
                    [0x51, 0x52, 0x53, 0x55, 0x57, 0x59][idx]
                } else {
                    [0x51, 0x52, 0x54, 0x56, 0x58, 0x5a][idx]
                }
            }
            Ty::Int(_) => {
                if signed(t) {
                    [0x46, 0x47, 0x48, 0x4a, 0x4c, 0x4e][idx]
                } else {
                    [0x46, 0x47, 0x49, 0x4b, 0x4d, 0x4f][idx]
                }
            }
            Ty::Bool | Ty::Enum(_) if self.w.class(t) == Class::Scalar(I32) => [0x46, 0x47, 0x49, 0x4b, 0x4d, 0x4f][idx],
            _ => return err(line, format!("cannot compare {:?}", t)),
        };
        self.op(code);
        Ok(())
    }

    fn checked_narrow(&mut self, it: IntTy) {
        let r = self.local(I64);
        self.tee(r);
        self.i64c(it.min() as i64);
        self.op(0x53);
        self.get(r);
        self.i64c(it.max() as i64);
        self.op(0x55);
        self.op(0x72);
        self.open(0x04);
        self.trap("arithmetic overflow");
        self.end();
        self.get(r);
        self.op(0xa7);
    }

    /// Apply a binary arithmetic operator to the two values of type `t` on the stack.
    fn arith(&mut self, op: &str, t: &Ty, line: u32) -> CResult<()> {
        match t {
            Ty::F32 | Ty::F64 => {
                let f64_ = *t == Ty::F64;
                match op {
                    "+" => self.op(if f64_ { 0xa0 } else { 0x92 }),
                    "-" => self.op(if f64_ { 0xa1 } else { 0x93 }),
                    "*" => self.op(if f64_ { 0xa2 } else { 0x94 }),
                    "/" => self.op(if f64_ { 0xa3 } else { 0x95 }),
                    "%" => {
                        // x - trunc(x / y) * y
                        let vt = if f64_ { F64 } else { F32 };
                        let y = self.local(vt);
                        let x = self.local(vt);
                        self.set(y);
                        self.set(x);
                        self.get(x);
                        self.get(x);
                        self.get(y);
                        self.op(if f64_ { 0xa3 } else { 0x95 });
                        self.op(if f64_ { 0x9d } else { 0x8f });
                        self.get(y);
                        self.op(if f64_ { 0xa2 } else { 0x94 });
                        self.op(if f64_ { 0xa1 } else { 0x93 });
                    }
                    _ => return err(line, format!("operator {} on floats", op)),
                }
                Ok(())
            }
            Ty::Int(it) => {
                let wide = it.bits() == 64;
                let sg = it.signed();
                let plain = |o: &str| -> Option<u8> {
                    Some(match (o, wide) {
                        ("+", false) => 0x6a,
                        ("-", false) => 0x6b,
                        ("*", false) => 0x6c,
                        ("/", false) => {
                            if sg {
                                0x6d
                            } else {
                                0x6e
                            }
                        }
                        ("%", false) => {
                            if sg {
                                0x6f
                            } else {
                                0x70
                            }
                        }
                        ("&", false) => 0x71,
                        ("|", false) => 0x72,
                        ("^", false) => 0x73,
                        ("+", true) => 0x7c,
                        ("-", true) => 0x7d,
                        ("*", true) => 0x7e,
                        ("/", true) => {
                            if sg {
                                0x7f
                            } else {
                                0x80
                            }
                        }
                        ("%", true) => {
                            if sg {
                                0x81
                            } else {
                                0x82
                            }
                        }
                        ("&", true) => 0x83,
                        ("|", true) => 0x84,
                        ("^", true) => 0x85,
                        _ => return None,
                    })
                };
                let code = plain(op).ok_or_else(|| format!("line {}: operator {} on integers", line, op))?;
                if self.wrap && op == "/" && sg && it.bits() >= 32 {
                    let vt = if wide { I64 } else { I32 };
                    let b = self.local(vt);
                    let a = self.local(vt);
                    self.set(b);
                    self.set(a);
                    self.get(b);
                    if wide {
                        self.i64c(-1);
                    } else {
                        self.i32c(-1);
                    }
                    self.op(if wide { 0x51 } else { 0x46 });
                    self.open_t(0x04, vt);
                    if wide {
                        self.i64c(0);
                    } else {
                        self.i32c(0);
                    }
                    self.get(a);
                    self.op(if wide { 0x7d } else { 0x6b });
                    self.else_();
                    self.get(a);
                    self.get(b);
                    self.op(code);
                    self.end();
                    return Ok(());
                }
                let narrow_division = op == "/" && sg && it.bits() < 32;
                let checked = !self.wrap && (narrow_division || matches!(op, "+" | "-" | "*"));
                if !checked {
                    self.op(code);
                    if narrow_division || matches!(op, "+" | "-" | "*" | "&" | "|" | "^") {
                        self.normalize(t);
                    }
                    return Ok(());
                }
                if !wide {
                    // compute in i64 and check the range
                    let b = self.local(I32);
                    let a = self.local(I32);
                    self.set(b);
                    self.set(a);
                    let ext = if sg { 0xac } else { 0xad };
                    self.get(a);
                    self.op(ext);
                    self.get(b);
                    self.op(ext);
                    self.op(plain(op).map(|c| c + 0x12).unwrap());
                    self.checked_narrow(*it);
                    return Ok(());
                }
                let b = self.local(I64);
                let a = self.local(I64);
                let r = self.local(I64);
                self.set(b);
                self.set(a);
                self.get(a);
                self.get(b);
                self.op(code);
                self.set(r);
                match (op, sg) {
                    ("+", false) => {
                        self.get(r);
                        self.get(a);
                        self.op(0x54);
                    }
                    ("-", false) => {
                        self.get(a);
                        self.get(b);
                        self.op(0x54);
                    }
                    ("*", _) => {
                        self.get(a);
                        self.op(0x50);
                        self.op(0x45);
                        self.open_t(0x04, I32);
                        self.get(r);
                        self.get(a);
                        self.op(if sg { 0x7f } else { 0x80 });
                        self.get(b);
                        self.op(0x52);
                        self.else_();
                        self.i32c(0);
                        self.end();
                    }
                    ("+", true) => {
                        self.get(a);
                        self.get(r);
                        self.op(0x85);
                        self.get(b);
                        self.get(r);
                        self.op(0x85);
                        self.op(0x83);
                        self.i64c(0);
                        self.op(0x53);
                    }
                    ("-", true) => {
                        self.get(a);
                        self.get(b);
                        self.op(0x85);
                        self.get(a);
                        self.get(r);
                        self.op(0x85);
                        self.op(0x83);
                        self.i64c(0);
                        self.op(0x53);
                    }
                    _ => self.i32c(0),
                }
                self.open(0x04);
                self.trap("arithmetic overflow");
                self.end();
                self.get(r);
                Ok(())
            }
            Ty::Bool => {
                match op {
                    "&" => self.op(0x71),
                    "|" => self.op(0x72),
                    "^" => self.op(0x73),
                    _ => return err(line, format!("operator {} on bool", op)),
                }
                Ok(())
            }
            _ => err(line, format!("operator {} on {:?}", op, t)),
        }
    }

    /// Convert the value of type `from` on the stack to `to`.
    fn convert(&mut self, from: &Ty, to: &Ty, line: u32) -> CResult<()> {
        let from = if let Ty::Enum(_) | Ty::Bool = from { Ty::Int(IntTy::U32) } else { from.clone() };
        match (&from, to) {
            (a, b) if a == b => {}
            (Ty::Int(_), Ty::Int(bt)) => {
                let (fw, tw) = (int_bits(&from) == 64, bt.bits() == 64);
                if fw && !tw {
                    self.op(0xa7);
                } else if !fw && tw {
                    self.op(if signed(&from) { 0xac } else { 0xad });
                }
                if bt.bits() < 32 {
                    self.normalize(to);
                }
            }
            (Ty::Int(_), Ty::F32 | Ty::F64) => {
                let w = int_bits(&from) == 64;
                let s = signed(&from);
                let code = match (to, w, s) {
                    (Ty::F32, false, true) => 0xb2,
                    (Ty::F32, false, false) => 0xb3,
                    (Ty::F32, true, true) => 0xb4,
                    (Ty::F32, true, false) => 0xb5,
                    (_, false, true) => 0xb7,
                    (_, false, false) => 0xb8,
                    (_, true, true) => 0xb9,
                    _ => 0xba,
                };
                self.op(code);
            }
            (Ty::F32 | Ty::F64, Ty::Int(bt)) => {
                let f64_ = from == Ty::F64;
                let s = bt.signed();
                if bt.bits() == 64 {
                    self.fc(match (f64_, s) {
                        (false, true) => 4,
                        (false, false) => 5,
                        (true, true) => 6,
                        (true, false) => 7,
                    });
                } else {
                    self.fc(match (f64_, s) {
                        (false, true) => 0,
                        (false, false) => 1,
                        (true, true) => 2,
                        (true, false) => 3,
                    });
                    if bt.bits() < 32 {
                        // saturate to the narrow range
                        let v = self.local(I32);
                        self.set(v);
                        let (lo, hi) = (bt.min() as i32, bt.max() as i32);
                        self.i32c(hi);
                        self.get(v);
                        self.get(v);
                        self.i32c(hi);
                        self.op(if s { 0x4a } else { 0x4b });
                        self.op(0x1b);
                        if s {
                            self.set(v);
                            self.i32c(lo);
                            self.get(v);
                            self.get(v);
                            self.i32c(lo);
                            self.op(0x48);
                            self.op(0x1b);
                        }
                    }
                }
            }
            (Ty::F32, Ty::F64) => self.op(0xbb),
            (Ty::F64, Ty::F32) => self.op(0xb6),
            _ => return err(line, format!("cannot convert {:?} to {:?}", from, to)),
        }
        Ok(())
    }
}

fn expr_name(e: &Expr) -> String {
    let d = format!("{:?}", e.kind);
    d.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("expression").to_string()
}

/// Where a matched value lives.
#[derive(Clone, Copy, Debug)]
enum Scrut {
    /// A scalar in a wasm local (a slice: two locals).
    Reg(u32),
    Mem(Dest),
}

impl<'w> Fx<'w> {
    // ------------------------------------------------ aggregates

    /// The aggregate type a literal builds.
    fn agg_type(&mut self, e: &Expr, want: Option<&Ty>) -> CResult<Ty> {
        match &e.kind {
            ExprKind::StructLit(p, _, _) => {
                let segs = path_of(p).ok_or_else(|| format!("line {}: bad struct literal", e.line))?;
                match self.w.prog.lookup(&self.ns, &segs) {
                    Some((ItemRef::Struct(s), n)) if n == segs.len() => Ok(Ty::Struct(s)),
                    Some((ItemRef::Enum(en), n)) if n + 1 == segs.len() => Ok(Ty::Enum(en)),
                    _ => err(e.line, format!("unknown struct {}", segs.join("."))),
                }
            }
            ExprKind::DotStructLit(..) => match want {
                Some(t @ (Ty::Struct(_) | Ty::Enum(_))) => Ok(t.clone()),
                _ => err(e.line, "a .{ } literal needs a known type"),
            },
            ExprKind::Array(items) => {
                if let Some(t @ Ty::Array(..)) = want {
                    return Ok(t.clone());
                }
                let et = match (want, items.first()) {
                    (Some(Ty::Slice(et)), _) => et.clone(),
                    (_, Some(x)) => Rc::new(settle(self.ty(x, None)?)),
                    _ => return err(e.line, "an empty array needs a type"),
                };
                Ok(Ty::Array(et, items.len() as u32))
            }
            ExprKind::Repeat(x, n) => {
                if let Some(t @ Ty::Array(..)) = want {
                    return Ok(t.clone());
                }
                let ns = self.ns.clone();
                let n = self.w.const_u64(&ns, n)?;
                let et = match want {
                    Some(Ty::Slice(et)) => et.clone(),
                    _ => Rc::new(settle(self.ty(x, None)?)),
                };
                Ok(Ty::Array(et, n as u32))
            }
            ExprKind::Tuple(items) => {
                if let Some(t @ Ty::Tuple(_)) = want {
                    return Ok(t.clone());
                }
                let mut ts = vec![];
                for x in items {
                    ts.push(settle(self.ty(x, None)?));
                }
                Ok(Ty::Tuple(Rc::new(ts)))
            }
            _ => err(e.line, "not an aggregate literal"),
        }
    }

    /// Evaluate `e`, of type `t`, into the memory at `d`, which nothing `e` reads overlaps.
    fn gen_into(&mut self, e: &Expr, t: &Ty, d: Dest) -> CResult<()> {
        if self.w.class(t) != Class::Agg {
            let got = self.expr(e, Some(t))?;
            if got == Ty::Never {
                return Ok(());
            }
            self.coerce_top(&got, t, e.line)?;
            return self.store_to(t, d);
        }
        let line = e.line;
        match &e.kind {
            ExprKind::StructLit(p, fields, base) => {
                let segs = path_of(p).ok_or_else(|| format!("line {}: bad struct literal", line))?;
                match self.w.prog.lookup(&self.ns, &segs) {
                    Some((ItemRef::Struct(s), n)) if n == segs.len() && *t == Ty::Struct(s) => {
                        self.struct_into(s, fields, base.as_deref(), d, line)
                    }
                    Some((ItemRef::Enum(en), n)) if n + 1 == segs.len() && *t == Ty::Enum(en) => {
                        self.variant_into(en, &segs[n], VArgs::Named(fields), d, line)
                    }
                    _ => err(line, format!("unknown struct {}", segs.join("."))),
                }
            }
            ExprKind::DotStructLit(name, fields) => match t {
                Ty::Struct(s) => self.struct_into(*s, fields, None, d, line),
                Ty::Enum(en) => self.variant_into(*en, name, VArgs::Named(fields), d, line),
                _ => err(line, "a .{ } literal needs a struct type"),
            },
            ExprKind::Array(items) => {
                let et = match t {
                    Ty::Array(et, n) if *n as usize == items.len() => (**et).clone(),
                    Ty::Array(..) => return err(line, "wrong number of array elements"),
                    _ => return err(line, "array literal for a non-array"),
                };
                let (s, a) = self.w.size_align(&et)?;
                let stride = align_up(s, a);
                for (i, x) in items.iter().enumerate() {
                    self.gen_into(x, &et, Dest { base: d.base, off: d.off + i as u32 * stride })?;
                }
                Ok(())
            }
            ExprKind::Repeat(x, count) => {
                let (et, n) = match t {
                    Ty::Array(et, n) => ((**et).clone(), *n),
                    _ => return err(line, "array literal for a non-array"),
                };
                if self.w.const_u64(&self.ns.clone(), count)? != n as u64 {
                    return err(line, "wrong number of array elements");
                }
                let (s, a) = self.w.size_align(&et)?;
                let stride = align_up(s, a);
                if n == 0 {
                    let snap = self.snapshot();
                    let checked = self.gen_into(x, &et, d);
                    self.restore(snap);
                    return checked;
                }
                self.gen_into(x, &et, d)?;
                if matches!(x.kind, ExprKind::Int(0, _) | ExprKind::Float(..)) && self.is_zero(x) {
                    // zero fill
                    self.addr(Dest { base: d.base, off: d.off + stride });
                    self.i32c(0);
                    self.i32c(((n - 1) * stride) as i32);
                    self.fc(11);
                    self.op(0);
                    return Ok(());
                }
                // copy the first item forward
                let i = self.local(I32);
                self.i32c(1);
                self.set(i);
                self.open(0x02);
                let brk = self.depth;
                self.open(0x03);
                let top = self.depth;
                self.get(i);
                self.i32c(n as i32);
                self.op(0x4f);
                self.br_if(brk);
                self.addr(d);
                self.get(i);
                self.i32c(stride as i32);
                self.op(0x6c);
                self.op(0x6a);
                self.addr(d);
                self.memcpy(s);
                self.get(i);
                self.i32c(1);
                self.op(0x6a);
                self.set(i);
                self.br(top);
                self.end();
                self.end();
                Ok(())
            }
            ExprKind::Tuple(items) => {
                let ts = match t {
                    Ty::Tuple(ts) if ts.len() == items.len() => ts.clone(),
                    Ty::Tuple(_) => return err(line, "wrong number of tuple elements"),
                    _ => return err(line, "tuple for a non-tuple"),
                };
                let (offs, _, _) = self.w.tuple_layout(&ts)?;
                for (k, x) in items.iter().enumerate() {
                    self.gen_into(x, &ts[k], Dest { base: d.base, off: d.off + offs[k] })?;
                }
                Ok(())
            }
            ExprKind::DotVariant(name) => match t {
                Ty::Enum(en) => {
                    self.variant_value(*en, name, line, Some(d))?;
                    Ok(())
                }
                Ty::Opt(_) if name == "None" => {
                    self.get(d.base);
                    self.i32c(0);
                    self.store_i32(d.off);
                    Ok(())
                }
                _ => err(line, format!(".{} for {:?}", name, t)),
            },
            ExprKind::Call(callee, args) => {
                let got = self.gen_call(callee, args, Some(t), Some(d), line)?;
                self.coerce_top(&got, t, line)
            }
            ExprKind::Block(b) => {
                let got = self.gen_block(b, Some(t), Some(d))?;
                self.coerce_top(&got, t, line)
            }
            ExprKind::If(c, th, els) => {
                let got = self.gen_if(c, th, els.as_deref(), Some(t), Some(d))?;
                self.coerce_top(&got, t, line)
            }
            ExprKind::Match(s, arms) => {
                let got = self.gen_match(s, arms, Some(t), Some(d), line)?;
                self.coerce_top(&got, t, line)
            }
            ExprKind::Attributed(attrs, x) => {
                let saved = self.wrap;
                for a in attrs {
                    if a.path.last().map(|s| s == "overflow").unwrap_or(false) {
                        self.wrap = attr_string(a).as_deref() == Some("wrap");
                    }
                }
                let r = self.gen_into(x, t, d);
                self.wrap = saved;
                r
            }
            _ => {
                let got = self.expr(e, Some(t))?;
                if got == Ty::Never {
                    return Ok(());
                }
                self.coerce_top(&got, t, line)?;
                let (s, _) = self.w.size_align(t)?;
                let src = self.local(I32);
                self.set(src);
                self.addr(d);
                self.get(src);
                self.memcpy(s);
                Ok(())
            }
        }
    }

    fn is_zero(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Int(0, _) => true,
            ExprKind::Float(f, _) => *f == 0.0 && f.is_sign_positive(),
            _ => false,
        }
    }

    fn struct_into(&mut self, sid: u32, fields: &[(String, Expr)], base: Option<&Expr>, d: Dest, line: u32) -> CResult<()> {
        let l = self.w.struct_layout(sid)?;
        if let Some(b) = base {
            let t = Ty::Struct(sid);
            self.gen_into(b, &t, d)?;
        }
        for (i, name) in l.names.iter().enumerate() {
            let fd = Dest { base: d.base, off: d.off + l.offs[i] };
            match fields.iter().find(|f| &f.0 == name) {
                Some((_, x)) => self.gen_into(x, &l.tys[i], fd)?,
                None if base.is_some() => {}
                None => match &l.defaults[i] {
                    Some(x) => {
                        let saved = std::mem::replace(&mut self.ns, self.w.prog.structs[sid as usize].ns.clone());
                        let r = self.gen_into(x, &l.tys[i], fd);
                        self.ns = saved;
                        r?
                    }
                    None => {
                        let ft = l.tys[i].clone();
                        self.zero_into(&ft, fd, line)?
                    }
                },
            }
        }
        for (n, _) in fields {
            if !l.names.contains(n) {
                return err(line, format!("no field {}", n));
            }
        }
        Ok(())
    }

    /// The default value of a type: field defaults, zero elsewhere.
    fn zero_into(&mut self, t: &Ty, d: Dest, line: u32) -> CResult<()> {
        match t {
            Ty::Struct(sid) => self.struct_into(*sid, &[], None, d, line),
            _ => {
                let (s, _) = self.w.size_align(t)?;
                self.addr(d);
                self.i32c(0);
                self.i32c(s as i32);
                self.fc(11);
                self.op(0);
                Ok(())
            }
        }
    }

    fn variant_into(&mut self, eid: u32, name: &str, args: VArgs, d: Dest, line: u32) -> CResult<()> {
        let l = self.w.enum_layout(eid)?;
        let v = match l.variants.iter().find(|v| v.name == name) {
            Some(v) => v.clone(),
            None => return err(line, format!("no variant {}", name)),
        };
        match args {
            VArgs::Pos(xs) => {
                if xs.len() != v.tys.len() {
                    return err(line, format!("{} takes {} values", name, v.tys.len()));
                }
                for (i, x) in xs.iter().enumerate() {
                    self.gen_into(&x.expr, &v.tys[i], Dest { base: d.base, off: d.off + v.offs[i] })?;
                }
            }
            VArgs::Named(fs) => {
                for (i, n) in v.names.iter().enumerate() {
                    let fd = Dest { base: d.base, off: d.off + v.offs[i] };
                    match fs.iter().find(|f| &f.0 == n) {
                        Some((_, x)) => self.gen_into(x, &v.tys[i], fd)?,
                        None => {
                            let ft = v.tys[i].clone();
                            self.zero_into(&ft, fd, line)?
                        }
                    }
                }
            }
        }
        // the tag last: a payload expression may read the destination's old value
        self.get(d.base);
        self.i32c(v.tag as i32);
        self.store_i32(d.off);
        Ok(())
    }

    fn some_into(&mut self, inner: &Ty, x: &Expr, d: Dest) -> CResult<()> {
        let (_, a) = self.w.size_align(inner)?;
        self.gen_into(x, inner, Dest { base: d.base, off: d.off + align_up(4, a.max(4)) })?;
        self.get(d.base);
        self.i32c(1);
        self.store_i32(d.off);
        Ok(())
    }

    // ------------------------------------------------ statements

    fn gen_block(&mut self, b: &Block, want: Option<&Ty>, dest: Option<Dest>) -> CResult<Ty> {
        self.scopes.push(vec![]);
        let r = self.gen_stmts(&b.stmts, want, dest);
        self.scopes.pop();
        r
    }

    fn gen_stmts(&mut self, stmts: &[Stmt], want: Option<&Ty>, dest: Option<Dest>) -> CResult<Ty> {
        let mut result = Ty::Unit;
        for (k, s) in stmts.iter().enumerate() {
            let last = k + 1 == stmts.len();
            self.memo.clear();
            match s {
                Stmt::Let { pat, ty, init, els, line } => {
                    self.gen_let(pat, ty.as_ref(), init.as_ref(), els.as_deref(), &stmts[k + 1..], *line)?;
                    result = Ty::Unit;
                }
                Stmt::Expr(e) => {
                    if last {
                        match dest {
                            Some(d) => {
                                let t = want.cloned().unwrap();
                                let et = self.ty(e, Some(&t))?;
                                if et == Ty::Never {
                                    self.expr(e, Some(&t))?;
                                    result = Ty::Never;
                                } else if et == Ty::Unit && t != Ty::Unit {
                                    // a statement ending a block that has a value
                                    self.expr(e, None)?;
                                    result = Ty::Unit;
                                } else {
                                    self.gen_into(e, &t, d)?;
                                    result = t;
                                }
                            }
                            None => result = self.expr(e, want)?,
                        }
                    } else {
                        let t = self.expr(e, None)?;
                        if t != Ty::Never {
                            self.drop_value(&t);
                        }
                    }
                }
                Stmt::Item(_) => {}
            }
        }
        Ok(result)
    }

    fn gen_let(
        &mut self,
        pat: &Pat,
        te: Option<&TypeExpr>,
        init: Option<&Expr>,
        els: Option<&Block>,
        rest: &[Stmt],
        line: u32,
    ) -> CResult<()> {
        let ns = self.ns.clone();
        let declared = match te {
            Some(te) => Some(self.w.resolve_type(&ns, te, line)?),
            None => None,
        };
        let name = match pat {
            Pat::Bind(n) | Pat::BindMode(n, _) => Some(n.clone()),
            Pat::Wild => None,
            _ => {
                // let PATTERN = e else { ... }
                let init = init.ok_or_else(|| format!("line {}: a pattern let needs a value", line))?;
                let st = match &declared {
                    Some(t) => t.clone(),
                    None => settle(self.ty(init, None)?),
                };
                let scrut = self.scrutinee(init, &st)?;
                self.pat_test(pat, &scrut, &st, line)?;
                self.op(0x45);
                self.open(0x04);
                match els {
                    Some(b) => {
                        self.gen_block(b, None, None)?;
                    }
                    None => self.trap("let pattern did not match"),
                }
                self.end();
                return self.pat_bind(pat, &scrut, &st, line);
            }
        };
        let t = match (&declared, init) {
            (Some(t), _) => t.clone(),
            (None, Some(e)) => {
                let t = self.ty(e, None)?;
                if t.is_lit() {
                    let n = name.clone().unwrap_or_default();
                    match self.infer_from_uses(&n, &t, rest) {
                        Some(Ty::Int(it)) if t == Ty::IntLit && !literals_fit(e, it) => settle(t),
                        Some(u) if (t == Ty::IntLit && (u.is_int() || u.is_float())) || (t == Ty::FloatLit && u.is_float()) => u,
                        _ => settle(t),
                    }
                } else {
                    t
                }
            }
            (None, None) => return err(line, "a let without a value needs a type"),
        };
        let t = if t == Ty::Never { Ty::Unit } else { t };
        let store = self.storage(&t)?;
        if let Some(e) = init {
            match &store {
                Store::Reg(r) => {
                    let got = self.expr(e, Some(&t))?;
                    if got != Ty::Never {
                        self.coerce_top(&got, &t, line)?;
                        self.write_reg(*r, &t);
                    }
                }
                Store::Mem(d) => self.gen_into(e, &t, *d)?,
            }
        }
        if let Some(n) = name {
            self.declare(&n, t, store);
        }
        Ok(())
    }

    /// Reconcile a value's type with the type it is stored as (literals typed differently, Never).
    fn coerce_top(&mut self, got: &Ty, want: &Ty, line: u32) -> CResult<()> {
        if got.same_element_layout(want) || *got == Ty::Never {
            return Ok(());
        }
        match (got, want) {
            (Ty::Int(_) | Ty::IntLit, Ty::Int(_)) if int_bits(got) == int_bits(want) => Ok(()),
            (Ty::Int(_), Ty::Int(_)) => self.convert(got, want, line),
            (Ty::F64 | Ty::FloatLit, Ty::F64) | (Ty::F32, Ty::F32) => Ok(()),
            (Ty::Enum(a), Ty::Enum(b)) if a == b => Ok(()),
            _ => err(line, format!("expected {:?}, found {:?}", want, got)),
        }
    }

    // ------------------------------------------------ assignment

    fn gen_assign(&mut self, op: &str, l: &Expr, r: &Expr, line: u32) -> CResult<()> {
        let lt = self.ty(l, None)?;
        let bin = op.trim_end_matches('=');
        if let ExprKind::Ident(n) = &l.kind {
            if let Some(i) = self.find(n) {
                if let Store::Reg(reg) = self.locals[i].store.clone() {
                    if bin.is_empty() {
                        let got = self.expr(r, Some(&lt))?;
                        self.coerce_top(&got, &lt, line)?;
                        self.write_reg(reg, &lt);
                    } else {
                        self.get(reg);
                        self.binary_rhs(bin, &lt, &lt, r, line)?;
                        self.set(reg);
                    }
                    return Ok(());
                }
            }
        }
        if self.w.class(&lt) == Class::Agg {
            if !bin.is_empty() {
                return err(line, format!("{} on an aggregate", op));
            }
            let (s, a) = self.w.size_align(&lt)?;
            let o = self.slot(s, a);
            let tmp = self.fp_dest(o);
            self.gen_into(r, &lt, tmp)?;
            let (_, d) = self.mem_of(l, None)?;
            self.copy(d, tmp, s);
            return Ok(());
        }
        let (_, d) = self.mem_of(l, None)?;
        if bin.is_empty() {
            let got = self.expr(r, Some(&lt))?;
            self.coerce_top(&got, &lt, line)?;
        } else {
            self.load_from(&lt, d)?;
            self.binary_rhs(bin, &lt, &lt, r, line)?;
        }
        self.store_to(&lt, d)
    }

    // ------------------------------------------------ control flow

    /// The type an if or match yields, from its branches.
    fn join_type(&mut self, branches: &[&Expr], want: Option<&Ty>) -> CResult<Ty> {
        if let Some(w) = want.and_then(|w| w.concrete()) {
            return Ok(w);
        }
        let mut lit = None;
        for b in branches {
            let t = self.ty(b, want)?;
            match t {
                Ty::Never => {}
                Ty::IntLit | Ty::FloatLit => {
                    if lit != Some(Ty::FloatLit) {
                        lit = Some(t)
                    }
                }
                t => return Ok(t),
            }
        }
        Ok(lit.unwrap_or(Ty::Never))
    }

    /// Set up where a branching expression's value goes: a wasm result type for one scalar, or result
    /// locals / a destination otherwise.
    fn result_slot(&mut self, t: &Ty, dest: Option<Dest>) -> CResult<Res> {
        if let Some(d) = dest {
            return Ok(Res::Mem(d));
        }
        Ok(match self.w.class(t) {
            Class::Unit => Res::None,
            Class::Scalar(vt) => Res::Reg(self.local(vt)),
            Class::Slice => {
                let p = self.local(I32);
                self.local(I32);
                Res::Reg(p)
            }
            Class::Agg => {
                let (s, a) = self.w.size_align(t)?;
                let o = self.slot(s, a);
                Res::Mem(self.fp_dest(o))
            }
        })
    }

    /// Generate one branch into the result.
    fn branch(&mut self, e: &Expr, t: &Ty, res: Res) -> CResult<()> {
        match res {
            Res::None => {
                let got = self.expr(e, Some(t))?;
                if got != Ty::Never {
                    self.drop_value(&got);
                }
            }
            Res::Reg(r) => {
                let got = self.expr(e, Some(t))?;
                if got != Ty::Never {
                    self.coerce_top(&got, t, e.line)?;
                    self.write_reg(r, t);
                }
            }
            Res::Mem(d) => self.gen_into(e, t, d)?,
        }
        Ok(())
    }

    fn finish(&mut self, t: &Ty, res: Res, dest: Option<Dest>) -> CResult<Ty> {
        match res {
            Res::None => {}
            Res::Reg(r) => match self.w.class(t) {
                Class::Slice => {
                    self.get(r);
                    self.get(r + 1);
                }
                _ => self.get(r),
            },
            Res::Mem(d) => {
                if dest.is_none() {
                    self.addr(d);
                }
            }
        }
        Ok(t.clone())
    }

    fn gen_if(&mut self, c: &Expr, th: &Rc<Block>, els: Option<&Expr>, want: Option<&Ty>, dest: Option<Dest>) -> CResult<Ty> {
        let the = Expr::new(ExprKind::Block(th.clone()), c.line);
        let t = match els {
            None => Ty::Unit,
            Some(e) => {
                let t = self.join_type(&[&the, e], want)?;
                if t == Ty::Never { Ty::Never } else { settle(t) }
            }
        };
        let res_t = if t == Ty::Never { Ty::Unit } else { t.clone() };
        let res = self.result_slot(&res_t, dest)?;
        self.scopes.push(vec![]);
        self.expr(c, Some(&Ty::Bool))?;
        self.open(0x04);
        self.branch(&the, &res_t, res)?;
        if let Some(e) = els {
            self.else_();
            self.branch(e, &res_t, res)?;
        }
        self.end();
        self.scopes.pop();
        if t == Ty::Never {
            self.op(0x00);
            return Ok(Ty::Never);
        }
        self.finish(&res_t, res, dest)
    }

    fn gen_while(&mut self, c: &Expr, b: &Rc<Block>, label: &Option<String>) -> CResult<()> {
        self.open(0x02);
        let brk = self.depth;
        self.open(0x03);
        let cont = self.depth;
        self.scopes.push(vec![]);
        self.expr(c, Some(&Ty::Bool))?;
        self.op(0x45);
        self.br_if(brk);
        self.loops.push(LoopCx { label: label.clone(), brk, cont, result: None });
        let t = self.gen_block(b, None, None)?;
        if t != Ty::Never {
            self.drop_value(&t);
        }
        self.loops.pop();
        self.scopes.pop();
        self.br(cont);
        self.end();
        self.end();
        Ok(())
    }

    fn gen_loop(&mut self, b: &Rc<Block>, label: &Option<String>, want: Option<&Ty>) -> CResult<Ty> {
        // the value of `break v`
        let t = match want.and_then(|w| w.concrete()) {
            Some(t) => Some(t),
            None => self.break_type(&b.stmts),
        };
        let result = match &t {
            Some(t) if *t != Ty::Unit => {
                let st = self.storage(t)?;
                Some((t.clone(), st))
            }
            _ => None,
        };
        self.open(0x02);
        let brk = self.depth;
        self.open(0x03);
        let cont = self.depth;
        self.loops.push(LoopCx { label: label.clone(), brk, cont, result: result.clone() });
        let bt = self.gen_block(b, None, None)?;
        if bt != Ty::Never {
            self.drop_value(&bt);
        }
        self.loops.pop();
        self.br(cont);
        self.end();
        self.end();
        match result {
            Some((t, Store::Reg(r))) => {
                match self.w.class(&t) {
                    Class::Slice => {
                        self.get(r);
                        self.get(r + 1);
                    }
                    _ => self.get(r),
                }
                Ok(t)
            }
            Some((t, Store::Mem(d))) => {
                self.addr(d);
                Ok(t)
            }
            None => {
                if self.has_break(&b.stmts) {
                    Ok(Ty::Unit)
                } else {
                    self.op(0x00);
                    Ok(Ty::Never)
                }
            }
        }
    }

    fn break_type(&mut self, stmts: &[Stmt]) -> Option<Ty> {
        fn find<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
            match &e.kind {
                ExprKind::Break(None, Some(v)) => out.push(v),
                ExprKind::Block(b) | ExprKind::If(_, b, None) => b.stmts.iter().for_each(|s| stmt(s, out)),
                ExprKind::If(_, b, Some(x)) => {
                    b.stmts.iter().for_each(|s| stmt(s, out));
                    find(x, out)
                }
                ExprKind::Match(_, arms) => arms.iter().for_each(|a| find(&a.body, out)),
                _ => {}
            }
        }
        fn stmt<'a>(s: &'a Stmt, out: &mut Vec<&'a Expr>) {
            if let Stmt::Expr(e) = s {
                find(e, out)
            }
        }
        let mut vals = vec![];
        stmts.iter().for_each(|s| stmt(s, &mut vals));
        let mut lit = None;
        for v in vals {
            match self.try_ty(v) {
                Some(t) if t.is_lit() => lit = Some(settle(t)),
                Some(Ty::Never) | None => {}
                Some(t) => return Some(t),
            }
        }
        lit
    }

    fn has_break(&self, stmts: &[Stmt]) -> bool {
        fn e_has(e: &Expr, depth: u32) -> bool {
            match &e.kind {
                ExprKind::Break(l, _) => depth == 0 || l.is_some(),
                ExprKind::Block(b) => b_has(b, depth),
                ExprKind::If(c, b, x) => e_has(c, depth) || b_has(b, depth) || x.as_ref().map(|x| e_has(x, depth)).unwrap_or(false),
                ExprKind::Match(_, arms) => arms.iter().any(|a| e_has(&a.body, depth)),
                ExprKind::While(_, b, _) | ExprKind::Loop(b, _) | ExprKind::For(_, _, _, b, _) => b_has(b, depth + 1),
                ExprKind::Attributed(_, x) => e_has(x, depth),
                _ => false,
            }
        }
        fn b_has(b: &Block, depth: u32) -> bool {
            b.stmts.iter().any(|s| match s {
                Stmt::Expr(e) => e_has(e, depth),
                Stmt::Let { init: Some(e), els, .. } => e_has(e, depth) || els.as_ref().map(|b| b_has(b, depth)).unwrap_or(false),
                _ => false,
            })
        }
        b_has(&Block { stmts: stmts.to_vec() }, 0)
    }

    fn gen_for(&mut self, pat: &Pat, te: Option<&TypeExpr>, it: &Expr, b: &Rc<Block>, label: &Option<String>, line: u32) -> CResult<()> {
        let name = match pat {
            Pat::Bind(n) | Pat::BindMode(n, _) => n.clone(),
            Pat::Wild => "_".to_string(),
            _ => return err(line, "unsupported for pattern"),
        };
        self.scopes.push(vec![]);
        if let ExprKind::Range(lo, hi, incl) = &it.kind {
            let (lo, hi) = match (lo, hi) {
                (Some(l), Some(h)) => (l, h),
                _ => return err(line, "a for range needs both ends"),
            };
            let ns = self.ns.clone();
            let lower = self.ty(lo, None)?.concrete();
            let upper = self.ty(hi, None)?.concrete();
            let t = match te {
                Some(te) => self.w.resolve_type(&ns, te, line)?,
                None => lower
                    .clone()
                    .or_else(|| upper.clone())
                    .or_else(|| self.infer_from_uses(&name, &Ty::IntLit, &b.stmts).filter(|t| t.is_int()))
                    .unwrap_or(Ty::Int(IntTy::I64)),
            };
            let mut bound = |expr: &Expr, ty: Option<Ty>| {
                if let Some(ty) = ty {
                    return (ty, None);
                }
                let value = match &expr.kind {
                    ExprKind::Int(n, None) => Some(*n as i128),
                    _ if integer_arithmetic(expr) => self.w.const_integer(&ns, expr).ok(),
                    _ => None,
                };
                let ty = match (value, &t) {
                    (Some(n), Ty::Int(it)) if (it.min()..=it.max()).contains(&n) => t.clone(),
                    (Some(n), _) if n > i64::MAX as i128 => Ty::Int(IntTy::U64),
                    (None, Ty::Int(IntTy::U64)) if self.is_literal(expr) => t.clone(),
                    _ => Ty::Int(IntTy::I64),
                };
                (ty, value)
            };
            let (lower, low) = bound(lo, lower);
            let (upper, high) = bound(hi, upper);
            if !lower.is_int() || !upper.is_int() || !t.is_int() {
                return err(line, "for range needs integer bounds and binding");
            }
            let (domain, mixed) = operation_type(&lower, &upper);
            let counter = if mixed {
                Ty::Int(IntTy::U64)
            } else if int_bits(&domain) < 32 {
                Ty::Int(if signed(&domain) { IntTy::I32 } else { IntTy::U32 })
            } else {
                domain
            };
            let vt = if int_bits(&counter) == 64 { I64 } else { I32 };
            let i = self.local(vt);
            let end = self.local(vt);
            for (expr, ty, value, dest) in [(lo, &lower, low, i), (hi, &upper, high, end)] {
                if let Some(n) = value {
                    if vt == I64 {
                        self.i64c(n as i64);
                    } else {
                        self.i32c(n as i32);
                    }
                } else {
                    let got = self.expr(expr, Some(ty))?;
                    self.coerce_operand(&got, &counter, line)?;
                }
                self.set(dest);
            }
            self.open(0x02);
            let brk = self.depth;
            let negative = if mixed && signed(&lower) {
                let flag = self.local(I32);
                self.get(i);
                self.i64c(0);
                self.op(0x53);
                self.set(flag);
                Some(flag)
            } else {
                if mixed {
                    self.get(end);
                    self.i64c(0);
                    self.op(0x53);
                    self.br_if(brk);
                }
                None
            };
            self.open(0x03);
            let top = self.depth;
            let exit_if = |fx: &mut Self, cmp: &str| -> CResult<()> {
                fx.get(i);
                fx.get(end);
                fx.compare(cmp, &counter, line)?;
                if let Some(flag) = negative {
                    fx.get(flag);
                    fx.op(0x45);
                    fx.op(0x71);
                }
                fx.br_if(brk);
                Ok(())
            };
            exit_if(self, if *incl { ">" } else { ">=" })?;
            self.open(0x02);
            let cont = self.depth;
            let v = self.local(if int_bits(&t) == 64 { I64 } else { I32 });
            self.get(i);
            self.convert(&counter, &t, line)?;
            self.set(v);
            self.declare(&name, t.clone(), Store::Reg(v));
            self.loops.push(LoopCx { label: label.clone(), brk, cont, result: None });
            let bt = self.gen_block(b, None, None)?;
            if bt != Ty::Never {
                self.drop_value(&bt);
            }
            self.loops.pop();
            self.end();
            if *incl {
                // stop after the last value without stepping past the type's range
                exit_if(self, "==")?;
            }
            self.get(i);
            if vt == I64 {
                self.i64c(1);
                self.op(0x7c);
            } else {
                self.i32c(1);
                self.op(0x6a);
            }
            self.set(i);
            if let Some(flag) = negative {
                self.get(flag);
                self.get(i);
                self.op(0x50);
                self.op(0x45);
                self.op(0x71);
                self.set(flag);
            }
            self.br(top);
            self.end();
            self.end();
            self.scopes.pop();
            return Ok(());
        }
        // items of an array or slice
        let at = self.ty(it, None)?;
        let (et, ptr, len) = match &at {
            Ty::Array(et, n) => {
                let (_, d) = self.mem_of(it, None)?;
                let ptr = self.local(I32);
                self.addr(d);
                self.set(ptr);
                let len = self.local(I32);
                self.i32c(*n as i32);
                self.set(len);
                ((**et).clone(), ptr, len)
            }
            Ty::Slice(et) => {
                self.expr(it, None)?;
                let len = self.local(I32);
                let ptr = self.local(I32);
                self.set(len);
                self.set(ptr);
                ((**et).clone(), ptr, len)
            }
            _ => return err(line, format!("cannot iterate over {:?}", at)),
        };
        let (s, a) = self.w.size_align(&et)?;
        let stride = align_up(s, a);
        let i = self.local(I32);
        self.i32c(0);
        self.set(i);
        self.open(0x02);
        let brk = self.depth;
        self.open(0x03);
        let top = self.depth;
        self.get(i);
        self.get(len);
        self.op(0x4f);
        self.br_if(brk);
        self.open(0x02);
        let cont = self.depth;
        let at_ = self.local(I32);
        self.get(ptr);
        self.get(i);
        self.i32c(stride as i32);
        self.op(0x6c);
        self.op(0x6a);
        self.set(at_);
        let item = Dest { base: at_, off: 0 };
        match self.w.class(&et) {
            Class::Agg => {
                self.declare(&name, et.clone(), Store::Mem(item));
            }
            _ => {
                let st = self.storage(&et)?;
                if let Store::Reg(r) = st {
                    self.load_from(&et, item)?;
                    self.write_reg(r, &et);
                }
                self.declare(&name, et.clone(), st);
            }
        }
        self.loops.push(LoopCx { label: label.clone(), brk, cont, result: None });
        let bt = self.gen_block(b, None, None)?;
        if bt != Ty::Never {
            self.drop_value(&bt);
        }
        self.loops.pop();
        self.end();
        self.get(i);
        self.i32c(1);
        self.op(0x6a);
        self.set(i);
        self.br(top);
        self.end();
        self.end();
        self.scopes.pop();
        Ok(())
    }

    // ------------------------------------------------ match

    fn scrutinee(&mut self, e: &Expr, t: &Ty) -> CResult<Scrut> {
        Ok(match self.w.class(t) {
            Class::Agg => {
                let (_, d) = self.mem_of(e, Some(t))?;
                Scrut::Mem(d)
            }
            Class::Unit => Scrut::Reg(u32::MAX),
            Class::Scalar(vt) => {
                let g = self.expr(e, Some(t))?;
                self.coerce_top(&g, t, e.line)?;
                let r = self.local(vt);
                self.set(r);
                Scrut::Reg(r)
            }
            Class::Slice => {
                self.expr(e, Some(t))?;
                let p = self.local(I32);
                let l = self.local(I32);
                self.set(l);
                self.set(p);
                Scrut::Reg(p)
            }
        })
    }

    fn scrut_load(&mut self, s: &Scrut, t: &Ty) -> CResult<()> {
        match s {
            Scrut::Reg(r) => {
                if self.w.class(t) == Class::Slice {
                    self.get(*r);
                    self.get(*r + 1);
                } else if *r != u32::MAX {
                    self.get(*r)
                }
                Ok(())
            }
            Scrut::Mem(d) => self.load_from(t, *d),
        }
    }

    /// The tag of an enum or option scrutinee.
    fn scrut_tag(&mut self, s: &Scrut, t: &Ty) -> CResult<()> {
        match (s, self.w.class(t)) {
            (Scrut::Reg(r), _) => {
                self.get(*r);
                Ok(())
            }
            (Scrut::Mem(d), Class::Scalar(_)) => self.load_from(t, *d),
            (Scrut::Mem(d), _) => {
                self.get(d.base);
                self.load_i32(d.off);
                Ok(())
            }
        }
    }

    fn variant_of(&mut self, t: &Ty, path: &[String], line: u32) -> CResult<Option<VariantLayout>> {
        let name = path.last().cloned().unwrap_or_default();
        match t {
            Ty::Enum(eid) => {
                let l = self.w.enum_layout(*eid)?;
                match l.variants.iter().find(|v| v.name == name) {
                    Some(v) => Ok(Some(v.clone())),
                    None => err(line, format!("no variant {}", name)),
                }
            }
            Ty::Opt(inner) => {
                let (_, a) = self.w.size_align(inner)?;
                match name.as_str() {
                    "None" => Ok(Some(VariantLayout { name, names: vec![], tys: vec![], offs: vec![], tag: 0 })),
                    "Some" => Ok(Some(VariantLayout {
                        name,
                        names: vec!["0".into()],
                        tys: vec![(**inner).clone()],
                        offs: vec![align_up(4, a.max(4))],
                        tag: 1,
                    })),
                    _ => err(line, format!("no variant {} of an Option", name)),
                }
            }
            _ => Ok(None),
        }
    }

    /// Push 1 when `pat` matches the scrutinee.
    fn pat_test(&mut self, pat: &Pat, s: &Scrut, t: &Ty, line: u32) -> CResult<()> {
        match pat {
            Pat::Wild | Pat::Rest | Pat::BindMode(..) => self.i32c(1),
            Pat::Bind(n) => {
                // a bare name may be a constant or a variant
                if let Some(v) = self.variant_of(t, &[n.clone()], line).ok().flatten() {
                    if matches!(t, Ty::Enum(_)) {
                        self.scrut_tag(s, t)?;
                        self.i32c(v.tag as i32);
                        self.op(0x46);
                        return Ok(());
                    }
                }
                match self.w.prog.lookup(&self.ns, &[n.clone()]) {
                    Some((ItemRef::Const(_), 1)) if self.w.class(t) != Class::Agg => {
                        self.scrut_load(s, t)?;
                        let bound = self.gen_path(&[n.clone()], line, Some(t))?;
                        self.compare_pair("==", t, &bound, line)?;
                    }
                    _ => self.i32c(1),
                }
            }
            Pat::Lit(e) => {
                self.scrut_load(s, t)?;
                let bound = self.expr(e, Some(t))?;
                self.compare_pair("==", t, &bound, line)?;
            }
            Pat::Range(lo, hi, incl) => {
                let mut parts = 0;
                if let Some(lo) = lo {
                    self.scrut_load(s, t)?;
                    let bound = self.expr(lo, Some(t))?;
                    self.compare_pair(">=", t, &bound, line)?;
                    parts += 1;
                }
                if let Some(hi) = hi {
                    self.scrut_load(s, t)?;
                    let bound = self.expr(hi, Some(t))?;
                    self.compare_pair(if *incl { "<=" } else { "<" }, t, &bound, line)?;
                    parts += 1;
                }
                match parts {
                    0 => self.i32c(1),
                    2 => self.op(0x71),
                    _ => {}
                }
            }
            Pat::Or(ps) => {
                for (k, p) in ps.iter().enumerate() {
                    self.pat_test(p, s, t, line)?;
                    if k > 0 {
                        self.op(0x72);
                    }
                }
            }
            Pat::Variant { path, payload, .. } => {
                let v = match self.variant_of(t, path, line)? {
                    Some(v) => v,
                    None => {
                        // a constant path
                        self.scrut_load(s, t)?;
                        let bound = self.gen_path(path, line, Some(t))?;
                        self.compare_pair("==", t, &bound, line)?;
                        return Ok(());
                    }
                };
                self.scrut_tag(s, t)?;
                self.i32c(v.tag as i32);
                self.op(0x46);
                let subs = self.sub_patterns(&v, payload, line)?;
                for (k, p) in subs {
                    if matches!(p, Pat::Wild | Pat::Bind(_) | Pat::BindMode(..) | Pat::Rest) {
                        continue;
                    }
                    let d = match s {
                        Scrut::Mem(d) => *d,
                        _ => return err(line, "payload pattern on a scalar"),
                    };
                    let fd = Dest { base: d.base, off: d.off + v.offs[k] };
                    // test the payload only when the tag matched
                    self.open_t(0x04, I32);
                    let ft = v.tys[k].clone();
                    let sub = self.field_scrut(&ft, fd)?;
                    self.pat_test(p, &sub, &ft, line)?;
                    self.else_();
                    self.i32c(0);
                    self.end();
                }
            }
            Pat::Tuple(ps) => {
                let (ts, d) = match (t, s) {
                    (Ty::Tuple(ts), Scrut::Mem(d)) => (ts.clone(), *d),
                    _ => return err(line, "tuple pattern on a non-tuple"),
                };
                let (offs, _, _) = self.w.tuple_layout(&ts)?;
                self.i32c(1);
                for (k, p) in ps.iter().enumerate() {
                    if matches!(p, Pat::Wild | Pat::Bind(_) | Pat::BindMode(..) | Pat::Rest) {
                        continue;
                    }
                    let fd = Dest { base: d.base, off: d.off + offs[k] };
                    self.pat_test(p, &Scrut::Mem(fd), &ts[k], line)?;
                    self.op(0x71);
                }
            }
            Pat::Slice(_) => return err(line, "slice patterns are not supported in wasm"),
        }
        Ok(())
    }

    fn field_scrut(&mut self, t: &Ty, d: Dest) -> CResult<Scrut> {
        Ok(match self.w.class(t) {
            Class::Agg => Scrut::Mem(d),
            _ => Scrut::Mem(d),
        })
    }

    fn sub_patterns<'p>(&self, v: &VariantLayout, payload: &'p PatPayload, line: u32) -> CResult<Vec<(usize, &'p Pat)>> {
        Ok(match payload {
            PatPayload::None => vec![],
            PatPayload::Tuple(ps) => {
                let mut out = vec![];
                for (k, p) in ps.iter().enumerate() {
                    if matches!(p, Pat::Rest) {
                        break;
                    }
                    if k >= v.tys.len() {
                        return err(line, format!("{} has {} fields", v.name, v.tys.len()));
                    }
                    out.push((k, p));
                }
                out
            }
            PatPayload::Struct(fs, _) => {
                let mut out = vec![];
                for (n, p) in fs {
                    match v.names.iter().position(|x| x == n) {
                        Some(k) => out.push((k, p)),
                        None => return err(line, format!("{} has no field {}", v.name, n)),
                    }
                }
                out
            }
        })
    }

    /// Declare the variables `pat` binds (after it matched).
    fn pat_bind(&mut self, pat: &Pat, s: &Scrut, t: &Ty, line: u32) -> CResult<()> {
        match pat {
            Pat::Bind(n) | Pat::BindMode(n, _) => {
                if let Pat::Bind(_) = pat {
                    if matches!(t, Ty::Enum(_)) && self.variant_of(t, &[n.clone()], line).ok().flatten().is_some() {
                        return Ok(());
                    }
                    if matches!(self.w.prog.lookup(&self.ns, &[n.clone()]), Some((ItemRef::Const(_), 1))) {
                        return Ok(());
                    }
                }
                match s {
                    Scrut::Mem(d) if self.w.class(t) == Class::Agg => {
                        // a copy: the scrutinee may change while the binding lives
                        let (sz, a) = self.w.size_align(t)?;
                        let o = self.slot(sz, a);
                        let nd = self.fp_dest(o);
                        self.copy(nd, *d, sz);
                        self.declare(n, t.clone(), Store::Mem(nd));
                    }
                    _ => {
                        let st = self.storage(t)?;
                        if let Store::Reg(r) = st {
                            self.scrut_load(s, t)?;
                            self.write_reg(r, t);
                        }
                        self.declare(n, t.clone(), st);
                    }
                }
            }
            Pat::Variant { path, payload, .. } => {
                if let Some(v) = self.variant_of(t, path, line)? {
                    let subs = self.sub_patterns(&v, payload, line)?;
                    for (k, p) in subs {
                        let d = match s {
                            Scrut::Mem(d) => *d,
                            _ => return err(line, "payload pattern on a scalar"),
                        };
                        let fd = Dest { base: d.base, off: d.off + v.offs[k] };
                        let ft = v.tys[k].clone();
                        self.pat_bind(p, &Scrut::Mem(fd), &ft, line)?;
                    }
                }
            }
            Pat::Or(ps) => {
                if let Some(p) = ps.first() {
                    self.pat_bind(p, s, t, line)?;
                }
            }
            Pat::Tuple(ps) => {
                let (ts, d) = match (t, s) {
                    (Ty::Tuple(ts), Scrut::Mem(d)) => (ts.clone(), *d),
                    _ => return err(line, "tuple pattern on a non-tuple"),
                };
                let (offs, _, _) = self.w.tuple_layout(&ts)?;
                for (k, p) in ps.iter().enumerate() {
                    let fd = Dest { base: d.base, off: d.off + offs[k] };
                    self.pat_bind(p, &Scrut::Mem(fd), &ts[k], line)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn gen_match(&mut self, se: &Expr, arms: &[MatchArm], want: Option<&Ty>, dest: Option<Dest>, line: u32) -> CResult<Ty> {
        let st = settle(self.ty(se, None)?);
        let bodies: Vec<&Expr> = arms.iter().map(|a| &a.body).collect();
        // arm bodies may use pattern variables: type them with the bindings in scope
        let t = {
            let snap = self.snapshot();
            let scrut = self.scrutinee(se, &st)?;
            let mut found = None;
            let mut lit = None;
            if let Some(w) = want.and_then(|w| w.concrete()) {
                found = Some(w);
            } else {
                for (k, a) in arms.iter().enumerate() {
                    self.scopes.push(vec![]);
                    self.pat_bind(&a.pat, &scrut, &st, line)?;
                    let bt = self.ty(bodies[k], want);
                    self.scopes.pop();
                    match bt? {
                        Ty::Never => {}
                        t if t.is_lit() => {
                            if lit != Some(Ty::FloatLit) {
                                lit = Some(t)
                            }
                        }
                        t => {
                            found = Some(t);
                            break;
                        }
                    }
                }
            }
            self.restore(snap);
            self.memo.clear();
            match found {
                Some(t) => t,
                None => lit.map(settle).unwrap_or(Ty::Never),
            }
        };
        let res_t = if t == Ty::Never { Ty::Unit } else { t.clone() };
        let res = self.result_slot(&res_t, dest)?;
        let scrut = self.scrutinee(se, &st)?;
        self.open(0x02);
        let done = self.depth;
        for (k, a) in arms.iter().enumerate() {
            self.open(0x02);
            let next = self.depth;
            self.scopes.push(vec![]);
            self.pat_test(&a.pat, &scrut, &st, line)?;
            self.op(0x45);
            self.br_if(next);
            self.pat_bind(&a.pat, &scrut, &st, line)?;
            if let Some(g) = &a.guard {
                self.expr(g, Some(&Ty::Bool))?;
                self.op(0x45);
                self.br_if(next);
            }
            self.branch(bodies[k], &res_t, res)?;
            self.br(done);
            self.scopes.pop();
            self.end();
        }
        self.trap("no match arm matched");
        self.end();
        if t == Ty::Never {
            self.op(0x00);
            return Ok(Ty::Never);
        }
        self.finish(&res_t, res, dest)
    }
}

#[derive(Clone, Copy, Debug)]
enum Res {
    None,
    Reg(u32),
    Mem(Dest),
}

enum VArgs<'a> {
    Pos(&'a [Arg]),
    Named(&'a [(String, Expr)]),
}

/// What a call's argument is: a source expression, or the receiver already evaluated.
#[derive(Clone, Copy)]
#[allow(dead_code)] // the mode is kept for borrowed (`mut`) arguments
enum CallArg<'a> {
    Expr(&'a Expr, Mode),
}

impl<'w> Fx<'w> {
    // ------------------------------------------------ calls

    fn gen_call(&mut self, callee: &Expr, args: &[Arg], want: Option<&Ty>, dest: Option<Dest>, line: u32) -> CResult<Ty> {
        // `.Variant(payload)` and `Some(x)`
        let dot = match &callee.kind {
            ExprKind::DotVariant(n) => Some(n.clone()),
            ExprKind::Ident(n) if n == "Some" && self.find(n).is_none() => Some(n.clone()),
            _ => None,
        };
        if let Some(name) = dot {
            let t = match want {
                Some(t @ (Ty::Enum(_) | Ty::Opt(_))) => t.clone(),
                _ if name == "Some" && args.len() == 1 => {
                    let it = settle(self.ty(&args[0].expr, None)?);
                    Ty::Opt(Rc::new(it))
                }
                _ => return err(line, format!(".{}(..) needs a known enum type", name)),
            };
            let d = self.agg_dest(&t, dest)?;
            match &t {
                Ty::Opt(inner) if name == "Some" && args.len() == 1 => {
                    let inner = (**inner).clone();
                    self.some_into(&inner, &args[0].expr, d)?
                }
                Ty::Enum(eid) => self.variant_into(*eid, &name, VArgs::Pos(args), d, line)?,
                _ => return err(line, format!(".{} for {:?}", name, t)),
            }
            return self.agg_result(&t, d, dest);
        }
        // a closure held in a variable
        if let ExprKind::Ident(n) = &callee.kind {
            if let Some(i) = self.find(n) {
                if let Ty::Fn(ps, ret) = self.locals[i].ty.clone() {
                    return self.call_closure(i, &ps, &ret, args, dest, line);
                }
            }
        }
        // a method on a value
        if let ExprKind::Field(recv, m) = &callee.kind {
            if self.value_root(recv) {
                return self.gen_method(recv, m, args, want, dest, line);
            }
        }
        let segs = match path_of(callee) {
            Some(s) => s,
            None => return err(line, "unsupported callee"),
        };
        let prog = self.w.prog.clone();
        match prog.lookup(&self.ns, &segs) {
            Some((ItemRef::Fn(fid), n)) if n == segs.len() => {
                let cargs: Vec<CallArg> = args.iter().map(|a| CallArg::Expr(&a.expr, a.mode)).collect();
                self.call_fn(fid, &cargs, dest, line)
            }
            Some((ItemRef::Native(id), n)) if n == segs.len() => {
                let name = prog.natives[id as usize];
                let xs: Vec<&Expr> = args.iter().map(|a| &a.expr).collect();
                self.gen_native(name, &xs, want, dest, line)
            }
            Some((ItemRef::Struct(sid), n)) if n == segs.len() => {
                let t = Ty::Struct(sid);
                let l = self.w.struct_layout(sid)?;
                let d = self.agg_dest(&t, dest)?;
                let fields: Vec<(String, Expr)> =
                    args.iter().enumerate().map(|(i, a)| (a.name.clone().unwrap_or_else(|| l.names[i].clone()), a.expr.clone())).collect();
                self.struct_into(sid, &fields, None, d, line)?;
                self.agg_result(&t, d, dest)
            }
            Some((ItemRef::Enum(eid), n)) if n + 1 == segs.len() => {
                let t = Ty::Enum(eid);
                if self.w.class(&t) != Class::Agg {
                    return self.variant_value(eid, &segs[n], line, dest);
                }
                let d = self.agg_dest(&t, dest)?;
                self.variant_into(eid, &segs[n], VArgs::Pos(args), d, line)?;
                self.agg_result(&t, d, dest)
            }
            // `value.method(...)` where the value is a constant
            _ if segs.len() >= 2 => {
                let recv = match &callee.kind {
                    ExprKind::Field(r, _) => r,
                    _ => return err(line, format!("unknown function {}", segs.join("."))),
                };
                self.gen_method(recv, segs.last().unwrap(), args, want, dest, line)
            }
            _ => err(line, format!("unknown function {}", segs.join("."))),
        }
    }

    fn agg_dest(&mut self, t: &Ty, dest: Option<Dest>) -> CResult<Dest> {
        Ok(match dest {
            Some(d) => d,
            None => {
                let (s, a) = self.w.size_align(t)?;
                let o = self.slot(s, a);
                self.fp_dest(o)
            }
        })
    }

    fn agg_result(&mut self, t: &Ty, d: Dest, dest: Option<Dest>) -> CResult<Ty> {
        if dest.is_none() {
            self.addr(d);
        }
        Ok(t.clone())
    }

    fn call_arg(&mut self, e: &Expr, param: &Ty) -> CResult<()> {
        let got = self.expr(e, Some(param))?;
        if let (Ty::Array(actual, n), Ty::Slice(expected)) = (&got, param) {
            if actual.same_element_layout(expected) {
                self.i32c(*n as i32);
                return Ok(());
            }
        }
        self.coerce_top(&got, param, e.line)
    }

    /// Call a Blood function; with an aggregate result, `dest` receives it.
    fn call_fn(&mut self, fid: u32, args: &[CallArg], dest: Option<Dest>, line: u32) -> CResult<Ty> {
        let sig = self.w.sig(fid)?;
        if args.len() != sig.params.len() {
            return err(line, format!("{} takes {} arguments, given {}", self.w.prog.fns[fid as usize].name, sig.params.len(), args.len()));
        }
        if self.inferring_uses {
            return Ok(sig.ret.clone());
        }
        let idx = self.w.fn_ref(fid);
        let ret_agg = self.w.class(&sig.ret) == Class::Agg;
        let mut rd = None;
        if ret_agg {
            // the callee writes its result while it may still read its arguments: a fresh slot unless the
            // destination is already one
            let d = match dest {
                Some(d) if d.base == self.fp => d,
                _ => {
                    let (s, a) = self.w.size_align(&sig.ret)?;
                    let o = self.slot(s, a);
                    self.fp_dest(o)
                }
            };
            rd = Some(d);
            self.addr(d);
        }
        let mut writebacks = vec![];
        for (k, a) in args.iter().enumerate() {
            let (_, pt, pm) = &sig.params[k];
            let CallArg::Expr(e, _) = *a;
            let pc = self.w.class(pt);
            if *pm == Mode::Mut && pc != Class::Slice {
                // pass an address; a variable held in wasm locals goes through a slot and back
                if let ExprKind::Ident(n) = &e.kind {
                    if let Some(i) = self.find(n) {
                        if let Store::Reg(r) = self.locals[i].store.clone() {
                            let t = self.locals[i].ty.clone();
                            t.check_mutable_layout(pt, e.line)?;
                            let (s, al) = self.w.size_align(&t)?;
                            let o = self.slot(s, al);
                            let d = self.fp_dest(o);
                            self.read_local(i)?;
                            self.store_to(&t, d)?;
                            self.addr(d);
                            writebacks.push((r, t, d));
                            continue;
                        }
                    }
                }
                let (t, d) = self.mem_of(e, Some(pt))?;
                t.check_mutable_layout(pt, e.line)?;
                self.addr(d);
                continue;
            }
            self.call_arg(e, pt)?;
        }
        self.op(0x10);
        self.imm(idx);
        for (r, t, d) in writebacks {
            self.load_from(&t, d)?;
            self.write_reg(r, &t);
        }
        let ret = sig.ret.clone();
        if let Some(d) = rd {
            match dest {
                Some(dd) if dd.base == d.base && dd.off == d.off => {}
                Some(dd) => {
                    let (s, _) = self.w.size_align(&ret)?;
                    self.copy(dd, d, s);
                }
                None => self.addr(d),
            }
        }
        Ok(ret)
    }

    fn gen_method(&mut self, recv: &Expr, m: &str, args: &[Arg], want: Option<&Ty>, dest: Option<Dest>, line: u32) -> CResult<Ty> {
        let rt = self.ty(recv, None)?;
        // methods of user types
        let tname = match &rt {
            Ty::Struct(s) => Some(self.w.prog.structs[*s as usize].name.clone()),
            Ty::Enum(e) => Some(self.w.prog.enums[*e as usize].name.clone()),
            _ => None,
        };
        if let Some(tn) = tname {
            let full = format!("{}.{}", tn, m);
            if let Some(ItemRef::Fn(fid)) = self.w.prog.items.get(&full).cloned() {
                let mut cargs = vec![CallArg::Expr(recv, Mode::Plain)];
                cargs.extend(args.iter().map(|a| CallArg::Expr(&a.expr, a.mode)));
                return self.call_fn(fid, &cargs, dest, line);
            }
        }
        match (&rt, m) {
            (Ty::Slice(_), "eq") => {
                let fid = match self.w.prog.lookup(&[], &["__wasm".to_string(), "bytes_eq".to_string()]) {
                    Some((ItemRef::Fn(f), 2)) => f,
                    _ => return err(line, "no bytes_eq"),
                };
                let cargs = vec![CallArg::Expr(recv, Mode::Plain), CallArg::Expr(&args[0].expr, Mode::Plain)];
                return self.call_fn(fid, &cargs, dest, line);
            }
            (Ty::Slice(_) | Ty::Array(..), "len") => {
                let e = Expr::new(ExprKind::Field(Box::new(recv.clone()), "len".into()), line);
                return self.expr(&e, want);
            }
            _ => {}
        }
        // numeric methods: the receiver's type, or for a literal the context's
        let t = if rt.is_lit() {
            let other =
                args.first().and_then(|a| if self.is_literal(&a.expr) { None } else { self.try_ty(&a.expr) }).and_then(|t| t.concrete());
            match (other, want.and_then(|w| w.concrete())) {
                (Some(t), _) => t,
                (None, Some(w)) if (w.is_float() || w.is_int()) && !m.starts_with("to_") => w,
                _ => settle(rt.clone()),
            }
        } else {
            rt.clone()
        };
        let mut xs: Vec<&Expr> = vec![recv];
        xs.extend(args.iter().map(|a| &a.expr));
        self.math(m, &t, &xs, line)
    }

    /// A call of a std native.
    fn gen_native(&mut self, name: &str, xs: &[&Expr], want: Option<&Ty>, dest: Option<Dest>, line: u32) -> CResult<Ty> {
        if name == "std.Default.default" {
            let t = match want {
                Some(t) => t.clone(),
                None => return err(line, "std.Default.default() needs a known type"),
            };
            if self.w.class(&t) == Class::Agg {
                let d = self.agg_dest(&t, dest)?;
                self.zero_into(&t, d, line)?;
                return self.agg_result(&t, d, dest);
            }
            match self.w.class(&t) {
                Class::Scalar(I64) => self.i64c(0),
                Class::Scalar(F32) => self.f32c(0.0),
                Class::Scalar(F64) => self.f64c(0.0),
                Class::Scalar(_) => self.i32c(0),
                Class::Slice => {
                    self.i32c(0);
                    self.i32c(0);
                }
                _ => {}
            }
            return Ok(t);
        }
        let (t, m) = if let Some(m) = name.strip_prefix("std.f64.") {
            (Ty::F64, m)
        } else if let Some(m) = name.strip_prefix("std.f32.") {
            (Ty::F32, m)
        } else {
            return err(line, format!("{} is not supported in wasm", name));
        };
        if m == "from_bits" {
            let it = Ty::Int(if t == Ty::F32 { IntTy::U32 } else { IntTy::U64 });
            let g = self.expr(xs[0], Some(&it))?;
            self.coerce_top(&g, &it, line)?;
            self.op(if t == Ty::F32 { 0xbe } else { 0xbf });
            return Ok(t);
        }
        self.math(m, &t, xs, line)
    }

    /// A numeric method `m` on a value of type `t`: `xs[0]` is the receiver.
    fn math(&mut self, m: &str, t: &Ty, xs: &[&Expr], line: u32) -> CResult<Ty> {
        let arg = |k: usize| -> CResult<&Expr> { xs.get(k).copied().ok_or_else(|| format!("line {}: {} needs more arguments", line, m)) };
        // conversions
        if let Some(to) = m.strip_prefix("to_").filter(|_| m != "to_bits") {
            let tt = match prim(to) {
                Some(tt) => tt,
                None => return err(line, format!("no method {} on {:?}", m, t)),
            };
            let g = self.expr(arg(0)?, Some(t))?;
            self.coerce_top(&g, t, line)?;
            if *t == Ty::F64 && tt == Ty::F32 {
                // f64 to f32: a result of zero is +0
                self.op(0xb6);
                let v = self.local(F32);
                self.set(v);
                self.f32c(0.0);
                self.get(v);
                self.get(v);
                self.f32c(0.0);
                self.op(0x5b);
                self.op(0x1b);
                return Ok(tt);
            }
            self.convert(t, &tt, line)?;
            return Ok(tt);
        }
        if m == "to_bits" {
            self.expr(arg(0)?, Some(t))?;
            return Ok(match t {
                Ty::F32 => {
                    self.op(0xbc);
                    Ty::Int(IntTy::U32)
                }
                Ty::F64 => {
                    self.op(0xbd);
                    Ty::Int(IntTy::U64)
                }
                _ => return err(line, "to_bits on a non-float"),
            });
        }
        if t.is_int() {
            return self.int_math(m, t, xs, line);
        }
        let f64_ = match t {
            Ty::F64 => true,
            Ty::F32 => false,
            _ => return err(line, format!("no method {} on {:?}", m, t)),
        };
        let vt = if f64_ { F64 } else { F32 };
        let o = |a: u8, b: u8| if f64_ { a } else { b };
        let push = |fx: &mut Self, k: usize| -> CResult<()> {
            let e = xs.get(k).copied().ok_or_else(|| format!("line {}: {} needs more arguments", line, m))?;
            let g = fx.expr(e, Some(t))?;
            if g.is_int() && !g.is_lit() {
                fx.convert(&g, t, line)?;
            } else if g == Ty::F32 && f64_ {
                fx.op(0xbb);
            }
            Ok(())
        };
        match m {
            "abs" | "sqrt" | "floor" | "ceil" | "trunc" => {
                push(self, 0)?;
                self.op(match m {
                    "abs" => o(0x99, 0x8b),
                    "sqrt" => o(0x9f, 0x91),
                    "floor" => o(0x9c, 0x8e),
                    "ceil" => o(0x9b, 0x8d),
                    _ => o(0x9d, 0x8f),
                });
                Ok(t.clone())
            }
            "min" | "max" => {
                // Rust semantics: NaN loses
                push(self, 0)?;
                push(self, 1)?;
                self.fminmax(m == "min", vt);
                Ok(t.clone())
            }
            "clamp" => {
                push(self, 0)?;
                push(self, 1)?;
                self.fminmax(false, vt);
                push(self, 2)?;
                self.fminmax(true, vt);
                Ok(t.clone())
            }
            "copysign" => {
                push(self, 0)?;
                push(self, 1)?;
                self.op(o(0xa6, 0x98));
                Ok(t.clone())
            }
            "round" => {
                // half away from zero: trunc(x + copysign(0.5 - ulp/2, x))
                push(self, 0)?;
                let x = self.local(vt);
                self.tee(x);
                self.op(o(0x9d, 0x8f));
                let tr = self.local(vt);
                self.tee(tr);
                self.get(tr);
                if f64_ {
                    self.f64c(1.0)
                } else {
                    self.f32c(1.0)
                }
                self.get(x);
                self.op(o(0xa6, 0x98));
                self.op(o(0xa0, 0x92));
                self.get(x);
                self.get(tr);
                self.op(o(0xa1, 0x93));
                self.op(o(0x99, 0x8b));
                if f64_ {
                    self.f64c(0.5)
                } else {
                    self.f32c(0.5)
                }
                // |x - trunc(x)| < 0.5 keeps trunc(x)
                self.op(o(0x63, 0x5d));
                self.op(0x1b);
                Ok(t.clone())
            }
            "fract" => {
                push(self, 0)?;
                let x = self.local(vt);
                self.tee(x);
                self.get(x);
                self.op(o(0x9d, 0x8f));
                self.op(o(0xa1, 0x93));
                Ok(t.clone())
            }
            "signum" => {
                push(self, 0)?;
                let x = self.local(vt);
                self.tee(x);
                if f64_ {
                    self.f64c(1.0)
                } else {
                    self.f32c(1.0)
                }
                self.get(x);
                self.op(o(0xa6, 0x98));
                self.get(x);
                self.get(x);
                self.op(o(0x61, 0x5b));
                self.op(0x1b);
                Ok(t.clone())
            }
            "is_finite" | "is_nan" | "is_infinite" | "is_sign_negative" | "is_sign_positive" => {
                push(self, 0)?;
                let x = self.local(vt);
                self.set(x);
                match m {
                    "is_nan" => {
                        self.get(x);
                        self.get(x);
                        self.op(o(0x62, 0x5c));
                    }
                    "is_finite" => {
                        // x - x is 0 only for finite x
                        self.get(x);
                        self.get(x);
                        self.op(o(0xa1, 0x93));
                        if f64_ {
                            self.f64c(0.0)
                        } else {
                            self.f32c(0.0)
                        }
                        self.op(o(0x61, 0x5b));
                    }
                    "is_infinite" => {
                        self.get(x);
                        self.op(o(0x99, 0x8b));
                        if f64_ {
                            self.f64c(f64::INFINITY)
                        } else {
                            self.f32c(f32::INFINITY)
                        }
                        self.op(o(0x61, 0x5b));
                    }
                    _ => {
                        self.get(x);
                        if f64_ {
                            self.op(0xbd);
                            self.i64c(0);
                            self.op(0x53);
                        } else {
                            self.op(0xbc);
                            self.i32c(0);
                            self.op(0x48);
                        }
                        if m == "is_sign_positive" {
                            self.op(0x45);
                        }
                    }
                }
                Ok(Ty::Bool)
            }
            "mul_add" => {
                push(self, 0)?;
                push(self, 1)?;
                self.op(o(0xa2, 0x94));
                push(self, 2)?;
                self.op(o(0xa0, 0x92));
                Ok(t.clone())
            }
            "powi" => {
                push(self, 0)?;
                let g = self.expr(arg(1)?, Some(&Ty::Int(IntTy::I32)))?;
                self.convert(&settle(g), t, line)?;
                self.lib_call("pow", 2, f64_, line)?;
                Ok(t.clone())
            }
            _ => {
                let (lib, n) = match m {
                    "sin" | "cos" | "tan" | "exp" | "exp2" | "expm1" | "ln" | "log2" | "log10" | "ln_1p" | "atan" | "asin" | "acos"
                    | "tanh" | "sinh" | "cosh" | "cbrt" => (m, 1),
                    "pow" | "powf" => ("pow", 2),
                    "atan2" | "hypot" | "log" => (m, 2),
                    _ => return err(line, format!("no method {} on {:?}", m, t)),
                };
                for k in 0..n {
                    push(self, k)?;
                }
                self.lib_call(lib, n, f64_, line)?;
                Ok(t.clone())
            }
        }
    }

    /// min or max of the two floats on the stack, ignoring a NaN operand.
    fn fminmax(&mut self, min: bool, vt: u8) {
        let f64_ = vt == F64;
        let b = self.local(vt);
        let a = self.local(vt);
        self.set(b);
        self.set(a);
        // isnan(a) ? b : (isnan(b) ? a : min/max(a, b))
        self.get(b);
        self.get(a);
        self.get(a);
        self.get(b);
        self.op(if min {
            if f64_ { 0xa4 } else { 0x96 }
        } else if f64_ {
            0xa5
        } else {
            0x97
        });
        self.get(b);
        self.get(b);
        self.op(if f64_ { 0x62 } else { 0x5c });
        self.op(0x1b);
        self.get(a);
        self.get(a);
        self.op(if f64_ { 0x62 } else { 0x5c });
        self.op(0x1b);
    }

    /// Call a function of the bundled math library with `n` floats on the stack.
    fn lib_call(&mut self, name: &str, n: usize, f64_: bool, line: u32) -> CResult<()> {
        let fid = match self.w.prog.lookup(&[], &["__wasm".to_string(), name.to_string()]) {
            Some((ItemRef::Fn(f), 2)) => f,
            _ => return err(line, format!("{} is not supported in wasm", name)),
        };
        let idx = self.w.fn_ref(fid);
        if !f64_ {
            if let Some((ItemRef::Fn(f32fid), 2)) = self.w.prog.lookup(&[], &["__wasm".to_string(), format!("{}f", name)]) {
                let i = self.w.fn_ref(f32fid);
                self.op(0x10);
                self.imm(i);
                return Ok(());
            }
            // promote the f32 arguments
            let mut tmps = vec![];
            for _ in 0..n {
                let l = self.local(F32);
                self.set(l);
                tmps.push(l);
            }
            for l in tmps.into_iter().rev() {
                self.get(l);
                self.op(0xbb);
            }
        }
        self.op(0x10);
        self.imm(idx);
        if !f64_ {
            self.op(0xb6);
        }
        Ok(())
    }

    fn int_math(&mut self, m: &str, t: &Ty, xs: &[&Expr], line: u32) -> CResult<Ty> {
        let t = settle(t.clone());
        let vt = if int_bits(&t) == 64 { I64 } else { I32 };
        let arg = |k: usize| xs.get(k).copied().ok_or_else(|| format!("line {}: {} needs more arguments", line, m));
        let push = |fx: &mut Self, k: usize| -> CResult<()> {
            let e = arg(k)?;
            let g = fx.expr(e, Some(&t))?;
            fx.coerce_top(&g, &t, line)
        };
        match m {
            "min" | "max" | "clamp" => {
                let save = |fx: &mut Self, k: usize| -> CResult<(u32, Ty)> {
                    let e = arg(k)?;
                    let actual = fx.expr(e, Some(&t))?;
                    if !actual.is_int() && actual != Ty::Never {
                        return err(e.line, format!("expected integer in {}, found {:?}", m, actual));
                    }
                    let actual = if actual == Ty::Never { t.clone() } else { settle(actual) };
                    let r = fx.local(if int_bits(&actual) == 64 { I64 } else { I32 });
                    fx.set(r);
                    Ok((r, actual))
                };
                let choose = |fx: &mut Self, op: &str, a: &(u32, Ty), b: &(u32, Ty)| -> CResult<()> {
                    fx.get(a.0);
                    fx.convert(&a.1, &t, line)?;
                    fx.get(b.0);
                    fx.convert(&b.1, &t, line)?;
                    fx.get(a.0);
                    fx.get(b.0);
                    fx.compare_pair(op, &a.1, &b.1, line)?;
                    fx.op(0x1b);
                    Ok(())
                };
                let value = save(self, 0)?;
                let bound = save(self, 1)?;
                if m == "clamp" {
                    let high = save(self, 2)?;
                    self.get(value.0);
                    self.get(bound.0);
                    self.compare_pair("<", &value.1, &bound.1, line)?;
                    self.open_t(0x04, vt);
                    choose(self, "<", &bound, &high)?;
                    self.else_();
                    choose(self, "<", &value, &high)?;
                    self.end();
                } else {
                    choose(self, if m == "min" { "<" } else { ">" }, &value, &bound)?;
                }
                Ok(t)
            }
            "leading_zeros" | "trailing_zeros" | "count_ones" => {
                push(self, 0)?;
                let k = match m {
                    "leading_zeros" => 0,
                    "trailing_zeros" => 1,
                    _ => 2,
                };
                let bits = int_bits(&t);
                if vt == I64 {
                    self.op(0x79 + k);
                    self.op(0xa7);
                } else {
                    if bits < 32 {
                        // a narrow value sits zero-extended (or sign-extended) in an i32
                        self.i32c(((1u64 << bits) - 1) as i32);
                        self.op(0x71);
                        if k == 1 {
                            // no trailing zeros past the width
                            self.i32c(1 << bits);
                            self.op(0x72);
                        }
                    }
                    self.op(0x67 + k);
                    if k == 0 && bits < 32 {
                        self.i32c(32 - bits as i32);
                        self.op(0x6b);
                    }
                }
                Ok(Ty::Int(IntTy::U32))
            }
            "abs" => {
                push(self, 0)?;
                let a = self.local(vt);
                self.tee(a);
                if vt == I64 {
                    self.i64c(0);
                    self.get(a);
                    self.op(0x7d);
                } else {
                    self.i32c(0);
                    self.get(a);
                    self.op(0x6b);
                }
                self.get(a);
                if vt == I64 {
                    self.i64c(0);
                } else {
                    self.i32c(0);
                }
                self.compare(">=", &t, line)?;
                self.op(0x1b);
                Ok(t)
            }
            _ => err(line, format!("no method {} on {:?}", m, t)),
        }
    }
}

// ---------------------------------------------------------------- functions and the module

pub const WASM_MATH: &str = include_str!("wasm_math.blood");

fn fn_wraps(d: &FnDecl) -> bool {
    d.attrs.iter().any(|a| a.path.last().map(|s| s == "overflow").unwrap_or(false) && attr_string(a).as_deref() == Some("wrap"))
}

impl Wasm {
    fn compile_fn(&mut self, fid: u32) -> CResult<Func> {
        let prog = self.prog.clone();
        let f = &prog.fns[fid as usize];
        let sig = self.sig(fid)?;
        let body = match f.decl.body.get()? {
            Some(b) => b,
            None => return Err(format!("{} has no body", f.name)),
        };
        self.compile_body(&f.name, &f.ns, fn_wraps(&f.decl), &sig.params, &sig.ret, body, f.decl.line, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_body(
        &mut self,
        fname: &str,
        ns: &[String],
        wrap: bool,
        params: &[(String, Ty, Mode)],
        ret: &Ty,
        body: Rc<Block>,
        line: u32,
        caps: Option<Vec<(String, Ty, u32)>>,
    ) -> CResult<Func> {
        let (ps, rs) = self.abi_of(params, ret, caps.is_some());
        let ty = self.type_index(ps.clone(), rs);
        let sig = Sig { params: params.to_vec(), ret: ret.clone() };
        let mut fx = Fx {
            w: self,
            ns: ns.to_vec(),
            wrap,
            locals: vec![],
            scopes: vec![vec![]],
            wtypes: ps.clone(),
            nparams: ps.len() as u32,
            code: vec![],
            frame: 0,
            fp: 0,
            old_sp: 0,
            depth: 0,
            loops: vec![],
            ret: sig.ret.clone(),
            sret: None,
            inferring_uses: false,
            memo: HashMap::new(),
        };
        struct F<'a> {
            name: &'a str,
            decl: D,
        }
        struct D {
            line: u32,
        }
        let f = F { name: fname, decl: D { line } };
        let mut pi = 0u32;
        let ret_agg = fx.w.class(&sig.ret) == Class::Agg;
        if ret_agg {
            fx.sret = Some(0);
            pi = 1;
        }
        if let Some(caps) = &caps {
            for (n, t, off) in caps {
                fx.declare(n, t.clone(), Store::Mem(Dest { base: pi, off: *off }));
            }
            pi += 1;
        }
        fx.fp = fx.local(I32);
        fx.old_sp = fx.local(I32);
        for (name, t, mode) in &sig.params {
            let c = fx.w.class(t);
            if *mode == Mode::Mut && c != Class::Slice {
                fx.declare(name, t.clone(), Store::Mem(Dest { base: pi, off: 0 }));
                pi += 1;
                continue;
            }
            match c {
                Class::Unit => {
                    fx.declare(name, t.clone(), Store::Reg(u32::MAX));
                }
                Class::Scalar(_) => {
                    fx.declare(name, t.clone(), Store::Reg(pi));
                    pi += 1;
                }
                Class::Slice => {
                    fx.declare(name, t.clone(), Store::Reg(pi));
                    pi += 2;
                }
                Class::Agg => {
                    // the caller's value is copied: the callee may change its parameter
                    let (s, a) = fx.w.size_align(t)?;
                    let o = fx.slot(s, a);
                    let d = fx.fp_dest(o);
                    fx.addr(d);
                    fx.get(pi);
                    fx.memcpy(s);
                    fx.declare(name, t.clone(), Store::Mem(d));
                    pi += 1;
                }
            }
        }
        let ret = sig.ret.clone();
        let be = Expr::new(ExprKind::Block(body.clone()), f.decl.line);
        if ret_agg {
            fx.gen_into(&be, &ret, Dest { base: 0, off: 0 }).map_err(|e| format!("{}: {}", f.name, e))?;
        } else {
            let g = fx.expr(&be, Some(&ret)).map_err(|e| format!("{}: {}", f.name, e))?;
            if g == Ty::Never {
            } else if ret == Ty::Unit {
                fx.drop_value(&g);
            } else if g == Ty::Unit {
                // the body ends in a statement: every path returned already
                fx.op(0x00);
            } else {
                fx.coerce_top(&g, &ret, f.decl.line).map_err(|e| format!("{}: {}", f.name, e))?;
            }
        }
        // epilogue
        fx.get(fx.old_sp);
        fx.op(0x24);
        fx.imm(G_SP);
        fx.op(0x0b);
        let frame = align_up(fx.frame, 16);
        let mut code = vec![];
        if frame > 0 {
            code.push(0x23);
            uleb(&mut code, G_SP as u64);
            code.push(0x22);
            uleb(&mut code, fx.old_sp as u64);
            code.push(0x41);
            sleb(&mut code, frame as i64);
            code.push(0x6b);
            code.push(0x22);
            uleb(&mut code, fx.fp as u64);
            code.push(0x24);
            uleb(&mut code, G_SP as u64);
        } else {
            code.push(0x23);
            uleb(&mut code, G_SP as u64);
            code.push(0x21);
            uleb(&mut code, fx.old_sp as u64);
        }
        code.extend_from_slice(&fx.code);
        let locals = fx.wtypes[fx.nparams as usize..].to_vec();
        Ok(Func { ty, locals, code })
    }

    fn runtime(&mut self) {
        let t_void = self.type_index(vec![], vec![]);
        let t_alloc = self.type_index(vec![I32, I32], vec![I32]);
        let t_free = self.type_index(vec![I32, I32], vec![]);
        let t_ptr = self.type_index(vec![], vec![I32]);
        let t_trap = self.type_index(vec![I32], vec![]);
        let mut c = Asm::default();
        c.b(&[0x0b]);
        self.funcs[F_CTORS as usize] = Some(Func { ty: t_void, locals: vec![], code: c.0 });
        // size class: n = next power of two >= max(size, 16), cls = log2(n)
        fn class(c: &mut Asm) {
            c.get(0);
            c.i32(16);
            c.get(0);
            c.i32(16);
            c.b(&[0x4b, 0x1b]); // gt_u, select
            c.i32(1);
            c.b(&[0x6b, 0x67]); // sub, clz
            c.set(3);
            c.i32(32);
            c.get(3);
            c.b(&[0x6b]);
            c.set(3); // cls
            c.get(3);
            c.i32(2);
            c.b(&[0x74]);
            c.i32(FREE_HEADS as i32);
            c.b(&[0x6a]);
            c.set(5); // head address
        }
        // blood_alloc(size, align): locals 2 n, 3 cls, 4 p, 5 head/new heap
        let mut c = Asm::default();
        class(&mut c);
        c.i32(1);
        c.get(3);
        c.b(&[0x74]);
        c.set(2);
        // reuse a freed block of the class
        c.get(5);
        c.load(0);
        c.tee(4);
        c.i32(0);
        c.b(&[0x47]);
        c.get(1);
        c.i32(17);
        c.b(&[0x49, 0x71]); // lt_u, and
        c.b(&[0x04, 0x40]);
        c.get(5);
        c.get(4);
        c.load(0);
        c.store(0);
        c.get(4);
        c.b(&[0x0f, 0x0b]);
        // bump
        c.get(1);
        c.i32(16);
        c.get(1);
        c.i32(16);
        c.b(&[0x4b, 0x1b]);
        c.set(1);
        c.gget(G_HEAP);
        c.get(1);
        c.b(&[0x6a]);
        c.i32(1);
        c.b(&[0x6b]);
        c.i32(0);
        c.get(1);
        c.b(&[0x6b, 0x71]);
        c.tee(4);
        c.get(2);
        c.b(&[0x6a]);
        c.tee(5);
        c.b(&[0x3f, 0x00]); // memory.size
        c.i32(16);
        c.b(&[0x74, 0x4b]); // shl, gt_u
        c.b(&[0x04, 0x40]);
        c.get(5);
        c.b(&[0x3f, 0x00]);
        c.i32(16);
        c.b(&[0x74, 0x6b]);
        c.i32(65535);
        c.b(&[0x6a]);
        c.i32(16);
        c.b(&[0x76]);
        c.b(&[0x40, 0x00]); // memory.grow
        c.i32(-1);
        c.b(&[0x46, 0x04, 0x40]);
        c.i32(0);
        c.b(&[0x0f, 0x0b]);
        c.b(&[0x0b]);
        c.get(5);
        c.gset(G_HEAP);
        c.get(4);
        c.b(&[0x0b]);
        self.funcs[F_ALLOC as usize] = Some(Func { ty: t_alloc, locals: vec![I32; 4], code: c.0 });
        // blood_free(ptr, size)
        let mut c = Asm::default();
        c.get(0);
        c.b(&[0x45, 0x04, 0x40, 0x0f, 0x0b]);
        // class() reads the size from local 0: swap through local 2
        c.get(0);
        c.set(2);
        c.get(1);
        c.set(0);
        class(&mut c);
        c.get(2);
        c.get(5);
        c.load(0);
        c.store(0);
        c.get(5);
        c.get(2);
        c.store(0);
        c.b(&[0x0b]);
        self.funcs[F_FREE as usize] = Some(Func { ty: t_free, locals: vec![I32; 4], code: c.0 });
        let mut c = Asm::default();
        c.gget(G_TRAP);
        c.b(&[0x0b]);
        self.funcs[F_TRAP_PTR as usize] = Some(Func { ty: t_ptr, locals: vec![], code: c.0 });
        let mut c = Asm::default();
        c.get(0);
        c.gset(G_TRAP);
        c.b(&[0x00, 0x0b]);
        self.funcs[F_TRAP as usize] = Some(Func { ty: t_trap, locals: vec![], code: c.0 });
    }

    fn emit(&mut self) -> Vec<u8> {
        let mut out = b"\0asm".to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        let mut b = vec![];
        uleb(&mut b, self.types.len() as u64);
        for (ps, rs) in &self.types {
            b.push(0x60);
            uleb(&mut b, ps.len() as u64);
            b.extend_from_slice(ps);
            uleb(&mut b, rs.len() as u64);
            b.extend_from_slice(rs);
        }
        section(&mut out, 1, &b);
        let funcs: Vec<Func> = self.funcs.drain(..).map(|f| f.expect("function compiled")).collect();
        let mut b = vec![];
        uleb(&mut b, funcs.len() as u64);
        for f in &funcs {
            uleb(&mut b, f.ty as u64);
        }
        section(&mut out, 3, &b);
        if !self.table.is_empty() {
            let mut b = vec![1, 0x70, 0];
            uleb(&mut b, self.table.len() as u64);
            section(&mut out, 4, &b);
        }
        // memory: data, then the stack, then the heap
        let data_end = DATA_BASE + self.data.len() as u32;
        let stack_top = align_up(data_end, 16) + STACK_SIZE;
        let heap = stack_top;
        let pages = (heap + 65535) / 65536 + 1;
        let mut b = vec![1, 0];
        uleb(&mut b, pages as u64);
        section(&mut out, 5, &b);
        let mut b = vec![3];
        for v in [stack_top, heap, 0] {
            b.extend_from_slice(&[I32, 1, 0x41]);
            sleb(&mut b, v as i64);
            b.push(0x0b);
        }
        section(&mut out, 6, &b);
        let mut ex: Vec<(String, u8, u32)> = vec![("memory".into(), 2, 0)];
        ex.push(("__wasm_call_ctors".into(), 0, F_CTORS));
        ex.push(("blood_alloc".into(), 0, F_ALLOC));
        ex.push(("blood_free".into(), 0, F_FREE));
        ex.push(("__blood_last_trap_ptr".into(), 0, F_TRAP_PTR));
        for (n, i) in &self.exports {
            ex.push((n.clone(), 0, *i));
        }
        let mut b = vec![];
        uleb(&mut b, ex.len() as u64);
        for (n, k, i) in &ex {
            name_bytes(&mut b, n);
            b.push(*k);
            uleb(&mut b, *i as u64);
        }
        section(&mut out, 7, &b);
        if !self.table.is_empty() {
            let mut b = vec![1, 0, 0x41, 0, 0x0b];
            uleb(&mut b, self.table.len() as u64);
            for i in &self.table {
                uleb(&mut b, *i as u64);
            }
            section(&mut out, 9, &b);
        }
        let mut b = vec![];
        uleb(&mut b, funcs.len() as u64);
        for f in &funcs {
            let mut body = vec![];
            let mut groups: Vec<(u32, u8)> = vec![];
            for &t in &f.locals {
                match groups.last_mut() {
                    Some(g) if g.1 == t => g.0 += 1,
                    _ => groups.push((1, t)),
                }
            }
            uleb(&mut body, groups.len() as u64);
            for (n, t) in groups {
                uleb(&mut body, n as u64);
                body.push(t);
            }
            body.extend_from_slice(&f.code);
            uleb(&mut b, body.len() as u64);
            b.extend_from_slice(&body);
        }
        section(&mut out, 10, &b);
        let data_section = !self.data.is_empty();
        if data_section {
            let mut b = vec![1, 0, 0x41];
            sleb(&mut b, DATA_BASE as i64);
            b.push(0x0b);
            uleb(&mut b, self.data.len() as u64);
            b.extend_from_slice(&self.data);
            section(&mut out, 11, &b);
        }
        // function names, for traces
        let mut names: Vec<(u32, String)> = vec![
            (F_CTORS, "__wasm_call_ctors".into()),
            (F_ALLOC, "blood_alloc".into()),
            (F_FREE, "blood_free".into()),
            (F_TRAP_PTR, "__blood_last_trap_ptr".into()),
            (F_TRAP, "__blood_trap".into()),
        ];
        for (fid, i) in &self.fn_index {
            names.push((*i, self.prog.fns[*fid as usize].name.clone()));
        }
        names.sort();
        let mut sub = vec![];
        uleb(&mut sub, names.len() as u64);
        for (i, n) in &names {
            uleb(&mut sub, *i as u64);
            name_bytes(&mut sub, n);
        }
        let mut b = vec![];
        name_bytes(&mut b, "name");
        b.push(1);
        uleb(&mut b, sub.len() as u64);
        b.extend_from_slice(&sub);
        section(&mut out, 0, &b);
        out
    }
}

#[derive(Default)]
struct Asm(Vec<u8>);

impl Asm {
    fn b(&mut self, x: &[u8]) {
        self.0.extend_from_slice(x);
    }
    fn get(&mut self, l: u32) {
        self.0.push(0x20);
        uleb(&mut self.0, l as u64);
    }
    fn set(&mut self, l: u32) {
        self.0.push(0x21);
        uleb(&mut self.0, l as u64);
    }
    fn tee(&mut self, l: u32) {
        self.0.push(0x22);
        uleb(&mut self.0, l as u64);
    }
    fn gget(&mut self, g: u32) {
        self.0.push(0x23);
        uleb(&mut self.0, g as u64);
    }
    fn gset(&mut self, g: u32) {
        self.0.push(0x24);
        uleb(&mut self.0, g as u64);
    }
    fn i32(&mut self, v: i32) {
        self.0.push(0x41);
        sleb(&mut self.0, v as i64);
    }
    fn load(&mut self, off: u32) {
        self.0.extend_from_slice(&[0x28, 2]);
        uleb(&mut self.0, off as u64);
    }
    fn store(&mut self, off: u32) {
        self.0.extend_from_slice(&[0x36, 2]);
        uleb(&mut self.0, off as u64);
    }
}

/// Compile the functions a wasm module of `entry` exports: the `@export` functions of the entry's root
/// namespace.
pub fn build(prog: Rc<Program>, entry: &str) -> Result<Vec<u8>, String> {
    let root = entry.split('.').next().unwrap_or("").to_string();
    let mut w = Wasm::new(prog.clone());
    w.runtime();
    match prog.lookup(&[], &entry.split('.').map(|s| s.to_string()).collect::<Vec<_>>()) {
        Some((ItemRef::Fn(_), _)) => {}
        _ => return Err(format!("no function {}", entry)),
    }
    for (fid, f) in prog.fns.iter().enumerate() {
        if f.ns.first() != Some(&root) {
            continue;
        }
        for a in &f.decl.attrs {
            if a.path.last().map(|s| s == "export").unwrap_or(false) {
                let name = attr_string(a).unwrap_or_else(|| f.decl.name.last().cloned().unwrap_or_default());
                let i = w.fn_ref(fid as u32);
                w.exports.push((name, i));
            }
        }
    }
    if let Ok(path) = std::env::var("BLOOD_WASM_ABI") {
        // name|param kinds|result, for test harnesses
        let mut out = String::new();
        let exports = w.exports.clone();
        let inv: HashMap<u32, u32> = w.fn_index.iter().map(|(f, i)| (*i, *f)).collect();
        for (name, i) in exports {
            let sig = w.sig(inv[&i])?;
            let kind = |t: &Ty| -> String {
                match t {
                    Ty::Slice(et) => format!("[{}]", ty_name(et)),
                    t => ty_name(t),
                }
            };
            let ps: Vec<String> =
                sig.params.iter().map(|(_, t, m)| format!("{}{}", if *m == Mode::Mut { "mut " } else { "" }, kind(t))).collect();
            out.push_str(&format!("{}|{}|{}\n", name, ps.join(","), kind(&sig.ret)));
        }
        let _ = std::fs::write(path, out);
    }
    let mut errors = vec![];
    while let Some(fid) = w.queue.pop() {
        let idx = w.fn_index[&fid];
        match w.compile_fn(fid) {
            Ok(f) => w.funcs[idx as usize] = Some(f),
            Err(e) => {
                errors.push(e);
                let t = w.type_index(vec![], vec![]);
                w.funcs[idx as usize] = Some(Func { ty: t, locals: vec![], code: vec![0x0b] });
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    Ok(w.emit())
}

#[cfg(test)]
fn build_example(src: &[u8], entry: &str) -> CResult<Vec<u8>> {
    let mut prog = Program::new();
    prog.load_source("example.blood", src, "example");
    prog.finish();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    build(Rc::new(prog), entry)
}

#[cfg(test)]
fn check_exports(src: &[u8], entry: &str, assertions: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let wasm = build_example(src, entry).unwrap();
    let check = format!(
        r#"
        const assert = require("node:assert/strict")
        const mod = new WebAssembly.Module(require("node:fs").readFileSync(0))
        const api = new WebAssembly.Instance(mod).exports
        {assertions}
    "#
    );
    let mut node = Command::new("node").args(["-e", &check]).stdin(Stdio::piped()).spawn().unwrap();
    node.stdin.take().unwrap().write_all(&wasm).unwrap();
    assert!(node.wait().unwrap().success());
}

#[test]
fn shared_bindings_keep_initializers_that_exceed_the_requested_width() {
    check_exports(
        br#"
            namespace example
            fn take(x: i32) -> i32 { x }
            fn bit(x: u8) -> u8 { x }
            @export("direct")
            fn direct() -> i64 {
                let a = 2147483648
                let b = 2147483648
                let _ = take(a - b)
                a as i64
            }
            @export("branch")
            fn branch(flag: bool) -> i64 {
                let a = if flag { -2147483649 } else { -2147483648 }
                let b = if flag { -2147483649 } else { -2147483648 }
                let _ = take(a - b)
                b as i64
            }
            @export("expression")
            fn expression() -> i64 {
                let a = 4294967296 + 2
                let b = 4294967296 + 2
                let _ = take(a - b)
                a as i64
            }
            @export("small")
            fn small() -> i64 {
                let a = 256
                let b = 256
                let _ = bit(a - b)
                (a >> 1) as i64
            }
        "#,
        "example.direct",
        r#"
            assert.equal(api.direct(), 2147483648n)
            assert.equal(api.branch(1), -2147483649n)
            assert.equal(api.branch(0), -2147483648n)
            assert.equal(api.expression(), 4294967298n)
            assert.equal(api.small(), 128n)
        "#,
    );
}

#[test]
fn shift_counts_respect_semantic_width_before_register_conversion() {
    check_exports(
        br#"
            namespace example
            fn take(x: i32) -> i32 { x }
            @export("shared")
            fn shared() -> i64 {
                let a = 1
                let b = 2
                let _ = take(a + b)
                (a << 40) as i64
            }
            @export("byte")
            fn byte(x: u8, amount: i64) -> u8 { x << amount }
            @export("word")
            fn word(x: i64, amount: i32) -> i64 { x >>= amount; x }
            @export("huge")
            fn huge(x: i32) -> i32 { x << 4294967297 }
            @export("right")
            fn right(x: i8, amount: u32) -> i8 { x >>= amount; x }
            @export("wrapped")
            @overflow(wrap)
            fn wrapped(x: u8, amount: i64) -> u8 { x <<= amount; x }
        "#,
        "example.shared",
        r#"
            assert.throws(() => api.shared(), WebAssembly.RuntimeError)
            assert.throws(() => api.huge(1), WebAssembly.RuntimeError)
            assert.equal(api.byte(1, 7n), 128)
            for (const n of [-1n, 8n, 4294967297n]) {
                assert.throws(() => api.byte(1, n), WebAssembly.RuntimeError)
            }
            assert.throws(() => api.right(-4, 8), WebAssembly.RuntimeError)
            assert.equal(api.right(-4, 1), -2)
            assert.equal(api.word(-4n, 63), -1n)
            assert.throws(() => api.word(1n, 64), WebAssembly.RuntimeError)
            assert.throws(() => api.word(1n, -1), WebAssembly.RuntimeError)
            assert.equal(api.wrapped(1, 8n), 1)
            assert.equal(api.wrapped(1, -1n), 128)
        "#,
    );
}

#[test]
fn narrow_division_checks_the_quotient_before_store_or_widening() {
    check_exports(
        br#"
            namespace example
            fn take(n: i8) -> i8 { n }
            @export("shared")
            fn shared() -> i64 {
                let a = -128
                let b = 0
                let _ = take(a + b)
                let c = a / -1
                let xs = [c]
                xs[0] as i64
            }
            @export("short")
            fn short(n: i16, d: i16) -> i64 { n /= d; n as i64 }
            @export("wrapped")
            @overflow(wrap)
            fn wrapped(n: i8, d: i8) -> i64 { (n / d) as i64 }
            @export("rest")
            fn rest(n: i8) -> i8 { n % -1 }
        "#,
        "example.shared",
        r#"
            assert.throws(() => api.shared(), WebAssembly.RuntimeError)
            assert.throws(() => api.short(-32768, -1), WebAssembly.RuntimeError)
            assert.equal(api.short(-32767, -1), 32767n)
            assert.equal(api.short(-32768, 1), -32768n)
            assert.equal(api.short(-7, 2), -3n)
            assert.throws(() => api.short(0, 0), WebAssembly.RuntimeError)
            assert.equal(api.wrapped(-128, -1), -128n)
            assert.throws(() => api.wrapped(1, 0), WebAssembly.RuntimeError)
            assert.equal(api.rest(-128), 0)
        "#,
    );
}

#[test]
fn provisional_mutable_arguments_keep_the_type_of_later_calls_visible() {
    check_exports(
        br#"
            namespace example
            fn widen(mut n: i64) -> f64 { n as f64 }
            fn tune(mut n: f32) -> f32 { n += 0.25; n }
            @export("start")
            fn start() -> f64 {
                let a = 1
                let c = 2
                let b = widen(c)
                a + b
            }
            @export("float")
            fn float() -> f32 {
                let x = 1
                let y = 2.5
                let z = tune(mut y)
                x + z + y
            }
        "#,
        "example.start",
        "assert.equal(api.start(), 3); assert.equal(api.float(), 6.5)",
    );
}

#[test]
fn shared_locals_compare_both_ways_without_truncating_integer_literals() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }
            @export("shared")
            fn shared() -> bool {
                let a = 1
                let b = 2
                let _ = take(a + b)
                a < 4294967296 && 4294967296 > b && a > -4294967296 && -4294967296 < b
            }
            @export("sum")
            fn sum(a: i32) -> i32 { a += 4294967296; a }
            @export("cancel")
            fn cancel(a: i32) -> i32 { a + 2147483648 }
            @export("left")
            fn left(a: i32) -> i64 { (2147483648 + a) as i64 }
            @export("left_wrap")
            @overflow(wrap)
            fn left_wrap(a: i32) -> i64 { (2147483648 + a) as i64 }
            @export("negative")
            fn negative(a: u32) -> bool { -1 < a && a > -1 }
            @export("big")
            fn big(a: i32) -> bool { a < 18446744073709551615 && 18446744073709551615 > a }
        "#,
        "example.shared",
        r#"
            assert.equal(api.shared(), 1)
            assert.throws(() => api.sum(1), WebAssembly.RuntimeError)
            assert.equal(api.cancel(-2147483648), 0)
            assert.equal(api.left(-2147483648), 0n)
            assert.throws(() => api.left(1), WebAssembly.RuntimeError)
            assert.equal(api.left_wrap(1), -2147483647n)
            assert.equal(api.negative(0), 1)
            assert.equal(api.big(-1), 1)
            assert.equal(api.big(1), 1)
        "#,
    );
}

#[test]
fn unary_negation_checks_the_operand_width() {
    check_exports(
        br#"
            namespace example
            fn take(n: i8) -> i8 { n }
            @export("shared")
            fn shared() -> i64 {
                let a = -128
                let b = 0
                let _ = take(a + b)
                (-a) as i64
            }
            @export("wide")
            fn wide(a: i64) -> i64 { -a }
            @export("wrapped")
            @overflow(wrap)
            fn wrapped(a: i8) -> i64 { (-a) as i64 }
        "#,
        "example.shared",
        r#"
            assert.throws(() => api.shared(), WebAssembly.RuntimeError)
            assert.throws(() => api.wide(-(1n << 63n)), WebAssembly.RuntimeError)
            assert.equal(api.wide(-23n), 23n)
            assert.equal(api.wrapped(-128), -128n)
        "#,
    );
}

#[test]
fn wrapping_division_handles_minimum_signed_integers_but_still_traps_on_zero() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }
            @export("shared")
            @overflow(wrap)
            fn shared() -> i64 {
                let a = -2147483648
                let b = 0
                let _ = take(a + b)
                (a / -1) as i64
            }
            @export("wide")
            @overflow(wrap)
            fn wide(a: i64, b: i64) -> i64 { a /= b; a }
        "#,
        "example.shared",
        r#"
            assert.equal(api.shared(), -2147483648n)
            assert.equal(api.wide(-(1n << 63n), -1n), -(1n << 63n))
            assert.equal(api.wide(24n, -1n), -24n)
            assert.equal(api.wide(24n, -5n), -4n)
            assert.throws(() => api.wide(24n, 0n), WebAssembly.RuntimeError)
        "#,
    );
}

#[test]
fn narrow_bitwise_results_do_not_leak_upper_register_bits() {
    check_exports(
        br#"
            namespace example
            @export("set")
            fn set() -> u32 {
                let x: u8 = 1
                let y: u32 = 256
                x |= y
                x as u32
            }
            @export("toggle")
            fn toggle(x: i8, y: i32) -> i32 { x ^= y; x as i32 }
            @export("clear")
            fn clear(x: i16, y: i32) -> i32 { x &= y; x as i32 }
            @export("both")
            fn both(x: u16, y: u32) -> u32 { (x | y) as u32 }
        "#,
        "example.set",
        r#"
            assert.equal(api.set(), 1)
            assert.equal(api.toggle(1, 128), -127)
            assert.equal(api.clear(-1, 65535), -1)
            assert.equal(api.both(1, 65536), 1)
        "#,
    );
}

#[test]
fn unsigned_range_endpoints_keep_context_inside_literal_arithmetic() {
    check_exports(
        br#"
            namespace example
            @export("high")
            fn high() -> i32 {
                let n: i32 = 0
                for i: u64 in 9223372036854775808..(9223372036854775808 + 2) {
                    n += 1
                    if n > 3 { break }
                }
                n
            }
            @export("top")
            fn top() -> i32 {
                let n: i32 = 0
                for i: u64 in (18446744073709551615 - 1)..=18446744073709551615 {
                    n += 1
                    if n > 3 { break }
                }
                n
            }
            @export("negative")
            fn negative() -> i32 {
                for i: u64 in 0..(2 - 3) { return 1 }
                0
            }
            @export("narrow")
            fn narrow() -> i32 {
                for i: u8 in 254..(255 + 1) { return 1 }
                0
            }
            fn choose(mut calls: i32) -> bool { calls += 1; true }
            @export("dynamic")
            fn dynamic() -> i32 {
                let calls: i32 = 0
                let n: i32 = 0
                for i: u64 in 9223372036854775808..(if choose(mut calls) { 9223372036854775808 + 1 } else { 0 }) {
                    n += 1
                    if n > 3 { break }
                }
                n * 10 + calls
            }
            @export("intermediate")
            fn intermediate() -> i32 {
                for i: u64 in 0..((9223372036854775807 + 1) / 9223372036854775808) { return 1 }
                0
            }
            @export("ordinary")
            fn ordinary(hi: u64) -> i32 {
                for i in (9223372036854775808 + 1)..hi { return 1 }
                0
            }
        "#,
        "example.high",
        r#"
            assert.equal(api.negative(), 0)
            assert.equal(api.narrow(), 1)
            assert.equal(api.dynamic(), 11)
            assert.equal(api.intermediate(), 1)
            assert.equal(api.high(), 2)
            assert.equal(api.top(), 2)
            assert.equal(api.ordinary(9223372036854775809n), 0)
            assert.equal(api.ordinary(9223372036854775810n), 1)
        "#,
    );
}

#[test]
fn for_ranges_compare_endpoints_before_converting_the_loop_variable() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }
            @export("shared")
            fn shared() -> i32 {
                let a = 1
                let b = 2
                let _ = take(a + b)
                for i in a..4294967296i64 { return 1 }
                0
            }
            @export("wide")
            fn wide(lo: i32, hi: i64) -> i32 {
                let n: i32 = 0
                for i in lo..=hi {
                    n += 1
                    if n > 4 { break }
                }
                n
            }
            @export("signed")
            fn signed(lo: i64, hi: u64) -> i32 {
                let n: i32 = 0
                for i in lo..=hi {
                    n += 1
                    if n > 4 { break }
                }
                n
            }
            @export("unsigned")
            fn unsigned(lo: u64, hi: i32) -> i32 {
                for i in lo..hi { return 1 }
                0
            }
            @export("narrow")
            fn narrow(lo: u8, hi: u32) -> i64 {
                let sum: i64 = 0
                for i in lo..hi { sum += i as i64 }
                sum
            }
        "#,
        "example.shared",
        r#"
            assert.equal(api.shared(), 1)
            assert.equal(api.wide(2147483647, 2147483648n), 2)
            assert.equal(api.wide(0, -4294967296n), 0)
            assert.equal(api.signed(-2n, 1n), 4)
            assert.equal(api.signed(-1n, -1n), 5)
            assert.equal(api.signed(9223372036854775807n, 9223372036854775808n), 2)
            assert.equal(api.unsigned(1n, -1), 0)
            assert.equal(api.unsigned(0n, 1), 1)
            assert.equal(api.narrow(254, 258), 510n)
        "#,
    );
}

#[test]
fn compound_assignments_preserve_the_right_operand_until_store() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }
            @export("shared")
            fn shared(delta: i64) -> i64 {
                let a = 1
                let b = 2
                let _ = take(a + b)
                a += delta
                a as i64
            }
            @export("narrow")
            fn narrow(x: u8, d: u32) -> u8 { x /= d; x }
            @export("stored")
            fn stored(n: i64) -> i32 {
                let xs: [i32; 2] = [7, 8]
                xs[1] %= n
                xs[1]
            }
            @export("unsigned")
            fn unsigned(n: u64) -> i32 { let x: i32 = -1; x += n; x }
            @overflow(wrap)
            @export("wrap")
            fn wrap(n: u64) -> u8 { let x: u8 = 2; x += n; x }
        "#,
        "example.shared",
        r#"
            assert.equal(api.shared(-2147483649n), -2147483648n)
            assert.throws(() => api.shared(4294967296n), WebAssembly.RuntimeError)
            assert.equal(api.narrow(252, 257), 0)
            assert.equal(api.stored(4294967299n), 8)
            assert.equal(api.unsigned(2147483648n), 2147483647)
            assert.throws(() => api.unsigned(-1n), WebAssembly.RuntimeError)
            assert.equal(api.wrap(-1n), 1)
        "#,
    );
}

#[test]
fn mutable_layout_matches_the_parameter_before_passing_an_address() {
    for body in [
        "let a = 1; let b = 2; let _ = take(a + b); inc(mut a, mut b)",
        "let p = Pair { a: 1, b: 2 }; inc(mut p.a, mut p.b)",
        "let v: [i32; 2] = [1, 2]; inc(mut v[0], mut v[1])",
        "let a: i64 = 1; let b: i32 = 2; inc(mut a, mut b)",
    ] {
        let source = format!(
            r#"
                namespace example
                struct Pair {{ a: i32, b: i32 }}
                fn take(n: i32) -> i32 {{ n }}
                fn inc(mut x: i64, mut y: i64) {{ x += 4294967296; y += 1 }}
                @export("start")
                fn start() {{ {body} }}
            "#
        );
        let err = build_example(source.as_bytes(), "example.start").unwrap_err();
        assert!(err.contains("mutable argument") && err.contains("I64") && err.contains("I32"), "{err}");
    }
}

#[test]
fn mutable_layout_allows_matching_parameters_in_registers_and_memory() {
    check_exports(
        br#"
            namespace example
            fn inc(mut x: i64, mut y: i64) { x += 4294967296; y += 1 }
            @export("start")
            fn start() -> i64 {
                let x: i64 = 1
                let v: [i64; 2] = [2, 3]
                inc(mut x, mut v[0])
                return x + v[0]
            }
        "#,
        "example.start",
        "assert.equal(api.start(), 4294967300n)",
    );
}

#[test]
fn pattern_width_keeps_numeric_bounds_and_literals_in_range() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }
            @export("shared")
            fn shared() -> i32 {
                let a = 1
                let b = 2
                let _ = take(a + b)
                match a { 0i64..2i64 => 1, _ => 0 }
            }
            @export("bounds")
            fn bounds(x: i32) -> i32 {
                match x {
                    4294967297i64 => 1,
                    1i64..4294967296i64 => 2,
                    -4294967296i64..=-1i64 => 3,
                    _ => 4,
                }
            }
            @export("unsigned")
            fn unsigned(x: u64) -> i32 {
                match x { -3i32..=1i32 => 1, _ => 2 }
            }
            @export("signed")
            fn signed(x: i32) -> i32 {
                match x { 0u64..=18446744073709551615u64 => 1, _ => 2 }
            }
        "#,
        "example.shared",
        r#"
            assert.equal(api.shared(), 1)
            assert.equal(api.bounds(1), 2)
            assert.equal(api.bounds(2147483647), 2)
            assert.equal(api.bounds(-1), 3)
            assert.equal(api.bounds(-2147483648), 3)
            assert.equal(api.bounds(0), 4)
            assert.equal(api.unsigned(0n), 1)
            assert.equal(api.unsigned(-1n), 2)
            assert.equal(api.signed(-1), 2)
            assert.equal(api.signed(1), 1)
        "#,
    );
}

#[test]
fn selection_width_compares_before_converting_the_chosen_value() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }
            @export("shared")
            fn shared() -> i64 {
                let a = 1
                let b = 2
                let _ = take(a + b)
                a.min(4294967296i64) as i64
            }
            @export("min")
            fn lower(a: i32, b: u64) -> i32 { a.min(b) }
            @export("max")
            fn upper(a: u64, b: i32) -> u64 { a.max(b) }
            @export("narrow")
            fn narrow(a: i16, b: u16) -> i16 { a.max(b) }
            @export("clamp")
            fn limit(a: i8, low: i64, high: u64) -> i8 { a.clamp(low, high) }
            @export("once")
            fn once() -> i64 {
                let n: i64 = 0
                let a: i32 = 1
                let b = a.clamp({ n = n * 10 + 3; -4294967294i64 }, { n = n * 10 + 7; 4294967296i64 })
                return n * 10 + (b as i64)
            }
        "#,
        "example.shared",
        r#"
            assert.equal(api.shared(), 1n)
            assert.equal(api.min(1, 4294967296n), 1)
            assert.equal(api.min(-1, -1n), -1)
            assert.equal(api.min(9, 3n), 3)
            assert.equal(api.max(5n, -1), 5n)
            assert.equal(api.max(-1n, 4), -1n)
            assert.equal(api.narrow(-32768, 65535), -1)
            assert.equal(api.clamp(1, -4294967294n, 4294967296n), 1)
            assert.equal(api.clamp(1, 4294967296n, 4294967298n), 0)
            assert.equal(api.clamp(127, -10n, 22n), 22)
            assert.equal(api.clamp(-90, -10n, 22n), -10)
            assert.equal(api.once(), 371n)
        "#,
    );
}

#[test]
fn shared_locals_widen_at_explicit_returns() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }

            @export("sum")
            fn sum(flag: bool) -> i64 {
                let a = 1
                let b = 2
                let _ = take(a + b)
                if flag { return a + b }
                return a - b
            }
        "#,
        "example.sum",
        r#"
            assert.equal(api.sum(1), 3n)
            assert.equal(api.sum(0), -1n)
        "#,
    );
}

#[test]
fn shared_locals_are_valid_slice_bounds() {
    check_exports(
        br#"
            namespace example
            fn take(n: i32) -> i32 { n }

            @export("span")
            fn span() -> u64 {
                let lo = 1
                let hi = 2
                let _ = take(lo + hi)
                let a = [3, 4, 5]
                a[lo..hi].len()
            }

            @export("closed")
            fn closed(lo: i32, hi: u64) -> u64 {
                let a = [3, 4, 5]
                a[lo..=hi].len()
            }

            @export("open")
            fn open(lo: u64, hi: i32) -> u64 {
                let a = [3, 4, 5]
                a[lo..hi].len()
            }
        "#,
        "example.span",
        r#"
            assert.equal(api.span(), 1n)
            assert.equal(api.closed(1, 2n), 2n)
            assert.equal(api.open(1n, 1), 0n)
            assert.throws(() => api.open(1n << 32n, 1), WebAssembly.RuntimeError)
            assert.throws(() => api.closed(0, 1n << 32n), WebAssembly.RuntimeError)
            assert.throws(() => api.closed(0, 0xffff_ffffn), WebAssembly.RuntimeError)
            assert.throws(() => api.closed(-1, 2n), WebAssembly.RuntimeError)
        "#,
    );
}

#[test]
fn mixed_sign_operations_preserve_both_integer_domains() {
    let src = br#"
        namespace example

        @export("before")
        fn before(a: i16, b: u32) -> bool { a < b }
        @export("fits")
        fn fits(a: u32, b: i32) -> u32 { a + b }
        @export("after")
        fn after(a: u64, b: i64) -> bool { a > b }
        @export("different")
        fn different(a: i64, b: u64) -> bool { a != b }
        @export("offset")
        fn offset(a: i64, b: u64) -> i64 { a + b }
        @export("distance")
        fn distance(a: u64, b: i64) -> u64 { a - b }
        @export("scale")
        fn scale(a: i64, b: u64) -> i64 { a * b }
        @export("divide")
        fn divide(a: u64, b: i64) -> u64 { a / b }
        @export("rem")
        fn rem(a: i64, b: u64) -> i64 { a % b }
    "#;
    check_exports(
        src,
        "example.before",
        r#"
        const high = 1n << 63n
        assert.equal(api.before(-3, 0xffffffff), 1)
        assert.equal(api.fits(0xffffffff, -2), -3)
        assert.throws(() => api.fits(0, -2), WebAssembly.RuntimeError)
        assert.equal(api.after(0n, -1n), 1)
        assert.equal(api.different(-1n, -1n), 1)
        assert.equal(api.offset(-1n, high), high - 1n)
        assert.throws(() => api.offset(0n, high), WebAssembly.RuntimeError)
        assert.equal(api.distance(0n, -1n), 1n)
        assert.throws(() => api.distance(-1n, -1n), WebAssembly.RuntimeError)
        assert.equal(api.scale(-1n, high), -high)
        assert.throws(() => api.scale(1n, high), WebAssembly.RuntimeError)
        assert.equal(api.divide(2n, -3n), 0n)
        assert.throws(() => api.divide(3n, -2n), WebAssembly.RuntimeError)
        assert.equal(api.rem(-9n, 4n), -1n)
    "#,
    );
}

#[test]
fn binary_operands_keep_their_full_values() {
    let src = br#"
        namespace example

        @export("product")
        fn product(a: i64, b: i64) -> i64 { a * b }

        @export("scale")
        fn scale(a: i8, b: i64) -> i8 { a * b }

        @export("smaller")
        fn smaller(big: u64) -> bool {
            let small: u8 = 2
            small < big
        }

        @export("subtract")
        fn subtract(big: i64) -> i32 {
            let start: i32 = 2147483647
            start - big
        }

        @export("multiply")
        fn multiply(big: u64) -> u8 {
            let start: u8 = 2
            start * big
        }

        @export("before")
        fn before(big: u32) -> bool {
            let small: u8 = 1
            small < big
        }

        @export("add")
        fn add(big: u16) -> u8 {
            let small: u8 = 10
            small + big
        }

        @export("signed")
        fn signed(big: i32) -> bool {
            let small: i8 = -1
            small > big
        }
    "#;
    check_exports(
        src,
        "example.before",
        r#"
        const min = -(1n << 63n)
        assert.equal(api.product(0n, min), 0n)
        assert.equal(api.product(-2n, 1n << 62n), min)
        assert.throws(() => api.product(min, -1n), WebAssembly.RuntimeError)
        assert.throws(() => api.product(-1n, min), WebAssembly.RuntimeError)
        assert.throws(() => api.scale(2, min), WebAssembly.RuntimeError)
        assert.equal(api.smaller(0x100000000n), 1)
        assert.equal(api.smaller(2n), 0)
        assert.equal(api.subtract(2147483650n), -3)
        assert.throws(() => api.subtract(0x100000000n), WebAssembly.RuntimeError)
        assert.throws(() => api.multiply(0x100000000n), WebAssembly.RuntimeError)
        assert.equal(api.multiply(127n), 254)
        assert.equal(api.before(256), 1)
        assert.equal(api.before(0), 0)
        assert.equal(api.signed(-256), 1)
        assert.equal(api.signed(255), 0)
        assert.equal(api.add(245), 255)
        assert.throws(() => api.add(256), WebAssembly.RuntimeError)
    "#,
    );
}

#[test]
fn dependent_float_initializers_keep_literal_constraints() {
    let src = br#"
        namespace example

        fn take(n: f64) -> f64 { n }
        fn narrow(n: f32) -> f32 { n }

        @export("sum")
        fn sum() -> f64 {
            let a = 1
            let b = a + 2.5
            take(a + b)
        }

        @export("reverse")
        fn reverse() -> f32 {
            let a = 1
            let b = 2.5 + a
            narrow(b + a)
        }
    "#;
    check_exports(
        src,
        "example.sum",
        r#"
        assert.equal(api.sum(), 4.5)
        assert.equal(api.reverse(), 4.5)
    "#,
    );
}

#[test]
fn infer_literal_bindings_through_dependent_locals() {
    let src = br#"
        namespace example

        @export("sum")
        fn sum() -> i32 {
            let n: i32 = 0
            for k in 0..3 {
                let h = k.to_i32() + 1
                for z in 0..h {
                    n += z + k
                }
            }
            n
        }

        fn take(n: i32) -> i32 { n }

        @export("left")
        fn left(flag: bool) -> i32 {
            let x = if flag { 8 } else { 386 }
            let w = if flag { 368 } else { 284 }
            let button = if flag { 100 } else { 80 }
            let _ = take(w - button)
            let _ = take(x)
            take(x - button)
        }

        @export("nested")
        fn nested(flag: bool) -> i32 {
            let start = 64
            let span = 32
            let margin = if flag { 5 } else { 9 }
            let _ = take(start - (span + margin))
            let _ = take(margin)
            take(margin - start)
        }

        @export("mixed")
        fn mixed() -> f64 {
            let a = 1
            let b = 2.5
            a + b
        }

        fn take_f32(n: f32) -> f32 { n }

        @export("later_f32")
        fn later_f32() -> f32 {
            let a = 1
            let _ = a + 2.5
            take_f32(a)
        }

        @export("increasing")
        fn increasing() -> bool {
            let k = 2
            let next = k.to_i32() + 1
            k < next
        }
    "#;
    check_exports(
        src,
        "example.sum",
        r#"
        assert.equal(api.sum(), 12)
        assert.equal(api.increasing(), 1)
        assert.equal(api.mixed(), 3.5)
        assert.equal(api.later_f32(), 1)
        assert.equal(api.left(0), 306)
        assert.equal(api.left(1), -92)
        assert.equal(api.nested(0), -55)
        assert.equal(api.nested(1), -59)
    "#,
    );
}

#[test]
fn floating_point_arithmetic_cannot_fill_integer_elements() {
    let src = br#"
        namespace example
        fn first(xs: [i32]) -> i32 { xs[0] }
        @export("start")
        fn start() -> i32 { first([1.5 + 2.5]) }
    "#;
    assert!(build_example(src, "example.start").is_err());
}

#[test]
fn an_existing_array_cannot_change_its_stride() {
    let src = br#"
        namespace example

        fn second(xs: [i32]) -> i32 { xs[1] }

        @export("start")
        fn start() -> i32 {
            let a: [i64; 2] = [1, 2]
            second(a)
        }
    "#;
    let err = build_example(src, "example.start").unwrap_err();
    assert!(err.contains("expected Slice(Int(I32)), found Array(Int(I64), 2)"), "{err}");
}

#[test]
fn slice_literals_check_the_shape_of_each_element() {
    for argument in
        ["[(1, 2, 3)]", "[(1, 2), (3,)]", "[1]", "[{ () }]", "[if true { () } else { (1, 2) }]", "[bad; 0]", "[second(); 0]", "[1; 0]"]
    {
        let src = format!(
            r#"
            namespace example
            fn second(xs: [i32]) -> i32 {{ xs[1] }}

            @export("start")
            fn start() -> i32 {{
                let take = |ns: [(i32, i32)]| -> i32 {{ 7 }}
                take({argument})
            }}
        "#
        );
        assert!(build_example(src.as_bytes(), "example.start").is_err(), "{argument}");
    }
}

#[test]
fn slice_arguments_use_the_parameter_element_layout() {
    let src = br#"
        namespace example

        fn second(xs: [i32]) -> i32 { xs[1] }
        fn count(xs: [i32]) -> u64 { xs.len() }
        fn tail(xs: [u8]) -> u8 { xs[2] }
        fn sample(xs: [f32]) -> f32 { xs[1] }

        @export("direct")
        fn direct() -> i32 { second([1, 2]) }

        @export("repeated")
        fn repeated() -> u8 { tail([37; 3]) }

        @export("empty")
        fn empty() -> u64 { count([]) }

        @export("floats")
        fn floats() -> f32 { sample([1.5, 2.25]) }

        @export("local")
        fn local() -> i32 {
            let a: [i32; 2] = [2, -3]
            second(a)
        }

        @export("pair")
        fn pair() -> i32 {
            let take = |ns: [(i32, i32)]| -> i32 { ns[1].0 }
            take([(1, 2), (3, 4)])
        }

        @export("unsigned")
        fn unsigned() -> u64 {
            let a = [1, 2]
            let take = |ns: [u64]| -> u64 { ns[1] }
            take(a)
        }

        @export("wide_break")
        fn wide_break(n: i64) -> i32 { second([loop { break n }; 2]) }

        @export("nested_unsigned")
        fn nested_unsigned() -> u64 {
            let a = [(1, 2), (3, 4)]
            let take = |ns: [(u64, u64)]| -> u64 { ns[1].1 }
            take(a)
        }

        @export("row")
        fn row() -> u64 {
            let p = [1, 2]
            let take = |ns: [[u64; 2]]| -> u64 { ns[0][1] }
            take([p])
        }

        @export("expression")
        fn expression(n: i64) -> i32 { second([1, n]) }

        @export("indirect")
        fn indirect() -> i32 {
            let take = |ns: [i32]| -> i32 { ns[1] }
            take([8, 13])
        }
    "#;
    check_exports(
        src,
        "example.direct",
        r#"
        assert.equal(api.direct(), 2)
        assert.equal(api.repeated(), 37)
        assert.equal(api.empty(), 0n)
        assert.equal(api.floats(), 2.25)
        assert.equal(api.local(), -3)
        assert.equal(api.pair(), 3)
        assert.equal(api.unsigned(), 2n)
        assert.equal(api.wide_break(10n), 10)
        assert.equal(api.nested_unsigned(), 4n)
        assert.equal(api.row(), 2n)
        assert.equal(api.expression(21n), 21)
        assert.equal(api.indirect(), 13)
    "#,
    );
}

fn ty_name(t: &Ty) -> String {
    match t {
        Ty::Int(it) => format!("{:?}", it).to_lowercase(),
        Ty::F32 => "f32".into(),
        Ty::F64 => "f64".into(),
        Ty::Bool => "bool".into(),
        Ty::Unit => "unit".into(),
        t => format!("{:?}", t),
    }
}

/// Every expression in a block, depth first.
fn walk_block(b: &Block, f: &mut dyn FnMut(&Expr)) {
    for s in &b.stmts {
        match s {
            Stmt::Let { init, els, .. } => {
                if let Some(e) = init {
                    walk_expr(e, f);
                }
                if let Some(b) = els {
                    walk_block(b, f);
                }
            }
            Stmt::Expr(e) => walk_expr(e, f),
            Stmt::Item(_) => {}
        }
    }
}

fn walk_expr(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    use ExprKind::*;
    match &e.kind {
        Str(segs) | CStr(segs) => {
            for s in segs {
                if let StrSeg::Expr(x) = s {
                    walk_expr(x, f)
                }
            }
        }
        Field(x, _)
        | OptField(x, _)
        | Generic(x, _)
        | Unary(_, x)
        | Try(x)
        | Fail(x)
        | TryExpr(x)
        | Move(x)
        | Cast(x, _)
        | Attributed(_, x)
        | Is(x, _) => walk_expr(x, f),
        Call(c, args) => {
            walk_expr(c, f);
            for a in args {
                walk_expr(&a.expr, f)
            }
        }
        Index(a, b) | Binary(_, a, b) | Assign(_, a, b) | Default(a, b) | Repeat(a, b) => {
            walk_expr(a, f);
            walk_expr(b, f)
        }
        Range(a, b, _) => {
            if let Some(a) = a {
                walk_expr(a, f)
            }
            if let Some(b) = b {
                walk_expr(b, f)
            }
        }
        StructLit(p, fs, base) => {
            walk_expr(p, f);
            for (_, x) in fs {
                walk_expr(x, f)
            }
            if let Some(b) = base {
                walk_expr(b, f)
            }
        }
        DotStructLit(_, fs) => {
            for (_, x) in fs {
                walk_expr(x, f)
            }
        }
        Array(xs) | Tuple(xs) | Provide(xs, _) => {
            for x in xs {
                walk_expr(x, f)
            }
            if let Provide(_, b) = &e.kind {
                walk_block(b, f)
            }
        }
        MapLit(kv) => {
            for (k, v) in kv {
                walk_expr(k, f);
                walk_expr(v, f)
            }
        }
        Block(b) | Loop(b, _) | Defer(b) | Errdefer(b) | Fork(b) | Scope(b) => walk_block(b, f),
        If(c, t, els) => {
            walk_expr(c, f);
            walk_block(t, f);
            if let Some(x) = els {
                walk_expr(x, f)
            }
        }
        IfLet(_, x, t, els) => {
            walk_expr(x, f);
            walk_block(t, f);
            if let Some(x) = els {
                walk_expr(x, f)
            }
        }
        Match(x, arms) => {
            walk_expr(x, f);
            for a in arms {
                if let Some(g) = &a.guard {
                    walk_expr(g, f)
                }
                walk_expr(&a.body, f)
            }
        }
        TryCatch(b, arms) => {
            walk_block(b, f);
            for a in arms {
                if let Some(g) = &a.guard {
                    walk_expr(g, f)
                }
                walk_expr(&a.body, f)
            }
        }
        While(c, b, _) => {
            walk_expr(c, f);
            walk_block(b, f)
        }
        For(_, _, it, b, _) => {
            walk_expr(it, f);
            walk_block(b, f)
        }
        Break(_, Some(x)) | Return(Some(x)) => walk_expr(x, f),
        LoopState(vs, b) => {
            for (_, _, x) in vs {
                walk_expr(x, f)
            }
            walk_block(b, f)
        }
        Comprehension(a, _, b, c) => {
            walk_expr(a, f);
            walk_expr(b, f);
            if let Some(c) = c {
                walk_expr(c, f)
            }
        }
        Assert(a, b) => {
            walk_expr(a, f);
            if let Some(b) = b {
                walk_expr(b, f)
            }
        }
        Closure(c) => walk_block(&c.body, f),
        _ => {}
    }
}

impl<'w> Fx<'w> {
    fn closure(&mut self, c: &Rc<Closure>, want: Option<&Ty>, line: u32) -> CResult<Ty> {
        let ns = self.ns.clone();
        let (wps, wret) = match want {
            Some(Ty::Fn(ps, r)) => (Some(ps.clone()), Some(r.clone())),
            _ => (None, None),
        };
        let mut params = vec![];
        for (k, p) in c.params.iter().enumerate() {
            let t = match &p.ty {
                Some(te) => self.w.resolve_type(&ns, te, line)?,
                None => match wps.as_ref().and_then(|v| v.get(k).cloned()) {
                    Some(t) => t,
                    None => return err(line, format!("closure parameter {} needs a type", p.name)),
                },
            };
            params.push((p.name.clone(), t, p.mode));
        }
        let ret = match &c.ret {
            Some(te) => self.w.resolve_type(&ns, te, line)?,
            None => match wret {
                Some(r) => (*r).clone(),
                None => return err(line, "a closure needs a return type"),
            },
        };
        // captured variables are copied into an environment in the frame
        let mut names: Vec<String> = vec![];
        walk_block(&c.body, &mut |e| {
            if let ExprKind::Ident(n) = &e.kind {
                if !names.contains(n) {
                    names.push(n.clone())
                }
            }
        });
        let mut caps = vec![];
        let mut off = 0;
        let mut al = 4;
        for n in names {
            if params.iter().any(|p| p.0 == n) {
                continue;
            }
            if let Some(i) = self.find(&n) {
                let t = self.locals[i].ty.clone();
                let (s, a) = self.w.size_align(&t)?;
                off = align_up(off, a);
                caps.push((n, t, off, i));
                off += s;
                al = al.max(a);
            }
        }
        let env = self.slot(off.max(1), al);
        let envd = self.fp_dest(env);
        for (_, t, o, i) in &caps {
            self.read_local(*i)?;
            self.store_to(t, Dest { base: self.fp, off: env + o })?;
        }
        let fidx = self.w.funcs.len();
        self.w.funcs.push(None);
        let capdecl: Vec<(String, Ty, u32)> = caps.iter().map(|(n, t, o, _)| (n.clone(), t.clone(), *o)).collect();
        let func = self.w.compile_body("<closure>", &ns, self.wrap, &params, &ret, c.body.clone(), line, Some(capdecl))?;
        self.w.funcs[fidx] = Some(func);
        self.w.table.push(fidx as u32);
        let tidx = self.w.table.len() - 1;
        self.i32c(tidx as i32);
        self.addr(envd);
        Ok(Ty::Fn(Rc::new(params.into_iter().map(|p| p.1).collect()), Rc::new(ret)))
    }

    fn call_closure(&mut self, i: usize, ps: &[Ty], ret: &Ty, args: &[Arg], dest: Option<Dest>, line: u32) -> CResult<Ty> {
        if args.len() != ps.len() {
            return err(line, format!("the closure takes {} arguments", ps.len()));
        }
        self.read_local(i)?;
        let env = self.local(I32);
        let tidx = self.local(I32);
        self.set(env);
        self.set(tidx);
        let params: Vec<(String, Ty, Mode)> = ps.iter().map(|t| (String::new(), t.clone(), Mode::Plain)).collect();
        let (wps, wrs) = self.w.abi_of(&params, ret, true);
        let ty = self.w.type_index(wps, wrs);
        let ret_agg = self.w.class(ret) == Class::Agg;
        let mut rd = None;
        if ret_agg {
            let d = match dest {
                Some(d) if d.base == self.fp => d,
                _ => {
                    let (s, a) = self.w.size_align(ret)?;
                    let o = self.slot(s, a);
                    self.fp_dest(o)
                }
            };
            rd = Some(d);
            self.addr(d);
        }
        self.get(env);
        for (k, a) in args.iter().enumerate() {
            self.call_arg(&a.expr, &ps[k])?;
        }
        self.get(tidx);
        self.op(0x11);
        self.imm(ty);
        self.op(0x00);
        if let Some(d) = rd {
            match dest {
                Some(dd) if dd.base == d.base && dd.off == d.off => {}
                Some(dd) => {
                    let (s, _) = self.w.size_align(ret)?;
                    self.copy(dd, d, s);
                }
                None => self.addr(d),
            }
        }
        Ok(ret.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_start(body: &str) -> CResult<Vec<u8>> {
        let mut prog = Program::new();
        let src = format!("namespace game\n\n@export(\"start\")\nfn start() -> u64 {{\n{body}\n}}");
        prog.load_source("main.blood", src.as_bytes(), "game");
        prog.finish();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        build(Rc::new(prog), "game.start")
    }

    #[test]
    fn unknown_slice_field() {
        let err = build_start("let note = b\"New\"\nnote.bytes.len").unwrap_err();
        assert!(err.contains("line 6: no field bytes on Slice"), "{err}");
    }

    #[test]
    fn tuple_field_and_slice_length() {
        build_start("let pair = (b\"New\", 0)\npair.0.len").unwrap();
    }
}
