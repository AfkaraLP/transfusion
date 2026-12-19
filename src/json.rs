// std.json: typed encode/decode, dynamic values and low-level helpers.
use crate::interp::*;
use crate::program::*;
use crate::shared::Rc;
use crate::stdlib::*;
use crate::value::*;

pub fn push_json_str(out: &mut Vec<u8>, s: &[u8]) {
    out.push(b'"');
    for &c in s {
        match c {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            8 => out.extend_from_slice(b"\\b"),
            12 => out.extend_from_slice(b"\\f"),
            c if c < 0x20 => out.extend_from_slice(format!("\\u{:04x}", c).as_bytes()),
            c => out.push(c),
        }
    }
    out.push(b'"');
}

fn is_empty_val(v: &Value) -> bool {
    match v {
        Value::Str(s) | Value::Bytes(s) => s.is_empty(),
        Value::List(l) => l.is_empty(),
        Value::Map(m) => m.len() == 0,
        Value::Tag(OPTION_ID, 1) => true,
        _ => false,
    }
}

fn attr_flag(attrs: &[crate::ast::Attr], key: &str) -> bool {
    for a in attrs {
        if a.path.last().map(|s| s == "Json").unwrap_or(false) {
            for (k, e) in &a.args {
                if k.as_deref() == Some(key) {
                    if let crate::ast::ExprKind::Bool(b) = &e.kind {
                        return *b;
                    }
                    return true;
                }
            }
        }
    }
    false
}

pub fn encode(it: &Interp, v: &Value, out: &mut Vec<u8>) {
    let prog = &it.prog;
    match v {
        Value::Unit => out.extend_from_slice(b"null"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::Int(b, t) => out.extend_from_slice(int_val(*b, *t).to_string().as_bytes()),
        Value::F64(f) => out.extend_from_slice(fmt_json_f64(*f).as_bytes()),
        Value::F32(f) => out.extend_from_slice(fmt_json_f64(*f as f64).as_bytes()),
        Value::Str(s) | Value::CStr(s) => push_json_str(out, s),
        Value::Bytes(b) => {
            out.push(b'[');
            for (i, x) in b.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(x.to_string().as_bytes());
            }
            out.push(b']');
        }
        Value::List(l) | Value::Tuple(l) => {
            out.push(b'[');
            for (i, x) in l.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                encode(it, x, out);
            }
            out.push(b']');
        }
        Value::Map(m) => {
            out.push(b'{');
            for (i, (k, x)) in m.keys.iter().zip(m.vals.iter()).enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                match k {
                    Value::Str(s) => push_json_str(out, s),
                    other => {
                        let mut t = vec![];
                        display_into(prog, other, &mut t);
                        push_json_str(out, &t);
                    }
                }
                out.push(b':');
                encode(it, x, out);
            }
            out.push(b'}');
        }
        Value::Struct(o) => {
            let sd = &prog.structs[o.ty as usize];
            out.push(b'{');
            let mut first = true;
            for (i, f) in sd.fields.iter().enumerate() {
                let x = &o.fields[i];
                if (attr_flag(&f.attrs, "omit_empty") && is_empty_val(x))
                    || matches!(x, Value::Tag(OPTION_ID, 1)) && attr_flag(&f.attrs, "omit_none")
                {
                    continue;
                }
                if !first {
                    out.push(b',');
                }
                first = false;
                push_json_str(out, sym_str(f.name).as_bytes());
                out.push(b':');
                encode(it, x, out);
            }
            out.push(b'}');
        }
        Value::Tag(t, x) => {
            if *t == OPTION_ID {
                out.extend_from_slice(b"null");
                return;
            }
            if prog.enums[*t as usize].name == "std.json.Value" {
                out.extend_from_slice(b"null");
                return;
            }
            push_json_str(out, sym_str(prog.enums[*t as usize].variants[*x as usize].name).as_bytes())
        }
        Value::Enum(e) => {
            if e.ty == OPTION_ID {
                encode(it, &e.fields[0], out);
                return;
            }
            let ed = &prog.enums[e.ty as usize];
            let vd = &ed.variants[e.var as usize];
            let vname = sym_str(vd.name);
            if ed.name == "std.json.Value" {
                match &*vname {
                    "Bool" | "Str" => encode(it, &e.fields[0], out),
                    "Number" => {
                        let n = &e.fields[0];
                        if let Value::Struct(o) = n {
                            if let Some(b) = o.fields[0].as_bytes() {
                                out.extend_from_slice(b);
                                return;
                            }
                        }
                        encode(it, n, out)
                    }
                    "List" => encode(it, &e.fields[0], out),
                    "Object" => {
                        out.push(b'{');
                        if let (Value::List(ks), Value::List(vs)) = (&e.fields[0], &e.fields[1]) {
                            for (i, (k, x)) in ks.iter().zip(vs.iter()).enumerate() {
                                if i > 0 {
                                    out.push(b',');
                                }
                                encode(it, k, out);
                                out.push(b':');
                                encode(it, x, out);
                            }
                        }
                        out.push(b'}');
                    }
                    _ => out.extend_from_slice(b"null"),
                }
                return;
            }
            out.push(b'{');
            push_json_str(out, vname.as_bytes());
            out.push(b':');
            if vd.tuple && e.fields.len() == 1 {
                encode(it, &e.fields[0], out);
            } else {
                out.push(b'{');
                for (i, f) in vd.fields.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    push_json_str(out, sym_str(f.name).as_bytes());
                    out.push(b':');
                    encode(it, &e.fields[i], out);
                }
                out.push(b'}');
            }
            out.push(b'}');
        }
        Value::Dot(d) => push_json_str(out, sym_str(d.0).as_bytes()),
        _ => out.extend_from_slice(b"null"),
    }
}

// ---------------- parsing ----------------

#[derive(Debug, Clone)]
pub enum J {
    Null,
    Bool(bool),
    Num(String),
    Str(Vec<u8>),
    Arr(Vec<J>),
    Obj(Vec<(Vec<u8>, J)>),
}

pub struct P<'a> {
    pub d: &'a [u8],
    pub i: usize,
}

impl<'a> P<'a> {
    pub fn ws(&mut self) {
        while self.i < self.d.len() && matches!(self.d[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    pub fn value(&mut self, depth: u32) -> Result<J, (usize, String)> {
        if depth > 512 {
            return Err((self.i, "too deep".into()));
        }
        self.ws();
        if self.i >= self.d.len() {
            return Err((self.i, "unexpected end of input".into()));
        }
        match self.d[self.i] {
            b'n' => self.lit(b"null", J::Null),
            b't' => self.lit(b"true", J::Bool(true)),
            b'f' => self.lit(b"false", J::Bool(false)),
            b'"' => Ok(J::Str(self.string()?)),
            b'[' => {
                self.i += 1;
                let mut v = vec![];
                self.ws();
                if self.i < self.d.len() && self.d[self.i] == b']' {
                    self.i += 1;
                    return Ok(J::Arr(v));
                }
                loop {
                    v.push(self.value(depth + 1)?);
                    self.ws();
                    match self.d.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(J::Arr(v));
                        }
                        _ => return Err((self.i, "expected , or ]".into())),
                    }
                }
            }
            b'{' => {
                self.i += 1;
                let mut v = vec![];
                self.ws();
                if self.i < self.d.len() && self.d[self.i] == b'}' {
                    self.i += 1;
                    return Ok(J::Obj(v));
                }
                loop {
                    self.ws();
                    if self.d.get(self.i) != Some(&b'"') {
                        return Err((self.i, "expected string key".into()));
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.d.get(self.i) != Some(&b':') {
                        return Err((self.i, "expected :".into()));
                    }
                    self.i += 1;
                    let x = self.value(depth + 1)?;
                    v.push((k, x));
                    self.ws();
                    match self.d.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(J::Obj(v));
                        }
                        _ => return Err((self.i, "expected , or }".into())),
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let st = self.i;
                if self.d[self.i] == b'-' {
                    self.i += 1;
                }
                let ds = self.i;
                while self.i < self.d.len() && self.d[self.i].is_ascii_digit() {
                    self.i += 1;
                }
                if self.i == ds {
                    return Err((self.i, "invalid number".into()));
                }
                if self.d[ds] == b'0' && self.i - ds > 1 {
                    return Err((ds, "invalid number".into()));
                }
                if self.i < self.d.len() && self.d[self.i] == b'.' {
                    self.i += 1;
                    let fs = self.i;
                    while self.i < self.d.len() && self.d[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                    if fs == self.i {
                        return Err((self.i, "invalid number".into()));
                    }
                }
                if self.i < self.d.len() && (self.d[self.i] == b'e' || self.d[self.i] == b'E') {
                    self.i += 1;
                    if self.i < self.d.len() && (self.d[self.i] == b'+' || self.d[self.i] == b'-') {
                        self.i += 1;
                    }
                    let es = self.i;
                    while self.i < self.d.len() && self.d[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                    if es == self.i {
                        return Err((self.i, "invalid number".into()));
                    }
                }
                Ok(J::Num(String::from_utf8_lossy(&self.d[st..self.i]).into_owned()))
            }
            _ => Err((self.i, "unexpected character".into())),
        }
    }
    fn lit(&mut self, w: &[u8], j: J) -> Result<J, (usize, String)> {
        if self.d[self.i..].starts_with(w) {
            self.i += w.len();
            Ok(j)
        } else {
            Err((self.i, "invalid literal".into()))
        }
    }
    pub fn string(&mut self) -> Result<Vec<u8>, (usize, String)> {
        self.i += 1;
        let mut out = vec![];
        loop {
            if self.i >= self.d.len() {
                return Err((self.i, "unterminated string".into()));
            }
            let c = self.d[self.i];
            self.i += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let e = *self.d.get(self.i).ok_or((self.i, "bad escape".to_string()))?;
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) {
                                if self.d[self.i..].starts_with(b"\\u") {
                                    let save = self.i;
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                    } else {
                                        self.i = save;
                                        cp = 0xFFFD;
                                    }
                                } else {
                                    cp = 0xFFFD;
                                }
                            } else if (0xDC00..0xE000).contains(&cp) {
                                cp = 0xFFFD;
                            }
                            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                            let mut b = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                        }
                        _ => return Err((self.i - 1, "bad escape".into())),
                    }
                }
                c if c < 0x20 => return Err((self.i - 1, "control character in string".into())),
                c => out.push(c),
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, (usize, String)> {
        if self.i + 4 > self.d.len() {
            return Err((self.i, "bad unicode escape".into()));
        }
        if !self.d[self.i..self.i + 4].iter().all(|c| c.is_ascii_hexdigit()) {
            return Err((self.i, "bad unicode escape".into()));
        }
        let s = std::str::from_utf8(&self.d[self.i..self.i + 4]).map_err(|_| (self.i, "bad unicode escape".to_string()))?;
        let v = u32::from_str_radix(s, 16).map_err(|_| (self.i, "bad unicode escape".to_string()))?;
        self.i += 4;
        Ok(v)
    }
}

pub fn parse_all(d: &[u8]) -> Result<J, (usize, String)> {
    let mut p = P { d, i: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.i != d.len() {
        return Err((p.i, "trailing characters".into()));
    }
    Ok(v)
}

fn bad(it: &mut Interp, at: usize, field: &str, msg: &str) -> Ctrl {
    Ctrl::Fail(
        it.mk_struct("std.json.Bad", vec![("at", Value::u64(at as u64)), ("field", Value::str(field)), ("message", Value::str(msg))]),
    )
}

pub fn j_to_dynamic(it: &mut Interp, j: &J) -> Value {
    match j {
        J::Null => it.mk_variant("std.json.Value", "Null", vec![]),
        J::Bool(b) => it.mk_variant("std.json.Value", "Bool", vec![Value::Bool(*b)]),
        J::Num(s) => {
            let n = it.mk_struct("std.json.Number", vec![("text", Value::str(s))]);
            it.mk_variant("std.json.Value", "Number", vec![n])
        }
        J::Str(s) => it.mk_variant("std.json.Value", "Str", vec![Value::Str(Rc::new(s.clone()))]),
        J::Arr(a) => {
            let items: Vec<Value> = a.iter().map(|x| j_to_dynamic(it, x)).collect();
            it.mk_variant("std.json.Value", "List", vec![Value::list(items)])
        }
        J::Obj(o) => {
            let keys: Vec<Value> = o.iter().map(|(k, _)| Value::Str(Rc::new(k.clone()))).collect();
            let vals: Vec<Value> = o.iter().map(|(_, x)| j_to_dynamic(it, x)).collect();
            it.mk_variant("std.json.Value", "Object", vec![Value::list(keys), Value::list(vals)])
        }
    }
}

fn j_untyped(it: &mut Interp, j: &J) -> Value {
    match j {
        J::Null => Value::none(),
        J::Bool(b) => Value::Bool(*b),
        J::Num(s) => match s.parse::<i64>() {
            Ok(v) => Value::lit(v),
            Err(_) => Value::F64(s.parse().unwrap_or(0.0)),
        },
        J::Str(s) => Value::Str(Rc::new(s.clone())),
        J::Arr(a) => Value::list(a.iter().map(|x| j_untyped(it, x)).collect()),
        J::Obj(o) => {
            let mut m = MapObj::default();
            for (k, x) in o {
                let v = j_untyped(it, x);
                m.insert(Value::Str(Rc::new(k.clone())), v);
            }
            Value::Map(Rc::new(m))
        }
    }
}

pub fn decode_typed(it: &mut Interp, j: &J, t: &RType, field: &str) -> R<Value> {
    let mismatch = |it: &mut Interp, what: &str| -> Ctrl { bad(it, 0, field, &format!("expected {}", what)) };
    match t {
        RType::Any => Ok(j_untyped(it, j)),
        RType::Bool => match j {
            J::Bool(b) => Ok(Value::Bool(*b)),
            _ => Err(mismatch(it, "bool")),
        },
        RType::Int(ty) => match j {
            J::Num(s) => match s.parse::<i128>() {
                Ok(v) if v >= ty.min() && v <= ty.max() => Ok(Value::Int(ty.wrap(v), *ty)),
                _ => Err(mismatch(it, ty.name())),
            },
            _ => Err(mismatch(it, ty.name())),
        },
        RType::F64 | RType::F32 => match j {
            J::Num(s) => {
                let f: f64 = s.parse().unwrap_or(0.0);
                Ok(if *t == RType::F32 { Value::F32(f as f32) } else { Value::F64(f) })
            }
            _ => Err(mismatch(it, "number")),
        },
        RType::Str | RType::CStr => match j {
            J::Str(s) => Ok(Value::Str(Rc::new(s.clone()))),
            _ => Err(mismatch(it, "string")),
        },
        RType::Bytes => match j {
            J::Arr(a) => {
                let mut out = vec![];
                for x in a {
                    match x {
                        J::Num(s) => out.push(s.parse::<u8>().map_err(|_| mismatch(it, "u8"))?),
                        _ => return Err(mismatch(it, "u8")),
                    }
                }
                Ok(Value::bytes(out))
            }
            J::Str(s) => Ok(Value::bytes(s.clone())),
            _ => Err(mismatch(it, "array")),
        },
        RType::List(inner) => match j {
            J::Arr(a) => {
                let mut out = vec![];
                for x in a {
                    out.push(decode_typed(it, x, inner, field)?);
                }
                Ok(Value::list(out))
            }
            _ => Err(mismatch(it, "array")),
        },
        RType::Map(_, vt) => match j {
            J::Obj(o) => {
                let mut m = MapObj::default();
                for (k, x) in o {
                    let v = decode_typed(it, x, vt, field)?;
                    m.insert(Value::Str(Rc::new(k.clone())), v);
                }
                Ok(Value::Map(Rc::new(m)))
            }
            _ => Err(mismatch(it, "object")),
        },
        RType::Option(inner) => match j {
            J::Null => Ok(Value::none()),
            other => Ok(Value::some(decode_typed(it, other, inner, field)?)),
        },
        RType::Tuple(ts) => match j {
            J::Arr(a) if a.len() == ts.len() => {
                let mut out = vec![];
                for (x, t) in a.iter().zip(ts.iter()) {
                    out.push(decode_typed(it, x, t, field)?);
                }
                Ok(Value::Tuple(Rc::new(out)))
            }
            _ => Err(mismatch(it, "array")),
        },
        RType::Struct(sid) => {
            let prog = it.prog.clone();
            let sd = &prog.structs[*sid as usize];
            if sd.name == "std.json.Number" {
                if let J::Num(s) = j {
                    return Ok(it.mk_struct("std.json.Number", vec![("text", Value::str(s))]));
                }
            }
            let o = match j {
                J::Obj(o) => o,
                _ => return Err(mismatch(it, "object")),
            };
            let mut fields = vec![];
            for (i, f) in sd.fields.iter().enumerate() {
                let fname = sym_str(f.name);
                match o.iter().rev().find(|(k, _)| k == fname.as_bytes()) {
                    Some((_, x)) => {
                        if matches!(x, J::Null) && f.default.is_some() && !matches!(f.ty, RType::Option(_)) {
                            fields.push(it.field_default(*sid, i)?);
                        } else {
                            fields.push(decode_typed(it, x, &f.ty, &fname)?);
                        }
                    }
                    None => {
                        if f.default.is_some() || matches!(f.ty, RType::Option(_)) {
                            fields.push(it.field_default(*sid, i)?);
                        } else {
                            return Err(bad(it, 0, &fname, &format!("missing field `{}`", fname)));
                        }
                    }
                }
            }
            Ok(Value::Struct(Rc::new(Obj { ty: *sid, fields })))
        }
        RType::Enum(en) => {
            let prog = it.prog.clone();
            let ed = &prog.enums[*en as usize];
            if ed.name == "std.json.Value" {
                return Ok(j_to_dynamic(it, j));
            }
            match j {
                J::Str(s) => {
                    let name = String::from_utf8_lossy(s);
                    match ed.var_idx.get(&intern(&name)) {
                        Some(&vi) if ed.variants[vi].fields.is_empty() => Ok(Value::Tag(*en, vi as u32)),
                        _ => Err(bad(it, 0, field, &format!("unknown variant `{}`", name))),
                    }
                }
                J::Obj(o) if o.len() == 1 => {
                    let name = String::from_utf8_lossy(&o[0].0).into_owned();
                    match ed.var_idx.get(&intern(&name)) {
                        Some(&vi) => {
                            let vd = &ed.variants[vi];
                            let mut fields = vec![];
                            if vd.tuple && vd.fields.len() == 1 {
                                fields.push(decode_typed(it, &o[0].1, &vd.fields[0].ty, field)?);
                            } else if let J::Obj(inner) = &o[0].1 {
                                for f in &vd.fields {
                                    let fname = sym_str(f.name);
                                    match inner.iter().find(|(k, _)| k == fname.as_bytes()) {
                                        Some((_, x)) => fields.push(decode_typed(it, x, &f.ty, &fname)?),
                                        None => fields.push(default_for(&prog, &f.ty)),
                                    }
                                }
                            }
                            Ok(Value::Enum(Rc::new(EnumObj { ty: *en, var: vi as u32, fields })))
                        }
                        None => Err(bad(it, 0, field, "unknown variant")),
                    }
                }
                _ => Err(mismatch(it, "enum")),
            }
        }
        _ => Ok(j_untyped(it, j)),
    }
}

fn pretty(j: &J, ind: usize, out: &mut Vec<u8>) {
    match j {
        J::Null => out.extend_from_slice(b"null"),
        J::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        J::Num(s) => out.extend_from_slice(s.as_bytes()),
        J::Str(s) => push_json_str(out, s),
        J::Arr(a) => {
            if a.is_empty() {
                out.extend_from_slice(b"[]");
                return;
            }
            out.extend_from_slice(b"[\n");
            for (i, x) in a.iter().enumerate() {
                out.extend(std::iter::repeat(b' ').take(ind + 2));
                pretty(x, ind + 2, out);
                if i + 1 < a.len() {
                    out.push(b',');
                }
                out.push(b'\n');
            }
            out.extend(std::iter::repeat(b' ').take(ind));
            out.push(b']');
        }
        J::Obj(o) => {
            if o.is_empty() {
                out.extend_from_slice(b"{}");
                return;
            }
            out.extend_from_slice(b"{\n");
            for (i, (k, x)) in o.iter().enumerate() {
                out.extend(std::iter::repeat(b' ').take(ind + 2));
                push_json_str(out, k);
                out.extend_from_slice(b": ");
                pretty(x, ind + 2, out);
                if i + 1 < o.len() {
                    out.push(b',');
                }
                out.push(b'\n');
            }
            out.extend(std::iter::repeat(b' ').take(ind));
            out.push(b'}');
        }
    }
}

fn dyn_lookup(it: &mut Interp, v: &Value, key: &[u8]) -> Option<Value> {
    if let Value::Enum(e) = v {
        if let (Value::List(ks), Value::List(vs)) = (e.fields.get(0)?, e.fields.get(1)?) {
            for (k, x) in ks.iter().zip(vs.iter()).rev() {
                if k.as_bytes() == Some(key) {
                    return Some(x.clone());
                }
            }
        }
    }
    let _ = it;
    None
}

pub fn register(v: &mut Vec<(&'static str, NativeFn)>) {
    nat!(v, "std.json.encode", |it, a, t| {
        let mut out = vec![];
        encode(it, arg(a, 0), &mut out);
        Ok(Value::Str(Rc::new(out)))
    });
    nat!(v, "std.json.decode", |it, a, t| {
        let d = bs(a, 0)?.into_owned();
        let j = match parse_all(&d) {
            Ok(j) => j,
            Err((at, msg)) => return Err(bad(it, at, "", &msg)),
        };
        let ty = t.first().cloned().unwrap_or(RType::Any);
        decode_typed(it, &j, &ty, "")
    });
    nat!(v, "std.json.decode_bytes", |it, a, t| {
        let d = bs(a, 0)?.into_owned();
        let j = match parse_all(&d) {
            Ok(j) => j,
            Err((at, msg)) => return Err(bad(it, at, "", &msg)),
        };
        let ty = t.first().cloned().unwrap_or(RType::Any);
        decode_typed(it, &j, &ty, "")
    });
    nat!(v, "std.json.parse", |it, a, t| {
        let d = bs(a, 0)?.into_owned();
        match parse_all(&d) {
            Ok(j) => Ok(j_to_dynamic(it, &j)),
            Err((at, msg)) => Err(bad(it, at, "", &msg)),
        }
    });
    nat!(v, "std.json.format_pretty", |it, a, t| {
        let d = bs(a, 0)?.into_owned();
        match parse_all(&d) {
            Ok(j) => {
                let mut out = vec![];
                pretty(&j, 0, &mut out);
                Ok(Value::Str(Rc::new(out)))
            }
            Err((at, msg)) => Err(bad(it, at, "", &msg)),
        }
    });
    nat!(v, "std.json.skip_ws", |it, a, t| {
        let d = bs(a, 0)?;
        let mut i = u(a, 1)? as usize;
        while i < d.len() && matches!(d[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        Ok(Value::u64(i as u64))
    });
    nat!(v, "std.json.find_escape", |it, a, t| {
        let d = bs(a, 0)?;
        let mut i = u(a, 1)? as usize;
        while i < d.len() && d[i] != b'\\' && d[i] != b'"' && d[i] >= 0x20 {
            i += 1;
        }
        Ok(Value::u64(i as u64))
    });
    nat!(v, "std.json.get_str", |it, a, t| {
        let d = bs(a, 0)?.into_owned();
        let at = u(a, 1)? as usize;
        let mut p = P { d: &d, i: at };
        if d.get(at) != Some(&b'"') {
            return Err(bad(it, at, "", "expected string"));
        }
        match p.string() {
            Ok(s) => {
                a[1] = Value::u64(p.i as u64);
                Ok(Value::Str(Rc::new(s)))
            }
            Err((at, msg)) => Err(bad(it, at, "", &msg)),
        }
    });
    nat!(v, "std.json.skip_value", |it, a, t| {
        let d = bs(a, 0)?.into_owned();
        let at = u(a, 1)? as usize;
        let mut p = P { d: &d, i: at };
        match p.value(0) {
            Ok(_) => {
                a[1] = Value::u64(p.i as u64);
                Ok(Value::Unit)
            }
            Err((at, msg)) => Err(bad(it, at, "", &msg)),
        }
    });
    nat!(v, "std.json.push_str", |it, a, t| {
        let s = bs(a, 1)?.into_owned();
        let mut out = vec![];
        push_json_str(&mut out, &s);
        crate::methods::push_bytes(&mut a[0], &out);
        Ok(Value::Unit)
    });
    nat!(v, "std.json.put_f64", |it, a, t| {
        let txt = fmt_json_f64(fl(a, 2)?);
        let at = u(a, 1)? as usize;
        crate::methods::write_at(&mut a[0], at, txt.as_bytes())?;
        a[1] = Value::u64((at + txt.len()) as u64);
        Ok(Value::Unit)
    });
    nat!(v, "std.json.object", |it, a, t| Ok(it.mk_struct("std.json.ObjectBuilder", vec![])));
    nat!(v, "std.json.ObjectBuilder.add", |it, a, t| {
        let k = arg(a, 1).clone();
        let x = arg(a, 2).clone();
        if let Value::Struct(o) = &mut a[0] {
            let o = Rc::make_mut(o);
            if let Value::List(l) = &mut o.fields[0] {
                Rc::make_mut(l).push(k);
            }
            if let Value::List(l) = &mut o.fields[1] {
                Rc::make_mut(l).push(x);
            }
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.json.ObjectBuilder.finish", |it, a, t| {
        let (k, x) = match arg(a, 0) {
            Value::Struct(o) => (o.fields[0].clone(), o.fields[1].clone()),
            _ => (Value::list(vec![]), Value::list(vec![])),
        };
        Ok(it.mk_variant("std.json.Value", "Object", vec![k, x]))
    });
    nat!(v, "std.json.Value.get", |it, a, t| {
        let key = bs(a, 1)?.into_owned();
        let v = arg(a, 0).clone();
        match dyn_lookup(it, &v, &key) {
            Some(x) => Ok(x),
            None => Err(it.not_found()),
        }
    });
    nat!(v, "std.json.Value.at", |it, a, t| {
        let i = u(a, 1)? as usize;
        if let Value::Enum(e) = arg(a, 0) {
            if let Some(Value::List(l)) = e.fields.first() {
                if let Some(x) = l.get(i) {
                    return Ok(x.clone());
                }
            }
        }
        Err(it.not_found())
    });
    nat!(v, "std.json.Value.text", |it, a, t| {
        let mut out = vec![];
        encode(it, arg(a, 0), &mut out);
        Ok(Value::Str(Rc::new(out)))
    });
}
