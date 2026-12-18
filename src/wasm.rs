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

fn is_arith(op: &str) -> bool {
    matches!(op, "+" | "-" | "*" | "/" | "%" | "&" | "|" | "^")
}

fn is_cmp(op: &str) -> bool {
    matches!(op, "==" | "!=" | "<" | ">" | "<=" | ">=")
}

/// Literals, `name` and arithmetic of them: an expression that takes `name`'s type from its context.
fn lit_or(e: &Expr, name: &str) -> bool {
    match &e.kind {
        ExprKind::Int(_, None) | ExprKind::Float(_, None) => true,
        ExprKind::Ident(n) => n == name,
        ExprKind::Unary("-", x) => lit_or(x, name),
        ExprKind::Binary(op, a, b) if is_arith(op) => lit_or(a, name) && lit_or(b, name),
        _ => false,
    }
}

fn mentions(e: &Expr, name: &str) -> bool {
    match &e.kind {
        ExprKind::Ident(n) => n == name,
        ExprKind::Unary(_, x) => mentions(x, name),
        ExprKind::Binary(_, a, b) => mentions(a, name) || mentions(b, name),
        _ => false,
    }
}

fn bare(e: &Expr, name: &str) -> bool {
    lit_or(e, name) && mentions(e, name)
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
        let r = self.gen(e, want);
        self.restore(s);
        let t = r?;
        // literal-only expressions keep their literal type so callers can retype them
        let t = if self.is_literal(e) && want.and_then(|w| w.concrete()).is_none() {
            if t.is_float() { Ty::FloatLit } else if t.is_int() { Ty::IntLit } else { t }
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
            ExprKind::Int(_, None) | ExprKind::Float(_, None) => true,
            ExprKind::Unary("-", x) => self.is_literal(x),
            ExprKind::Binary(op, a, b) if is_arith(op) || *op == "<<" || *op == ">>" => self.is_literal(a) && self.is_literal(b),
            ExprKind::Block(b) => b.stmts.len() == 1 && matches!(&b.stmts[0], Stmt::Expr(x) if self.is_literal(x)),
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

    /// The type a variable initialised by a bare literal takes, from its first use in `rest`.
    fn infer_from_uses(&mut self, name: &str, rest: &[Stmt]) -> Option<Ty> {
        for s in rest {
            match s {
                Stmt::Let { pat, ty, init, .. } => {
                    if let Some(init) = init {
                        if let Some(t) = self.use_in(name, init) {
                            return Some(t);
                        }
                        if bare(init, name) {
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
        self.infer_from_uses(name, &b.stmts)
    }

    fn use_in(&mut self, name: &str, e: &Expr) -> Option<Ty> {
        match &e.kind {
            ExprKind::Binary(op, a, b) => {
                if *op != "<<" && *op != ">>" && *op != "&&" && *op != "||" {
                    if bare(a, name) && !self.is_literal(b) {
                        if let Some(t) = self.try_ty(b).and_then(|t| t.concrete()) {
                            return Some(t);
                        }
                    }
                    if bare(b, name) && !self.is_literal(a) {
                        if let Some(t) = self.try_ty(a).and_then(|t| t.concrete()) {
                            return Some(t);
                        }
                    }
                }
                self.use_in(name, a).or_else(|| self.use_in(name, b))
            }
            ExprKind::Assign(op, l, r) => {
                if *op != "<<=" && *op != ">>=" {
                    if bare(r, name) {
                        if let Some(t) = self.try_ty(l).and_then(|t| t.concrete()) {
                            return Some(t);
                        }
                    }
                    if bare(l, name) && !self.is_literal(r) {
                        if let Some(t) = self.try_ty(r).and_then(|t| t.concrete()) {
                            return Some(t);
                        }
                    }
                }
                self.use_in(name, l).or_else(|| self.use_in(name, r))
            }
            ExprKind::Index(b, i) => {
                if bare(i, name) {
                    return Some(Ty::Int(IntTy::U64));
                }
                if let ExprKind::Range(lo, hi, _) = &i.kind {
                    if lo.as_ref().map(|x| bare(x, name)).unwrap_or(false) || hi.as_ref().map(|x| bare(x, name)).unwrap_or(false) {
                        return Some(Ty::Int(IntTy::U64));
                    }
                }
                self.use_in(name, b).or_else(|| self.use_in(name, i))
            }
            ExprKind::Call(callee, args) => {
                if let Some(ps) = self.param_types(callee) {
                    for (k, a) in args.iter().enumerate() {
                        if bare(&a.expr, name) {
                            if let Some(t) = ps.get(k) {
                                return Some(t.clone());
                            }
                        }
                    }
                }
                if let ExprKind::Field(recv, m) = &callee.kind {
                    if matches!(m.as_str(), "min" | "max" | "clamp" | "pow" | "atan2" | "hypot") {
                        if bare(recv, name) {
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
                if bare(x, name) {
                    return self.ret.concrete();
                }
                self.use_in(name, x)
            }
            ExprKind::Unary(_, x) | ExprKind::Field(x, _) | ExprKind::Move(x) | ExprKind::Attributed(_, x) => self.use_in(name, x),
            ExprKind::Block(b) | ExprKind::Loop(b, _) => self.use_in_block(name, b),
            ExprKind::If(c, t, els) => self
                .use_in(name, c)
                .or_else(|| self.use_in_block(name, t))
                .or_else(|| els.as_ref().and_then(|x| self.use_in(name, x))),
            ExprKind::While(c, b, _) => self.use_in(name, c).or_else(|| self.use_in_block(name, b)),
            ExprKind::For(_, _, it, b, _) => self.use_in(name, it).or_else(|| self.use_in_block(name, b)),
            ExprKind::Match(s, arms) => {
                if let Some(t) = self.use_in(name, s) {
                    return Some(t);
                }
                for a in arms {
                    if let Some(t) = self.use_in(name, &a.body) {
                        return Some(t);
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
                if it.bits() == 64 {
                    self.i64c(bits as i64)
                } else {
                    self.i32c(bits as u32 as i32)
                }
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
        let (item, n) = match prog.lookup(&self.ns, segs) {
            Some(x) => x,
            None => return err(line, format!("unknown name {}", segs.join("."))),
        };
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
                for f in &segs[n..] {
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
            _ => err(line, format!("no field {} on {:?}", f, t)),
        }
    }

    /// Whether `e` names memory that can be written (a variable, or a field or element of one).
    fn is_place(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Ident(n) => self.find(n).is_some(),
            ExprKind::Field(b, _) | ExprKind::Index(b, _) => self.is_place(b),
            ExprKind::Move(x) => self.is_place(x),
            _ => false,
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
                    if let Ty::Struct(_) = bt {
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
                        self.gen(b, None)?;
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

    /// Evaluate an index into an i32 local, checking it against `bound` (a constant length when
    /// non-negative, else -(local)-1 holding the length).
    fn index_value(&mut self, i: &Expr, bound: i64) -> CResult<u32> {
        let it = self.ty(i, Some(&Ty::Int(IntTy::U64)))?;
        let it = if it.is_lit() { Ty::Int(IntTy::U64) } else { it };
        self.gen(i, Some(&it))?;
        let idx = self.local(I32);
        if int_bits(&it) == 64 {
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

    fn gen(&mut self, e: &Expr, want: Option<&Ty>) -> CResult<Ty> {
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
            ExprKind::Unit => Ok(Ty::Unit),
            ExprKind::Ident(n) => match self.find(n) {
                Some(i) => self.read_local(i),
                None => self.gen_path(&[n.clone()], line, want),
            },
            ExprKind::Move(x) => self.gen(x, want),
            ExprKind::Attributed(attrs, x) => {
                let saved = self.wrap;
                for a in attrs {
                    if a.path.last().map(|s| s == "overflow").unwrap_or(false) {
                        self.wrap = attr_string(a).as_deref() == Some("wrap");
                    }
                }
                let r = self.gen(x, want);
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
                        self.gen(b, None)?;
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
                        let (ft, d) = self.mem_of(e, want)?;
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
            ExprKind::StructLit(..) | ExprKind::DotStructLit(..) | ExprKind::Array(_) | ExprKind::Repeat(..) => {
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
                            self.gen(v, Some(&t))?;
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
                            self.gen(v, Some(&ret))?;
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
                self.gen(c, Some(&Ty::Bool))?;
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
                self.gen(x, Some(&from))?;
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
                self.gen(b, None)?;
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
                self.gen(x, Some(&Ty::Int(IntTy::U64)))?;
                self.op(0xa7);
            }
            None => self.i32c(0),
        }
        self.set(a);
        match hi {
            Some(x) => {
                self.gen(x, Some(&Ty::Int(IntTy::U64)))?;
                self.op(0xa7);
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
                let t = self.gen(x, want)?;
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
                        self.op(if vt == I64 { 0x7d } else { 0x6b });
                        self.normalize(&t);
                    }
                    _ => return err(line, format!("cannot negate {:?}", t)),
                }
                Ok(t)
            }
            "!" | "~" => {
                let t = self.gen(x, want)?;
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
        match op {
            "&&" => {
                self.gen(a, Some(&Ty::Bool))?;
                self.open_t(0x04, I32);
                self.gen(b, Some(&Ty::Bool))?;
                self.else_();
                self.i32c(0);
                self.end();
                return Ok(Ty::Bool);
            }
            "||" => {
                self.gen(a, Some(&Ty::Bool))?;
                self.open_t(0x04, I32);
                self.i32c(1);
                self.else_();
                self.gen(b, Some(&Ty::Bool))?;
                self.end();
                return Ok(Ty::Bool);
            }
            "<<" | ">>" => {
                let t = if self.is_literal(a) { want.filter(|t| t.is_int()).cloned().unwrap_or(Ty::Int(IntTy::I64)) } else { settle(self.ty(a, want)?) };
                self.gen(a, Some(&t))?;
                let rt = if self.is_literal(b) { t.clone() } else { settle(self.ty(b, None)?) };
                self.gen(b, Some(&rt))?;
                let (lw, rw) = (int_bits(&t) == 64, int_bits(&rt) == 64);
                if lw && !rw {
                    self.op(0xad);
                } else if !lw && rw {
                    self.op(0xa7);
                }
                let code = match (op, lw, signed(&t)) {
                    ("<<", false, _) => 0x74,
                    (">>", false, true) => 0x75,
                    (">>", false, false) => 0x76,
                    ("<<", true, _) => 0x86,
                    (">>", true, true) => 0x87,
                    _ => 0x88,
                };
                self.op(code);
                if op == "<<" {
                    self.normalize(&t);
                }
                return Ok(t);
            }
            _ => {}
        }
        let ot = self.operand_type(a, b, if is_cmp(op) { None } else { want })?;
        self.gen(a, Some(&ot))?;
        self.gen(b, Some(&ot))?;
        if is_cmp(op) {
            self.compare(op, &ot, line)?;
            return Ok(Ty::Bool);
        }
        self.arith(op, &ot, line)?;
        Ok(ot)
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
                        ("/", false) => if sg { 0x6d } else { 0x6e },
                        ("%", false) => if sg { 0x6f } else { 0x70 },
                        ("&", false) => 0x71,
                        ("|", false) => 0x72,
                        ("^", false) => 0x73,
                        ("+", true) => 0x7c,
                        ("-", true) => 0x7d,
                        ("*", true) => 0x7e,
                        ("/", true) => if sg { 0x7f } else { 0x80 },
                        ("%", true) => if sg { 0x81 } else { 0x82 },
                        ("&", true) => 0x83,
                        ("|", true) => 0x84,
                        ("^", true) => 0x85,
                        _ => return None,
                    })
                };
                let code = plain(op).ok_or_else(|| format!("line {}: operator {} on integers", line, op))?;
                let checked = !self.wrap && matches!(op, "+" | "-" | "*");
                if !checked {
                    self.op(code);
                    if matches!(op, "+" | "-" | "*") {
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
                    ("*", false) => {
                        self.get(a);
                        self.op(0x50);
                        self.op(0x45);
                        self.open_t(0x04, I32);
                        self.get(r);
                        self.get(a);
                        self.op(0x80);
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
                let et = match items.first() {
                    Some(x) => settle(self.ty(x, None)?),
                    None => return err(e.line, "an empty array needs a type"),
                };
                Ok(Ty::Array(Rc::new(et), items.len() as u32))
            }
            ExprKind::Repeat(x, n) => {
                if let Some(t @ Ty::Array(..)) = want {
                    return Ok(t.clone());
                }
                let ns = self.ns.clone();
                let n = self.w.const_u64(&ns, n)?;
                let et = settle(self.ty(x, None)?);
                Ok(Ty::Array(Rc::new(et), n as u32))
            }
            _ => err(e.line, "not an aggregate literal"),
        }
    }

    /// Evaluate `e`, of type `t`, into the memory at `d`, which nothing `e` reads overlaps.
    fn gen_into(&mut self, e: &Expr, t: &Ty, d: Dest) -> CResult<()> {
        if self.w.class(t) != Class::Agg {
            let got = self.gen(e, Some(t))?;
            if got == Ty::Never {
                return Ok(());
            }
            return self.store_to(t, d);
        }
        let line = e.line;
        match &e.kind {
            ExprKind::StructLit(p, fields, base) => {
                let segs = path_of(p).ok_or_else(|| format!("line {}: bad struct literal", line))?;
                match self.w.prog.lookup(&self.ns, &segs) {
                    Some((ItemRef::Struct(s), n)) if n == segs.len() => self.struct_into(s, fields, base.as_deref(), d, line),
                    Some((ItemRef::Enum(en), n)) if n + 1 == segs.len() => self.variant_into(en, &segs[n], VArgs::Named(fields), d, line),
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
                    Ty::Array(et, _) => (**et).clone(),
                    _ => return err(line, "array literal for a non-array"),
                };
                let (s, a) = self.w.size_align(&et)?;
                let stride = align_up(s, a);
                for (i, x) in items.iter().enumerate() {
                    self.gen_into(x, &et, Dest { base: d.base, off: d.off + i as u32 * stride })?;
                }
                Ok(())
            }
            ExprKind::Repeat(x, _) => {
                let (et, n) = match t {
                    Ty::Array(et, n) => ((**et).clone(), *n),
                    _ => return err(line, "array literal for a non-array"),
                };
                let (s, a) = self.w.size_align(&et)?;
                let stride = align_up(s, a);
                if n == 0 {
                    return Ok(());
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
                self.gen_call(callee, args, Some(t), Some(d), line)?;
                Ok(())
            }
            ExprKind::Block(b) => {
                self.gen_block(b, Some(t), Some(d))?;
                Ok(())
            }
            ExprKind::If(c, th, els) => {
                self.gen_if(c, th, els.as_deref(), Some(t), Some(d))?;
                Ok(())
            }
            ExprKind::Match(s, arms) => {
                self.gen_match(s, arms, Some(t), Some(d), line)?;
                Ok(())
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
                let got = self.gen(e, Some(t))?;
                if got == Ty::Never {
                    return Ok(());
                }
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
                                    self.gen(e, Some(&t))?;
                                    result = Ty::Never;
                                } else if et == Ty::Unit && t != Ty::Unit {
                                    // a statement ending a block that has a value
                                    self.gen(e, None)?;
                                    result = Ty::Unit;
                                } else {
                                    self.gen_into(e, &t, d)?;
                                    result = t;
                                }
                            }
                            None => result = self.gen(e, want)?,
                        }
                    } else {
                        let t = self.gen(e, None)?;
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

    fn gen_let(&mut self, pat: &Pat, te: Option<&TypeExpr>, init: Option<&Expr>, els: Option<&Block>, rest: &[Stmt], line: u32) -> CResult<()> {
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
                    match self.infer_from_uses(&n, rest) {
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
                    let got = self.gen(e, Some(&t))?;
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
        if got == want || *got == Ty::Never {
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
                        let got = self.gen(r, Some(&lt))?;
                        self.coerce_top(&got, &lt, line)?;
                        self.write_reg(reg, &lt);
                    } else {
                        self.get(reg);
                        self.compound(bin, &lt, r, line)?;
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
            let got = self.gen(r, Some(&lt))?;
            self.coerce_top(&got, &lt, line)?;
        } else {
            self.load_from(&lt, d)?;
            self.compound(bin, &lt, r, line)?;
        }
        self.store_to(&lt, d)
    }

    /// With the left operand on the stack, apply `op` with `r`.
    fn compound(&mut self, op: &str, t: &Ty, r: &Expr, line: u32) -> CResult<()> {
        if op == "<<" || op == ">>" {
            let rt = if self.is_literal(r) { t.clone() } else { settle(self.ty(r, None)?) };
            self.gen(r, Some(&rt))?;
            let (lw, rw) = (int_bits(t) == 64, int_bits(&rt) == 64);
            if lw && !rw {
                self.op(0xad);
            } else if !lw && rw {
                self.op(0xa7);
            }
            let code = match (op, lw, signed(t)) {
                ("<<", false, _) => 0x74,
                (">>", false, true) => 0x75,
                (">>", false, false) => 0x76,
                ("<<", true, _) => 0x86,
                (">>", true, true) => 0x87,
                _ => 0x88,
            };
            self.op(code);
            if op == "<<" {
                self.normalize(t);
            }
            return Ok(());
        }
        let got = self.gen(r, Some(t))?;
        self.coerce_top(&got, t, line)?;
        self.arith(op, t, line)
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
                let got = self.gen(e, Some(t))?;
                if got != Ty::Never {
                    self.drop_value(&got);
                }
            }
            Res::Reg(r) => {
                let got = self.gen(e, Some(t))?;
                if got != Ty::Never {
                    self.coerce_top(&got, t, e.line)?;
                    self.write_reg(r, t);
                }
            }
            Res::Mem(d) => self.gen_into(e, t, d)?,
        }
        Ok(())
    }

    fn branch_block(&mut self, b: &Rc<Block>, t: &Ty, res: Res) -> CResult<()> {
        let e = Expr::new(ExprKind::Block(b.clone()), 0);
        self.branch(&e, t, res)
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
        self.gen(c, Some(&Ty::Bool))?;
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
        self.gen(c, Some(&Ty::Bool))?;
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
            let t = match te {
                Some(te) => self.w.resolve_type(&ns, te, line)?,
                None => {
                    let lt = self.ty(lo, None)?;
                    let ht = self.ty(hi, None)?;
                    match (lt.concrete(), ht.concrete()) {
                        (Some(t), _) | (None, Some(t)) => t,
                        _ => self.use_in_block(&name, b).filter(|t| t.is_int()).unwrap_or(Ty::Int(IntTy::I64)),
                    }
                }
            };
            let vt = if int_bits(&t) == 64 { I64 } else { I32 };
            let i = self.local(vt);
            let end = self.local(vt);
            let g = self.gen(lo, Some(&t))?;
            self.coerce_top(&g, &t, line)?;
            self.set(i);
            let g = self.gen(hi, Some(&t))?;
            self.coerce_top(&g, &t, line)?;
            self.set(end);
            self.open(0x02);
            let brk = self.depth;
            self.open(0x03);
            let top = self.depth;
            self.get(i);
            self.get(end);
            let cmp = if *incl { ">" } else { ">=" };
            self.compare(cmp, &t, line)?;
            self.br_if(brk);
            self.open(0x02);
            let cont = self.depth;
            let v = self.local(vt);
            self.get(i);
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
                self.get(i);
                self.get(end);
                self.compare("==", &t, line)?;
                self.br_if(brk);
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
                self.gen(it, None)?;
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
                let g = self.gen(e, Some(t))?;
                self.coerce_top(&g, t, e.line)?;
                let r = self.local(vt);
                self.set(r);
                Scrut::Reg(r)
            }
            Class::Slice => {
                self.gen(e, Some(t))?;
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
                        self.gen_path(&[n.clone()], line, Some(t))?;
                        self.compare("==", t, line)?;
                    }
                    _ => self.i32c(1),
                }
            }
            Pat::Lit(e) => {
                self.scrut_load(s, t)?;
                let g = self.gen(e, Some(t))?;
                self.coerce_top(&g, t, line)?;
                self.compare("==", t, line)?;
            }
            Pat::Range(lo, hi, incl) => {
                let mut parts = 0;
                if let Some(lo) = lo {
                    self.scrut_load(s, t)?;
                    self.gen(lo, Some(t))?;
                    self.compare(">=", t, line)?;
                    parts += 1;
                }
                if let Some(hi) = hi {
                    self.scrut_load(s, t)?;
                    self.gen(hi, Some(t))?;
                    self.compare(if *incl { "<=" } else { "<" }, t, line)?;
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
                        self.gen_path(path, line, Some(t))?;
                        self.compare("==", t, line)?;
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
            Pat::Tuple(_) | Pat::Slice(_) => return err(line, "tuple and slice patterns are not supported in wasm"),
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
                self.gen(g, Some(&Ty::Bool))?;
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
