//! The transport under `http.fetch`: one request over TCP, or over TLS 1.3 through the system's OpenSSL,
//! loaded when first needed. The response is read until the peer closes or the message is complete.

use crate::interp::*;
use crate::program::*;
use crate::stdlib::*;
use crate::value::*;
use std::ffi::{CString, c_char, c_int, c_long, c_void};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

#[allow(non_snake_case)]
struct Ssl {
    TLS_client_method: unsafe extern "C" fn() -> *const c_void,
    SSL_CTX_new: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    SSL_CTX_free: unsafe extern "C" fn(*mut c_void),
    SSL_CTX_ctrl: unsafe extern "C" fn(*mut c_void, c_int, c_long, *mut c_void) -> c_long,
    SSL_CTX_set_default_verify_paths: unsafe extern "C" fn(*mut c_void) -> c_int,
    SSL_CTX_set_verify: unsafe extern "C" fn(*mut c_void, c_int, *const c_void),
    SSL_CTX_get_cert_store: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    SSL_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    SSL_free: unsafe extern "C" fn(*mut c_void),
    SSL_set_fd: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    SSL_ctrl: unsafe extern "C" fn(*mut c_void, c_int, c_long, *mut c_void) -> c_long,
    SSL_set1_host: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    SSL_connect: unsafe extern "C" fn(*mut c_void) -> c_int,
    SSL_read: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
    SSL_write: unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int,
    SSL_get_error: unsafe extern "C" fn(*const c_void, c_int) -> c_int,
    SSL_get_verify_result: unsafe extern "C" fn(*const c_void) -> c_long,
    SSL_shutdown: unsafe extern "C" fn(*mut c_void) -> c_int,
    ERR_get_error: unsafe extern "C" fn() -> std::ffi::c_ulong,
    ERR_error_string_n: unsafe extern "C" fn(std::ffi::c_ulong, *mut c_char, usize),
    X509_verify_cert_error_string: unsafe extern "C" fn(c_long) -> *const c_char,
    BIO_new_mem_buf: unsafe extern "C" fn(*const c_void, c_int) -> *mut c_void,
    BIO_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    PEM_read_bio_X509: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void, *mut c_void) -> *mut c_void,
    X509_STORE_add_cert: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    X509_free: unsafe extern "C" fn(*mut c_void),
}

fn load_ssl() -> Result<&'static Ssl, String> {
    static CELL: std::sync::OnceLock<Result<Ssl, String>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| unsafe {
        let open = |names: &[&str]| -> *mut c_void {
            for n in names {
                let c = CString::new(*n).unwrap();
                let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL);
                if !h.is_null() {
                    return h;
                }
            }
            std::ptr::null_mut()
        };
        let crypto = open(&["libcrypto.so.3", "libcrypto.so", "libcrypto.dylib"]);
        let ssl = open(&["libssl.so.3", "libssl.so", "libssl.dylib"]);
        if ssl.is_null() || crypto.is_null() {
            return Err("OpenSSL 3 (libssl.so.3) is not available".to_string());
        }
        macro_rules! sym {
            ($n:ident) => {{
                let c = CString::new(stringify!($n)).unwrap();
                let mut p = libc::dlsym(ssl, c.as_ptr());
                if p.is_null() {
                    p = libc::dlsym(crypto, c.as_ptr());
                }
                if p.is_null() {
                    return Err(format!("OpenSSL lacks {}", stringify!($n)));
                }
                std::mem::transmute(p)
            }};
        }
        Ok(Ssl {
            TLS_client_method: sym!(TLS_client_method),
            SSL_CTX_new: sym!(SSL_CTX_new),
            SSL_CTX_free: sym!(SSL_CTX_free),
            SSL_CTX_ctrl: sym!(SSL_CTX_ctrl),
            SSL_CTX_set_default_verify_paths: sym!(SSL_CTX_set_default_verify_paths),
            SSL_CTX_set_verify: sym!(SSL_CTX_set_verify),
            SSL_CTX_get_cert_store: sym!(SSL_CTX_get_cert_store),
            SSL_new: sym!(SSL_new),
            SSL_free: sym!(SSL_free),
            SSL_set_fd: sym!(SSL_set_fd),
            SSL_ctrl: sym!(SSL_ctrl),
            SSL_set1_host: sym!(SSL_set1_host),
            SSL_connect: sym!(SSL_connect),
            SSL_read: sym!(SSL_read),
            SSL_write: sym!(SSL_write),
            SSL_get_error: sym!(SSL_get_error),
            SSL_get_verify_result: sym!(SSL_get_verify_result),
            SSL_shutdown: sym!(SSL_shutdown),
            ERR_get_error: sym!(ERR_get_error),
            ERR_error_string_n: sym!(ERR_error_string_n),
            X509_verify_cert_error_string: sym!(X509_verify_cert_error_string),
            BIO_new_mem_buf: sym!(BIO_new_mem_buf),
            BIO_free: sym!(BIO_free),
            PEM_read_bio_X509: sym!(PEM_read_bio_X509),
            X509_STORE_add_cert: sym!(X509_STORE_add_cert),
            X509_free: sym!(X509_free),
        })
    })
    .as_ref()
    .map_err(|e| e.clone())
}

enum Fail {
    Io(std::io::Error),
    Timeout,
    Tls(String),
    TooLarge,
}

fn ssl_error(s: &Ssl, what: &str) -> String {
    let mut msg = String::from(what);
    unsafe {
        loop {
            let e = (s.ERR_get_error)();
            if e == 0 {
                break;
            }
            let mut buf = [0 as c_char; 256];
            (s.ERR_error_string_n)(e, buf.as_mut_ptr(), buf.len());
            let t = std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy();
            msg.push_str(": ");
            msg.push_str(&t);
        }
    }
    msg
}

/// Whether `buf` holds a whole HTTP response (head plus a body framed by length or chunks).
fn complete(buf: &[u8]) -> bool {
    let end = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(e) => e,
        None => return false,
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
    let body = &buf[end + 4..];
    let status: u32 = head.get(9..12).and_then(|s| s.parse().ok()).unwrap_or(0);
    if status == 204 || status == 304 || (100..200).contains(&status) {
        return true;
    }
    for line in head.split("\r\n") {
        if let Some(v) = line.strip_prefix("content-length:") {
            if let Ok(n) = v.trim().parse::<usize>() {
                return body.len() >= n;
            }
        }
        if line.starts_with("transfer-encoding:") && line.contains("chunked") {
            return body.ends_with(b"0\r\n\r\n") && (body.len() == 5 || body.ends_with(b"\r\n0\r\n\r\n"));
        }
    }
    false
}

/// Try each address in turn until one completes the exchange; a reset or refused connection moves on.
fn exchange(
    tls: bool,
    sni: &str,
    addrs: &[String],
    port: u16,
    wire: &[u8],
    deadline: Instant,
    max: usize,
    pem: &[u8],
    system: bool,
    head_only: bool,
) -> Result<Vec<u8>, Fail> {
    let mut last = Fail::Io(std::io::Error::from_raw_os_error(libc::EHOSTUNREACH));
    for a in addrs {
        match exchange_one(tls, sni, std::slice::from_ref(a), port, wire, deadline, max, pem, system, head_only) {
            Ok(v) => return Ok(v),
            Err(Fail::Io(e)) => last = Fail::Io(e),
            Err(Fail::Tls(m)) if m.contains("os error") && !m.contains("certificate") => last = Fail::Tls(m),
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

fn exchange_one(
    tls: bool,
    sni: &str,
    addrs: &[String],
    port: u16,
    wire: &[u8],
    deadline: Instant,
    max: usize,
    pem: &[u8],
    system: bool,
    head_only: bool,
) -> Result<Vec<u8>, Fail> {
    let left = || deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero());
    let mut last: Option<std::io::Error> = None;
    let mut stream = None;
    for a in addrs {
        let ip: IpAddr = match a.trim_start_matches('[').trim_end_matches(']').parse() {
            Ok(ip) => ip,
            Err(_) => continue,
        };
        let t = left().ok_or(Fail::Timeout)?;
        match TcpStream::connect_timeout(&SocketAddr::new(ip, port), t) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => last = Some(e),
            Err(e) => last = Some(e),
        }
    }
    let mut stream = match stream {
        Some(s) => s,
        None => {
            return Err(match last {
                Some(e) if e.kind() == std::io::ErrorKind::TimedOut => Fail::Timeout,
                Some(e) => Fail::Io(e),
                None => Fail::Io(std::io::Error::from_raw_os_error(libc::EHOSTUNREACH)),
            });
        }
    };
    let _ = stream.set_nodelay(true);
    let mut out = Vec::new();
    let _ = head_only;
    if !tls {
        stream.set_write_timeout(left()).map_err(Fail::Io)?;
        stream.write_all(wire).map_err(|e| if e.kind() == std::io::ErrorKind::WouldBlock { Fail::Timeout } else { Fail::Io(e) })?;
        let mut buf = vec![0u8; 65536];
        loop {
            let t = left().ok_or(Fail::Timeout)?;
            stream.set_read_timeout(Some(t)).map_err(Fail::Io)?;
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if out.len() > max {
                        return Err(Fail::TooLarge);
                    }
                    if complete(&out) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return Err(Fail::Timeout),
                Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) && !out.is_empty() => break,
                Err(e) => return Err(Fail::Io(e)),
            }
        }
        return Ok(out);
    }
    let s = load_ssl().map_err(Fail::Tls)?;
    unsafe {
        let ctx = (s.SSL_CTX_new)((s.TLS_client_method)());
        if ctx.is_null() {
            return Err(Fail::Tls(ssl_error(s, "SSL_CTX_new")));
        }
        struct Guard<'a>(&'a Ssl, *mut c_void, *mut c_void);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                unsafe {
                    if !self.2.is_null() {
                        (self.0.SSL_free)(self.2);
                    }
                    (self.0.SSL_CTX_free)(self.1);
                }
            }
        }
        let mut g = Guard(s, ctx, std::ptr::null_mut());
        // TLS 1.3 only
        (s.SSL_CTX_ctrl)(ctx, 123, 0x0304, std::ptr::null_mut());
        if system || pem.is_empty() {
            (s.SSL_CTX_set_default_verify_paths)(ctx);
        }
        if !pem.is_empty() {
            let store = (s.SSL_CTX_get_cert_store)(ctx);
            let bio = (s.BIO_new_mem_buf)(pem.as_ptr() as *const c_void, pem.len() as c_int);
            loop {
                let x = (s.PEM_read_bio_X509)(bio, std::ptr::null_mut(), std::ptr::null(), std::ptr::null_mut());
                if x.is_null() {
                    break;
                }
                (s.X509_STORE_add_cert)(store, x);
                (s.X509_free)(x);
            }
            (s.BIO_free)(bio);
            while (s.ERR_get_error)() != 0 {}
        }
        (s.SSL_CTX_set_verify)(ctx, 1, std::ptr::null());
        let ssl = (s.SSL_new)(ctx);
        g.2 = ssl;
        (s.SSL_set_fd)(ssl, stream.as_raw_fd());
        let host = CString::new(sni).unwrap_or_default();
        if !sni.is_empty() && sni.parse::<IpAddr>().is_err() {
            (s.SSL_ctrl)(ssl, 55, 0, host.as_ptr() as *mut c_void);
        }
        (s.SSL_set1_host)(ssl, host.as_ptr());
        stream.set_read_timeout(left()).map_err(Fail::Io)?;
        stream.set_write_timeout(left()).map_err(Fail::Io)?;
        let rc = (s.SSL_connect)(ssl);
        if rc != 1 {
            let code = (s.SSL_get_error)(ssl, rc);
            let os = std::io::Error::last_os_error();
            let v = (s.SSL_get_verify_result)(ssl);
            let mut msg = ssl_error(s, &format!("TLS handshake failed (ssl error {}, {})", code, os));
            if v != 0 {
                let t = std::ffi::CStr::from_ptr((s.X509_verify_cert_error_string)(v)).to_string_lossy();
                msg.push_str(&format!(" (certificate: {})", t));
            }
            if left().is_none() {
                return Err(Fail::Timeout);
            }
            return Err(Fail::Tls(msg));
        }
        let mut at = 0;
        while at < wire.len() {
            let n = (s.SSL_write)(ssl, wire[at..].as_ptr() as *const c_void, (wire.len() - at).min(1 << 30) as c_int);
            if n <= 0 {
                return Err(Fail::Tls(ssl_error(s, "TLS write failed")));
            }
            at += n as usize;
        }
        let mut buf = vec![0u8; 65536];
        loop {
            let t = left().ok_or(Fail::Timeout)?;
            stream.set_read_timeout(Some(t)).map_err(Fail::Io)?;
            let n = (s.SSL_read)(ssl, buf.as_mut_ptr() as *mut c_void, buf.len() as c_int);
            if n > 0 {
                out.extend_from_slice(&buf[..n as usize]);
                if out.len() > max {
                    return Err(Fail::TooLarge);
                }
                if complete(&out) {
                    break;
                }
                continue;
            }
            let e = (s.SSL_get_error)(ssl, n);
            match e {
                6 => break,                    // closed cleanly
                5 if !out.is_empty() => break, // peer hung up without close_notify
                2 | 3 => return Err(Fail::Timeout),
                _ => {
                    let errno = std::io::Error::last_os_error();
                    if matches!(errno.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
                        return Err(Fail::Timeout);
                    }
                    return Err(Fail::Tls(ssl_error(s, "TLS read failed")));
                }
            }
        }
        (s.SSL_shutdown)(ssl);
    }
    Ok(out)
}

pub fn register(v: &mut Vec<(&'static str, NativeFn)>) {
    nat!(v, "http.exchange", |it, a, t| {
        let tls = matches!(arg(a, 0), Value::Bool(true));
        let sni = st(a, 1)?;
        let addrs = strs(a, 2)?;
        let port = u(a, 3)? as u16;
        let wire = bs(a, 4)?.into_owned();
        let deadline_ms = u(a, 5)?;
        let max = u(a, 6)? as usize;
        let pem = bs(a, 7)?.into_owned();
        let system = matches!(arg(a, 8), Value::Bool(true));
        if std::env::var_os("BLOOD_TRACE_HTTP").is_some() {
            eprintln!("http.exchange tls={} sni={:?} addrs={:?} port={}", tls, sni, addrs, port);
        }
        let now_ms = crate::sys::mono_ns() / 1_000_000;
        let deadline = Instant::now() + Duration::from_millis(deadline_ms.saturating_sub(now_ms));
        let r = crate::gil::blocking(|| exchange(tls, &sni, &addrs, port, &wire, deadline, max, &pem, system, false));
        match r {
            Ok(out) => Ok(Value::bytes(out)),
            Err(Fail::Timeout) => fail(it.mk_variant("http.FetchError", "Timeout", vec![])),
            Err(Fail::TooLarge) => fail(it.mk_variant("http.FetchError", "TooLarge", vec![Value::u64(max as u64)])),
            Err(Fail::Tls(m)) => {
                let e = it.mk_struct("tls.Error", vec![("message", Value::string(m))]);
                fail(it.mk_variant("http.FetchError", "Tls", vec![e]))
            }
            Err(Fail::Io(e)) => {
                let err = match it.from_io(e, "") {
                    Ctrl::Fail(v) => v,
                    other => return Err(other),
                };
                fail(it.mk_variant("http.FetchError", "Network", vec![err]))
            }
        }
    });
}
