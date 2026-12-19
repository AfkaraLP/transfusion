// Native standard library functions.
use crate::interp::*;
use crate::program::*;
use crate::shared::Rc;
use crate::value::*;

pub type NativeFn = fn(&mut Interp, &mut Vec<Value>, &[RType]) -> R<Value>;

pub fn call_native(it: &mut Interp, id: u32, args: &mut Vec<Value>, targs: &[RType]) -> R<Value> {
    let f = it.prog.native_fns[id as usize];
    f(it, args, targs)
}

// ---------------- argument helpers ----------------

const UNIT: Value = Value::Unit;
pub fn arg(a: &[Value], i: usize) -> &Value {
    a.get(i).unwrap_or(&UNIT)
}

pub fn bs<'a>(a: &'a [Value], i: usize) -> R<std::borrow::Cow<'a, [u8]>> {
    match arg(a, i) {
        Value::Str(b) | Value::Bytes(b) | Value::CStr(b) => Ok(std::borrow::Cow::Borrowed(&b[..])),
        Value::List(l) => Ok(std::borrow::Cow::Owned(l.iter().map(|x| x.as_int().unwrap_or(0) as u8).collect())),
        Value::Struct(o) if o.fields.len() == 1 => match &o.fields[0] {
            Value::Str(b) | Value::Bytes(b) => Ok(std::borrow::Cow::Borrowed(&b[..])),
            _ => trap(format!("expected bytes for argument {}", i)),
        },
        v => trap(format!("expected str/bytes for argument {}, got {}", i, v.kind_name())),
    }
}

pub fn st(a: &[Value], i: usize) -> R<String> {
    Ok(String::from_utf8_lossy(&bs(a, i)?).into_owned())
}

pub fn int(a: &[Value], i: usize) -> R<i128> {
    match arg(a, i) {
        Value::Int(b, t) => Ok(int_val(*b, *t)),
        Value::F64(f) => Ok(*f as i128),
        Value::Struct(o) if o.fields.len() == 1 => match &o.fields[0] {
            Value::Int(b, t) => Ok(int_val(*b, *t)),
            _ => trap(format!("expected integer for argument {}", i)),
        },
        v => trap(format!("expected integer for argument {}, got {}", i, v.kind_name())),
    }
}

pub fn u(a: &[Value], i: usize) -> R<u64> {
    Ok(int(a, i)? as u64)
}

pub fn fl(a: &[Value], i: usize) -> R<f64> {
    match arg(a, i) {
        Value::F64(f) => Ok(*f),
        Value::F32(f) => Ok(*f as f64),
        Value::Int(b, t) => Ok(int_val(*b, *t) as f64),
        v => trap(format!("expected float for argument {}, got {}", i, v.kind_name())),
    }
}

pub fn bo(a: &[Value], i: usize) -> R<bool> {
    match arg(a, i) {
        Value::Bool(b) => Ok(*b),
        v => trap(format!("expected bool for argument {}, got {}", i, v.kind_name())),
    }
}

pub fn list(a: &[Value], i: usize) -> R<Rc<Vec<Value>>> {
    match arg(a, i) {
        Value::List(l) | Value::Tuple(l) => Ok(l.clone()),
        Value::Bytes(b) | Value::Str(b) => Ok(Rc::new(b.iter().map(|x| Value::u8(*x)).collect())),
        Value::Map(m) => Ok(Rc::new(m.keys.clone())),
        v => trap(format!("expected list for argument {}, got {}", i, v.kind_name())),
    }
}

pub fn strs(a: &[Value], i: usize) -> R<Vec<String>> {
    let l = list(a, i)?;
    Ok(l.iter()
        .map(|v| match v {
            Value::Str(b) | Value::Bytes(b) | Value::CStr(b) => String::from_utf8_lossy(b).into_owned(),
            _ => String::new(),
        })
        .collect())
}

pub fn fail<T>(v: Value) -> R<T> {
    Err(Ctrl::Fail(v))
}

impl Interp {
    pub fn struct_id(&self, name: &str) -> u32 {
        match self.prog.items.get(name) {
            Some(ItemRef::Struct(id)) => *id,
            _ => panic!("missing std struct {}", name),
        }
    }
    pub fn enum_id(&self, name: &str) -> u32 {
        match self.prog.items.get(name) {
            Some(ItemRef::Enum(id)) => *id,
            _ => panic!("missing std enum {}", name),
        }
    }
    pub fn mk_struct(&mut self, name: &str, fields: Vec<(&str, Value)>) -> Value {
        let sid = self.struct_id(name);
        let prog = self.prog.clone();
        let sd = &prog.structs[sid as usize];
        let mut vals = Vec::with_capacity(sd.fields.len());
        for (i, f) in sd.fields.iter().enumerate() {
            let fname = sym_str(f.name);
            match fields.iter().find(|(n, _)| *n == &*fname) {
                Some((_, v)) => {
                    let v = self.coerce(v.clone(), &f.ty).unwrap_or_else(|_| v.clone());
                    vals.push(v)
                }
                None => vals.push(self.field_default(sid, i).unwrap_or(Value::Unit)),
            }
        }
        Value::Struct(Rc::new(Obj { ty: sid, fields: vals }))
    }
    pub fn mk_variant(&mut self, en: &str, var: &str, fields: Vec<Value>) -> Value {
        let eid = self.enum_id(en);
        let vi = *self.prog.enums[eid as usize].var_idx.get(&intern(var)).unwrap_or_else(|| panic!("no variant {}.{}", en, var)) as u32;
        if fields.is_empty() && self.prog.enums[eid as usize].variants[vi as usize].fields.is_empty() {
            Value::Tag(eid, vi)
        } else {
            Value::Enum(Rc::new(EnumObj { ty: eid, var: vi, fields }))
        }
    }
    pub fn variant_name(&self, v: &Value) -> Option<&'static str> {
        match v {
            Value::Tag(t, x) => Some(sym_str(self.prog.enums[*t as usize].variants[*x as usize].name)),
            Value::Enum(e) => Some(sym_str(self.prog.enums[e.ty as usize].variants[e.var as usize].name)),
            Value::Dot(d) => Some(sym_str(d.0)),
            _ => None,
        }
    }
    pub fn sfield(&self, v: &Value, name: &str) -> Value {
        match v {
            Value::Struct(o) => {
                let sd = &self.prog.structs[o.ty as usize];
                match sd.field_idx.get(&intern(name)) {
                    Some(&i) => o.fields[i].clone(),
                    None => Value::Unit,
                }
            }
            Value::Enum(e) => {
                let vd = &self.prog.enums[e.ty as usize].variants[e.var as usize];
                match vd.field_idx.get(&intern(name)) {
                    Some(&i) => e.fields[i].clone(),
                    None => Value::Unit,
                }
            }
            Value::Dot(d) => d.1.iter().find(|x| x.0 == Some(intern(name))).map(|x| x.1.clone()).unwrap_or(Value::Unit),
            _ => Value::Unit,
        }
    }
    pub fn not_found(&mut self) -> Ctrl {
        Ctrl::Fail(self.mk_struct("std.NotFound", vec![]))
    }
    pub fn malformed(&mut self, at: u64) -> Ctrl {
        Ctrl::Fail(self.mk_struct("std.Malformed", vec![("at", Value::u64(at))]))
    }
}

fn targ_is_u8(t: &[RType]) -> bool {
    matches!(t.first(), Some(RType::Int(IntTy::U8)))
}

fn new_seq(t: &[RType]) -> Value {
    if targ_is_u8(t) { Value::bytes(vec![]) } else { Value::list(vec![]) }
}

fn filled(t: &[RType], n: u64, v: Value) -> Value {
    if targ_is_u8(t) || (t.is_empty() && matches!(v, Value::Int(_, IntTy::U8))) {
        Value::bytes(vec![v.as_int().unwrap_or(0) as u8; n as usize])
    } else {
        Value::list(vec![v; n as usize])
    }
}

pub fn utf8_lossy(b: &[u8]) -> Vec<u8> {
    String::from_utf8_lossy(b).into_owned().into_bytes()
}

pub fn ord(o: std::cmp::Ordering) -> Value {
    Value::ordering(o)
}

// ---------------- float formatting ----------------

/// serde_json / ryu style float text.
pub fn fmt_json_f64(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    let a = x.abs();
    if a >= 1e-5 && a < 1e16 {
        let s = format!("{}", x);
        if s.contains('.') { s } else { format!("{}.0", s) }
    } else {
        let s = format!("{:e}", x);
        // rust gives 1e16, 1.5e-10
        let (m, e) = s.split_once('e').unwrap();
        if e.starts_with('-') { format!("{}e{}", m, e) } else { format!("{}e+{}", m, e) }
    }
}

// ---------------- natives table ----------------

macro_rules! nat {
    ($v:ident, $name:expr, |$it:ident, $a:ident, $t:ident| $body:expr) => {
        $v.push(($name, {
            fn f($it: &mut Interp, $a: &mut Vec<Value>, $t: &[RType]) -> R<Value> {
                #[allow(unused_variables)]
                let _ = (&$it, &$a, &$t);
                $body
            }
            f as NativeFn
        }));
    };
}
pub(crate) use nat;

pub fn natives() -> Vec<(&'static str, NativeFn)> {
    let mut v: Vec<(&'static str, NativeFn)> = vec![];
    // constructors
    for n in ["std.Vec.new", "std.buf.new", "std.Set.new_list"] {
        let _ = n;
    }
    nat!(v, "std.Vec.new", |it, a, t| Ok(new_seq(t)));
    nat!(v, "std.buf.new", |it, a, t| Ok(new_seq(t)));
    nat!(v, "std.Vec.with_capacity", |it, a, t| Ok(new_seq(t)));
    nat!(v, "std.Vec.with_capacity_u8", |it, a, t| Ok(Value::bytes(vec![])));
    nat!(v, "std.Vec.filled", |it, a, t| Ok(filled(t, u(a, 0)?, arg(a, 1).clone())));
    nat!(v, "std.buf.filled", |it, a, t| Ok(filled(t, u(a, 0)?, arg(a, 1).clone())));
    nat!(v, "std.buf.one", |it, a, t| Ok(filled(t, 1, arg(a, 0).clone())));
    nat!(v, "std.slice.new", |it, a, t| Ok(filled(t, u(a, 0)?, arg(a, 1).clone())));
    nat!(v, "std.slice.to_vec", |it, a, t| Ok(arg(a, 0).clone()));
    nat!(v, "std.buf.truncate", |it, a, t| {
        let n = u(a, 1)? as usize;
        crate::methods::truncate(&mut a[0], n);
        Ok(Value::Unit)
    });
    nat!(v, "std.buf.reserve", |it, a, t| Ok(Value::Unit));
    nat!(v, "std.buf.copy_within", |it, a, t| {
        let (to, from, n) = (u(a, 1)? as usize, u(a, 2)? as usize, u(a, 3)? as usize);
        crate::methods::copy_within(&mut a[0], to, from, n)
    });
    nat!(v, "std.Map.new", |it, a, t| Ok(Value::Map(Rc::new(MapObj::default()))));
    nat!(v, "std.Set.new", |it, a, t| Ok(Value::Map(Rc::new(MapObj::default()))));
    nat!(v, "std.bytes.Bytes.new", |it, a, t| Ok(Value::bytes(vec![])));
    nat!(v, "std.bytes.Bytes.with_capacity", |it, a, t| Ok(Value::bytes(Vec::with_capacity(u(a, 0)?.min(1 << 24) as usize))));
    nat!(v, "std.bytes.Bytes.zeroed", |it, a, t| Ok(Value::bytes(vec![0; u(a, 0)? as usize])));
    nat!(v, "std.bytes.Bytes.from_vec", |it, a, t| Ok(Value::bytes(bs(a, 0)?.into_owned())));
    nat!(v, "std.bytes.of_str", |it, a, t| Ok(Value::bytes(bs(a, 0)?.into_owned())));
    nat!(v, "std.text.to_bytes", |it, a, t| Ok(Value::bytes(bs(a, 0)?.into_owned())));
    nat!(v, "std.bytes.eq", |it, a, t| Ok(Value::Bool(bs(a, 0)? == bs(a, 1)?)));
    nat!(v, "std.bytes.find", |it, a, t| {
        let d = bs(a, 0)?;
        let (from, to) = (u(a, 1)? as usize, (u(a, 2)? as usize).min(d.len()));
        let n = bs(a, 3)?;
        if n.is_empty() {
            return Ok(Value::u64(from as u64));
        }
        let mut i = from;
        while i + n.len() <= to {
            if &d[i..i + n.len()] == &n[..] {
                return Ok(Value::u64(i as u64));
            }
            i += 1;
        }
        Ok(Value::u64(u(a, 2)?))
    });
    nat!(v, "std.bytes.find_byte", |it, a, t| find_bytes(a, 3));
    nat!(v, "std.bytes.find_byte2", |it, a, t| find_bytes(a, 3));
    nat!(v, "std.bytes.find_byte3", |it, a, t| find_bytes(a, 3));
    nat!(v, "std.text.find_byte_in", |it, a, t| find_bytes(a, 3));
    nat!(v, "std.bytes.mask64", |it, a, t| {
        let d = bs(a, 0)?;
        let at = u(a, 1)? as usize;
        let b = u(a, 2)? as u8;
        let mut m = 0u64;
        for k in 0..64 {
            if at + k < d.len() && d[at + k] == b {
                m |= 1 << k;
            }
        }
        Ok(Value::u64(m))
    });
    nat!(v, "std.bytes.is_ascii", |it, a, t| Ok(Value::Bool(bs(a, 0)?.is_ascii())));
    nat!(v, "std.bytes.is_valid_utf8", |it, a, t| Ok(Value::Bool(std::str::from_utf8(&bs(a, 0)?).is_ok())));
    nat!(v, "std.bytes.to_str_view", |it, a, t| to_str_strict(it, a));
    nat!(v, "std.text.from_utf8_slice", |it, a, t| to_str_strict(it, a));
    nat!(v, "std.text.from_utf8_lossy", |it, a, t| Ok(Value::Str(Rc::new(utf8_lossy(&bs(a, 0)?)))));
    nat!(v, "std.bytes.load_u32_le", |it, a, t| load(a, 4, false).map(|x| Value::u32(x as u32)));
    nat!(v, "std.bytes.load_u64_le", |it, a, t| load(a, 8, false).map(Value::u64));
    nat!(v, "std.bytes.load_u64_be", |it, a, t| load(a, 8, true).map(Value::u64));
    nat!(v, "std.bytes.load_u16_le", |it, a, t| load(a, 2, false).map(|x| Value::Int(x, IntTy::U16)));
    nat!(v, "std.bytes.store_u16_le", |it, a, t| store(a, 2));
    nat!(v, "std.bytes.store_u32_le", |it, a, t| store(a, 4));
    nat!(v, "std.bytes.store_u64_le", |it, a, t| store(a, 8));
    nat!(v, "std.bytes.store_u16_le_slice", |it, a, t| store(a, 2));
    nat!(v, "std.bytes.store_u32_le_slice", |it, a, t| store(a, 4));
    nat!(v, "std.bytes.store_u64_le_slice", |it, a, t| store(a, 8));

    // text
    nat!(v, "std.text.join", |it, a, t| {
        let parts = list(a, 0)?;
        let sep = bs(a, 1)?;
        let mut out = vec![];
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(&sep);
            }
            if let Some(b) = p.as_bytes() {
                out.extend_from_slice(b);
            }
        }
        Ok(Value::Str(Rc::new(out)))
    });
    nat!(v, "std.text.with_capacity", |it, a, t| Ok(Value::Str(Rc::new(Vec::with_capacity(u(a, 0)?.min(1 << 24) as usize)))));
    nat!(v, "std.text.repeat", |it, a, t| Ok(Value::Str(Rc::new(bs(a, 0)?.repeat(u(a, 1)? as usize)))));
    nat!(v, "std.text.Char", |it, a, t| Ok(Value::u32(u(a, 0)? as u32)));
    nat!(v, "std.text.from_scalar", |it, a, t| {
        let c = char::from_u32(u(a, 0)? as u32).unwrap_or('\u{FFFD}');
        Ok(Value::string(c.to_string()))
    });
    nat!(v, "std.text.scalar_len", |it, a, t| {
        let b = u(a, 0)? as u8;
        Ok(Value::u64(utf8_len(b)))
    });
    nat!(v, "std.text.decode_char", |it, a, t| {
        let s = bs(a, 0)?.into_owned();
        let at = u(a, 1)? as usize;
        let (c, l) = decode_utf8(&s, at);
        Ok(it.mk_struct("std.text.Decoded", vec![("c", Value::u32(c)), ("len", Value::u64(l as u64))]))
    });
    nat!(v, "std.text.decimal_len", |it, a, t| Ok(Value::u64(u(a, 0)?.to_string().len() as u64)));
    nat!(v, "std.text.i64_len", |it, a, t| Ok(Value::u64((int(a, 0)? as i64).to_string().len() as u64)));
    nat!(v, "std.text.ascii_lower", |it, a, t| Ok(Value::u8((u(a, 0)? as u8).to_ascii_lowercase())));
    nat!(v, "std.text.ascii_lower_str", |it, a, t| Ok(Value::Str(Rc::new(bs(a, 0)?.to_ascii_lowercase()))));
    nat!(v, "std.text.lower", |it, a, t| Ok(Value::string(st(a, 0)?.to_lowercase())));
    nat!(v, "std.text.upper", |it, a, t| Ok(Value::string(st(a, 0)?.to_uppercase())));
    nat!(v, "std.text.lower_char", |it, a, t| Ok(Value::u32(case_char(u(a, 0)? as u32, false))));
    nat!(v, "std.text.upper_char", |it, a, t| Ok(Value::u32(case_char(u(a, 0)? as u32, true))));
    nat!(v, "std.text.is_ascii_digit", |it, a, t| Ok(Value::Bool((u(a, 0)? as u8).is_ascii_digit() && u(a, 0)? < 128)));
    nat!(v, "std.text.is_ascii_alpha", |it, a, t| Ok(Value::Bool(u(a, 0)? < 128 && (u(a, 0)? as u8).is_ascii_alphabetic())));
    nat!(v, "std.text.is_ascii_alnum", |it, a, t| Ok(Value::Bool(u(a, 0)? < 128 && (u(a, 0)? as u8).is_ascii_alphanumeric())));
    nat!(v, "std.text.is_ascii_lower", |it, a, t| Ok(Value::Bool(u(a, 0)? < 128 && (u(a, 0)? as u8).is_ascii_lowercase())));
    nat!(v, "std.text.cmp", |it, a, t| Ok(ord(bs(a, 0)?.cmp(&bs(a, 1)?))));
    nat!(v, "std.Ord.cmp", |it, a, t| Ok(ord(compare(&it.prog, arg(a, 0), arg(a, 1)).unwrap_or(std::cmp::Ordering::Equal))));
    nat!(v, "std.text.contains", |it, a, t| Ok(Value::Bool(find_sub(&bs(a, 0)?, &bs(a, 1)?, 0).is_some())));
    nat!(v, "std.text.strip_prefix", |it, a, t| {
        let (s, p) = (bs(a, 0)?, bs(a, 1)?);
        if s.starts_with(&p) { Ok(Value::some(Value::Str(Rc::new(s[p.len()..].to_vec())))) } else { Ok(Value::none()) }
    });
    nat!(v, "std.text.strip_suffix", |it, a, t| {
        let (s, p) = (bs(a, 0)?, bs(a, 1)?);
        if s.ends_with(&p) { Ok(Value::some(Value::Str(Rc::new(s[..s.len() - p.len()].to_vec())))) } else { Ok(Value::none()) }
    });
    nat!(v, "std.text.lines", |it, a, t| {
        let s = bs(a, 0)?;
        let mut out = vec![];
        if !s.is_empty() {
            let body = if s.ends_with(b"\n") { &s[..s.len() - 1] } else { &s[..] };
            for l in body.split(|c| *c == b'\n') {
                let l = if l.ends_with(b"\r") { &l[..l.len() - 1] } else { l };
                out.push(Value::Str(Rc::new(l.to_vec())));
            }
        }
        Ok(Value::list(out))
    });
    nat!(v, "std.text.split", |it, a, t| Ok(split(&bs(a, 0)?, &bs(a, 1)?)));
    nat!(v, "std.text.split_whitespace", |it, a, t| Ok(split_ws(&bs(a, 0)?)));
    nat!(v, "std.text.trim", |it, a, t| Ok(Value::Str(Rc::new(trim(&bs(a, 0)?, true, true).to_vec()))));
    nat!(v, "std.text.push", |it, a, t| {
        let x = bs(a, 1)?.into_owned();
        crate::methods::push_bytes(&mut a[0], &x);
        Ok(Value::Unit)
    });
    nat!(v, "std.text.push_u64", |it, a, t| {
        let x = u(a, 1)?.to_string();
        crate::methods::push_bytes(&mut a[0], x.as_bytes());
        Ok(Value::Unit)
    });
    nat!(v, "std.text.push_hex_u64", |it, a, t| {
        let w = u(a, 2)? as usize;
        let x = format!("{:0w$x}", u(a, 1)?, w = w);
        crate::methods::push_bytes(&mut a[0], x.as_bytes());
        Ok(Value::Unit)
    });
    nat!(v, "std.text.push_f64_shortest", |it, a, t| {
        let x = fmt_json_f64(fl(a, 1)?);
        crate::methods::push_bytes(&mut a[0], x.as_bytes());
        Ok(Value::Unit)
    });
    nat!(v, "std.text.parse_u64", |it, a, t| parse_u64(it, &bs(a, 0)?, 10));
    nat!(v, "std.num.parse_u64", |it, a, t| parse_u64(it, &bs(a, 0)?, 10));
    nat!(v, "std.num.parse_u64_radix", |it, a, t| parse_u64(it, &bs(a, 0)?, u(a, 1)? as u32));
    nat!(v, "std.num.parse_f64", |it, a, t| parse_f64(it, &bs(a, 0)?));
    nat!(v, "std.num.parse_f64_bytes", |it, a, t| parse_f64(it, &bs(a, 0)?));
    nat!(v, "std.num.digit_value", |it, a, t| {
        let c = u(a, 0)? as u8;
        Ok(Value::u8(match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'z' => c - b'a' + 10,
            b'A'..=b'Z' => c - b'A' + 10,
            _ => 255,
        }))
    });
    nat!(v, "std.text.from_hex", |it, a, t| {
        let s = bs(a, 0)?;
        match hex_decode(&s) {
            Some(b) => Ok(Value::bytes(b)),
            None => Err(it.malformed(0)),
        }
    });
    nat!(v, "std.text.show", |it, a, t| {
        let s = it.debug_value(arg(a, 0));
        Ok(Value::string(s))
    });
    nat!(v, "std.is_some", |it, a, t| Ok(Value::Bool(matches!(arg(a, 0).as_option(), Some(Some(_))))));
    nat!(v, "std.is_none", |it, a, t| Ok(Value::Bool(matches!(arg(a, 0).as_option(), Some(None)))));

    // numbers
    nat!(v, "std.u64.MAX", |it, a, t| Ok(Value::u64(u64::MAX)));
    nat!(v, "std.u64.MIN", |it, a, t| Ok(Value::u64(0)));
    nat!(v, "std.u32.MAX", |it, a, t| Ok(Value::u32(u32::MAX)));
    nat!(v, "std.u16.MAX", |it, a, t| Ok(Value::Int(u16::MAX as u64, IntTy::U16)));
    nat!(v, "std.u8.MAX", |it, a, t| Ok(Value::u8(255)));
    nat!(v, "std.i64.MAX", |it, a, t| Ok(Value::i64(i64::MAX)));
    nat!(v, "std.i64.MIN", |it, a, t| Ok(Value::i64(i64::MIN)));
    nat!(v, "std.i32.MAX", |it, a, t| Ok(Value::i32(i32::MAX)));
    nat!(v, "std.i32.MIN", |it, a, t| Ok(Value::i32(i32::MIN)));
    nat!(v, "std.u64.saturating_sub", |it, a, t| Ok(Value::u64(u(a, 0)?.saturating_sub(u(a, 1)?))));
    nat!(v, "std.u64.wrapping_add", |it, a, t| Ok(Value::u64(u(a, 0)?.wrapping_add(u(a, 1)?))));
    nat!(v, "std.f64.NAN", |it, a, t| Ok(Value::F64(f64::NAN)));
    nat!(v, "std.f64.INFINITY", |it, a, t| Ok(Value::F64(f64::INFINITY)));
    nat!(v, "std.f64.NEG_INFINITY", |it, a, t| Ok(Value::F64(f64::NEG_INFINITY)));
    nat!(v, "std.f64.PI", |it, a, t| Ok(Value::F64(std::f64::consts::PI)));
    nat!(v, "std.f64.TAU", |it, a, t| Ok(Value::F64(std::f64::consts::TAU)));
    nat!(v, "std.f64.E", |it, a, t| Ok(Value::F64(std::f64::consts::E)));
    nat!(v, "std.f64.EPSILON", |it, a, t| Ok(Value::F64(f64::EPSILON)));
    nat!(v, "std.f64.MAX", |it, a, t| Ok(Value::F64(f64::MAX)));
    nat!(v, "std.f64.MIN_POSITIVE", |it, a, t| Ok(Value::F64(f64::MIN_POSITIVE)));
    nat!(v, "std.f64.from_bits", |it, a, t| Ok(Value::F64(f64::from_bits(u(a, 0)?))));
    nat!(v, "std.f32.from_bits", |it, a, t| Ok(Value::F32(f32::from_bits(u(a, 0)? as u32))));
    for name in [
        "is_nan",
        "is_finite",
        "is_infinite",
        "max",
        "min",
        "floor",
        "ceil",
        "round",
        "trunc",
        "fract",
        "sqrt",
        "cbrt",
        "exp",
        "exp2",
        "ln",
        "log2",
        "log10",
        "pow",
        "sin",
        "cos",
        "tan",
        "asin",
        "acos",
        "atan",
        "atan2",
        "hypot",
        "tanh",
        "sinh",
        "cosh",
        "abs",
        "to_bits",
        "signum",
        "copysign",
        "powi",
        "expm1",
        "ln_1p",
        "asinh",
        "acosh",
        "atanh",
        "mul_add",
    ] {
        let _ = name;
    }
    macro_rules! fstatic {
        ($($n:literal),*) => {
            $(
                nat!(v, concat!("std.f64.", $n), |it, a, t| {
                    let mut recv = Value::F64(fl(a, 0)?);
                    let mut rest: Vec<Value> = a[1..].to_vec();
                    crate::methods::call_method(it, &mut recv, intern($n), &mut rest, 0)
                });
                nat!(v, concat!("std.f32.", $n), |it, a, t| {
                    let mut recv = Value::F32(fl(a, 0)? as f32);
                    let mut rest: Vec<Value> = a[1..].to_vec();
                    crate::methods::call_method(it, &mut recv, intern($n), &mut rest, 0)
                });
            )*
        };
    }
    fstatic!(
        "is_nan",
        "is_finite",
        "is_infinite",
        "max",
        "min",
        "floor",
        "ceil",
        "round",
        "trunc",
        "fract",
        "sqrt",
        "cbrt",
        "exp",
        "exp2",
        "ln",
        "log2",
        "log10",
        "pow",
        "sin",
        "cos",
        "tan",
        "asin",
        "acos",
        "atan",
        "atan2",
        "hypot",
        "tanh",
        "sinh",
        "cosh",
        "abs",
        "to_bits",
        "signum",
        "copysign",
        "powi",
        "expm1",
        "ln_1p",
        "asinh",
        "acosh",
        "atanh",
        "mul_add",
        "log",
        "is_sign_negative"
    );

    // enc / hash / crypto
    nat!(v, "std.enc.hex_str", |it, a, t| Ok(Value::string(hex(&bs(a, 0)?))));
    nat!(v, "std.enc.hex_32", |it, a, t| Ok(Value::string(hex(&bs(a, 0)?))));
    nat!(v, "std.enc.hex_digit_lower", |it, a, t| Ok(Value::u8(b"0123456789abcdef"[(u(a, 0)? & 15) as usize])));
    nat!(v, "std.enc.HEX_VALUES", |it, a, t| {
        let mut tbl = vec![255u8; 256];
        for (i, c) in b"0123456789abcdef".iter().enumerate() {
            tbl[*c as usize] = i as u8;
        }
        for (i, c) in b"ABCDEF".iter().enumerate() {
            tbl[*c as usize] = 10 + i as u8;
        }
        Ok(Value::bytes(tbl))
    });
    nat!(v, "std.enc.hex_decode", |it, a, t| {
        let s = bs(a, 0)?;
        match hex_decode(&s) {
            Some(b) => {
                let n = b.len();
                crate::methods::overwrite_prefix(&mut a[1], &b);
                Ok(Value::u64(n as u64))
            }
            None => Err(it.malformed(0)),
        }
    });
    nat!(v, "std.enc.base64_decode", |it, a, t| {
        let s = bs(a, 0)?.into_owned();
        let mode = it.variant_name(arg(a, 1)).unwrap_or("Standard");
        let url = mode.starts_with("UrlSafe");
        let padded = !mode.ends_with("NoPad");
        match crate::codec::base64_decode_mode(&s, url, padded) {
            Some(b) => {
                let n = b.len();
                crate::methods::push_bytes(&mut a[2], &b);
                Ok(Value::u64(n as u64))
            }
            None => Err(it.malformed(0)),
        }
    });
    nat!(v, "std.enc.base64_encode", |it, a, t| Ok(Value::string(crate::codec::base64_encode(&bs(a, 0)?))));
    nat!(v, "std.hash.crc32", |it, a, t| Ok(Value::u32(crate::codec::crc32(0, &bs(a, 0)?))));
    nat!(v, "std.hash.crc32_from", |it, a, t| Ok(Value::u32(crate::codec::crc32(u(a, 0)? as u32, &bs(a, 1)?))));
    nat!(v, "std.crypto.sha256", |it, a, t| Ok(Value::bytes(crate::codec::sha256(&bs(a, 0)?).to_vec())));
    nat!(v, "std.crypto.sha384", |it, a, t| Ok(Value::bytes(crate::codec::sha512_generic(&bs(a, 0)?, true))));
    nat!(v, "std.crypto.sha512", |it, a, t| Ok(Value::bytes(crate::codec::sha512_generic(&bs(a, 0)?, false))));
    nat!(v, "std.crypto.Sha256.new", |it, a, t| Ok(it.mk_struct("std.crypto.Sha256", vec![])));
    nat!(v, "std.crypto.Sha512.new", |it, a, t| Ok(it.mk_struct("std.crypto.Sha512", vec![])));
    // the streaming hashers keep what they are given and hash it at `finish`
    nat!(v, "std.crypto.Sha256.update", |it, a, t| hasher_update(it, a));
    nat!(v, "std.crypto.Sha512.update", |it, a, t| hasher_update(it, a));
    nat!(v, "std.crypto.Sha256.finish", |it, a, t| Ok(Value::bytes(crate::codec::sha256(&hasher_data(it, arg(a, 0))).to_vec())));
    nat!(v, "std.crypto.Sha512.finish", |it, a, t| Ok(Value::bytes(crate::codec::sha512_generic(&hasher_data(it, arg(a, 0)), false))));
    nat!(v, "std.crypto.Wipe.wipe_in_place", |it, a, t| {
        crate::methods::zero_fill(&mut a[0]);
        Ok(Value::Unit)
    });
    nat!(v, "std.mem.volatile_zero", |it, a, t| {
        crate::methods::zero_fill(&mut a[0]);
        Ok(Value::Unit)
    });
    nat!(v, "std.crypto.ed25519_verify_bytes", |it, a, t| {
        let ok = crate::codec::ed25519_verify(&bs(a, 0)?, &bs(a, 1)?, &bs(a, 2)?);
        Ok(it.mk_variant("std.crypto.Verify", if ok { "Valid" } else { "Invalid" }, vec![]))
    });
    nat!(v, "std.compress.gzip.compress", |it, a, t| Ok(Value::bytes(crate::codec::gzip_compress(&bs(a, 0)?))));
    nat!(v, "std.compress.gzip.decompress", |it, a, t| {
        let d = bs(a, 0)?.into_owned();
        let max = if a.len() > 1 { u(a, 1)? } else { u64::MAX };
        match crate::codec::gunzip_all(&d, max) {
            Ok((out, _)) => Ok(Value::bytes(out)),
            Err(e) => {
                let v = it.mk_variant("std.compress.gzip.GzipError", e, vec![]);
                fail(v)
            }
        }
    });
    nat!(v, "std.compress.gzip.GzipDecoder.with_options", |it, a, t| {
        let max = it.sfield(arg(a, 0), "max_out");
        Ok(it.mk_struct("std.compress.gzip.GzipDecoder", vec![("max_out", max)]))
    });
    nat!(v, "std.compress.gzip.GzipDecoder.new", |it, a, t| Ok(it.mk_struct("std.compress.gzip.GzipDecoder", vec![])));
    nat!(v, "std.compress.gzip.GzipDecoder.push_bounded", |it, a, t| crate::codec::gz_push(it, a, false));
    nat!(v, "std.compress.gzip.GzipDecoder.push", |it, a, t| crate::codec::gz_push(it, a, false));
    nat!(v, "std.compress.gzip.GzipDecoder.finish", |it, a, t| crate::codec::gz_push(it, a, true));
    nat!(v, "std.compress.gzip.GzipDecoder.members", |it, a, t| Ok(it.sfield(arg(a, 0), "members")));
    nat!(v, "std.compress.gzip.GzipDecoder.bytes_out", |it, a, t| Ok(it.sfield(arg(a, 0), "out_total")));
    nat!(v, "std.utf16.utf8_to_utf16", |it, a, t| {
        let s = st(a, 0)?;
        Ok(Value::list(s.encode_utf16().map(|x| Value::Int(x as u64, IntTy::U16)).collect()))
    });
    nat!(v, "std.utf16.utf16_to_utf8_lossy", |it, a, t| {
        let l = list(a, 0)?;
        let w: Vec<u16> = l.iter().map(|x| x.as_int().unwrap_or(0) as u16).collect();
        Ok(Value::string(String::from_utf16_lossy(&w)))
    });
    nat!(v, "std.url.encode_component", |it, a, t| {
        let s = bs(a, 1)?.into_owned();
        let mut out = vec![];
        for c in s {
            if c.is_ascii_alphanumeric() || b"-._~".contains(&c) {
                out.push(c);
            } else {
                out.extend_from_slice(format!("%{:02X}", c).as_bytes());
            }
        }
        crate::methods::push_bytes(&mut a[0], &out);
        Ok(Value::Unit)
    });
    nat!(v, "std.url.decode_segment", |it, a, t| {
        let s = bs(a, 0)?.into_owned();
        let mut out = vec![];
        let mut i = 0;
        while i < s.len() {
            if s[i] == b'%' {
                if i + 2 < s.len() + 0 && i + 2 <= s.len() - 1 + 0 || i + 3 <= s.len() {
                    if let Some(b) = hex_decode(&s[i + 1..(i + 3).min(s.len())]) {
                        if b.len() == 1 {
                            out.push(b[0]);
                            i += 3;
                            continue;
                        }
                    }
                }
                return Err(it.malformed(i as u64));
            }
            out.push(s[i]);
            i += 1;
        }
        if let Err(e) = std::str::from_utf8(&out) {
            return Err(it.malformed(e.valid_up_to() as u64));
        }
        crate::methods::push_bytes(&mut a[1], &out);
        Ok(Value::Unit)
    });

    // Default
    nat!(v, "std.Default.default", |it, a, t| match t.first() {
        Some(rt) => Ok(it.default_value(rt)),
        None => Ok(Value::Unit),
    });

    // json
    crate::json::register(&mut v);
    // system
    crate::sys::register(&mut v);
    crate::simd::register(&mut v);
    crate::net::register(&mut v);
    nat!(v, "cli.parse_as", |it, a, t| cli_parse_as(it, a, t));
    nat!(v, "zip.inflate_raw", |it, a, t| {
        let mut out = vec![];
        match crate::codec::inflate(&bs(a, 0)?, &mut out, u(a, 1)?) {
            Ok(_) if out.len() as u64 <= u(a, 1)? => Ok(Value::bytes(out)),
            Ok(_) => fail(it.mk_variant("zip.Error", "SizeMismatch", vec![])),
            Err("Truncated") => fail(it.mk_variant("zip.Error", "Truncated", vec![])),
            Err(_) => fail(it.mk_variant("zip.Error", "Corrupt", vec![])),
        }
    });
    nat!(v, "tls.hmac", |it, a, t| {
        let alg = match it.variant_name(arg(a, 0)) {
            Some("Sha384") => 384,
            Some("Sha512") => 512,
            _ => 256,
        };
        Ok(Value::bytes(crate::codec::hmac(alg, &bs(a, 1)?, &bs(a, 2)?)))
    });
    nat!(v, "tls.chacha20_block", |it, a, t| {
        let blk = crate::codec::chacha20_block(&bs(a, 0)?, u(a, 1)? as u32, &bs(a, 2)?);
        write_into(&mut a[3], &blk);
        Ok(Value::Unit)
    });
    nat!(v, "tls.poly1305_mac", |it, a, t| {
        let tag = crate::codec::poly1305(&bs(a, 0)?, &bs(a, 1)?);
        write_into(&mut a[2], &tag);
        Ok(Value::Unit)
    });
    nat!(v, "tls.chacha20_poly1305_seal", |it, a, t| {
        let ct = crate::codec::chacha20_poly1305_seal(&bs(a, 0)?, &bs(a, 1)?, &bs(a, 2)?, &bs(a, 3)?);
        append_into(&mut a[4], &ct);
        Ok(Value::Unit)
    });
    nat!(v, "tls.chacha20_poly1305_open", |it, a, t| {
        match crate::codec::chacha20_poly1305_open(&bs(a, 0)?, &bs(a, 1)?, &bs(a, 2)?, &bs(a, 3)?) {
            Some(p) => {
                append_into(&mut a[4], &p);
                Ok(Value::Unit)
            }
            None => fail(it.mk_struct("tls.BadTag", vec![])),
        }
    });
    v
}

impl Interp {
    pub fn default_value(&mut self, t: &RType) -> Value {
        match t {
            RType::Struct(sid) => {
                let n = self.prog.structs[*sid as usize].fields.len();
                let mut fields = vec![];
                for i in 0..n {
                    fields.push(self.field_default(*sid, i).unwrap_or(Value::Unit));
                }
                Value::Struct(Rc::new(Obj { ty: *sid, fields }))
            }
            other => default_for(&self.prog, other),
        }
    }
}

fn find_bytes(a: &[Value], first: usize) -> R<Value> {
    let d = bs(a, 0)?;
    let from = u(a, 1)? as usize;
    let to_raw = u(a, 2)?;
    let to = (to_raw as usize).min(d.len());
    let needles: Vec<u8> = (first..a.len()).map(|i| u(a, i).unwrap_or(0) as u8).collect();
    for i in from..to {
        if needles.contains(&d[i]) {
            return Ok(Value::u64(i as u64));
        }
    }
    Ok(Value::u64(to_raw))
}

fn load(a: &[Value], n: usize, be: bool) -> R<u64> {
    let d = bs(a, 0)?;
    let at = u(a, 1)? as usize;
    if at + n > d.len() {
        return trap(format!("load out of bounds: {}+{} > {}", at, n, d.len()));
    }
    let mut x = 0u64;
    for k in 0..n {
        let b = d[at + k] as u64;
        if be {
            x = (x << 8) | b;
        } else {
            x |= b << (8 * k);
        }
    }
    Ok(x)
}

fn store(a: &mut Vec<Value>, n: usize) -> R<Value> {
    let at = u(a, 1)? as usize;
    let x = u(a, 2)?;
    let bytes: Vec<u8> = (0..n).map(|k| (x >> (8 * k)) as u8).collect();
    crate::methods::write_at(&mut a[0], at, &bytes)?;
    Ok(Value::Unit)
}

fn to_str_strict(it: &mut Interp, a: &[Value]) -> R<Value> {
    let b = bs(a, 0)?;
    match std::str::from_utf8(&b) {
        Ok(_) => Ok(Value::Str(Rc::new(b.into_owned()))),
        Err(e) => Err(it.malformed(e.valid_up_to() as u64)),
    }
}

pub fn utf8_len(b: u8) -> u64 {
    if b < 0x80 {
        1
    } else if b >= 0xF0 && b < 0xF8 {
        4
    } else if b >= 0xE0 && b < 0xF0 {
        3
    } else if b >= 0xC0 && b < 0xE0 {
        2
    } else {
        1
    }
}

pub fn decode_utf8(s: &[u8], at: usize) -> (u32, usize) {
    if at >= s.len() {
        return (0xFFFD, 1);
    }
    let b = s[at];
    let n = utf8_len(b) as usize;
    if n == 1 {
        return (if b < 0x80 { b as u32 } else { 0xFFFD }, 1);
    }
    if at + n > s.len() {
        return (0xFFFD, 1);
    }
    match std::str::from_utf8(&s[at..at + n]) {
        Ok(t) => (t.chars().next().unwrap() as u32, n),
        Err(_) => (0xFFFD, 1),
    }
}

fn case_char(c: u32, upper: bool) -> u32 {
    match char::from_u32(c) {
        Some(ch) => {
            let mut it: Box<dyn Iterator<Item = char>> = if upper { Box::new(ch.to_uppercase()) } else { Box::new(ch.to_lowercase()) };
            let first = it.next().unwrap_or(ch);
            if it.next().is_some() { c } else { first as u32 }
        }
        None => c,
    }
}

pub fn find_sub(h: &[u8], n: &[u8], from: usize) -> Option<usize> {
    if n.is_empty() {
        return if from <= h.len() { Some(from) } else { None };
    }
    if n.len() > h.len() {
        return None;
    }
    let mut i = from;
    while i + n.len() <= h.len() {
        if h[i] == n[0] && &h[i..i + n.len()] == n {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn split(s: &[u8], sep: &[u8]) -> Value {
    let mut out = vec![];
    if sep.is_empty() {
        out.push(Value::Str(Rc::new(s.to_vec())));
        return Value::list(out);
    }
    let mut start = 0;
    while let Some(i) = find_sub(s, sep, start) {
        out.push(Value::Str(Rc::new(s[start..i].to_vec())));
        start = i + sep.len();
    }
    out.push(Value::Str(Rc::new(s[start..].to_vec())));
    Value::list(out)
}

/// At most `n` pieces: the last holds the rest.
pub fn splitn(s: &[u8], sep: &[u8], n: usize) -> Value {
    let mut out = vec![];
    let mut start = 0;
    while out.len() + 1 < n.max(1) && !sep.is_empty() {
        match find_sub(s, sep, start) {
            Some(i) => {
                out.push(Value::Str(Rc::new(s[start..i].to_vec())));
                start = i + sep.len();
            }
            None => break,
        }
    }
    out.push(Value::Str(Rc::new(s[start..].to_vec())));
    Value::list(out)
}

pub fn split_ws(s: &[u8]) -> Value {
    Value::list(s.split(|c| c.is_ascii_whitespace()).filter(|p| !p.is_empty()).map(|p| Value::Str(Rc::new(p.to_vec()))).collect())
}

pub fn trim(s: &[u8], start: bool, end: bool) -> &[u8] {
    let mut a = 0;
    let mut b = s.len();
    if start {
        while a < b && s[a].is_ascii_whitespace() {
            a += 1;
        }
    }
    if end {
        while b > a && s[b - 1].is_ascii_whitespace() {
            b -= 1;
        }
    }
    &s[a..b]
}

pub fn parse_u64(it: &mut Interp, s: &[u8], radix: u32) -> R<Value> {
    let t = match std::str::from_utf8(s) {
        Ok(t) => t,
        Err(_) => return Err(it.malformed(0)),
    };
    if t.is_empty() || t.starts_with('+') || t.starts_with('-') {
        return Err(it.malformed(0));
    }
    match u64::from_str_radix(t, radix) {
        Ok(v) => Ok(Value::u64(v)),
        Err(_) => {
            let at = t.bytes().position(|c| !(c as char).is_digit(radix)).unwrap_or(0);
            Err(it.malformed(at as u64))
        }
    }
}

pub fn parse_f64(it: &mut Interp, s: &[u8]) -> R<Value> {
    let t = match std::str::from_utf8(s) {
        Ok(t) => t,
        Err(_) => return Err(it.malformed(0)),
    };
    let ok_chars = !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit() || b"+-.eE".contains(&c));
    if !ok_chars {
        return Err(it.malformed(0));
    }
    match t.parse::<f64>() {
        Ok(v) => Ok(Value::F64(v)),
        Err(_) => Err(it.malformed(0)),
    }
}

pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{:02x}", x));
    }
    s
}

pub fn hex_decode(s: &[u8]) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = vec![];
    for i in (0..s.len()).step_by(2) {
        let h = (s[i] as char).to_digit(16)?;
        let l = (s[i + 1] as char).to_digit(16)?;
        out.push((h * 16 + l) as u8);
    }
    Some(out)
}

/// `cli.parse_as<T>(program, args)`: fill the fields of struct `T` from a command line. `bool` fields are
/// flags, `Option<str>` fields take a value, `Vec<str>` fields collect values (or every positional word when
/// marked `@cli.Command(positional: true)`).
fn cli_parse_as(it: &mut Interp, a: &mut Vec<Value>, t: &[RType]) -> R<Value> {
    let sid = match t.first() {
        Some(RType::Struct(s)) => *s,
        _ => return trap("cli.parse_as needs a struct type"),
    };
    let prog = it.program();
    let sd = &prog.structs[sid as usize];
    let words = strs(a, 1)?;
    struct F {
        name: String,
        short: String,
        positional: bool,
        last_wins: bool,
        kind: u8, // 0 bool, 1 option, 2 list
    }
    let mut fs = vec![];
    for f in &sd.fields {
        let mut fd = F { name: sym_str(f.name).replace('_', "-"), short: String::new(), positional: false, last_wins: false, kind: 0 };
        fd.kind = match &f.ty {
            RType::Bool => 0,
            RType::Option(_) => 1,
            RType::List(_) => 2,
            _ => 1,
        };
        for at in &f.attrs {
            if at.path.last().map(|s| s == "Command").unwrap_or(false) {
                for (k, e) in &at.args {
                    let k = k.clone().unwrap_or_default();
                    match (&*k, &e.kind) {
                        ("positional", crate::ast::ExprKind::Bool(b)) => fd.positional = *b,
                        ("last_wins", crate::ast::ExprKind::Bool(b)) => fd.last_wins = *b,
                        ("short", crate::ast::ExprKind::Str(segs)) => {
                            for sg in segs {
                                if let crate::ast::StrSeg::Lit(l) = sg {
                                    fd.short.push_str(&String::from_utf8_lossy(l));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        fs.push(fd);
    }
    let mut vals: Vec<Value> = fs
        .iter()
        .map(|f| match f.kind {
            0 => Value::Bool(false),
            1 => Value::none(),
            _ => Value::list(vec![]),
        })
        .collect();
    let mut seen = vec![false; fs.len()];
    let usage = |it: &mut Interp, var: &str, flag: &str, msg: String| -> Ctrl {
        let p = it.mk_variant("cli.Problem", var, vec![Value::string(flag.to_string())]);
        let kind = it.mk_variant("cli.UsageKind", "Error", vec![p]);
        Ctrl::Fail(it.mk_struct("cli.Usage", vec![("kind", kind), ("message", Value::string(msg))]))
    };
    let mut i = 0;
    let mut only_positional = false;
    while i < words.len() {
        let w = words[i].clone();
        i += 1;
        let flag = if only_positional {
            None
        } else if w == "--" {
            only_positional = true;
            continue;
        } else if let Some(n) = w.strip_prefix("--") {
            Some(n.to_string())
        } else if w.len() > 1 && w.starts_with('-') {
            let s = &w[1..];
            match fs.iter().find(|f| f.short == s) {
                Some(f) => Some(f.name.clone()),
                None => return Err(usage(it, "UnknownFlag", &w, format!("unknown flag {}", w))),
            }
        } else {
            None
        };
        match flag {
            None => match fs.iter().position(|f| f.positional) {
                Some(k) => {
                    if let Value::List(l) = &mut vals[k] {
                        Rc::make_mut(l).push(Value::string(w));
                    }
                }
                None => {
                    let p = it.mk_variant("cli.Problem", "Unexpected", vec![Value::string(w.clone())]);
                    let kind = it.mk_variant("cli.UsageKind", "Error", vec![p]);
                    return Err(Ctrl::Fail(
                        it.mk_struct("cli.Usage", vec![("kind", kind), ("message", Value::string(format!("unexpected argument {}", w)))]),
                    ));
                }
            },
            Some(name) => {
                let (name, inline) = match name.split_once('=') {
                    Some((n, v)) => (n.to_string(), Some(v.to_string())),
                    None => (name, None),
                };
                let k = match fs.iter().position(|f| f.name == name && !f.positional) {
                    Some(k) => k,
                    None => return Err(usage(it, "UnknownFlag", &w, format!("unknown flag {}", w))),
                };
                let shown = format!("--{}", name);
                match fs[k].kind {
                    0 => vals[k] = Value::Bool(true),
                    kind => {
                        let v = match inline {
                            Some(v) => v,
                            None => {
                                if i >= words.len() {
                                    return Err(usage(it, "MissingValue", &shown, format!("{} needs a value", shown)));
                                }
                                i += 1;
                                words[i - 1].clone()
                            }
                        };
                        if kind == 1 {
                            if seen[k] && !fs[k].last_wins {
                                return Err(usage(it, "Repeated", &shown, format!("{} given twice", shown)));
                            }
                            vals[k] = Value::some(Value::string(v));
                        } else if let Value::List(l) = &mut vals[k] {
                            Rc::make_mut(l).push(Value::string(v));
                        }
                    }
                }
                seen[k] = true;
            }
        }
    }
    Ok(Value::Struct(Rc::new(Obj { ty: sid, fields: vals })))
}

/// Overwrite the start of a byte buffer.
pub fn write_into(dst: &mut Value, src: &[u8]) {
    match dst {
        Value::Bytes(b) | Value::Str(b) => {
            let b = Rc::make_mut(b);
            let n = src.len().min(b.len());
            b[..n].copy_from_slice(&src[..n]);
        }
        Value::List(l) => {
            let l = Rc::make_mut(l);
            for i in 0..src.len().min(l.len()) {
                l[i] = Value::u8(src[i]);
            }
        }
        _ => {}
    }
}

/// Append to a growable byte buffer.
/// Append the argument's bytes to a streaming hasher's `data`.
fn hasher_update(it: &mut Interp, a: &mut [Value]) -> R<Value> {
    let d = bs(a, 1)?.into_owned();
    let data = intern("data");
    if let Value::Struct(o) = &mut a[0] {
        if let Some(&i) = it.prog.structs[o.ty as usize].field_idx.get(&data) {
            let f = &mut Rc::make_mut(o).fields[i];
            if !matches!(f, Value::Bytes(_)) {
                *f = Value::bytes(hasher_bytes(f));
            }
            append_into(f, &d);
        }
    }
    Ok(Value::Unit)
}

fn hasher_data(it: &Interp, v: &Value) -> Vec<u8> {
    hasher_bytes(&it.sfield(v, "data"))
}

fn hasher_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Bytes(b) | Value::Str(b) => b.to_vec(),
        Value::List(l) => l.iter().map(|x| x.as_int().unwrap_or(0) as u8).collect(),
        _ => vec![],
    }
}

pub fn append_into(dst: &mut Value, src: &[u8]) {
    match dst {
        Value::Bytes(b) | Value::Str(b) => Rc::make_mut(b).extend_from_slice(src),
        Value::List(l) => Rc::make_mut(l).extend(src.iter().map(|x| Value::u8(*x))),
        Value::Unit => *dst = Value::bytes(src.to_vec()),
        _ => {}
    }
}
