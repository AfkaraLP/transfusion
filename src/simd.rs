//! `std.simd`: fixed-width vectors of unsigned lanes and their boolean masks, computed lane by lane.

use crate::interp::*;
use crate::program::*;
use crate::shared::Rc;
use crate::stdlib::*;
use crate::value::*;

#[derive(Clone, Debug, PartialEq)]
pub struct Simd {
    /// lane width in bits; 1 for a mask
    pub bits: u32,
    pub lanes: Vec<u64>,
}

impl Simd {
    fn ty(&self) -> IntTy {
        match self.bits {
            8 => IntTy::U8,
            16 => IntTy::U16,
            32 => IntTy::U32,
            _ => IntTy::U64,
        }
    }
    fn mask_bits(&self) -> u64 {
        if self.bits >= 64 { u64::MAX } else { (1u64 << self.bits) - 1 }
    }
}

fn mk(bits: u32, lanes: Vec<u64>) -> Value {
    Value::Simd(Rc::new(Simd { bits, lanes }))
}

fn shape(name: &str) -> (u32, usize) {
    match name {
        "u8x16" => (8, 16),
        "u8x32" => (8, 32),
        "u16x16" => (16, 16),
        "u16x8" => (16, 8),
        "u32x4" => (32, 4),
        "u32x8" => (32, 8),
        "u64x2" => (64, 2),
        "u64x4" => (64, 4),
        _ => (8, 16),
    }
}

fn source_bytes(v: &Value) -> R<Vec<u8>> {
    Ok(match v {
        Value::Bytes(b) | Value::Str(b) | Value::CStr(b) => b.to_vec(),
        Value::List(l) => l.iter().map(|x| x.as_int().unwrap_or(0) as u8).collect(),
        other => return trap(format!("simd: cannot load from {}", other.kind_name())),
    })
}

fn lanes_of(v: &Value, bits: u32, n: usize) -> R<Simd> {
    match v {
        Value::Simd(s) => Ok((**s).clone()),
        Value::Int(..) | Value::Bool(_) => {
            let x = v.as_int().unwrap_or(if matches!(v, Value::Bool(true)) { 1 } else { 0 }) as u64;
            Ok(Simd { bits, lanes: vec![x; n] })
        }
        Value::List(l) => Ok(Simd { bits, lanes: l.iter().map(|x| x.as_int().unwrap_or(0) as u64).collect() }),
        Value::Bytes(b) | Value::Str(b) => Ok(Simd { bits, lanes: b.iter().map(|x| *x as u64).collect() }),
        other => trap(format!("simd: expected a vector, got {}", other.kind_name())),
    }
}

pub fn register(v: &mut Vec<(&'static str, NativeFn)>) {
    macro_rules! shapes {
        ($($s:literal),*) => {$(
            nat!(v, concat!("std.simd.", $s, ".splat"), |it, a, t| {
                let (bits, n) = shape($s);
                let x = arg(a, 0).as_int().unwrap_or(0) as u64;
                let _ = it;
                Ok(mk(bits, vec![x & if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 }; n]))
            });
            nat!(v, concat!("std.simd.", $s, ".from_array"), |it, a, t| {
                let (bits, n) = shape($s);
                let _ = it;
                let s = lanes_of(arg(a, 0), bits, n)?;
                Ok(mk(bits, s.lanes))
            });
            nat!(v, concat!("std.simd.", $s, ".load"), |it, a, t| {
                let (bits, n) = shape($s);
                let _ = it;
                let src = source_bytes(arg(a, 0))?;
                let at = arg(a, 1).as_int().unwrap_or(0) as usize;
                let w = (bits / 8) as usize;
                if at + n * w > src.len() {
                    return trap(format!("simd load out of range: {}+{} > {}", at, n * w, src.len()));
                }
                let lanes = (0..n)
                    .map(|i| {
                        let mut x = 0u64;
                        for k in 0..w {
                            x |= (src[at + i * w + k] as u64) << (8 * k);
                        }
                        x
                    })
                    .collect();
                Ok(mk(bits, lanes))
            });
            nat!(v, concat!("std.simd.", $s, ".store"), |it, a, t| {
                let (bits, n) = shape($s);
                let _ = it;
                let s = lanes_of(arg(a, 0), bits, n)?;
                let at = arg(a, 2).as_int().unwrap_or(0) as usize;
                let w = (bits / 8) as usize;
                let mut bytes = vec![];
                for x in &s.lanes {
                    for k in 0..w {
                        bytes.push((x >> (8 * k)) as u8);
                    }
                }
                match &mut a[1] {
                    Value::Bytes(b) | Value::Str(b) => {
                        let b = Rc::make_mut(b);
                        if at + bytes.len() > b.len() {
                            return trap("simd store out of range");
                        }
                        b[at..at + bytes.len()].copy_from_slice(&bytes);
                    }
                    Value::List(l) => {
                        let l = Rc::make_mut(l);
                        if at + bytes.len() > l.len() {
                            return trap("simd store out of range");
                        }
                        for (k, x) in bytes.into_iter().enumerate() {
                            l[at + k] = Value::u8(x);
                        }
                    }
                    other => return trap(format!("simd: cannot store into {}", other.kind_name())),
                }
                Ok(Value::Unit)
            });
            nat!(v, concat!("std.simd.", $s, ".select"), |it, a, t| {
                let (bits, n) = shape($s);
                let _ = it;
                let m = lanes_of(arg(a, 0), 1, n)?;
                let x = lanes_of(arg(a, 1), bits, n)?;
                let y = lanes_of(arg(a, 2), bits, n)?;
                Ok(mk(bits, (0..n).map(|i| if m.lanes[i] != 0 { x.lanes[i] } else { y.lanes[i] }).collect()))
            });
            nat!(v, concat!("std.simd.", $s, ".to_array"), |it, a, t| {
                let (bits, n) = shape($s);
                let _ = it;
                let s = lanes_of(arg(a, 0), bits, n)?;
                Ok(to_array(&s))
            });
            nat!(v, concat!("std.simd.", $s, ".swizzle"), |it, a, t| {
                let (bits, n) = shape($s);
                let _ = it;
                let s = lanes_of(arg(a, 0), bits, n)?;
                let ix = lanes_of(arg(a, 1), bits, n)?;
                Ok(Value::Simd(Rc::new(swizzle(&s, &ix))))
            });
            nat!(v, concat!("std.simd.", $s, ".bitmask"), |it, a, t| {
                let (bits, n) = shape($s);
                let _ = it;
                let s = lanes_of(arg(a, 0), bits, n)?;
                Ok(bitmask(&s))
            });
        )*};
    }
    shapes!("u8x16", "u8x32", "u16x16", "u16x8", "u32x4", "u32x8", "u64x2", "u64x4");
}

fn to_array(s: &Simd) -> Value {
    if s.bits == 1 {
        return Value::list(s.lanes.iter().map(|x| Value::Bool(*x != 0)).collect());
    }
    let ty = s.ty();
    Value::list(s.lanes.iter().map(|x| Value::Int(*x, ty)).collect())
}

fn swizzle(s: &Simd, ix: &Simd) -> Simd {
    let n = s.lanes.len();
    Simd { bits: s.bits, lanes: ix.lanes.iter().map(|&i| if (i as usize) < n { s.lanes[i as usize] } else { 0 }).collect() }
}

fn bitmask(s: &Simd) -> Value {
    let mut m = 0u64;
    for (i, x) in s.lanes.iter().enumerate() {
        let set = if s.bits == 1 { *x != 0 } else { (x >> (s.bits - 1)) & 1 == 1 };
        if set {
            m |= 1 << i;
        }
    }
    match s.lanes.len() {
        n if n <= 16 => Value::Int(m, IntTy::U16),
        n if n <= 32 => Value::Int(m, IntTy::U32),
        _ => Value::u64(m),
    }
}

pub fn method(recv: &Simd, name: &str, a: &[Value]) -> R<Value> {
    match name {
        "swizzle" => {
            let ix = lanes_of(arg(a, 0), recv.bits, recv.lanes.len())?;
            Ok(Value::Simd(Rc::new(swizzle(recv, &ix))))
        }
        "bitmask" => Ok(bitmask(recv)),
        "to_array" => Ok(to_array(recv)),
        "any" => Ok(Value::Bool(recv.lanes.iter().any(|x| *x != 0))),
        "all" => Ok(Value::Bool(recv.lanes.iter().all(|x| *x != 0))),
        "len" => Ok(Value::u64(recv.lanes.len() as u64)),
        _ => trap(format!("no method {} on simd", name)),
    }
}

/// A binary operator with at least one vector operand.
pub fn binop(op: crate::ir::BinOp, a: &Value, b: &Value) -> R<Value> {
    use crate::ir::BinOp::*;
    let (bits, n) = match (a, b) {
        (Value::Simd(s), _) => (s.bits, s.lanes.len()),
        (_, Value::Simd(s)) => (s.bits, s.lanes.len()),
        _ => unreachable!(),
    };
    let x = lanes_of(a, bits, n)?;
    let y = lanes_of(b, bits, n)?;
    let m = x.mask_bits();
    let sh = |v: u64| if bits >= 64 { v as u32 % 64 } else { (v % bits as u64) as u32 };
    let lanes: Vec<u64> = (0..n)
        .map(|i| {
            let (p, q) = (x.lanes[i], y.lanes[i]);
            match op {
                Add => p.wrapping_add(q) & m,
                Sub => p.wrapping_sub(q) & m,
                Mul => p.wrapping_mul(q) & m,
                Div => {
                    if q == 0 {
                        0
                    } else {
                        p / q
                    }
                }
                Rem => {
                    if q == 0 {
                        0
                    } else {
                        p % q
                    }
                }
                BitAnd => p & q,
                BitOr => p | q,
                BitXor => p ^ q,
                Shl => (p << sh(q)) & m,
                Shr => p >> sh(q),
                Eq => (p == q) as u64,
                Ne => (p != q) as u64,
                Lt => (p < q) as u64,
                Gt => (p > q) as u64,
                Le => (p <= q) as u64,
                Ge => (p >= q) as u64,
            }
        })
        .collect();
    let out_bits = if matches!(op, Eq | Ne | Lt | Gt | Le | Ge) { 1 } else { bits };
    Ok(mk(out_bits, lanes))
}

pub fn not(s: &Simd) -> Value {
    let m = s.mask_bits();
    mk(s.bits, s.lanes.iter().map(|x| !x & m).collect())
}
