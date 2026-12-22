// Runtime values.
use crate::shared::Rc;
use crate::shared::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;

pub type Sym = u32;

static INTERNER: std::sync::Mutex<Option<HashMap<&'static str, Sym>>> = std::sync::Mutex::new(None);
static SYMS: std::sync::RwLock<Vec<&'static str>> = std::sync::RwLock::new(Vec::new());

/// Symbols are shared by every thread; their text lives for the whole run.
pub fn intern(s: &str) -> Sym {
    let mut m = INTERNER.lock().unwrap_or_else(|e| e.into_inner());
    let m = m.get_or_insert_with(HashMap::new);
    if let Some(&id) = m.get(s) {
        return id;
    }
    let text: &'static str = Box::leak(s.to_string().into_boxed_str());
    let mut syms = SYMS.write().unwrap_or_else(|e| e.into_inner());
    let id = syms.len() as Sym;
    syms.push(text);
    m.insert(text, id);
    id
}

pub fn sym_str(s: Sym) -> &'static str {
    thread_local! {
        /// This thread's copy of the symbol table: symbols are only ever added, so a copy stays
        /// right and needs refreshing only for a symbol newer than it.
        static LOCAL: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    LOCAL.with(|l| {
        if let Some(t) = l.borrow().get(s as usize) {
            return *t;
        }
        let all = SYMS.read().unwrap_or_else(|e| e.into_inner());
        let t = all[s as usize];
        *l.borrow_mut() = all.clone();
        t
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntTy {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    Lit,
}

impl IntTy {
    pub fn from_name(s: &str) -> Option<IntTy> {
        Some(match s {
            "i8" => IntTy::I8,
            "i16" => IntTy::I16,
            "i32" => IntTy::I32,
            "i64" | "isize" => IntTy::I64,
            "u8" => IntTy::U8,
            "u16" => IntTy::U16,
            "u32" => IntTy::U32,
            "u64" | "usize" => IntTy::U64,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            IntTy::I8 => "i8",
            IntTy::I16 => "i16",
            IntTy::I32 => "i32",
            IntTy::I64 => "i64",
            IntTy::U8 => "u8",
            IntTy::U16 => "u16",
            IntTy::U32 => "u32",
            IntTy::U64 => "u64",
            IntTy::Lit => "int",
        }
    }
    pub fn signed(self) -> bool {
        matches!(self, IntTy::I8 | IntTy::I16 | IntTy::I32 | IntTy::I64 | IntTy::Lit)
    }
    pub fn bits(self) -> u32 {
        match self {
            IntTy::I8 | IntTy::U8 => 8,
            IntTy::I16 | IntTy::U16 => 16,
            IntTy::I32 | IntTy::U32 => 32,
            _ => 64,
        }
    }
    pub fn min(self) -> i128 {
        match self {
            IntTy::I8 => i8::MIN as i128,
            IntTy::I16 => i16::MIN as i128,
            IntTy::I32 => i32::MIN as i128,
            IntTy::I64 | IntTy::Lit => i64::MIN as i128,
            _ => 0,
        }
    }
    pub fn max(self) -> i128 {
        match self {
            IntTy::I8 => i8::MAX as i128,
            IntTy::I16 => i16::MAX as i128,
            IntTy::I32 => i32::MAX as i128,
            IntTy::I64 => i64::MAX as i128,
            IntTy::Lit => u64::MAX as i128,
            IntTy::U8 => u8::MAX as i128,
            IntTy::U16 => u16::MAX as i128,
            IntTy::U32 => u32::MAX as i128,
            IntTy::U64 => u64::MAX as i128,
        }
    }
    /// Wrap an i128 into this type's range, returning the canonical stored bits.
    pub fn wrap(self, v: i128) -> u64 {
        match self {
            IntTy::I8 => (v as i8) as i64 as u64,
            IntTy::I16 => (v as i16) as i64 as u64,
            IntTy::I32 => (v as i32) as i64 as u64,
            IntTy::I64 | IntTy::Lit => (v as i64) as u64,
            IntTy::U8 => (v as u8) as u64,
            IntTy::U16 => (v as u16) as u64,
            IntTy::U32 => (v as u32) as u64,
            IntTy::U64 => v as u64,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Obj {
    pub ty: u32, // struct id
    pub fields: Vec<Value>,
}

#[derive(Clone, Debug)]
pub struct EnumObj {
    pub ty: u32,
    pub var: u32,
    pub fields: Vec<Value>,
}

/// Ordered map (insertion order) with hash index.
#[derive(Clone, Debug, Default)]
pub struct MapObj {
    pub keys: Vec<Value>,
    pub vals: Vec<Value>,
    pub index: HashMap<KeyRepr, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyRepr {
    Int(i128),
    Bytes(Vec<u8>),
    Bool(bool),
    Other(String),
}

impl MapObj {
    pub fn get(&self, k: &Value) -> Option<&Value> {
        self.index.get(&k.key_repr()).map(|&i| &self.vals[i])
    }
    pub fn get_mut(&mut self, k: &Value) -> Option<&mut Value> {
        match self.index.get(&k.key_repr()) {
            Some(&i) => Some(&mut self.vals[i]),
            None => None,
        }
    }
    pub fn insert(&mut self, k: Value, v: Value) -> Option<Value> {
        let kr = k.key_repr();
        if let Some(&i) = self.index.get(&kr) {
            return Some(std::mem::replace(&mut self.vals[i], v));
        }
        self.index.insert(kr, self.keys.len());
        self.keys.push(k);
        self.vals.push(v);
        None
    }
    pub fn remove(&mut self, k: &Value) -> Option<Value> {
        let kr = k.key_repr();
        let i = self.index.remove(&kr)?;
        self.keys.remove(i);
        let v = self.vals.remove(i);
        for (_, idx) in self.index.iter_mut() {
            if *idx > i {
                *idx -= 1;
            }
        }
        Some(v)
    }
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    pub fn index_of(&self, k: &Value) -> Option<usize> {
        self.index.get(&k.key_repr()).copied()
    }
}

#[derive(Clone)]
pub struct ClosureVal {
    pub def: Rc<crate::ir::ClosureDef>,
    pub layer: Option<Rc<crate::interp::LayerInst>>,
    pub handlers: crate::interp::Handlers,
    pub fn_id: u32,
    pub params: Vec<Rc<crate::interp::ParamBinding>>,
}

impl std::fmt::Debug for ClosureVal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<closure>")
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Unit,
    Bool(bool),
    Int(u64, IntTy),
    F64(f64),
    F32(f32),
    Str(Rc<Vec<u8>>),
    Bytes(Rc<Vec<u8>>),
    List(Rc<Vec<Value>>),
    Tuple(Rc<Vec<Value>>),
    Map(Rc<MapObj>),
    Struct(Rc<Obj>),
    Enum(Rc<EnumObj>),
    Tag(u32, u32),
    // `.Name` whose enum type is not known yet, with payload.
    Dot(Rc<(Sym, Vec<(Option<Sym>, Value)>)>),
    Closure(Rc<ClosureVal>),
    Layer(Rc<crate::interp::LayerInst>),
    Native(Rc<RefCell<NativeObj>>),
    CStr(Rc<Vec<u8>>),
    // half-open integer range [lo, hi) with element type
    Range(Rc<(i128, i128, IntTy)>),
    Simd(Rc<crate::simd::Simd>),
}

impl Default for Value {
    fn default() -> Self {
        Value::Unit
    }
}

/// Opaque native handles (mutexes, channels, tasks, file handles...).
#[derive(Debug)]
pub enum NativeObj {
    Shared(Value),
    Channel(std::collections::VecDeque<Value>, bool),
    Task(Option<Result<Value, Value>>),
    Other(String, Value),
}

pub const OPTION_ID: u32 = 0;
pub const RESULT_ID: u32 = 1;
pub const ORDERING_ID: u32 = 2;

impl Value {
    pub fn str(s: &str) -> Value {
        Value::Str(Rc::new(s.as_bytes().to_vec()))
    }
    pub fn string(s: String) -> Value {
        Value::Str(Rc::new(s.into_bytes()))
    }
    pub fn bytes_str(b: Vec<u8>) -> Value {
        Value::Str(Rc::new(b))
    }
    pub fn u64(v: u64) -> Value {
        Value::Int(v, IntTy::U64)
    }
    pub fn i64(v: i64) -> Value {
        Value::Int(v as u64, IntTy::I64)
    }
    pub fn u32(v: u32) -> Value {
        Value::Int(v as u64, IntTy::U32)
    }
    pub fn i32(v: i32) -> Value {
        Value::Int(v as i64 as u64, IntTy::I32)
    }
    pub fn u8(v: u8) -> Value {
        Value::Int(v as u64, IntTy::U8)
    }
    pub fn lit(v: i64) -> Value {
        Value::Int(v as u64, IntTy::Lit)
    }
    pub fn int(v: i128, t: IntTy) -> Value {
        Value::Int(t.wrap(v), t)
    }
    pub fn some(v: Value) -> Value {
        Value::Enum(Rc::new(EnumObj { ty: OPTION_ID, var: 0, fields: vec![v] }))
    }
    pub fn none() -> Value {
        Value::Tag(OPTION_ID, 1)
    }
    pub fn opt(v: Option<Value>) -> Value {
        match v {
            Some(v) => Value::some(v),
            None => Value::none(),
        }
    }
    pub fn ordering(o: std::cmp::Ordering) -> Value {
        Value::Tag(
            ORDERING_ID,
            match o {
                std::cmp::Ordering::Less => 0,
                std::cmp::Ordering::Equal => 1,
                std::cmp::Ordering::Greater => 2,
            },
        )
    }
    pub fn list(v: Vec<Value>) -> Value {
        Value::List(Rc::new(v))
    }
    pub fn bytes(v: Vec<u8>) -> Value {
        Value::Bytes(Rc::new(v))
    }

    /// Integer as i128 (respecting signedness), if an integer.
    pub fn as_int(&self) -> Option<i128> {
        match self {
            Value::Int(b, t) => Some(int_val(*b, *t)),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => Some(&s[..]),
            _ => None,
        }
    }
    /// Option view: Some(Some(v)) for .Some, Some(None) for .None, None if not an option.
    pub fn as_option(&self) -> Option<Option<&Value>> {
        match self {
            Value::Enum(e) if e.ty == OPTION_ID => Some(Some(&e.fields[0])),
            Value::Tag(OPTION_ID, 1) => Some(None),
            Value::Dot(d) => {
                let name = sym_str(d.0);
                if &*name == "None" {
                    Some(None)
                } else if &*name == "Some" && d.1.len() == 1 {
                    Some(Some(&d.1[0].1))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn key_repr(&self) -> KeyRepr {
        match self {
            Value::Int(b, t) => KeyRepr::Int(int_val(*b, *t)),
            Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => KeyRepr::Bytes(s.to_vec()),
            Value::Bool(b) => KeyRepr::Bool(*b),
            other => KeyRepr::Other(format!("{:?}", DebugKey(other))),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Value::Unit => "unit",
            Value::Simd(_) => "simd",
            Value::Bool(_) => "bool",
            Value::Int(..) => "int",
            Value::F64(_) => "f64",
            Value::F32(_) => "f32",
            Value::Str(_) => "str",
            Value::Bytes(_) => "bytes",
            Value::List(_) => "list",
            Value::Tuple(_) => "tuple",
            Value::Map(_) => "map",
            Value::Struct(_) => "struct",
            Value::Enum(_) | Value::Tag(..) => "enum",
            Value::Dot(_) => "variant",
            Value::Closure(_) => "closure",
            Value::Layer(_) => "layer",
            Value::Native(_) => "native",
            Value::CStr(_) => "cstr",
            Value::Range(_) => "range",
        }
    }
}

struct DebugKey<'a>(&'a Value);
impl<'a> std::fmt::Debug for DebugKey<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Value::Struct(o) => {
                write!(f, "S{}(", o.ty)?;
                for x in &o.fields {
                    write!(f, "{:?},", DebugKey(x))?;
                }
                write!(f, ")")
            }
            Value::Enum(e) => {
                write!(f, "E{}.{}(", e.ty, e.var)?;
                for x in &e.fields {
                    write!(f, "{:?},", DebugKey(x))?;
                }
                write!(f, ")")
            }
            Value::Tag(a, b) => write!(f, "E{}.{}()", a, b),
            Value::Int(b, t) => write!(f, "{}", int_val(*b, *t)),
            Value::Str(s) | Value::Bytes(s) => write!(f, "{:?}", s),
            Value::List(l) | Value::Tuple(l) => {
                write!(f, "[")?;
                for x in l.iter() {
                    write!(f, "{:?},", DebugKey(x))?;
                }
                write!(f, "]")
            }
            other => write!(f, "{:?}", other),
        }
    }
}

pub fn int_val(bits: u64, t: IntTy) -> i128 {
    if t.signed() { bits as i64 as i128 } else { bits as i128 }
}

/// Format a float the way Rust's `{}` Display does (shortest round-trip, no exponent).
pub fn fmt_f64(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let mut s = String::new();
    let _ = write!(s, "{}", x);
    s
}

/// A fast hash for small integer keys (symbols, type ids): the multiply-rotate hash rustc uses.
/// The maps it serves are keyed by the program, not by input, so they need no flood resistance.
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);

impl FxHasher {
    #[inline]
    fn add(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl std::hash::Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            self.add(u64::from_le_bytes(w));
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64)
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i)
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64)
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

pub type FastMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;
