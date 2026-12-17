// Built-in methods on str, Vec, Bytes, Map, Option, Result, numbers and native handles.
use crate::interp::*;
use crate::stdlib::*;
use crate::value::*;
use std::cmp::Ordering;
use std::rc::Rc;

pub fn push_bytes(v: &mut Value, b: &[u8]) {
    match v {
        Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => Rc::make_mut(s).extend_from_slice(b),
        Value::List(l) => {
            let l = Rc::make_mut(l);
            for x in b {
                l.push(Value::u8(*x));
            }
        }
        Value::Unit => *v = Value::Str(Rc::new(b.to_vec())),
        _ => {}
    }
}

pub fn truncate(v: &mut Value, n: usize) {
    match v {
        Value::Str(s) | Value::Bytes(s) => Rc::make_mut(s).truncate(n),
        Value::List(l) => Rc::make_mut(l).truncate(n),
        _ => {}
    }
}

pub fn zero_fill(v: &mut Value) {
    match v {
        Value::Str(s) | Value::Bytes(s) => Rc::make_mut(s).iter_mut().for_each(|x| *x = 0),
        Value::List(l) => Rc::make_mut(l).iter_mut().for_each(|x| {
            if let Value::Int(_, t) = x {
                *x = Value::Int(0, *t)
            }
        }),
        _ => {}
    }
}

pub fn overwrite_prefix(v: &mut Value, b: &[u8]) {
    let _ = write_at(v, 0, b);
}

pub fn write_at(v: &mut Value, at: usize, b: &[u8]) -> R<()> {
    match v {
        Value::Str(s) | Value::Bytes(s) => {
            let s = Rc::make_mut(s);
            if at + b.len() > s.len() {
                return trap(format!("store out of bounds: {}+{} > {}", at, b.len(), s.len()));
            }
            s[at..at + b.len()].copy_from_slice(b);
            Ok(())
        }
        Value::List(l) => {
            let l = Rc::make_mut(l);
            if at + b.len() > l.len() {
                return trap("store out of bounds");
            }
            for (k, x) in b.iter().enumerate() {
                l[at + k] = Value::u8(*x);
            }
            Ok(())
        }
        _ => trap("store into non-bytes"),
    }
}

pub fn copy_within(v: &mut Value, to: usize, from: usize, n: usize) -> R<Value> {
    match v {
        Value::Str(s) | Value::Bytes(s) => {
            let s = Rc::make_mut(s);
            if from + n > s.len() || to + n > s.len() {
                return trap("copy_within out of bounds");
            }
            s.copy_within(from..from + n, to);
        }
        Value::List(l) => {
            let l = Rc::make_mut(l);
            if from + n > l.len() || to + n > l.len() {
                return trap("copy_within out of bounds");
            }
            let tmp: Vec<Value> = l[from..from + n].to_vec();
            for (k, x) in tmp.into_iter().enumerate() {
                l[to + k] = x;
            }
        }
        _ => return trap("copy_within on non-sequence"),
    }
    Ok(Value::Unit)
}

fn seq_len(v: &Value) -> Option<usize> {
    match v {
        Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => Some(s.len()),
        Value::List(l) | Value::Tuple(l) => Some(l.len()),
        Value::Map(m) => Some(m.len()),
        _ => None,
    }
}

fn idx(a: &[Value], i: usize, len: usize) -> R<usize> {
    let x = int(a, i)?;
    if x < 0 || x as usize >= len {
        return trap(format!("index out of bounds: the len is {} but the index is {}", len, x));
    }
    Ok(x as usize)
}

fn range_check(a: usize, b: usize, len: usize) -> R<()> {
    if a > b || b > len {
        return trap(format!("range {}..{} out of bounds for length {}", a, b, len));
    }
    Ok(())
}

pub fn builtin_field(it: &mut Interp, v: &Value, f: Sym) -> R<Value> {
    let n = sym_str(f);
    match (v, &*n) {
        (Value::Map(m), "len") => Ok(Value::u64(m.len() as u64)),
        (Value::Native(_), _) => trap(format!("no field {} on native handle", n)),
        _ => trap(format!("no field {} on {}", n, describe(&it.prog, v))),
    }
}

pub fn conv_int(it: &Interp, v: i128, t: IntTy) -> R<Value> {
    if v < t.min() || v > t.max() {
        if it.wrap {
            return Ok(Value::Int(t.wrap(v), t));
        }
        return trap(format!("integer conversion overflow: {} does not fit {}", v, t.name()));
    }
    Ok(Value::Int(t.wrap(v), t))
}

fn float_to_int(f: f64, t: IntTy) -> Value {
    let v: i128 = if f.is_nan() {
        0
    } else {
        let tr = f.trunc();
        if tr <= t.min() as f64 {
            t.min()
        } else if tr >= t.max() as f64 {
            t.max()
        } else {
            tr as i128
        }
    };
    Value::Int(t.wrap(v), t)
}

pub fn call_method(it: &mut Interp, recv: &mut Value, m: Sym, a: &mut Vec<Value>, line: u32) -> R<Value> {
    let name = sym_str(m);
    let name: &str = &name;
    // universal
    match name {
        "clone" | "borrow" | "view" | "copy" | "to_owned" => return Ok(recv.clone()),
        "eq" if a.len() == 1 => return Ok(Value::Bool(values_eq(&it.prog, recv, &a[0]))),
        "ne" if a.len() == 1 => return Ok(Value::Bool(!values_eq(&it.prog, recv, &a[0]))),
        "cmp" if a.len() == 1 => {
            return Ok(ord(compare(&it.prog, recv, &a[0]).unwrap_or(Ordering::Equal)));
        }
        _ => {}
    }
    match recv {
        Value::Int(b, t) => int_method(it, int_val(*b, *t), *t, name, a),
        Value::F64(f) => float_method(it, *f, false, name, a),
        Value::F32(f) => float_method(it, *f as f64, true, name, a),
        Value::Bool(b) => match name {
            "to_u8" => Ok(Value::u8(*b as u8)),
            "to_u64" => Ok(Value::u64(*b as u64)),
            "to_u32" => Ok(Value::u32(*b as u32)),
            _ => no_method(it, recv, name, line),
        },
        Value::Str(_) | Value::CStr(_) => str_method(it, recv, name, a, line),
        Value::Bytes(_) => bytes_method(it, recv, name, a, line),
        Value::List(_) => list_method(it, recv, name, a, line),
        Value::Map(_) => map_method(it, recv, name, a, line),
        Value::Enum(e) if e.ty == OPTION_ID => option_method(it, recv, name, a, line),
        Value::Tag(t, _) if *t == OPTION_ID => option_method(it, recv, name, a, line),
        Value::Enum(e) if e.ty == RESULT_ID => {
            let (ok, val) = (e.var == 0, e.fields.first().cloned().unwrap_or(Value::Unit));
            match name {
                "is_ok" => Ok(Value::Bool(ok)),
                "is_err" => Ok(Value::Bool(!ok)),
                "ok" => Ok(if ok { Value::some(val) } else { Value::none() }),
                "err" => Ok(if !ok { Value::some(val) } else { Value::none() }),
                "unwrap" | "get" => {
                    if ok {
                        Ok(val)
                    } else {
                        fail(val)
                    }
                }
                _ => no_method(it, recv, name, line),
            }
        }
        Value::Tag(t, x) if *t == ORDERING_ID => {
            let x = *x;
            match name {
                "reverse" => Ok(Value::Tag(ORDERING_ID, 2 - x)),
                "is_lt" => Ok(Value::Bool(x == 0)),
                "is_eq" => Ok(Value::Bool(x == 1)),
                "is_gt" => Ok(Value::Bool(x == 2)),
                "is_le" => Ok(Value::Bool(x != 2)),
                "is_ge" => Ok(Value::Bool(x != 0)),
                "is_ne" => Ok(Value::Bool(x != 1)),
                "then" => Ok(if x == 1 { a[0].clone() } else { recv.clone() }),
                _ => no_method(it, recv, name, line),
            }
        }
        Value::Tuple(_) => no_method(it, recv, name, line),
        Value::Native(_) => crate::sys::native_obj_method(it, recv, name, a, line),
        Value::Closure(_) => match name {
            "call" => {
                let f = recv.clone();
                it.call1(&f, std::mem::take(a))
            }
            _ => no_method(it, recv, name, line),
        },
        _ => no_method(it, recv, name, line),
    }
}

fn no_method<T>(it: &Interp, recv: &Value, name: &str, line: u32) -> R<T> {
    trap(format!("line {}: no method {} on {}", line, name, describe(&it.prog, recv)))
}

fn int_method(it: &mut Interp, v: i128, t: IntTy, name: &str, a: &mut Vec<Value>) -> R<Value> {
    let tt = if t == IntTy::Lit { IntTy::I64 } else { t };
    match name {
        "to_u8" => conv_int(it, v, IntTy::U8),
        "to_u16" => conv_int(it, v, IntTy::U16),
        "to_u32" => conv_int(it, v, IntTy::U32),
        "to_u64" | "to_usize" => conv_int(it, v, IntTy::U64),
        "to_i8" => conv_int(it, v, IntTy::I8),
        "to_i16" => conv_int(it, v, IntTy::I16),
        "to_i32" => conv_int(it, v, IntTy::I32),
        "to_i64" => conv_int(it, v, IntTy::I64),
        "to_f64" => Ok(Value::F64(v as f64)),
        "to_f32" => Ok(Value::F32(v as f32)),
        "to_char" => Ok(Value::u32(v as u32)),
        "trailing_zeros" => {
            let bits = tt.bits();
            let x = tt.wrap(v);
            let r = if x == 0 { bits } else { x.trailing_zeros().min(bits) };
            Ok(Value::Int(r as u64, tt))
        }
        "leading_zeros" => {
            let bits = tt.bits();
            let x = tt.wrap(v);
            let r = x.leading_zeros() - (64 - bits);
            Ok(Value::Int(r as u64, tt))
        }
        "count_ones" => Ok(Value::Int(tt.wrap(v).count_ones() as u64, tt)),
        "swap_bytes" => {
            let x = tt.wrap(v);
            let r = match tt.bits() {
                16 => (x as u16).swap_bytes() as u64,
                32 => (x as u32).swap_bytes() as u64,
                64 => x.swap_bytes(),
                _ => x,
            };
            Ok(Value::Int(tt.wrap(int_val(r, tt)), tt))
        }
        "clear_lowest" => {
            let x = tt.wrap(v);
            Ok(Value::Int(x & x.wrapping_sub(1), tt))
        }
        "wrapping_add" => Ok(Value::Int(tt.wrap(v + int(a, 0)?), tt)),
        "wrapping_sub" => Ok(Value::Int(tt.wrap(v - int(a, 0)?), tt)),
        "wrapping_mul" => Ok(Value::Int(tt.wrap(v.wrapping_mul(int(a, 0)?)), tt)),
        "saturating_sub" => {
            let r = (v - int(a, 0)?).max(tt.min());
            Ok(Value::Int(tt.wrap(r), tt))
        }
        "saturating_add" => {
            let r = (v + int(a, 0)?).min(tt.max());
            Ok(Value::Int(tt.wrap(r), tt))
        }
        "checked_add" => {
            let r = v + int(a, 0)?;
            Ok(if r > tt.max() || r < tt.min() { Value::none() } else { Value::some(Value::Int(tt.wrap(r), tt)) })
        }
        "checked_sub" => {
            let r = v - int(a, 0)?;
            Ok(if r > tt.max() || r < tt.min() { Value::none() } else { Value::some(Value::Int(tt.wrap(r), tt)) })
        }
        "checked_mul" => {
            let r = v.checked_mul(int(a, 0)?).unwrap_or(i128::MAX);
            Ok(if r > tt.max() || r < tt.min() { Value::none() } else { Value::some(Value::Int(tt.wrap(r), tt)) })
        }
        "abs" => int_result(v.abs(), t, it.wrap),
        "min" => Ok(Value::Int(tt.wrap(v.min(int(a, 0)?)), t)),
        "max" => Ok(Value::Int(tt.wrap(v.max(int(a, 0)?)), t)),
        "pow" => {
            let mut r: i128 = 1;
            for _ in 0..u(a, 0)? {
                r = r.checked_mul(v).unwrap_or(i128::MAX);
            }
            int_result(r, t, it.wrap)
        }
        "is_power_of_two" => Ok(Value::Bool(v > 0 && (v & (v - 1)) == 0)),
        "to_bits" => Ok(Value::Int(tt.wrap(v), t)),
        "signum" => Ok(Value::Int(tt.wrap(v.signum()), t)),
        "to_string" | "text" => Ok(Value::string(v.to_string())),
        "rotate_left" | "rotate_right" => {
            let bits = tt.bits();
            let n = (u(a, 0)? % bits as u64) as u32;
            let x = tt.wrap(v);
            let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let r = if name == "rotate_left" {
                ((x << n) | (x >> ((bits - n) % bits))) & mask
            } else {
                ((x >> n) | (x << ((bits - n) % bits))) & mask
            };
            Ok(Value::Int(r, tt))
        }
        _ => trap(format!("no method {} on {}", name, t.name())),
    }
}

fn float_method(it: &mut Interp, f: f64, is32: bool, name: &str, a: &mut Vec<Value>) -> R<Value> {
    let mk = |x: f64| if is32 { Value::F32(x as f32) } else { Value::F64(x) };
    Ok(match name {
        "to_u8" => float_to_int(f, IntTy::U8),
        "to_u16" => float_to_int(f, IntTy::U16),
        "to_u32" => float_to_int(f, IntTy::U32),
        "to_u64" => float_to_int(f, IntTy::U64),
        "to_i8" => float_to_int(f, IntTy::I8),
        "to_i16" => float_to_int(f, IntTy::I16),
        "to_i32" => float_to_int(f, IntTy::I32),
        "to_i64" => float_to_int(f, IntTy::I64),
        "to_f64" => Value::F64(f),
        "to_f32" => {
            let r = f as f32;
            Value::F32(if r == 0.0 { 0.0 } else { r })
        }
        "to_bits" => {
            if is32 {
                Value::u32((f as f32).to_bits())
            } else {
                Value::u64(f.to_bits())
            }
        }
        "is_nan" => Value::Bool(f.is_nan()),
        "is_finite" => Value::Bool(f.is_finite()),
        "is_infinite" => Value::Bool(f.is_infinite()),
        "is_sign_negative" => Value::Bool(f.is_sign_negative()),
        "is_sign_positive" => Value::Bool(f.is_sign_positive()),
        "abs" => mk(f.abs()),
        "floor" => mk(f.floor()),
        "ceil" => mk(f.ceil()),
        "round" => mk(f.round()),
        "trunc" => mk(f.trunc()),
        "fract" => mk(f.fract()),
        "sqrt" => mk(if is32 { (f as f32).sqrt() as f64 } else { f.sqrt() }),
        "cbrt" => mk(f.cbrt()),
        "exp" => mk(f.exp()),
        "exp2" => mk(f.exp2()),
        "expm1" => mk(f.exp_m1()),
        "ln" => mk(f.ln()),
        "ln_1p" => mk(f.ln_1p()),
        "log" => mk(f.log(fl(a, 0)?)),
        "log2" => mk(f.log2()),
        "log10" => mk(f.log10()),
        "pow" | "powf" => mk(f.powf(fl(a, 0)?)),
        "powi" => mk(f.powi(int(a, 0)? as i32)),
        "sin" => mk(if is32 { (f as f32).sin() as f64 } else { f.sin() }),
        "cos" => mk(if is32 { (f as f32).cos() as f64 } else { f.cos() }),
        "tan" => mk(f.tan()),
        "asin" => mk(f.asin()),
        "acos" => mk(f.acos()),
        "atan" => mk(f.atan()),
        "atan2" => mk(f.atan2(fl(a, 0)?)),
        "sinh" => mk(f.sinh()),
        "cosh" => mk(f.cosh()),
        "tanh" => mk(f.tanh()),
        "asinh" => mk(f.asinh()),
        "acosh" => mk(f.acosh()),
        "atanh" => mk(f.atanh()),
        "hypot" => mk(f.hypot(fl(a, 0)?)),
        "signum" => mk(f.signum()),
        "copysign" => mk(f.copysign(fl(a, 0)?)),
        "mul_add" => mk(f.mul_add(fl(a, 0)?, fl(a, 1)?)),
        "min" => mk(f.min(fl(a, 0)?)),
        "max" => mk(f.max(fl(a, 0)?)),
        "clamp" => mk(f.max(fl(a, 0)?).min(fl(a, 1)?)),
        "to_string" => Value::string(fmt_f64(f)),
        _ => return trap(format!("no method {} on float", name)),
    })
}

fn get_bytes(v: &Value) -> &[u8] {
    match v {
        Value::Str(s) | Value::Bytes(s) | Value::CStr(s) => s,
        _ => &[],
    }
}

fn str_method(it: &mut Interp, recv: &mut Value, name: &str, a: &mut Vec<Value>, line: u32) -> R<Value> {
    let s = get_bytes(recv);
    let mk = |b: &[u8]| Value::Str(Rc::new(b.to_vec()));
    Ok(match name {
        "len" => Value::u64(s.len() as u64),
        "is_empty" => Value::Bool(s.is_empty()),
        "byte" | "at" => {
            let i = idx(a, 0, s.len())?;
            Value::u8(s[i])
        }
        "starts_with" => Value::Bool(s.starts_with(&bs(a, 0)?)),
        "ends_with" => Value::Bool(s.ends_with(&bs(a, 0)?)),
        "contains" => Value::Bool(find_sub(s, &bs(a, 0)?, 0).is_some()),
        "find" => match find_sub(s, &bs(a, 0)?, 0) {
            Some(i) => Value::u64(i as u64),
            None => return Err(it.not_found()),
        },
        "rfind" => {
            let n = bs(a, 0)?;
            let mut r = None;
            let mut from = 0;
            while let Some(i) = find_sub(s, &n, from) {
                r = Some(i);
                from = i + 1;
            }
            match r {
                Some(i) => Value::u64(i as u64),
                None => return Err(it.not_found()),
            }
        }
        "find_from" => match find_sub(s, &bs(a, 0)?, u(a, 1)? as usize) {
            Some(i) => Value::u64(i as u64),
            None => return Err(it.not_found()),
        },
        "split" => split(s, &bs(a, 0)?),
        "split_once" => {
            let sep = bs(a, 0)?;
            match find_sub(s, &sep, 0) {
                Some(i) => {
                    let p = it.mk_struct("std.text.Pair", vec![("before", mk(&s[..i])), ("after", mk(&s[i + sep.len()..]))]);
                    Value::some(p)
                }
                None => Value::none(),
            }
        }
        "split_whitespace" => split_ws(s),
        "lines" => {
            let mut v = vec![Value::Str(Rc::new(s.to_vec()))];
            let r = call_native_by_name(it, "std.text.lines", &mut v)?;
            r
        }
        "trim" => mk(trim(s, true, true)),
        "trim_start" => mk(trim(s, true, false)),
        "trim_end" => mk(trim(s, false, true)),
        "replace" => {
            let (from, to) = (bs(a, 0)?, bs(a, 1)?);
            if from.is_empty() {
                mk(s)
            } else {
                let mut out = vec![];
                let mut i = 0;
                while let Some(j) = find_sub(s, &from, i) {
                    out.extend_from_slice(&s[i..j]);
                    out.extend_from_slice(&to);
                    i = j + from.len();
                }
                out.extend_from_slice(&s[i..]);
                Value::Str(Rc::new(out))
            }
        }
        "lower" | "to_lowercase" => Value::string(String::from_utf8_lossy(s).to_lowercase()),
        "upper" | "to_uppercase" => Value::string(String::from_utf8_lossy(s).to_uppercase()),
        "to_ascii_lowercase" | "ascii_lower" => mk(&s.to_ascii_lowercase()),
        "to_ascii_uppercase" | "ascii_upper" => mk(&s.to_ascii_uppercase()),
        "eq_ignore_ascii_case" => Value::Bool(s.eq_ignore_ascii_case(&bs(a, 0)?)),
        "char_count" => Value::u64(String::from_utf8_lossy(s).chars().count() as u64),
        "chars" => Value::list(String::from_utf8_lossy(s).chars().map(|c| Value::u32(c as u32)).collect()),
        "bytes" | "as_bytes" | "view_of" | "to_bytes" => Value::bytes(s.to_vec()),
        "scalar_at" => {
            let (c, _) = decode_utf8(s, u(a, 0)? as usize);
            Value::u32(c)
        }
        "to_str" | "as_str" | "to_string" => Value::Str(Rc::new(s.to_vec())),
        "as_ptr" => crate::ffi::cstr_ptr(it, recv)?,
        "push" | "push_str" => {
            let b = bs(a, 0)?.into_owned();
            push_bytes(recv, &b);
            Value::Unit
        }
        "push_byte" | "push_char_byte" => {
            let b = u(a, 0)? as u8;
            push_bytes(recv, &[b]);
            Value::Unit
        }
        "push_char" | "push_scalar" => {
            let c = char::from_u32(u(a, 0)? as u32).unwrap_or('\u{FFFD}');
            let mut buf = [0u8; 4];
            let e = c.encode_utf8(&mut buf);
            let n = e.len();
            push_bytes(recv, e.as_bytes());
            Value::u64(n as u64)
        }
        "push_u64" | "push_i64" | "push_u32" | "push_i32" => {
            let x = int(a, 0)?.to_string();
            push_bytes(recv, x.as_bytes());
            Value::Unit
        }
        "push_u64_pad_start" => {
            let x = u(a, 0)?.to_string();
            let w = u(a, 1)? as usize;
            let fill = u(a, 2)? as u32;
            let fc = char::from_u32(fill).unwrap_or('0').to_string();
            let mut out = String::new();
            for _ in x.len()..w {
                out.push_str(&fc);
            }
            out.push_str(&x);
            push_bytes(recv, out.as_bytes());
            Value::Unit
        }
        "push_f64_shortest" => {
            let x = fmt_json_f64(fl(a, 0)?);
            push_bytes(recv, x.as_bytes());
            Value::Unit
        }
        "push_bytes" => {
            let b = bs(a, 0)?.into_owned();
            push_bytes(recv, &b);
            Value::Unit
        }
        "truncate" => {
            truncate(recv, u(a, 0)? as usize);
            Value::Unit
        }
        "clear" => {
            truncate(recv, 0);
            Value::Unit
        }
        "reserve" | "shrink_to_fit" => Value::Unit,
        "slice" | "view_range" | "substr" => {
            let (x, y) = (u(a, 0)? as usize, u(a, 1)? as usize);
            range_check(x, y, s.len())?;
            mk(&s[x..y])
        }
        "repeat" => mk(&s.repeat(u(a, 0)? as usize)),
        "parse_u64" => return parse_u64(it, &s.to_vec(), 10),
        "parse_f64" => return parse_f64(it, &s.to_vec()),
        "strip_prefix" => {
            let p = bs(a, 0)?;
            if s.starts_with(&p) {
                Value::some(mk(&s[p.len()..]))
            } else {
                Value::none()
            }
        }
        "strip_suffix" => {
            let p = bs(a, 0)?;
            if s.ends_with(&p) {
                Value::some(mk(&s[..s.len() - p.len()]))
            } else {
                Value::none()
            }
        }
        "into_vec" => Value::bytes(s.to_vec()),
        _ => return no_method(it, recv, name, line),
    })
}

pub fn call_native_by_name(it: &mut Interp, name: &str, a: &mut Vec<Value>) -> R<Value> {
    match it.prog.items.get(name) {
        Some(crate::program::ItemRef::Native(id)) => {
            let id = *id;
            call_native(it, id, a, &[])
        }
        _ => trap(format!("missing native {}", name)),
    }
}

fn bytes_method(it: &mut Interp, recv: &mut Value, name: &str, a: &mut Vec<Value>, line: u32) -> R<Value> {
    let s = get_bytes(recv);
    Ok(match name {
        "len" => Value::u64(s.len() as u64),
        "cap" | "capacity" => Value::u64(s.len().max(match recv {
            Value::Bytes(b) => b.capacity(),
            _ => 0,
        }) as u64),
        "is_empty" => Value::Bool(s.is_empty()),
        "byte" | "get" | "at" => {
            let i = idx(a, 0, s.len())?;
            Value::u8(s[i])
        }
        "first" => match s.first() {
            Some(b) => Value::some(Value::u8(*b)),
            None => Value::none(),
        },
        "last" => match s.last() {
            Some(b) => Value::some(Value::u8(*b)),
            None => Value::none(),
        },
        "set" => {
            let i = idx(a, 0, s.len())?;
            let b = u(a, 1)? as u8;
            if let Value::Bytes(v) = recv {
                Rc::make_mut(v)[i] = b;
            }
            Value::Unit
        }
        "push" | "push_byte" => {
            let b = u(a, 0)? as u8;
            push_bytes(recv, &[b]);
            Value::Unit
        }
        "pop" => {
            if let Value::Bytes(v) = recv {
                match Rc::make_mut(v).pop() {
                    Some(b) => Value::u8(b),
                    None => return Err(it.not_found()),
                }
            } else {
                Value::Unit
            }
        }
        "push_str" | "push_bytes" | "append_copy" | "extend" | "extend_from_slice" | "append" => {
            let b = bs(a, 0)?.into_owned();
            push_bytes(recv, &b);
            Value::Unit
        }
        "push_str_range" => {
            let b = bs(a, 0)?;
            let (st, n) = (u(a, 1)? as usize, u(a, 2)? as usize);
            range_check(st, st + n, b.len())?;
            let x = b[st..st + n].to_vec();
            push_bytes(recv, &x);
            Value::Unit
        }
        "copy_from_str" => {
            // (at, s, from, n)
            let at = u(a, 0)? as usize;
            let src = bs(a, 1)?.into_owned();
            let (from, n) = (u(a, 2)? as usize, u(a, 3)? as usize);
            range_check(from, from + n, src.len())?;
            write_at(recv, at, &src[from..from + n])?;
            Value::Unit
        }
        "push_u64" | "push_i64" | "push_u32" | "push_i32" => {
            let x = int(a, 0)?.to_string();
            push_bytes(recv, x.as_bytes());
            Value::Unit
        }
        "push_u16_le" => {
            let x = u(a, 0)? as u16;
            push_bytes(recv, &x.to_le_bytes());
            Value::Unit
        }
        "push_u32_le" => {
            let x = u(a, 0)? as u32;
            push_bytes(recv, &x.to_le_bytes());
            Value::Unit
        }
        "push_u64_le" => {
            let x = u(a, 0)?;
            push_bytes(recv, &x.to_le_bytes());
            Value::Unit
        }
        "push_u16_be" => {
            let x = u(a, 0)? as u16;
            push_bytes(recv, &x.to_be_bytes());
            Value::Unit
        }
        "push_u32_be" => {
            let x = u(a, 0)? as u32;
            push_bytes(recv, &x.to_be_bytes());
            Value::Unit
        }
        "push_scalar" | "push_char" => {
            let c = char::from_u32(u(a, 0)? as u32).unwrap_or('\u{FFFD}');
            let mut buf = [0u8; 4];
            let e = c.encode_utf8(&mut buf);
            let n = e.len();
            push_bytes(recv, e.as_bytes());
            Value::u64(n as u64)
        }
        "push_zero_bytes" | "push_zeros" => {
            let n = u(a, 0)? as usize;
            push_bytes(recv, &vec![0u8; n]);
            Value::Unit
        }
        "push_f64_shortest" => {
            let x = fmt_json_f64(fl(a, 0)?);
            push_bytes(recv, x.as_bytes());
            Value::Unit
        }
        "clear" => {
            truncate(recv, 0);
            Value::Unit
        }
        "truncate" => {
            truncate(recv, u(a, 0)? as usize);
            Value::Unit
        }
        "resize" => {
            let n = u(a, 0)? as usize;
            let f = if a.len() > 1 { u(a, 1)? as u8 } else { 0 };
            if let Value::Bytes(v) = recv {
                Rc::make_mut(v).resize(n, f);
            }
            Value::Unit
        }
        "reserve" | "shrink_to_fit" => Value::Unit,
        "view_of" | "view_of_mut" | "as_slice" | "into_vec" | "to_vec" | "slice_u8_all" => Value::bytes(s.to_vec()),
        "view_range" | "slice" | "slice_mut" | "slice_u8" | "slice_u8_mut" | "view_range_mut" => {
            let (x, y) = (u(a, 0)? as usize, u(a, 1)? as usize);
            range_check(x, y, s.len())?;
            Value::bytes(s[x..y].to_vec())
        }
        "to_str" => match std::str::from_utf8(s) {
            Ok(_) => Value::Str(Rc::new(s.to_vec())),
            Err(e) => return Err(it.malformed(e.valid_up_to() as u64)),
        },
        "to_str_lossy" => Value::Str(Rc::new(utf8_lossy(s))),
        "zeroize" => {
            zero_fill(recv);
            Value::Unit
        }
        "contains" => {
            let b = u(a, 0)? as u8;
            Value::Bool(s.contains(&b))
        }
        "starts_with" => Value::Bool(s.starts_with(&bs(a, 0)?)),
        "ends_with" => Value::Bool(s.ends_with(&bs(a, 0)?)),
        "reverse" => {
            if let Value::Bytes(v) = recv {
                Rc::make_mut(v).reverse();
            }
            Value::Unit
        }
        "swap" => {
            let (i, j) = (idx(a, 0, s.len())?, idx(a, 1, s.len())?);
            if let Value::Bytes(v) = recv {
                Rc::make_mut(v).swap(i, j);
            }
            Value::Unit
        }
        "insert" => {
            let i = u(a, 0)? as usize;
            let b = u(a, 1)? as u8;
            if let Value::Bytes(v) = recv {
                let v = Rc::make_mut(v);
                if i > v.len() {
                    return trap("insert index out of bounds");
                }
                v.insert(i, b);
            }
            Value::Unit
        }
        "remove" => {
            let i = idx(a, 0, s.len())?;
            if let Value::Bytes(v) = recv {
                Value::u8(Rc::make_mut(v).remove(i))
            } else {
                Value::Unit
            }
        }
        "drop_front" => {
            let n = (u(a, 0)? as usize).min(s.len());
            if let Value::Bytes(v) = recv {
                Rc::make_mut(v).drain(..n);
            }
            Value::Unit
        }
        "copy_within" => {
            // Vec.copy_within(dst, src, n)? std.buf.copy_within(to, from, len)
            let (to, from, n) = (u(a, 0)? as usize, u(a, 1)? as usize, u(a, 2)? as usize);
            copy_within(recv, to, from, n)?
        }
        "fill" => {
            let b = u(a, 0)? as u8;
            if let Value::Bytes(v) = recv {
                Rc::make_mut(v).iter_mut().for_each(|x| *x = b);
            }
            Value::Unit
        }
        "sort" | "sort_u64" | "sort_unstable" => {
            if let Value::Bytes(v) = recv {
                Rc::make_mut(v).sort();
            }
            Value::Unit
        }
        "split" => split(s, &bs(a, 0)?),
        "find" => match find_sub(s, &bs(a, 0)?, 0) {
            Some(i) => Value::u64(i as u64),
            None => return Err(it.not_found()),
        },
        "update" => Value::Unit,
        "as_ptr" => crate::ffi::cstr_ptr(it, recv)?,
        _ => {
            // fall back to list behaviour
            let mut l = Value::list(s.iter().map(|x| Value::u8(*x)).collect());
            let r = list_method(it, &mut l, name, a, line)?;
            if let Value::List(items) = &l {
                let nb: Vec<u8> = items.iter().map(|x| x.as_int().unwrap_or(0) as u8).collect();
                if nb != s {
                    *recv = Value::bytes(nb);
                }
            }
            r
        }
    })
}

fn sort_values(it: &mut Interp, items: &mut Vec<Value>, f: Option<&Value>, key: bool) -> R<()> {
    let mut err: Option<Ctrl> = None;
    match f {
        None => {
            let prog = it.prog.clone();
            items.sort_by(|x, y| compare(&prog, x, y).unwrap_or(Ordering::Equal));
        }
        Some(f) => {
            if key {
                let mut keyed: Vec<(Value, Value)> = vec![];
                for x in items.drain(..) {
                    let k = it.call1(f, vec![x.clone()])?;
                    keyed.push((k, x));
                }
                let prog = it.prog.clone();
                keyed.sort_by(|x, y| compare(&prog, &x.0, &y.0).unwrap_or(Ordering::Equal));
                items.extend(keyed.into_iter().map(|x| x.1));
                return Ok(());
            }
            // merge sort with fallible comparator
            let mut v: Vec<Value> = std::mem::take(items);
            let mut cmp = |x: &Value, y: &Value| -> Ordering {
                if err.is_some() {
                    return Ordering::Equal;
                }
                match it.call1(f, vec![x.clone(), y.clone()]) {
                    Ok(Value::Tag(_, 0)) => Ordering::Less,
                    Ok(Value::Tag(_, 1)) => Ordering::Equal,
                    Ok(Value::Tag(_, 2)) => Ordering::Greater,
                    Ok(Value::Bool(true)) => Ordering::Less,
                    Ok(Value::Bool(false)) => Ordering::Greater,
                    Ok(Value::Dot(d)) => match &*sym_str(d.0) {
                        "Less" => Ordering::Less,
                        "Greater" => Ordering::Greater,
                        _ => Ordering::Equal,
                    },
                    Ok(_) => Ordering::Equal,
                    Err(e) => {
                        err = Some(e);
                        Ordering::Equal
                    }
                }
            };
            merge_sort(&mut v, &mut cmp);
            *items = v;
        }
    }
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn merge_sort(v: &mut Vec<Value>, cmp: &mut dyn FnMut(&Value, &Value) -> Ordering) {
    let n = v.len();
    if n <= 1 {
        return;
    }
    if n <= 16 {
        for i in 1..n {
            let mut j = i;
            while j > 0 && cmp(&v[j - 1], &v[j]) == Ordering::Greater {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
        return;
    }
    let right = v.split_off(n / 2);
    let mut left = std::mem::take(v);
    let mut right = right;
    merge_sort(&mut left, cmp);
    merge_sort(&mut right, cmp);
    let mut out = Vec::with_capacity(n);
    let mut li = left.into_iter().peekable();
    let mut ri = right.into_iter().peekable();
    loop {
        match (li.peek(), ri.peek()) {
            (Some(a), Some(b)) => {
                if cmp(b, a) == Ordering::Less {
                    out.push(ri.next().unwrap());
                } else {
                    out.push(li.next().unwrap());
                }
            }
            (Some(_), None) => out.push(li.next().unwrap()),
            (None, Some(_)) => out.push(ri.next().unwrap()),
            (None, None) => break,
        }
    }
    *v = out;
}

fn list_method(it: &mut Interp, recv: &mut Value, name: &str, a: &mut Vec<Value>, line: u32) -> R<Value> {
    let len = match recv {
        Value::List(l) => l.len(),
        _ => 0,
    };
    macro_rules! l {
        () => {
            match recv {
                Value::List(l) => Rc::make_mut(l),
                _ => unreachable!(),
            }
        };
    }
    macro_rules! r {
        () => {
            match recv {
                Value::List(l) => &**l,
                _ => unreachable!(),
            }
        };
    }
    Ok(match name {
        "len" => Value::u64(len as u64),
        "is_empty" => Value::Bool(len == 0),
        "cap" | "capacity" => Value::u64(len as u64),
        "push" | "push_back" => {
            let x = std::mem::take(&mut a[0]);
            l!().push(x);
            Value::Unit
        }
        "pop" => match l!().pop() {
            Some(x) => x,
            None => return Err(it.not_found()),
        },
        "pop_opt" => Value::opt(l!().pop()),
        "insert" => {
            let i = u(a, 0)? as usize;
            if i > len {
                return trap("insert index out of bounds");
            }
            let x = std::mem::take(&mut a[1]);
            l!().insert(i, x);
            Value::Unit
        }
        "remove" => {
            let i = idx(a, 0, len)?;
            l!().remove(i)
        }
        "swap_remove" => {
            let i = idx(a, 0, len)?;
            l!().swap_remove(i)
        }
        "contains" => {
            let prog = it.prog.clone();
            Value::Bool(r!().iter().any(|x| values_eq(&prog, x, &a[0])))
        }
        "index_of" | "position" => {
            let prog = it.prog.clone();
            Value::opt(r!().iter().position(|x| values_eq(&prog, x, &a[0])).map(|i| Value::u64(i as u64)))
        }
        "get" | "at" | "view_at" | "get_ref" => {
            let i = idx(a, 0, len)?;
            r!()[i].clone()
        }
        "get_cloned" | "get_opt" | "try_get" => {
            let i = int(a, 0)?;
            if i < 0 || i as usize >= len {
                Value::none()
            } else {
                Value::some(r!()[i as usize].clone())
            }
        }
        "set" => {
            let i = idx(a, 0, len)?;
            let x = std::mem::take(&mut a[1]);
            l!()[i] = x;
            Value::Unit
        }
        "first" => Value::opt(r!().first().cloned()),
        "last" => Value::opt(r!().last().cloned()),
        "sort" | "sort_u64" | "sort_unstable" => {
            let mut items = std::mem::take(l!());
            sort_values(it, &mut items, None, false)?;
            *l!() = items;
            Value::Unit
        }
        "sort_by" | "sort_unstable_by" => {
            let f = a[0].clone();
            let mut items = std::mem::take(l!());
            let r = sort_values(it, &mut items, Some(&f), false);
            *l!() = items;
            r?;
            Value::Unit
        }
        "sort_by_key" => {
            let f = a[0].clone();
            let mut items = std::mem::take(l!());
            let r = sort_values(it, &mut items, Some(&f), true);
            *l!() = items;
            r?;
            Value::Unit
        }
        "dedup" => {
            let prog = it.prog.clone();
            l!().dedup_by(|x, y| values_eq(&prog, x, y));
            Value::Unit
        }
        "reverse" => {
            l!().reverse();
            Value::Unit
        }
        "swap" => {
            let (i, j) = (idx(a, 0, len)?, idx(a, 1, len)?);
            l!().swap(i, j);
            Value::Unit
        }
        "truncate" => {
            let n = u(a, 0)? as usize;
            l!().truncate(n);
            Value::Unit
        }
        "clear" => {
            l!().clear();
            Value::Unit
        }
        "reserve" | "shrink_to_fit" => Value::Unit,
        "resize" => {
            let n = u(a, 0)? as usize;
            let x = a.get(1).cloned().unwrap_or(Value::Unit);
            l!().resize(n, x);
            Value::Unit
        }
        "fill" => {
            let x = a[0].clone();
            l!().iter_mut().for_each(|y| *y = x.clone());
            Value::Unit
        }
        "drop_front" => {
            let n = (u(a, 0)? as usize).min(len);
            l!().drain(..n);
            Value::Unit
        }
        "append" | "append_copy" | "extend" | "extend_from_slice" | "push_all" => {
            let other = list(a, 0)?;
            l!().extend(other.iter().cloned());
            if let Value::List(o) = &mut a[0] {
                if name == "append" {
                    Rc::make_mut(o).clear();
                }
            }
            Value::Unit
        }
        "push_bytes" | "push_str" => {
            let b = bs(a, 0)?.into_owned();
            push_bytes(recv, &b);
            Value::Unit
        }
        "copy_within" => {
            let (to, from, n) = (u(a, 0)? as usize, u(a, 1)? as usize, u(a, 2)? as usize);
            copy_within(recv, to, from, n)?
        }
        "view_of" | "view_of_mut" | "as_slice" | "to_vec" | "into_vec" | "iter" | "values" => recv.clone(),
        "view_range" | "slice" | "slice_mut" | "view_range_mut" | "sub" => {
            let (x, y) = (u(a, 0)? as usize, u(a, 1)? as usize);
            range_check(x, y, len)?;
            Value::list(r!()[x..y].to_vec())
        }
        "join" => {
            let sep = bs(a, 0)?.into_owned();
            let mut out = vec![];
            for (i, p) in r!().iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(&sep);
                }
                if let Some(b) = p.as_bytes() {
                    out.extend_from_slice(b);
                }
            }
            Value::Str(Rc::new(out))
        }
        "to_array" => recv.clone(),
        "bitmask" => {
            let mut m = 0u64;
            for (i, x) in r!().iter().enumerate() {
                if matches!(x, Value::Bool(true)) || x.as_int().map(|v| v != 0).unwrap_or(false) {
                    m |= 1 << i;
                }
            }
            Value::u32(m as u32)
        }
        _ => return no_method(it, recv, name, line),
    })
}

fn map_method(it: &mut Interp, recv: &mut Value, name: &str, a: &mut Vec<Value>, line: u32) -> R<Value> {
    macro_rules! m {
        () => {
            match recv {
                Value::Map(m) => Rc::make_mut(m),
                _ => unreachable!(),
            }
        };
    }
    macro_rules! r {
        () => {
            match recv {
                Value::Map(m) => &**m,
                _ => unreachable!(),
            }
        };
    }
    Ok(match name {
        "len" => Value::u64(r!().len() as u64),
        "is_empty" => Value::Bool(r!().len() == 0),
        "contains" | "contains_key" | "has" => Value::Bool(r!().get(&a[0]).is_some()),
        "insert" => {
            if a.len() == 1 {
                // Set insert
                let k = std::mem::take(&mut a[0]);
                let had = r!().get(&k).is_some();
                if !had {
                    m!().insert(k, Value::Unit);
                }
                Value::Bool(!had)
            } else {
                let k = std::mem::take(&mut a[0]);
                let v = std::mem::take(&mut a[1]);
                Value::opt(m!().insert(k, v))
            }
        }
        "put" => {
            let k = std::mem::take(&mut a[0]);
            let v = std::mem::take(&mut a[1]);
            m!().insert(k.clone(), v);
            let i = r!().index_of(&k).unwrap_or(0);
            Value::u64(i as u64)
        }
        "get" | "get_ref" | "at" => match r!().get(&a[0]) {
            Some(v) => v.clone(),
            None => return Err(it.not_found()),
        },
        "get_view" | "get_cloned" | "lookup" | "lookup_str" | "get_opt" | "find" => Value::opt(r!().get(&a[0]).cloned()),
        "index_of_str_opt" | "index_of" => Value::opt(r!().index_of(&a[0]).map(|i| Value::u64(i as u64))),
        "ensure_str" | "ensure" | "get_or_insert" => {
            let k = std::mem::take(&mut a[0]);
            if r!().get(&k).is_none() {
                let d = a.get(1).cloned().unwrap_or(Value::Unit);
                m!().insert(k.clone(), d);
            }
            r!().get(&k).cloned().unwrap()
        }
        "remove" => Value::opt(m!().remove(&a[0])),
        "keys" | "keys_view" | "iter" | "to_vec" | "items" => Value::list(r!().keys.clone()),
        "values" | "values_view" => Value::list(r!().vals.clone()),
        "entries" => Value::list(r!().keys.iter().zip(r!().vals.iter()).map(|(k, v)| Value::Tuple(Rc::new(vec![k.clone(), v.clone()]))).collect()),
        "clear" => {
            *m!() = MapObj::default();
            Value::Unit
        }
        "key_at" => {
            let i = idx(a, 0, r!().len())?;
            r!().keys[i].clone()
        }
        "value_at" => {
            let i = idx(a, 0, r!().len())?;
            r!().vals[i].clone()
        }
        "set_at" => {
            let i = idx(a, 0, r!().len())?;
            let v = std::mem::take(&mut a[1]);
            m!().vals[i] = v;
            Value::Unit
        }
        "reserve" => Value::Unit,
        _ => return no_method(it, recv, name, line),
    })
}

fn option_method(it: &mut Interp, recv: &mut Value, name: &str, a: &mut Vec<Value>, line: u32) -> R<Value> {
    let inner = recv.as_option().unwrap().cloned();
    Ok(match name {
        "is_some" => Value::Bool(inner.is_some()),
        "is_none" => Value::Bool(inner.is_none()),
        "get" | "unwrap" | "value" | "expect" => match inner {
            Some(v) => v,
            None => return Err(it.not_found()),
        },
        "unwrap_or" | "or" => inner.unwrap_or_else(|| a[0].clone()),
        "take" => {
            *recv = Value::none();
            Value::opt(inner)
        }
        "ok_or" => match inner {
            Some(v) => v,
            None => return fail(a[0].clone()),
        },
        "map" => match inner {
            Some(v) => {
                let f = a[0].clone();
                Value::some(it.call1(&f, vec![v])?)
            }
            None => Value::none(),
        },
        _ => return no_method(it, recv, name, line),
    })
}
