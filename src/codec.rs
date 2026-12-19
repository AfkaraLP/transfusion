// Encoders, hashes and compression used by the standard library.
use crate::interp::*;
use crate::stdlib::*;
use crate::value::*;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(d: &[u8]) -> String {
    let mut out = String::new();
    for c in d.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Canonical base64: padding exactly as needed (or none, for the unpadded alphabets) and zero
/// trailing bits.
pub fn base64_decode(s: &[u8], url: bool) -> Option<Vec<u8>> {
    base64_decode_mode(s, url, !url)
}

pub fn base64_decode_mode(s: &[u8], url: bool, padded: bool) -> Option<Vec<u8>> {
    let pads = s.iter().rev().take_while(|&&c| c == b'=').count();
    let body = &s[..s.len() - pads];
    if padded {
        if s.len() % 4 != 0 || pads > 2 {
            return None;
        }
        if pads > 0 && (body.len() % 4) + pads != 4 {
            return None;
        }
    } else if pads > 0 || body.len() % 4 == 1 {
        return None;
    }
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for &c in body {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' if !url => 62,
            b'/' if !url => 63,
            b'-' if url => 62,
            b'_' if url => 63,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    // the bits after the last byte must be zero
    if bits > 0 && acc & ((1 << bits) - 1) != 0 {
        return None;
    }
    Some(out)
}

pub fn crc32(seed: u32, d: &[u8]) -> u32 {
    let mut c = !seed;
    for &b in d {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB88320 } else { c >> 1 };
        }
    }
    !c
}

pub fn sha256(d: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be,
        0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa,
        0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85,
        0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
        0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f,
        0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = d.to_vec();
    let bitlen = (d.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[4 * i..4 * i + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

pub fn sha512_generic(d: &[u8], is384: bool) -> Vec<u8> {
    const K: [u64; 80] = [
        0x428a2f98d728ae22,
        0x7137449123ef65cd,
        0xb5c0fbcfec4d3b2f,
        0xe9b5dba58189dbbc,
        0x3956c25bf348b538,
        0x59f111f1b605d019,
        0x923f82a4af194f9b,
        0xab1c5ed5da6d8118,
        0xd807aa98a3030242,
        0x12835b0145706fbe,
        0x243185be4ee4b28c,
        0x550c7dc3d5ffb4e2,
        0x72be5d74f27b896f,
        0x80deb1fe3b1696b1,
        0x9bdc06a725c71235,
        0xc19bf174cf692694,
        0xe49b69c19ef14ad2,
        0xefbe4786384f25e3,
        0x0fc19dc68b8cd5b5,
        0x240ca1cc77ac9c65,
        0x2de92c6f592b0275,
        0x4a7484aa6ea6e483,
        0x5cb0a9dcbd41fbd4,
        0x76f988da831153b5,
        0x983e5152ee66dfab,
        0xa831c66d2db43210,
        0xb00327c898fb213f,
        0xbf597fc7beef0ee4,
        0xc6e00bf33da88fc2,
        0xd5a79147930aa725,
        0x06ca6351e003826f,
        0x142929670a0e6e70,
        0x27b70a8546d22ffc,
        0x2e1b21385c26c926,
        0x4d2c6dfc5ac42aed,
        0x53380d139d95b3df,
        0x650a73548baf63de,
        0x766a0abb3c77b2a8,
        0x81c2c92e47edaee6,
        0x92722c851482353b,
        0xa2bfe8a14cf10364,
        0xa81a664bbc423001,
        0xc24b8b70d0f89791,
        0xc76c51a30654be30,
        0xd192e819d6ef5218,
        0xd69906245565a910,
        0xf40e35855771202a,
        0x106aa07032bbd1b8,
        0x19a4c116b8d2d0c8,
        0x1e376c085141ab53,
        0x2748774cdf8eeb99,
        0x34b0bcb5e19b48a8,
        0x391c0cb3c5c95a63,
        0x4ed8aa4ae3418acb,
        0x5b9cca4f7763e373,
        0x682e6ff3d6b2b8a3,
        0x748f82ee5defb2fc,
        0x78a5636f43172f60,
        0x84c87814a1f0ab72,
        0x8cc702081a6439ec,
        0x90befffa23631e28,
        0xa4506cebde82bde9,
        0xbef9a3f7b2c67915,
        0xc67178f2e372532b,
        0xca273eceea26619c,
        0xd186b8c721c0c207,
        0xeada7dd6cde0eb1e,
        0xf57d4f7fee6ed178,
        0x06f067aa72176fba,
        0x0a637dc5a2c898a6,
        0x113f9804bef90dae,
        0x1b710b35131c471b,
        0x28db77f523047d84,
        0x32caab7b40c72493,
        0x3c9ebe0a15c9bebc,
        0x431d67c49c100d4c,
        0x4cc5d4becb3e42b6,
        0x597f299cfc657e2a,
        0x5fcb6fab3ad6faec,
        0x6c44198c4a475817,
    ];
    let mut h: [u64; 8] = if is384 {
        [
            0xcbbb9d5dc1059ed8,
            0x629a292a367cd507,
            0x9159015a3070dd17,
            0x152fecd8f70e5939,
            0x67332667ffc00b31,
            0x8eb44a8768581511,
            0xdb0c2e0d64f98fa7,
            0x47b5481dbefa4fa4,
        ]
    } else {
        [
            0x6a09e667f3bcc908,
            0xbb67ae8584caa73b,
            0x3c6ef372fe94f82b,
            0xa54ff53a5f1d36f1,
            0x510e527fade682d1,
            0x9b05688c2b3e6c1f,
            0x1f83d9abfb41bd6b,
            0x5be0cd19137e2179,
        ]
    };
    let mut msg = d.to_vec();
    let bitlen = (d.len() as u128) * 8;
    msg.push(0x80);
    while msg.len() % 128 != 112 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in msg.chunks(128) {
        let mut w = [0u64; 80];
        for i in 0..16 {
            let mut b = [0u8; 8];
            b.copy_from_slice(&chunk[8 * i..8 * i + 8]);
            w[i] = u64::from_be_bytes(b);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..80 {
            let s1 = v[4].rotate_right(14) ^ v[4].rotate_right(18) ^ v[4].rotate_right(41);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(28) ^ v[0].rotate_right(34) ^ v[0].rotate_right(39);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    let mut out = vec![];
    for x in h.iter() {
        out.extend_from_slice(&x.to_be_bytes());
    }
    out.truncate(if is384 { 48 } else { 64 });
    out
}

// ---------------- ed25519 (RFC 8032 verification) ----------------

type Fe = [u64; 5];
const M51: u64 = (1 << 51) - 1;

fn fe_carry(mut t: Fe) -> Fe {
    for _ in 0..2 {
        for i in 0..4 {
            t[i + 1] += t[i] >> 51;
            t[i] &= M51;
        }
        t[0] += 19 * (t[4] >> 51);
        t[4] &= M51;
    }
    t
}

fn fe_add(a: &Fe, b: &Fe) -> Fe {
    fe_carry([a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3], a[4] + b[4]])
}

fn fe_sub(a: &Fe, b: &Fe) -> Fe {
    // a + 2p - b; operands are carried, so every limb of b is below 2p's
    fe_carry([
        a[0] + 0xFFFFFFFFFFFDA - b[0],
        a[1] + 0xFFFFFFFFFFFFE - b[1],
        a[2] + 0xFFFFFFFFFFFFE - b[2],
        a[3] + 0xFFFFFFFFFFFFE - b[3],
        a[4] + 0xFFFFFFFFFFFFE - b[4],
    ])
}

fn fe_mul(a: &Fe, b: &Fe) -> Fe {
    let m = |x: u64, y: u64| x as u128 * y as u128;
    let (b1, b2, b3, b4) = (b[1] * 19, b[2] * 19, b[3] * 19, b[4] * 19);
    let r = [
        m(a[0], b[0]) + m(a[1], b4) + m(a[2], b3) + m(a[3], b2) + m(a[4], b1),
        m(a[0], b[1]) + m(a[1], b[0]) + m(a[2], b4) + m(a[3], b3) + m(a[4], b2),
        m(a[0], b[2]) + m(a[1], b[1]) + m(a[2], b[0]) + m(a[3], b4) + m(a[4], b3),
        m(a[0], b[3]) + m(a[1], b[2]) + m(a[2], b[1]) + m(a[3], b[0]) + m(a[4], b4),
        m(a[0], b[4]) + m(a[1], b[3]) + m(a[2], b[2]) + m(a[3], b[1]) + m(a[4], b[0]),
    ];
    let mut o = [0u64; 5];
    let mut c: u128 = 0;
    for i in 0..5 {
        let v = r[i] + c;
        o[i] = (v as u64) & M51;
        c = v >> 51;
    }
    o[0] += (c as u64) * 19;
    fe_carry(o)
}

fn fe_pow(a: &Fe, e: &[u8; 32]) -> Fe {
    let mut r: Fe = [1, 0, 0, 0, 0];
    for i in (0..256).rev() {
        r = fe_mul(&r, &r);
        if (e[i / 8] >> (i % 8)) & 1 == 1 {
            r = fe_mul(&r, a);
        }
    }
    r
}

fn fe_from_bytes(b: &[u8]) -> Fe {
    let mut w = [0u64; 4];
    for i in 0..4 {
        w[i] = u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
    }
    [
        w[0] & M51,
        ((w[0] >> 51) | (w[1] << 13)) & M51,
        ((w[1] >> 38) | (w[2] << 26)) & M51,
        ((w[2] >> 25) | (w[3] << 39)) & M51,
        (w[3] >> 12) & M51,
    ]
}

fn fe_to_bytes(a: &Fe) -> [u8; 32] {
    let mut t = fe_carry(*a);
    let mut q = (t[0] + 19) >> 51;
    for i in 1..5 {
        q = (t[i] + q) >> 51;
    }
    t[0] += 19 * q;
    for i in 0..4 {
        t[i + 1] += t[i] >> 51;
        t[i] &= M51;
    }
    t[4] &= M51;
    let mut out = [0u8; 32];
    let mut acc: u128 = 0;
    let mut bits = 0;
    let mut k = 0;
    for limb in t {
        acc |= (limb as u128) << bits;
        bits += 51;
        while bits >= 8 && k < 32 {
            out[k] = acc as u8;
            acc >>= 8;
            bits -= 8;
            k += 1;
        }
    }
    while k < 32 {
        out[k] = acc as u8;
        acc >>= 8;
        k += 1;
    }
    out
}

fn fe_eq(a: &Fe, b: &Fe) -> bool {
    fe_to_bytes(a) == fe_to_bytes(b)
}

fn fe_const(hex: &str) -> Fe {
    // big-endian hex
    let mut b = [0u8; 32];
    for i in 0..32 {
        b[31 - i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    fe_from_bytes(&b)
}

#[derive(Clone, Copy)]
struct Ge {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

fn ed_d() -> Fe {
    fe_const("52036cee2b6ffe738cc740797779e89800700a4d4141d8ab75eb4dca135978a3")
}

fn ge_add(p: &Ge, q: &Ge) -> Ge {
    let d2 = fe_add(&ed_d(), &ed_d());
    let a = fe_mul(&fe_sub(&p.y, &p.x), &fe_sub(&q.y, &q.x));
    let b = fe_mul(&fe_add(&p.y, &p.x), &fe_add(&q.y, &q.x));
    let c = fe_mul(&fe_mul(&p.t, &d2), &q.t);
    let zz = fe_mul(&p.z, &q.z);
    let d = fe_add(&zz, &zz);
    let (e, f, g, h) = (fe_sub(&b, &a), fe_sub(&d, &c), fe_add(&d, &c), fe_add(&b, &a));
    Ge { x: fe_mul(&e, &f), y: fe_mul(&g, &h), t: fe_mul(&e, &h), z: fe_mul(&f, &g) }
}

fn ge_mul(p: &Ge, k: &[u8; 32]) -> Ge {
    let mut r = Ge { x: [0; 5], y: [1, 0, 0, 0, 0], z: [1, 0, 0, 0, 0], t: [0; 5] };
    for i in (0..256).rev() {
        r = ge_add(&r, &r);
        if (k[i / 8] >> (i % 8)) & 1 == 1 {
            r = ge_add(&r, p);
        }
    }
    r
}

fn ge_decode(b: &[u8]) -> Option<Ge> {
    if b.len() != 32 {
        return None;
    }
    let sign = b[31] >> 7;
    let mut yb = [0u8; 32];
    yb.copy_from_slice(b);
    yb[31] &= 0x7f;
    let y = fe_from_bytes(&yb);
    if fe_to_bytes(&y) != yb {
        return None; // y >= p
    }
    let one: Fe = [1, 0, 0, 0, 0];
    let yy = fe_mul(&y, &y);
    let u = fe_sub(&yy, &one);
    let v = fe_add(&fe_mul(&ed_d(), &yy), &one);
    let v3 = fe_mul(&fe_mul(&v, &v), &v);
    let v7 = fe_mul(&fe_mul(&v3, &v3), &v);
    // (p - 5) / 8 = 2^252 - 3
    let mut e = [0xffu8; 32];
    e[0] = 0xfd;
    e[31] = 0x0f;
    let mut x = fe_mul(&fe_mul(&u, &v3), &fe_pow(&fe_mul(&u, &v7), &e));
    let vxx = fe_mul(&v, &fe_mul(&x, &x));
    if !fe_eq(&vxx, &u) {
        if !fe_eq(&vxx, &fe_sub(&[0; 5], &u)) {
            return None;
        }
        x = fe_mul(&x, &fe_const("2b8324804fc1df0b2b4d00993dfbd7a72f431806ad2fe478c4ee1b274a0ea0b0"));
    }
    let xb = fe_to_bytes(&x);
    if xb == [0u8; 32] && sign == 1 {
        return None;
    }
    if xb[0] & 1 != sign {
        x = fe_sub(&[0; 5], &x);
    }
    Some(Ge { x, y, z: one, t: fe_mul(&x, &y) })
}

fn ge_encode(p: &Ge) -> [u8; 32] {
    let zi = {
        let mut e = [0xffu8; 32];
        e[0] = 0xeb;
        e[31] = 0x7f;
        fe_pow(&p.z, &e)
    };
    let mut out = fe_to_bytes(&fe_mul(&p.y, &zi));
    out[31] |= (fe_to_bytes(&fe_mul(&p.x, &zi))[0] & 1) << 7;
    out
}

/// The group order L, little-endian.
const ED_L: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0x10,
];

fn lt_le(a: &[u8; 32], b: &[u8; 32]) -> bool {
    for i in (0..32).rev() {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
    }
    false
}

/// A little-endian number of any length reduced mod L.
fn mod_l(d: &[u8]) -> [u8; 32] {
    let mut r = [0u8; 33];
    let l = ED_L;
    for i in (0..d.len() * 8).rev() {
        // r = 2r + bit
        let mut c = (d[i / 8] >> (i % 8)) & 1;
        for b in r.iter_mut() {
            let v = (*b as u16) << 1 | c as u16;
            *b = v as u8;
            c = (v >> 8) as u8;
        }
        // if r >= L: r -= L
        let mut ge = r[32] != 0;
        if !ge {
            ge = !lt_le(&r[..32].try_into().unwrap(), &l);
        }
        if ge {
            let mut borrow = 0i16;
            for k in 0..33 {
                let lv = if k < 32 { l[k] as i16 } else { 0 };
                let mut v = r[k] as i16 - lv - borrow;
                borrow = 0;
                if v < 0 {
                    v += 256;
                    borrow = 1;
                }
                r[k] = v as u8;
            }
        }
    }
    r[..32].try_into().unwrap()
}

pub fn ed25519_verify(key: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    if key.len() != 32 || sig.len() != 64 {
        return false;
    }
    let s: [u8; 32] = sig[32..].try_into().unwrap();
    if !lt_le(&s, &ED_L) {
        return false;
    }
    let a = match ge_decode(key) {
        Some(a) => a,
        None => return false,
    };
    if ge_decode(&sig[..32]).is_none() {
        return false;
    }
    let mut h = sig[..32].to_vec();
    h.extend_from_slice(key);
    h.extend_from_slice(msg);
    let k = mod_l(&sha512_generic(&h, false));
    let mut bb = [0x66u8; 32];
    bb[0] = 0x58;
    let base = ge_decode(&bb).unwrap();
    let sb = ge_mul(&base, &s);
    let ka = ge_mul(&a, &k);
    let neg = Ge { x: fe_sub(&[0; 5], &ka.x), y: ka.y, z: ka.z, t: fe_sub(&[0; 5], &ka.t) };
    ge_encode(&ge_add(&sb, &neg)) == sig[..32]
}

// ---------------- deflate ----------------

pub fn gzip_compress(d: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    if d.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    let chunks: Vec<&[u8]> = d.chunks(65535).collect();
    for (i, c) in chunks.iter().enumerate() {
        out.push(if i + 1 == chunks.len() { 1 } else { 0 });
        let n = c.len() as u16;
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&(!n).to_le_bytes());
        out.extend_from_slice(c);
    }
    out.extend_from_slice(&crc32(0, d).to_le_bytes());
    out.extend_from_slice(&(d.len() as u32).to_le_bytes());
    out
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    bit: u32,
    nbits: u32,
}

impl<'a> Bits<'a> {
    fn need(&mut self, n: u32) -> Result<u32, &'static str> {
        while self.nbits < n {
            if self.pos >= self.d.len() {
                return Err("Truncated");
            }
            self.bit |= (self.d[self.pos] as u32) << self.nbits;
            self.pos += 1;
            self.nbits += 8;
        }
        let v = self.bit & ((1u64 << n) - 1) as u32;
        self.bit >>= n;
        self.nbits -= n;
        Ok(v)
    }
    fn align(&mut self) {
        self.bit = 0;
        self.nbits = 0;
    }
}

struct Huff {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

fn build_huff(lengths: &[u8]) -> Huff {
    let mut counts = [0u16; 16];
    for &l in lengths {
        counts[l as usize] += 1;
    }
    counts[0] = 0;
    let mut offs = [0u16; 16];
    for i in 1..16 {
        offs[i] = offs[i - 1] + counts[i - 1];
    }
    let mut symbols = vec![0u16; lengths.len()];
    for (s, &l) in lengths.iter().enumerate() {
        if l != 0 {
            symbols[offs[l as usize] as usize] = s as u16;
            offs[l as usize] += 1;
        }
    }
    Huff { counts, symbols }
}

fn decode_sym(b: &mut Bits, h: &Huff) -> Result<u16, &'static str> {
    let mut code: i32 = 0;
    let mut first: i32 = 0;
    let mut index: i32 = 0;
    for len in 1..16 {
        code |= b.need(1)? as i32;
        let count = h.counts[len] as i32;
        if code - count < first {
            return Ok(h.symbols[(index + (code - first)) as usize]);
        }
        index += count;
        first += count;
        first <<= 1;
        code <<= 1;
    }
    Err("Corrupt")
}

const LBASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEXT: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DBASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385,
    24577,
];
const DEXT: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

/// Inflate a raw deflate stream; returns bytes consumed.
pub fn inflate(d: &[u8], out: &mut Vec<u8>, max: u64) -> Result<usize, &'static str> {
    let mut b = Bits { d, pos: 0, bit: 0, nbits: 0 };
    let start_len = out.len();
    loop {
        let last = b.need(1)?;
        let ty = b.need(2)?;
        match ty {
            0 => {
                b.align();
                if b.pos + 4 > d.len() {
                    return Err("Truncated");
                }
                let len = u16::from_le_bytes([d[b.pos], d[b.pos + 1]]) as usize;
                let nlen = u16::from_le_bytes([d[b.pos + 2], d[b.pos + 3]]) as usize;
                if len != (!nlen & 0xffff) {
                    return Err("Corrupt");
                }
                b.pos += 4;
                if b.pos + len > d.len() {
                    // a decoder hands out what it has of a stored block
                    out.extend_from_slice(&d[b.pos..]);
                    return Err("Truncated");
                }
                out.extend_from_slice(&d[b.pos..b.pos + len]);
                b.pos += len;
            }
            1 | 2 => {
                let (lit, dist) = if ty == 1 {
                    let mut l = [0u8; 288];
                    for i in 0..288 {
                        l[i] = if i < 144 {
                            8
                        } else if i < 256 {
                            9
                        } else if i < 280 {
                            7
                        } else {
                            8
                        };
                    }
                    (build_huff(&l), build_huff(&[5u8; 30]))
                } else {
                    let hlit = b.need(5)? as usize + 257;
                    let hdist = b.need(5)? as usize + 1;
                    let hclen = b.need(4)? as usize + 4;
                    const ORD: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                    let mut cl = [0u8; 19];
                    for i in 0..hclen {
                        cl[ORD[i]] = b.need(3)? as u8;
                    }
                    let ch = build_huff(&cl);
                    let mut lens = vec![0u8; hlit + hdist];
                    let mut i = 0;
                    while i < hlit + hdist {
                        let sym = decode_sym(&mut b, &ch)?;
                        match sym {
                            0..=15 => {
                                lens[i] = sym as u8;
                                i += 1;
                            }
                            16 => {
                                if i == 0 {
                                    return Err("Corrupt");
                                }
                                let prev = lens[i - 1];
                                let r = 3 + b.need(2)? as usize;
                                for _ in 0..r {
                                    if i >= lens.len() {
                                        return Err("Corrupt");
                                    }
                                    lens[i] = prev;
                                    i += 1;
                                }
                            }
                            17 | 18 => {
                                let r = if sym == 17 { 3 + b.need(3)? as usize } else { 11 + b.need(7)? as usize };
                                i += r;
                                if i > lens.len() {
                                    return Err("Corrupt");
                                }
                            }
                            _ => return Err("Corrupt"),
                        }
                    }
                    (build_huff(&lens[..hlit]), build_huff(&lens[hlit..]))
                };
                loop {
                    let sym = decode_sym(&mut b, &lit)?;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let si = (sym - 257) as usize;
                        if si >= 29 {
                            return Err("Corrupt");
                        }
                        let len = LBASE[si] as usize + b.need(LEXT[si] as u32)? as usize;
                        let ds = decode_sym(&mut b, &dist)? as usize;
                        if ds >= 30 {
                            return Err("Corrupt");
                        }
                        let dd = DBASE[ds] as usize + b.need(DEXT[ds] as u32)? as usize;
                        if dd > out.len() {
                            return Err("Corrupt");
                        }
                        let st = out.len() - dd;
                        for k in 0..len {
                            let x = out[st + k];
                            out.push(x);
                        }
                    }
                    if (out.len() - start_len) as u64 > max {
                        return Err("OutputTooLarge");
                    }
                }
            }
            _ => return Err("Corrupt"),
        }
        if (out.len() - start_len) as u64 > max {
            return Err("OutputTooLarge");
        }
        if last == 1 {
            break;
        }
    }
    Ok(b.pos)
}

/// Decode one gzip member at the start of `d`; returns (consumed).
fn gunzip_member(d: &[u8], out: &mut Vec<u8>, max: u64) -> Result<usize, &'static str> {
    if d.len() < 10 {
        if d.len() >= 2 && (d[0] != 0x1f || d[1] != 0x8b) {
            return Err("BadMagic");
        }
        return Err("Truncated");
    }
    if d[0] != 0x1f || d[1] != 0x8b {
        return Err("BadMagic");
    }
    if d[2] != 8 {
        return Err("Corrupt");
    }
    let flg = d[3];
    let mut p = 10;
    if flg & 4 != 0 {
        if p + 2 > d.len() {
            return Err("Truncated");
        }
        let xl = u16::from_le_bytes([d[p], d[p + 1]]) as usize;
        p += 2 + xl;
    }
    for bit in [8u8, 16u8] {
        if flg & bit != 0 {
            while p < d.len() && d[p] != 0 {
                p += 1;
            }
            p += 1;
        }
    }
    if flg & 2 != 0 {
        p += 2;
    }
    if p > d.len() {
        return Err("Truncated");
    }
    let start = out.len();
    let n = inflate(&d[p..], out, max)?;
    p += n;
    if p + 8 > d.len() {
        return Err("Truncated");
    }
    let crc = u32::from_le_bytes([d[p], d[p + 1], d[p + 2], d[p + 3]]);
    let isize = u32::from_le_bytes([d[p + 4], d[p + 5], d[p + 6], d[p + 7]]);
    if crc != crc32(0, &out[start..]) || isize != (out.len() - start) as u32 {
        return Err("ChecksumMismatch");
    }
    Ok(p + 8)
}

pub fn gunzip_all(d: &[u8], max: u64) -> Result<(Vec<u8>, u64), &'static str> {
    let mut out = vec![];
    let mut p = 0;
    let mut members = 0;
    if d.is_empty() {
        return Err("Truncated");
    }
    while p < d.len() {
        let n = gunzip_member(&d[p..], &mut out, max)?;
        p += n;
        members += 1;
        if out.len() as u64 > max {
            return Err("OutputTooLarge");
        }
    }
    Ok((out, members))
}

/// GzipDecoder.push_bounded(mut d, chunk, _, mut out) / finish(mut d, mut out)
pub fn gz_push(it: &mut Interp, a: &mut Vec<Value>, finish: bool) -> R<Value> {
    let max = it.sfield(&a[0], "max_out").as_int().unwrap_or(u64::MAX as i128) as u64;
    let mut pending = match it.sfield(&a[0], "pending") {
        Value::Bytes(b) => b.to_vec(),
        Value::List(l) => l.iter().map(|x| x.as_int().unwrap_or(0) as u8).collect(),
        _ => vec![],
    };
    let out_idx;
    if !finish {
        pending.extend_from_slice(&bs(a, 1)?);
        out_idx = a.len() - 1;
    } else {
        out_idx = 1;
    }
    let mut members = it.sfield(&a[0], "members").as_int().unwrap_or(0) as u64;
    let mut total = it.sfield(&a[0], "out_total").as_int().unwrap_or(0) as u64;
    // bytes of the current (unfinished) member already handed out
    let mut emitted = it.sfield(&a[0], "emitted").as_int().unwrap_or(0) as usize;
    // decode as many complete members as possible
    let mut err: Option<&'static str> = None;
    loop {
        if pending.is_empty() {
            break;
        }
        let mut out = vec![];
        match gunzip_member(&pending, &mut out, (max.saturating_sub(total)).saturating_add(emitted as u64)) {
            Ok(n) => {
                pending.drain(..n);
                members += 1;
                let fresh = &out[emitted.min(out.len())..];
                total += fresh.len() as u64;
                if total > max {
                    err = Some("OutputTooLarge");
                    break;
                }
                crate::methods::push_bytes(&mut a[out_idx], fresh);
                emitted = 0;
            }
            Err("Truncated") => {
                // hand out what the member has decoded so far
                if out.len() > emitted {
                    let fresh = &out[emitted..];
                    total += fresh.len() as u64;
                    crate::methods::push_bytes(&mut a[out_idx], fresh);
                    emitted = out.len();
                }
                if finish {
                    err = Some("Truncated");
                }
                break;
            }
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    if finish && err.is_none() && members == 0 {
        err = Some("Truncated");
    }
    let sid = it.struct_id("std.compress.gzip.GzipDecoder");
    let prog = it.prog.clone();
    let sd = &prog.structs[sid as usize];
    if let Value::Struct(o) = &mut a[0] {
        let o = crate::shared::Rc::make_mut(o);
        o.fields[sd.field_idx[&intern("pending")]] = Value::bytes(pending);
        o.fields[sd.field_idx[&intern("members")]] = Value::u64(members);
        o.fields[sd.field_idx[&intern("out_total")]] = Value::u64(total);
        o.fields[sd.field_idx[&intern("emitted")]] = Value::u64(emitted as u64);
    }
    match err {
        Some(e) => {
            let v = it.mk_variant("std.compress.gzip.GzipError", e, vec![]);
            fail(v)
        }
        None => Ok(Value::Unit),
    }
}

// ---------------- HMAC, ChaCha20, Poly1305 (RFC 2104, RFC 8439) ----------------

pub fn hmac(alg: u32, key: &[u8], msg: &[u8]) -> Vec<u8> {
    let (block, h): (usize, fn(&[u8]) -> Vec<u8>) = match alg {
        384 => (128, |d| sha512_generic(d, true)),
        512 => (128, |d| sha512_generic(d, false)),
        _ => (64, |d| sha256(d).to_vec()),
    };
    let mut k = if key.len() > block { h(key) } else { key.to_vec() };
    k.resize(block, 0);
    let mut inner: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(msg);
    let ih = h(&inner);
    let mut outer: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&ih);
    h(&outer)
}

fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

pub fn chacha20_block(key: &[u8], counter: u32, nonce: &[u8]) -> [u8; 64] {
    let w = |b: &[u8], i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    let mut st = [0u32; 16];
    st[0] = 0x61707865;
    st[1] = 0x3320646e;
    st[2] = 0x79622d32;
    st[3] = 0x6b206574;
    for i in 0..8 {
        st[4 + i] = w(key, i);
    }
    st[12] = counter;
    for i in 0..3 {
        st[13 + i] = w(nonce, i);
    }
    let mut x = st;
    for _ in 0..10 {
        qr(&mut x, 0, 4, 8, 12);
        qr(&mut x, 1, 5, 9, 13);
        qr(&mut x, 2, 6, 10, 14);
        qr(&mut x, 3, 7, 11, 15);
        qr(&mut x, 0, 5, 10, 15);
        qr(&mut x, 1, 6, 11, 12);
        qr(&mut x, 2, 7, 8, 13);
        qr(&mut x, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[4 * i..4 * i + 4].copy_from_slice(&x[i].wrapping_add(st[i]).to_le_bytes());
    }
    out
}

pub fn chacha20_xor(key: &[u8], counter: u32, nonce: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for (j, chunk) in data.chunks(64).enumerate() {
        let ks = chacha20_block(key, counter.wrapping_add(j as u32), nonce);
        for (i, b) in chunk.iter().enumerate() {
            out.push(b ^ ks[i]);
        }
    }
    out
}

pub fn poly1305(key: &[u8], msg: &[u8]) -> [u8; 16] {
    // 130-bit arithmetic with 26-bit limbs
    let le = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let r0 = le(&key[0..]) & 0x3ffffff;
    let r1 = (le(&key[3..]) >> 2) & 0x3ffff03;
    let r2 = (le(&key[6..]) >> 4) & 0x3ffc0ff;
    let r3 = (le(&key[9..]) >> 6) & 0x3f03fff;
    let r4 = (le(&key[12..]) >> 8) & 0x00fffff;
    let (s1, s2, s3, s4) = (r1 * 5, r2 * 5, r3 * 5, r4 * 5);
    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u32, 0u32, 0u32, 0u32, 0u32);
    for chunk in msg.chunks(16) {
        let mut b = [0u8; 17];
        b[..chunk.len()].copy_from_slice(chunk);
        b[chunk.len()] = 1;
        let hibit = (b[16] as u32) << 24;
        h0 += le(&b[0..]) & 0x3ffffff;
        h1 += (le(&b[3..]) >> 2) & 0x3ffffff;
        h2 += (le(&b[6..]) >> 4) & 0x3ffffff;
        h3 += (le(&b[9..]) >> 6) & 0x3ffffff;
        h4 += (le(&b[12..]) >> 8) | hibit;
        let m = |a: u32, b: u32| a as u64 * b as u64;
        let d0 = m(h0, r0) + m(h1, s4) + m(h2, s3) + m(h3, s2) + m(h4, s1);
        let mut d1 = m(h0, r1) + m(h1, r0) + m(h2, s4) + m(h3, s3) + m(h4, s2);
        let mut d2 = m(h0, r2) + m(h1, r1) + m(h2, r0) + m(h3, s4) + m(h4, s3);
        let mut d3 = m(h0, r3) + m(h1, r2) + m(h2, r1) + m(h3, r0) + m(h4, s4);
        let mut d4 = m(h0, r4) + m(h1, r3) + m(h2, r2) + m(h3, r1) + m(h4, r0);
        let mut c = (d0 >> 26) as u32;
        h0 = d0 as u32 & 0x3ffffff;
        d1 += c as u64;
        c = (d1 >> 26) as u32;
        h1 = d1 as u32 & 0x3ffffff;
        d2 += c as u64;
        c = (d2 >> 26) as u32;
        h2 = d2 as u32 & 0x3ffffff;
        d3 += c as u64;
        c = (d3 >> 26) as u32;
        h3 = d3 as u32 & 0x3ffffff;
        d4 += c as u64;
        c = (d4 >> 26) as u32;
        h4 = d4 as u32 & 0x3ffffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x3ffffff;
        h1 += c;
    }
    let mut c = h1 >> 26;
    h1 &= 0x3ffffff;
    h2 += c;
    c = h2 >> 26;
    h2 &= 0x3ffffff;
    h3 += c;
    c = h3 >> 26;
    h3 &= 0x3ffffff;
    h4 += c;
    c = h4 >> 26;
    h4 &= 0x3ffffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x3ffffff;
    h1 += c;
    // h - p
    let mut g0 = h0.wrapping_add(5);
    c = g0 >> 26;
    g0 &= 0x3ffffff;
    let mut g1 = h1.wrapping_add(c);
    c = g1 >> 26;
    g1 &= 0x3ffffff;
    let mut g2 = h2.wrapping_add(c);
    c = g2 >> 26;
    g2 &= 0x3ffffff;
    let mut g3 = h3.wrapping_add(c);
    c = g3 >> 26;
    g3 &= 0x3ffffff;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);
    let mask = (g4 >> 31).wrapping_sub(1);
    let nm = !mask;
    h0 = (h0 & nm) | (g0 & mask);
    h1 = (h1 & nm) | (g1 & mask);
    h2 = (h2 & nm) | (g2 & mask);
    h3 = (h3 & nm) | (g3 & mask);
    h4 = (h4 & nm) | (g4 & mask);
    let f0 = (h0 | (h1 << 26)) as u64;
    let f1 = ((h1 >> 6) | (h2 << 20)) as u64;
    let f2 = ((h2 >> 12) | (h3 << 14)) as u64;
    let f3 = ((h3 >> 18) | (h4 << 8)) as u64;
    let mut f = f0 + le(&key[16..]) as u64;
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&(f as u32).to_le_bytes());
    f = f1 + le(&key[20..]) as u64 + (f >> 32);
    out[4..8].copy_from_slice(&(f as u32).to_le_bytes());
    f = f2 + le(&key[24..]) as u64 + (f >> 32);
    out[8..12].copy_from_slice(&(f as u32).to_le_bytes());
    f = f3 + le(&key[28..]) as u64 + (f >> 32);
    out[12..16].copy_from_slice(&(f as u32).to_le_bytes());
    out
}

fn aead_tag(key: &[u8], nonce: &[u8], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let otk = chacha20_block(key, 0, nonce);
    let mut m = Vec::with_capacity(aad.len() + ct.len() + 48);
    m.extend_from_slice(aad);
    m.resize(m.len() + (16 - aad.len() % 16) % 16, 0);
    m.extend_from_slice(ct);
    m.resize(m.len() + (16 - ct.len() % 16) % 16, 0);
    m.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    m.extend_from_slice(&(ct.len() as u64).to_le_bytes());
    poly1305(&otk[..32], &m)
}

pub fn chacha20_poly1305_seal(key: &[u8], nonce: &[u8], aad: &[u8], plain: &[u8]) -> Vec<u8> {
    let mut ct = chacha20_xor(key, 1, nonce, plain);
    let tag = aead_tag(key, nonce, aad, &ct);
    ct.extend_from_slice(&tag);
    ct
}

pub fn chacha20_poly1305_open(key: &[u8], nonce: &[u8], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 16 {
        return None;
    }
    let (ct, tag) = sealed.split_at(sealed.len() - 16);
    let want = aead_tag(key, nonce, aad, ct);
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= want[i] ^ tag[i];
    }
    if diff != 0 {
        return None;
    }
    Some(chacha20_xor(key, 1, nonce, ct))
}

#[cfg(test)]
mod tests {
    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    #[test]
    fn ed25519() {
        // RFC 8032 test 1, then signatures made by OpenSSL
        let cases = [
            (
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
                "",
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
            ),
            (
                "3707d59fa756822162637ce241e20bb1776642f86f570f32b4cdf8e1b273febe",
                "f054e0a4f98f7591042288c957637a54b3a7df56d35a24ef89125972e1d9e577677317ba32",
                "c87e9ff5ff592f233eb7cc11f4780d70c5d2b943c2351027731449f316f41363ddfb86d55bfea60ed61fa77c0b33bc29855db2e2447472d392be85e8262dd80c",
            ),
            (
                "988f5a3ad33ab1e4591332258a1fbe60342ac0577d94fac0d5ed1403e7dc67b9",
                "90667b3511940795ef8558e987c3a3a081fe20d17e08de32e14183d62b465acf705367a130f5fc679a7c8580bead9279a772f429428be43ed7cc3160a1e8b33153c64329718687d3d487",
                "e23499d6af3a9086dff79530dbe2dcda8c8d2e81ed2186ba5a47b59022786949aa2aebd9d34c9556b1ad0746c3a83332ecc2befd49f058673634aef928c3660b",
            ),
            (
                "757ae4f812bb1f4880e15ecf99711107ceadaffa1622618251aef2f0e47a9ef0",
                "5f428f5ae5b346487633afecd68c5eb0af56dfb5946432807856721eb01acf3e6e1c998411975996b661c0f52f004352cb78cfa3b4ac1bc6132a8f09a4ce5b83f9aa2f6f7dc9b8328f9c36d6f3d242259267620225e213299efeb59400ee97bc4e5c0aac2bd36e6ac9d2d52037f790",
                "0f64784e6658ee8ce885d5093dd9125d6f67db94a313a42b90359a812a591bb3c6c0bd54de1f92ff39d1abb92fe11ff7dbc85e324a09224691315378dac3c700",
            ),
        ];
        for (k, m, s) in cases {
            let (k, m, s) = (unhex(k), unhex(m), unhex(s));
            assert!(super::ed25519_verify(&k, &m, &s));
            let mut bad = m.clone();
            bad.push(0);
            assert!(!super::ed25519_verify(&k, &bad, &s));
            let mut bs = s.clone();
            bs[5] ^= 1;
            assert!(!super::ed25519_verify(&k, &m, &bs));
            let mut bs = s.clone();
            bs[40] ^= 1;
            assert!(!super::ed25519_verify(&k, &m, &bs));
        }
    }
}
