// std.sys / std.os / std.path / std.time / std.sync / std.hot natives.
use crate::interp::*;
use crate::program::*;
use crate::shared::Rc;
use crate::shared::RefCell;
use crate::stdlib::*;
use crate::value::*;
use std::ffi::CString;

pub fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub fn strerror(code: i32) -> String {
    unsafe {
        let p = libc::strerror(code);
        if p.is_null() {
            return format!("Unknown error {}", code);
        }
        std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

impl Interp {
    pub fn io_kind(&mut self, code: i32) -> Value {
        let name = match code {
            libc::ENOENT => "NotFound",
            libc::EACCES | libc::EPERM => "Denied",
            libc::EEXIST => "Exists",
            libc::ENOTDIR => "NotDir",
            libc::EISDIR => "IsDir",
            libc::EINVAL => "Invalid",
            libc::ENOTEMPTY => "NotEmpty",
            libc::ETIMEDOUT => "TimedOut",
            libc::EPIPE => "BrokenPipe",
            _ => {
                return self.mk_variant("std.sys.IoKind", "Other", vec![Value::i32(code)]);
            }
        };
        self.mk_variant("std.sys.IoKind", name, vec![])
    }
    pub fn io_err(&mut self, code: i32, path: &str) -> Ctrl {
        let k = self.io_kind(code);
        Ctrl::Fail(self.mk_struct("std.sys.IoError", vec![("kind", k), ("path", Value::str(path))]))
    }
    pub fn io_err_kind(&mut self, kind: &str, path: &str) -> Ctrl {
        let k = self.mk_variant("std.sys.IoKind", kind, vec![]);
        Ctrl::Fail(self.mk_struct("std.sys.IoError", vec![("kind", k), ("path", Value::str(path))]))
    }
    pub fn from_io(&mut self, e: std::io::Error, path: &str) -> Ctrl {
        match e.raw_os_error() {
            Some(c) => self.io_err(c, path),
            None => match e.kind() {
                std::io::ErrorKind::UnexpectedEof => self.io_err_kind("UnexpectedEof", path),
                std::io::ErrorKind::InvalidData => self.malformed(0),
                std::io::ErrorKind::TimedOut => self.io_err_kind("TimedOut", path),
                _ => self.io_err(libc::EIO, path),
            },
        }
    }
    pub fn errno_err(&mut self, code: i32) -> Ctrl {
        Ctrl::Fail(self.mk_struct("std.os.Errno", vec![("code", Value::i32(code))]))
    }
    pub fn fd_val(&mut self, fd: i32) -> Value {
        self.mk_struct("std.os.Fd", vec![("raw", Value::i32(fd))])
    }
}

pub fn fd_of(a: &[Value], i: usize) -> R<i32> {
    Ok(int(a, i)? as i32)
}

fn cpath(p: &str) -> CString {
    CString::new(p.as_bytes().iter().copied().filter(|c| *c != 0).collect::<Vec<u8>>()).unwrap()
}

fn lstat(p: &str) -> Result<libc::stat, i32> {
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        let c = cpath(p);
        if libc::lstat(c.as_ptr(), &mut st) != 0 {
            return Err(errno());
        }
        Ok(st)
    }
}

fn file_kind(it: &mut Interp, mode: u32) -> Value {
    let k = match mode & libc::S_IFMT {
        libc::S_IFREG => "File",
        libc::S_IFDIR => "Dir",
        libc::S_IFLNK => "Symlink",
        _ => "Other",
    };
    it.mk_variant("std.sys.FileKind", k, vec![])
}

fn stat_value(it: &mut Interp, st: &libc::stat) -> Value {
    let kind = file_kind(it, st.st_mode);
    let ts = it.mk_struct("std.time.Timestamp", vec![("ns", Value::i64(st.st_mtime * 1_000_000_000 + st.st_mtime_nsec))]);
    it.mk_struct(
        "std.sys.Stat",
        vec![
            ("kind", kind),
            ("len", Value::u64(st.st_size as u64)),
            ("mode", Value::Int((st.st_mode & 0xffff) as u64, IntTy::U16)),
            ("modified", ts),
            ("dev", Value::u64(st.st_dev as u64)),
            ("inode", Value::u64(st.st_ino as u64)),
        ],
    )
}

fn write_file_atomic(path: &str, data: &[u8], sync: bool) -> std::io::Result<()> {
    use std::io::Write;
    let p = std::path::Path::new(path);
    let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mode = std::fs::metadata(path).ok().map(|m| {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode()
    });
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let tmp = dir.join(format!(".{}.{}.{}.tmp", name, std::process::id(), n));
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(m))?;
        }
        if sync {
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
        // report errors against the destination
        if let Err(e) = &res {
            if e.raw_os_error() == Some(libc::ENOENT) || e.raw_os_error() == Some(libc::ENOTDIR) {
                return res;
            }
        }
    }
    res
}

fn remove_tree(p: &str) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }
}

pub fn normalize(p: &str) -> String {
    let abs = p.starts_with('/');
    let mut parts: Vec<&str> = vec![];
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !abs {
                    parts.push("..");
                }
            }
            c => parts.push(c),
        }
    }
    let s = parts.join("/");
    if abs {
        format!("/{}", s)
    } else if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

fn resolve(p: &str) -> String {
    let abs = if p.starts_with('/') {
        p.to_string()
    } else {
        let cwd = std::env::current_dir().map(|c| c.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
        format!("{}/{}", cwd, p)
    };
    let norm = normalize(&abs);
    // realpath the longest existing prefix
    let comps: Vec<&str> = norm.split('/').filter(|c| !c.is_empty()).collect();
    for k in (0..=comps.len()).rev() {
        let prefix = format!("/{}", comps[..k].join("/"));
        if let Ok(r) = std::fs::canonicalize(&prefix) {
            let mut out = r.to_string_lossy().into_owned();
            for c in &comps[k..] {
                if !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(c);
            }
            return out;
        }
    }
    norm
}

fn path_join(a: &str, b: &str) -> String {
    if b.starts_with('/') {
        return b.to_string();
    }
    if a.is_empty() {
        return b.to_string();
    }
    if b.is_empty() {
        return a.to_string();
    }
    if a.ends_with('/') { format!("{}{}", a, b) } else { format!("{}/{}", a, b) }
}

fn path_parent(p: &str) -> Option<String> {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return None;
    }
    match t.rfind('/') {
        Some(0) => Some("/".into()),
        Some(i) => Some(t[..i].trim_end_matches('/').to_string()).map(|s| if s.is_empty() { "/".into() } else { s }),
        None => None,
    }
}

fn path_file_name(p: &str) -> Option<String> {
    let t = p.trim_end_matches('/');
    let name = match t.rfind('/') {
        Some(i) => &t[i + 1..],
        None => t,
    };
    if name.is_empty() || name == "." || name == ".." { None } else { Some(name.to_string()) }
}

pub fn mono_ns() -> u64 {
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }
}

fn wall_ns() -> i64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    d.as_nanos() as i64
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

pub fn format_rfc3339(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let frac = ns.rem_euclid(1_000_000_000);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let base = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", y, m, d, rem / 3600, (rem / 60) % 60, rem % 60);
    if frac == 0 {
        format!("{}Z", base)
    } else {
        let f = format!("{:09}", frac);
        format!("{}.{}Z", base, f.trim_end_matches('0'))
    }
}

pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let num = |a: usize, n: usize| -> Option<i64> { std::str::from_utf8(&b[a..a + n]).ok()?.parse().ok() };
    let y = num(0, 4)?;
    let mo = num(5, 2)? as u32;
    let d = num(8, 2)? as u32;
    let h = num(11, 2)?;
    let mi = num(14, 2)?;
    let se = num(17, 2)?;
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't' && b[10] != b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let mut i = 19;
    let mut frac: i64 = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let st = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let digits = &s[st..i];
        let mut f = String::from(digits);
        f.truncate(9);
        while f.len() < 9 {
            f.push('0');
        }
        frac = f.parse().ok()?;
    }
    let mut off: i64 = 0;
    if i < b.len() && (b[i] == b'Z' || b[i] == b'z') {
        i += 1;
    } else if i + 6 <= b.len() && (b[i] == b'+' || b[i] == b'-') {
        let oh = num(i + 1, 2)?;
        let om = num(i + 4, 2)?;
        off = (oh * 3600 + om * 60) * if b[i] == b'+' { 1 } else { -1 };
        i += 6;
    } else {
        return None;
    }
    if i != b.len() {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    Some(((days * 86400 + h * 3600 + mi * 60 + se) - off) * 1_000_000_000 + frac)
}

fn find_in_path(prog: &str) -> Option<String> {
    if prog.contains('/') {
        return Some(prog.to_string());
    }
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split(':') {
        let cand = format!("{}/{}", if dir.is_empty() { "." } else { dir }, prog);
        if let Ok(md) = std::fs::metadata(&cand) {
            use std::os::unix::fs::PermissionsExt;
            if md.is_file() && md.permissions().mode() & 0o111 != 0 {
                return Some(cand);
            }
        }
    }
    None
}

struct Cmd {
    program: String,
    args: Vec<String>,
    cwd: String,
    env: Option<Vec<String>>,
    stdout: (String, String),
    stderr: (String, String),
    timeout_ns: u64,
}

fn read_cmd(it: &mut Interp, v: &Value) -> Cmd {
    let s = |it: &Interp, n: &str| -> String {
        match it.sfield(v, n) {
            Value::Str(b) => String::from_utf8_lossy(&b).into_owned(),
            _ => String::new(),
        }
    };
    let program = s(it, "program");
    let cwd = s(it, "cwd");
    let args = strs(&[it.sfield(v, "args")], 0).unwrap_or_default();
    let env = match it.sfield(v, "env").as_option() {
        Some(Some(l)) => Some(strs(&[l.clone()], 0).unwrap_or_default()),
        _ => None,
    };
    let stream = |it: &Interp, n: &str| -> (String, String) {
        let sv = it.sfield(v, n);
        let name = it.variant_name(&sv).map(|x| x.to_string()).unwrap_or("Capture".into());
        let path = match it.sfield(&sv, "path") {
            Value::Str(b) => String::from_utf8_lossy(&b).into_owned(),
            _ => String::new(),
        };
        (name, path)
    };
    let stdout = stream(it, "stdout");
    let stderr = stream(it, "stderr");
    let timeout_ns = it.sfield(v, "timeout_ns").as_int().unwrap_or(0) as u64;
    Cmd { program, args, cwd, env, stdout, stderr, timeout_ns }
}

fn build_command(c: &Cmd) -> std::process::Command {
    use std::process::Stdio;
    let mut cmd = std::process::Command::new(&c.program);
    cmd.args(&c.args);
    if !c.cwd.is_empty() {
        cmd.current_dir(&c.cwd);
    }
    if let Some(env) = &c.env {
        cmd.env_clear();
        for kv in env {
            if let Some((k, v)) = kv.split_once('=') {
                cmd.env(k, v);
            }
        }
    }
    let mk = |s: &(String, String)| -> Stdio {
        match s.0.as_str() {
            "Inherit" => Stdio::inherit(),
            "Null" => Stdio::null(),
            "File" => match std::fs::OpenOptions::new().create(true).append(true).open(&s.1) {
                Ok(f) => Stdio::from(f),
                Err(_) => Stdio::null(),
            },
            _ => Stdio::piped(),
        }
    };
    cmd.stdout(mk(&c.stdout));
    cmd.stderr(mk(&c.stderr));
    cmd
}

fn exit_value(it: &mut Interp, st: std::process::ExitStatus) -> Value {
    use std::os::unix::process::ExitStatusExt;
    if let Some(c) = st.code() {
        it.mk_variant("std.sys.Exit", "Code", vec![Value::u8(c as u8)])
    } else if let Some(s) = st.signal() {
        it.mk_variant("std.sys.Exit", "Signal", vec![Value::u8(s as u8)])
    } else {
        it.mk_variant("std.sys.Exit", "Unknown", vec![])
    }
}

fn run_cmd(it: &mut Interp, c: &Cmd) -> R<Value> {
    let mut cmd = build_command(c);
    cmd.stdin(std::process::Stdio::null());
    let program = c.program.clone();
    let mut child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => return Err(it.from_io(e, &program)),
    };
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let h1 = std::thread::spawn(move || {
        let mut v = vec![];
        if let Some(p) = out_pipe.as_mut() {
            use std::io::Read;
            let _ = p.read_to_end(&mut v);
        }
        v
    });
    let h2 = std::thread::spawn(move || {
        let mut v = vec![];
        if let Some(p) = err_pipe.as_mut() {
            use std::io::Read;
            let _ = p.read_to_end(&mut v);
        }
        v
    });
    let start = std::time::Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if c.timeout_ns > 0 && start.elapsed().as_nanos() as u64 > c.timeout_ns {
                    let _ = child.kill();
                    timed_out = true;
                    break child.wait().unwrap();
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            Err(e) => return Err(it.from_io(e, &program)),
        }
    };
    let so = h1.join().unwrap_or_default();
    let se = h2.join().unwrap_or_default();
    let ev = exit_value(it, status);
    Ok(it.mk_struct(
        "std.sys.Output",
        vec![
            ("status", ev),
            ("stdout", Value::Str(Rc::new(so))),
            ("stderr", Value::Str(Rc::new(se))),
            ("timed_out", Value::Bool(timed_out)),
        ],
    ))
}

/// Spawned pipe children by pid, for every task: one task may start a child and another finish it.
static CHILDREN: std::sync::Mutex<Option<std::collections::HashMap<u32, std::process::Child>>> = std::sync::Mutex::new(None);

fn children<T>(f: impl FnOnce(&mut std::collections::HashMap<u32, std::process::Child>) -> T) -> T {
    f(CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default))
}

fn struct_words(v: &Value, it: &Interp) -> Vec<u64> {
    match it.sfield(v, "words") {
        Value::List(l) => l.iter().map(|x| x.as_int().unwrap_or(0) as u64).collect(),
        Value::Bytes(b) => b.iter().map(|x| *x as u64).collect(),
        _ => vec![],
    }
}

fn set_words(it: &Interp, v: &mut Value, words: &[u64]) {
    let _ = it;
    if let Value::Struct(o) = v {
        let o = Rc::make_mut(o);
        o.fields[0] = Value::list(words.iter().map(|w| Value::u64(*w)).collect());
    }
}

fn set_field(it: &Interp, v: &mut Value, name: &str, x: Value) {
    if let Value::Struct(o) = v {
        if let Some(&i) = it.prog.structs[o.ty as usize].field_idx.get(&intern(name)) {
            Rc::make_mut(o).fields[i] = x;
        }
    }
}

/// Copy `from` to `to` only if `to` does not exist, so that it appears whole: copy to a temporary
/// file beside it, then hard-link that into place, which fails if `to` exists. Where hard links
/// are refused, create `to` exclusively and copy into it.
fn copy_new(from: &str, to: &str) -> std::io::Result<u64> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dest = std::path::Path::new(to);
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dest.with_file_name(format!(".{}.{}.{}.copy", name, std::process::id(), n));
    let copied = std::fs::copy(from, &tmp)?;
    let linked = std::fs::hard_link(&tmp, dest);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(copied),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut src = std::fs::File::open(from)?;
            let perm = src.metadata()?.permissions();
            let mut dst = std::fs::OpenOptions::new().write(true).create_new(true).mode(perm.mode()).open(dest)?;
            let n = std::io::copy(&mut src, &mut dst)?;
            dst.set_permissions(std::fs::Permissions::from_mode(perm.mode()))?;
            Ok(n)
        }
    }
}

fn cstrs(v: &[String]) -> (Vec<CString>, Vec<*const libc::c_char>) {
    let cs: Vec<CString> = v.iter().map(|s| cpath(s)).collect();
    let mut ps: Vec<*const libc::c_char> = cs.iter().map(|c| c.as_ptr()).collect();
    ps.push(std::ptr::null());
    (cs, ps)
}

pub fn register(v: &mut Vec<(&'static str, NativeFn)>) {
    // ---- Env ----
    nat!(v, "svc:std.sys.Env.var", |it, a, t| Ok(Value::opt(std::env::var_os(st(a, 0)?).map(|x| {
        use std::os::unix::ffi::OsStrExt;
        Value::Str(Rc::new(x.as_bytes().to_vec()))
    }))));
    nat!(v, "svc:std.sys.Env.arg", |it, a, t| {
        let i = u(a, 0)? as usize;
        Ok(Value::opt(it.args.get(i).map(|s| Value::str(s))))
    });
    nat!(v, "svc:std.sys.Env.arg_bytes", |it, a, t| {
        let i = u(a, 0)? as usize;
        Ok(Value::opt(it.args.get(i).map(|s| Value::bytes(s.as_bytes().to_vec()))))
    });
    nat!(v, "svc:std.sys.Env.hostname", |it, a, t| {
        let mut buf = [0u8; 256];
        unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, 255) };
        let n = buf.iter().position(|c| *c == 0).unwrap_or(0);
        Ok(Value::Str(Rc::new(buf[..n].to_vec())))
    });
    nat!(v, "std.os.args", |it, a, t| Ok(Value::list(it.args.iter().map(|s| Value::str(s)).collect())));
    nat!(v, "std.sys.inherited_env", |it, a, t| {
        use std::os::unix::ffi::OsStrExt;
        Ok(Value::list(
            std::env::vars_os()
                .map(|(k, x)| {
                    let mut b = k.as_bytes().to_vec();
                    b.push(b'=');
                    b.extend_from_slice(x.as_bytes());
                    Value::Str(Rc::new(b))
                })
                .collect(),
        ))
    });
    nat!(v, "std.sys.home_dir", |it, a, t| Ok(Value::opt(std::env::var("HOME").ok().map(|s| Value::string(s)))));
    nat!(v, "std.sys.temp_dir", |it, a, t| Ok(Value::string(
        std::env::var("TMPDIR").ok().filter(|s| !s.is_empty()).unwrap_or("/tmp".into())
    )));

    // ---- Stdio ----
    nat!(v, "svc:std.sys.Stdio.eprintln", |it, a, t| {
        use std::io::Write;
        let mut b = bs(a, 0)?.into_owned();
        b.push(b'\n');
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().write_all(&b);
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Stdio.println", |it, a, t| {
        use std::io::Write;
        let mut b = bs(a, 0)?.into_owned();
        b.push(b'\n');
        let _ = std::io::stdout().write_all(&b);
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Stdio.print", |it, a, t| {
        use std::io::Write;
        let _ = std::io::stdout().write_all(&bs(a, 0)?);
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Stdio.write_out", |it, a, t| {
        use std::io::Write;
        let mut o = std::io::stdout();
        match o.write_all(&bs(a, 0)?).and_then(|_| o.flush()) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, "")),
        }
    });
    nat!(v, "svc:std.sys.Stdio.write_err", |it, a, t| {
        use std::io::Write;
        let _ = std::io::stderr().write_all(&bs(a, 0)?);
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Stdio.is_tty", |it, a, t| Ok(Value::Bool(unsafe { libc::isatty(fd_of(a, 0)?) } == 1)));
    nat!(v, "svc:std.sys.Stdio.read_in", |it, a, t| {
        let mut buf = vec![0u8; 65536];
        let n = crate::gil::blocking(|| unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) });
        if n < 0 {
            return Err(it.io_err(errno(), ""));
        }
        crate::methods::push_bytes(&mut a[0], &buf[..n as usize]);
        Ok(Value::u64(n as u64))
    });

    // ---- Clock / Time / Sleep / Random / Zone ----
    nat!(v, "svc:std.sys.Clock.now", |it, a, t| Ok(Value::u64(mono_ns())));
    nat!(v, "svc:std.sys.Time.now", |it, a, t| Ok(it.mk_struct("std.time.Timestamp", vec![("ns", Value::i64(wall_ns()))])));
    nat!(v, "svc:std.sys.Sleep.sleep", |it, a, t| {
        crate::gil::sleep(std::time::Duration::from_nanos(u(a, 0)?));
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Random.bytes", |it, a, t| {
        let n = u(a, 0)? as usize;
        let mut buf = vec![0u8; n];
        let r = unsafe { libc::getrandom(buf.as_mut_ptr() as *mut libc::c_void, n, 0) };
        if r < 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(Value::bytes(buf))
    });
    nat!(v, "svc:std.sys.Random.u64", |it, a, t| {
        let mut buf = [0u8; 8];
        unsafe { libc::getrandom(buf.as_mut_ptr() as *mut libc::c_void, 8, 0) };
        Ok(Value::u64(u64::from_le_bytes(buf)))
    });
    nat!(v, "svc:std.sys.Zone.offset", |it, a, t| Ok(Value::i64(0)));
    nat!(v, "std.time.wall_ns", |it, a, t| Ok(Value::i64(wall_ns())));
    nat!(v, "std.time.mono_ns", |it, a, t| Ok(Value::u64(mono_ns())));
    nat!(v, "std.time.Timer.start", |it, a, t| Ok(it.mk_struct("std.time.Timer", vec![("start", Value::u64(mono_ns()))])));
    nat!(v, "std.time.Timer.elapsed_ns", |it, a, t| {
        let s = it.sfield(arg(a, 0), "start").as_int().unwrap_or(0) as u64;
        Ok(Value::u64(mono_ns().saturating_sub(s)))
    });
    nat!(v, "std.time.Timer.elapsed_ms", |it, a, t| {
        let s = it.sfield(arg(a, 0), "start").as_int().unwrap_or(0) as u64;
        Ok(Value::u64(mono_ns().saturating_sub(s) / 1_000_000))
    });
    nat!(v, "std.time.millis", |it, a, t| Ok(it.mk_struct("std.time.Duration", vec![("ns", Value::i64((int(a, 0)? * 1_000_000) as i64))])));
    nat!(v, "std.time.nanos", |it, a, t| Ok(it.mk_struct("std.time.Duration", vec![("ns", Value::i64(int(a, 0)? as i64))])));
    nat!(v, "std.time.sleep", |it, a, t| {
        let ns = it.sfield(arg(a, 0), "ns").as_int().unwrap_or(0).max(0) as u64;
        crate::gil::sleep(std::time::Duration::from_nanos(ns));
        Ok(Value::Unit)
    });
    nat!(v, "std.time.format_rfc3339", |it, a, t| {
        let ns = it.sfield(arg(a, 0), "ns").as_int().unwrap_or(0) as i64;
        Ok(Value::string(format_rfc3339(ns)))
    });
    nat!(v, "std.time.parse_rfc3339", |it, a, t| match parse_rfc3339(&st(a, 0)?) {
        Some(ns) => Ok(it.mk_struct("std.time.Timestamp", vec![("ns", Value::i64(ns))])),
        None => Err(it.malformed(0)),
    });

    // ---- Fs ----
    nat!(v, "svc:std.sys.Fs.read_text", |it, a, t| {
        let p = st(a, 0)?;
        match std::fs::read(&p) {
            Ok(b) => match std::str::from_utf8(&b) {
                Ok(_) => Ok(Value::Str(Rc::new(b))),
                Err(e) => Err(it.malformed(e.valid_up_to() as u64)),
            },
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.read", |it, a, t| {
        let p = st(a, 0)?;
        match std::fs::read(&p) {
            Ok(b) => Ok(Value::bytes(b)),
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.write", |it, a, t| {
        let p = st(a, 0)?;
        match write_file_atomic(&p, &bs(a, 1)?, true) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.write_atomic", |it, a, t| {
        let p = st(a, 0)?;
        match write_file_atomic(&p, &bs(a, 1)?, false) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "std.sys.write_text", |it, a, t| {
        let p = st(a, 0)?;
        match write_file_atomic(&p, &bs(a, 1)?, true) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.append", |it, a, t| {
        use std::io::Write;
        let p = st(a, 0)?;
        let d = bs(a, 1)?.into_owned();
        match std::fs::OpenOptions::new().create(true).append(true).open(&p).and_then(|mut f| f.write_all(&d)) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.exists", |it, a, t| {
        let p = st(a, 0)?;
        match lstat(&p) {
            Ok(_) => Ok(Value::Bool(true)),
            Err(libc::ENOENT) | Err(libc::ENOTDIR) => Ok(Value::Bool(false)),
            Err(c) => Err(it.io_err(c, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.stat", |it, a, t| {
        let p = st(a, 0)?;
        match lstat(&p) {
            Ok(s) => Ok(stat_value(it, &s)),
            Err(c) => Err(it.io_err(c, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.list", |it, a, t| {
        let p = st(a, 0)?;
        let rd = match std::fs::read_dir(&p) {
            Ok(r) => r,
            Err(e) => return Err(it.from_io(e, &p)),
        };
        let mut names: Vec<(Vec<u8>, u32)> = vec![];
        for e in rd.flatten() {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::FileTypeExt;
            let ft = e.file_type().ok();
            let mode = match ft {
                Some(f) if f.is_symlink() => libc::S_IFLNK,
                Some(f) if f.is_dir() => libc::S_IFDIR,
                Some(f) if f.is_file() => libc::S_IFREG,
                Some(f) if f.is_fifo() || f.is_socket() || f.is_char_device() || f.is_block_device() => 0,
                _ => 0,
            };
            names.push((e.file_name().as_bytes().to_vec(), mode));
        }
        names.sort();
        let mut out = vec![];
        for (n, m) in names {
            let k = file_kind(it, m);
            out.push(it.mk_struct("std.sys.DirEntry", vec![("name", Value::Str(Rc::new(n))), ("kind", k)]));
        }
        Ok(Value::list(out))
    });
    nat!(v, "svc:std.sys.Fs.make_dir_all", |it, a, t| {
        let p = st(a, 0)?;
        match std::fs::create_dir_all(&p) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => {
                if e.raw_os_error() == Some(libc::ENOTDIR) || e.raw_os_error() == Some(libc::EEXIST) {
                    return Err(it.io_err(libc::EEXIST, &p));
                }
                Err(it.from_io(e, &p))
            }
        }
    });
    nat!(v, "svc:std.sys.Fs.create_dir", |it, a, t| {
        let p = st(a, 0)?;
        match std::fs::create_dir(&p) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.create_dir_mode", |it, a, t| {
        let p = st(a, 0)?;
        let c = cpath(&p);
        if unsafe { libc::mkdir(c.as_ptr(), u(a, 1)? as libc::mode_t) } != 0 {
            return Err(it.io_err(errno(), &p));
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Fs.set_mode", |it, a, t| {
        let p = st(a, 0)?;
        let c = cpath(&p);
        if unsafe { libc::chmod(c.as_ptr(), u(a, 1)? as libc::mode_t) } != 0 {
            return Err(it.io_err(errno(), &p));
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Fs.remove", |it, a, t| {
        let p = st(a, 0)?;
        let c = cpath(&p);
        unsafe {
            if libc::unlink(c.as_ptr()) != 0 {
                let e = errno();
                if e == libc::EISDIR || e == libc::EPERM {
                    if libc::rmdir(c.as_ptr()) == 0 {
                        return Ok(Value::Unit);
                    }
                    return Err(it.io_err(errno(), &p));
                }
                return Err(it.io_err(e, &p));
            }
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Fs.remove_tree", |it, a, t| {
        let p = st(a, 0)?;
        match remove_tree(&p) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.rename", |it, a, t| {
        let (x, y) = (st(a, 0)?, st(a, 1)?);
        match std::fs::rename(&x, &y) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &x)),
        }
    });
    nat!(v, "svc:std.sys.Fs.resolve", |it, a, t| Ok(Value::string(resolve(&st(a, 0)?))));
    nat!(v, "svc:std.sys.Fs.read_link", |it, a, t| {
        let p = st(a, 0)?;
        match std::fs::read_link(&p) {
            Ok(r) => {
                use std::os::unix::ffi::OsStrExt;
                Ok(Value::Str(Rc::new(r.as_os_str().as_bytes().to_vec())))
            }
            Err(e) => Err(it.from_io(e, &p)),
        }
    });
    nat!(v, "svc:std.sys.Fs.symlink", |it, a, t| {
        let (x, y) = (st(a, 0)?, st(a, 1)?);
        match std::os::unix::fs::symlink(&x, &y) {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, &y)),
        }
    });
    nat!(v, "svc:std.sys.Fs.copy_file", |it, a, t| {
        let (x, y) = (st(a, 0)?, st(a, 1)?);
        match std::fs::copy(&x, &y) {
            Ok(n) => Ok(Value::u64(n)),
            Err(e) => Err(it.from_io(e, &x)),
        }
    });
    nat!(v, "svc:std.sys.Fs.copy_file_with", |it, a, t| {
        let (x, y) = (st(a, 0)?, st(a, 1)?);
        let ow = it.sfield(arg(a, 2), "overwrite");
        if it.variant_name(&ow).as_deref() == Some("FailIfExists") {
            // check and create in one step: tasks and processes may race to publish the same path
            return match copy_new(&x, &y) {
                Ok(n) => Ok(Value::u64(n)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(it.io_err(libc::EEXIST, &y)),
                Err(e) => Err(it.from_io(e, &x)),
            };
        }
        match std::fs::copy(&x, &y) {
            Ok(n) => Ok(Value::u64(n)),
            Err(e) => Err(it.from_io(e, &x)),
        }
    });
    nat!(v, "svc:std.sys.Fs.open", |it, a, t| {
        let p = st(a, 0)?;
        let how = it.variant_name(arg(a, 1)).map(|s| s.to_string()).unwrap_or_default();
        open_how(it, &p, &how, 0o666)
    });
    nat!(v, "svc:std.sys.Fs.open_mode_os", |it, a, t| {
        let p = match arg(a, 0) {
            Value::Struct(_) => {
                let x = it.sfield(arg(a, 0), "text");
                String::from_utf8_lossy(x.as_bytes().unwrap_or(b"")).into_owned()
            }
            _ => st(a, 0)?,
        };
        let how = it.variant_name(arg(a, 1)).map(|s| s.to_string()).unwrap_or_default();
        open_how(it, &p, &how, u(a, 2)? as u32)
    });
    nat!(v, "svc:std.sys.Fs.close", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        if unsafe { libc::close(fd) } != 0 {
            return Err(it.io_err(errno(), ""));
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Fs.write_all", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        let d = bs(a, 1)?.into_owned();
        write_all_fd(it, fd, &d)
    });
    nat!(v, "svc:std.sys.Fs.read_at", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        let off = u(a, 1)?;
        let n = u(a, 2)? as usize;
        let mut buf = vec![0u8; n];
        let mut got = 0usize;
        while got < n {
            let r = unsafe { libc::pread(fd, buf[got..].as_mut_ptr() as *mut libc::c_void, n - got, (off + got as u64) as libc::off_t) };
            if r < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                return Err(it.io_err(errno(), ""));
            }
            if r == 0 {
                break;
            }
            got += r as usize;
        }
        crate::methods::push_bytes(&mut a[3], &buf[..got]);
        Ok(Value::u64(got as u64))
    });
    nat!(v, "svc:std.sys.Fs.read_some", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        let mut buf = vec![0u8; 65536];
        let r = crate::gil::blocking(|| unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) });
        if r < 0 {
            return Err(it.io_err(errno(), ""));
        }
        crate::methods::push_bytes(&mut a[1], &buf[..r as usize]);
        Ok(Value::u64(r as u64))
    });
    nat!(v, "svc:std.sys.Fs.sync", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        if unsafe { libc::fsync(fd) } != 0 {
            let e = errno();
            if e != libc::EINVAL && e != libc::EBADF {
                return Err(it.io_err(e, ""));
            }
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Fs.lock", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        let mode = it.variant_name(arg(a, 1)).map(|s| s.to_string()).unwrap_or_default();
        let op = match mode.as_str() {
            "Shared" => libc::LOCK_SH,
            "SharedNonBlocking" => libc::LOCK_SH | libc::LOCK_NB,
            "ExclusiveNonBlocking" => libc::LOCK_EX | libc::LOCK_NB,
            "Unlock" => libc::LOCK_UN,
            _ => libc::LOCK_EX,
        };
        if crate::gil::blocking(|| unsafe { libc::flock(fd, op) }) != 0 {
            return Err(it.io_err(errno(), ""));
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Fs.temp_seed", |it, a, t| {
        let mut buf = [0u8; 8];
        unsafe { libc::getrandom(buf.as_mut_ptr() as *mut libc::c_void, 8, 0) };
        Ok(Value::Tuple(Rc::new(vec![Value::i32(std::process::id() as i32), Value::u64(u64::from_le_bytes(buf) >> 16)])))
    });

    nat!(v, "std.sys.io", |it, a, t| {
        let k = arg(a, 0).clone();
        let p = arg(a, 1).clone();
        Ok(it.mk_struct("std.sys.IoError", vec![("kind", k), ("path", p)]))
    });
    nat!(v, "std.sys.io_of", |it, a, t| {
        let k = it.io_kind(int(a, 0)? as i32);
        let p = arg(a, 1).clone();
        Ok(it.mk_struct("std.sys.IoError", vec![("kind", k), ("path", p)]))
    });
    nat!(v, "std.sys.IoKind.message", |it, a, t| {
        let name = it.variant_name(arg(a, 0)).map(|s| s.to_string()).unwrap_or_default();
        let code = match name.as_str() {
            "NotFound" => libc::ENOENT,
            "Denied" => libc::EACCES,
            "Exists" => libc::EEXIST,
            "NotDir" => libc::ENOTDIR,
            "IsDir" => libc::EISDIR,
            "Invalid" => libc::EINVAL,
            "NotEmpty" => libc::ENOTEMPTY,
            "TimedOut" => libc::ETIMEDOUT,
            "BrokenPipe" => libc::EPIPE,
            "UnexpectedEof" => return Ok(Value::str("unexpected end of file")),
            _ => it.sfield(arg(a, 0), "code").as_int().unwrap_or(0) as i32,
        };
        Ok(Value::string(strerror(code)))
    });
    nat!(v, "std.os.Errno.message", |it, a, t| {
        let c = it.sfield(arg(a, 0), "code").as_int().unwrap_or(0) as i32;
        Ok(Value::string(strerror(c)))
    });
    nat!(v, "std.sys.close_raw", |it, a, t| {
        let fd = int(a, 0)? as i32;
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.sys.close_quiet", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.os.close_quiet", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.sys.close_on_exec", |it, a, t| {
        let fd = int(a, 0)? as i32;
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.os.Fd.raw_fd", |it, a, t| Ok(Value::i32(fd_raw(it, arg(a, 0)))));
    nat!(v, "std.os.Fd.borrow", |it, a, t| Ok(arg(a, 0).clone()));
    nat!(v, "std.os.into_raw", |it, a, t| Ok(Value::i32(fd_raw(it, arg(a, 0)))));
    nat!(v, "std.os.from_raw", |it, a, t| {
        let fd = int(a, 0)? as i32;
        Ok(it.fd_val(fd))
    });
    nat!(v, "std.os.linux", |it, a, t| Ok(Value::Bool(true)));
    nat!(v, "std.os.macos", |it, a, t| Ok(Value::Bool(false)));
    nat!(v, "std.os.windows", |it, a, t| Ok(Value::Bool(false)));
    nat!(v, "std.os.target_os", |it, a, t| Ok(Value::u8(0)));
    nat!(v, "std.os.host_arch", |it, a, t| {
        let arch = if cfg!(target_arch = "aarch64") { "Aarch64" } else { "X86_64" };
        let x = it.mk_variant("std.os.Arch", arch, vec![]);
        Ok(Value::some(x))
    });
    nat!(v, "std.os.current_pid", |it, a, t| Ok(Value::u32(std::process::id())));
    nat!(v, "std.os.open", |it, a, t| {
        let p = cpath(&st(a, 0)?);
        let fd = unsafe { libc::open(p.as_ptr(), int(a, 1)? as i32 | libc::O_CLOEXEC, u(a, 2)? as libc::c_uint) };
        if fd < 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(it.fd_val(fd))
    });
    nat!(v, "std.os.write_all", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        let d = bs(a, 1)?.into_owned();
        let mut off = 0;
        while off < d.len() {
            let r = unsafe { libc::write(fd, d[off..].as_ptr() as *const libc::c_void, d.len() - off) };
            if r < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                return Err(it.errno_err(errno()));
            }
            off += r as usize;
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.os.mkdir", |it, a, t| {
        let p = cpath(&st(a, 0)?);
        if unsafe { libc::mkdir(p.as_ptr(), u(a, 1)? as libc::mode_t) } != 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.os.rmdir", |it, a, t| {
        let p = cpath(&st(a, 0)?);
        if unsafe { libc::rmdir(p.as_ptr()) } != 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.os.fchmod", |it, a, t| {
        if unsafe { libc::fchmod(int(a, 0)? as i32, u(a, 1)? as libc::mode_t) } != 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.os.fcntl_nonblocking", |it, a, t| {
        let fd = int(a, 0)? as i32;
        let on = bo(a, 1)?;
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            if fl < 0 {
                return Err(it.errno_err(errno()));
            }
            let nfl = if on { fl | libc::O_NONBLOCK } else { fl & !libc::O_NONBLOCK };
            if libc::fcntl(fd, libc::F_SETFL, nfl) < 0 {
                return Err(it.errno_err(errno()));
            }
        }
        Ok(Value::Unit)
    });
    nat!(v, "std.os.lstat", |it, a, t| {
        let p = st(a, 0)?;
        match lstat(&p) {
            Ok(s) => {
                let ct = it.mk_struct("std.os.Timespec", vec![("sec", Value::i64(s.st_ctime)), ("nsec", Value::i64(s.st_ctime_nsec))]);
                let mt = it.mk_struct("std.os.Timespec", vec![("sec", Value::i64(s.st_mtime)), ("nsec", Value::i64(s.st_mtime_nsec))]);
                Ok(it.mk_struct(
                    "std.os.RawStat",
                    vec![
                        ("mode", Value::Int((s.st_mode & 0xffff) as u64, IntTy::U16)),
                        ("size", Value::i64(s.st_size)),
                        ("uid", Value::u32(s.st_uid)),
                        ("gid", Value::u32(s.st_gid)),
                        ("dev", Value::u64(s.st_dev)),
                        ("ino", Value::u64(s.st_ino)),
                        ("ctime", ct),
                        ("mtime", mt),
                    ],
                ))
            }
            Err(c) => Err(it.errno_err(c)),
        }
    });
    nat!(v, "std.sys.stat_mode", |it, a, t| Ok(it.sfield(arg(a, 0), "mode")));
    nat!(v, "std.sys.stat_size", |it, a, t| Ok(it.sfield(arg(a, 0), "size")));
    nat!(v, "std.sys.stat_uid", |it, a, t| Ok(it.sfield(arg(a, 0), "uid")));
    nat!(v, "std.sys.stat_gid", |it, a, t| Ok(it.sfield(arg(a, 0), "gid")));
    nat!(v, "std.sys.stat_dev", |it, a, t| Ok(it.sfield(arg(a, 0), "dev")));
    nat!(v, "std.sys.stat_ino", |it, a, t| Ok(it.sfield(arg(a, 0), "ino")));
    nat!(v, "std.sys.stat_ctime", |it, a, t| Ok(it.sfield(arg(a, 0), "ctime")));
    nat!(v, "std.sys.stat_mtime", |it, a, t| Ok(it.sfield(arg(a, 0), "mtime")));
    nat!(v, "std.os.temp_dir", |it, a, t| {
        let tmpl = format!("{}/{}-XXXXXX", st(a, 0)?, st(a, 1)?);
        let mut b = tmpl.into_bytes();
        b.push(0);
        let r = unsafe { libc::mkdtemp(b.as_mut_ptr() as *mut libc::c_char) };
        if r.is_null() {
            return Err(it.errno_err(errno()));
        }
        b.pop();
        Ok(Value::Str(Rc::new(b)))
    });
    nat!(v, "std.os.temp_name", |it, a, t| {
        let dir = st(a, 0)?;
        let leaf = st(a, 1)?;
        Ok(Value::string(format!("{}/.{}.{}.{:x}.tmp", dir, leaf, int(a, 2)?, u(a, 3)?)))
    });
    nat!(v, "svc:std.os.Libc.read", |it, a, t| {
        let fd = int(a, 0)? as i32;
        let n = crate::stdlib::bs(a, 1)?.len();
        let mut buf = vec![0u8; n];
        let r = crate::gil::blocking(|| unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, n) });
        if r < 0 {
            return Err(it.errno_err(errno()));
        }
        crate::methods::write_at(&mut a[1], 0, &buf[..r as usize])?;
        Ok(Value::i64(r as i64))
    });
    nat!(v, "svc:std.os.Libc.write", |it, a, t| {
        let fd = int(a, 0)? as i32;
        let d = bs(a, 1)?.into_owned();
        let r = unsafe { libc::write(fd, d.as_ptr() as *const libc::c_void, d.len()) };
        if r < 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(Value::i64(r as i64))
    });

    // ---- paths ----
    nat!(v, "std.path.join", |it, a, t| Ok(Value::string(path_join(&st(a, 0)?, &st(a, 1)?))));
    nat!(v, "std.path.normalize", |it, a, t| Ok(Value::string(normalize(&st(a, 0)?))));
    nat!(v, "std.path.parent", |it, a, t| Ok(Value::opt(path_parent(&st(a, 0)?).map(Value::string))));
    nat!(v, "std.path.file_name", |it, a, t| Ok(Value::opt(path_file_name(&st(a, 0)?).map(Value::string))));
    nat!(v, "std.path.extension", |it, a, t| {
        let f = path_file_name(&st(a, 0)?);
        Ok(Value::opt(f.and_then(|f| f.rfind('.').filter(|i| *i > 0).map(|i| Value::string(f[i + 1..].to_string())))))
    });
    nat!(v, "std.path.is_absolute", |it, a, t| Ok(Value::Bool(bs(a, 0)?.starts_with(b"/"))));
    nat!(v, "std.path.trim_slashes", |it, a, t| {
        let s = bs(a, 0)?;
        let mut n = s.len();
        while n > 1 && s[n - 1] == b'/' {
            n -= 1;
        }
        Ok(Value::u64(n as u64))
    });
    nat!(v, "std.path.host_flavor", |it, a, t| Ok(it.mk_variant("std.path.PathFlavor", "Posix", vec![])));
    nat!(v, "std.path.is_sep_in", |it, a, t| {
        let win = it.variant_name(arg(a, 0)).as_deref() == Some("Windows");
        let c = u(a, 1)? as u8;
        Ok(Value::Bool(c == b'/' || (win && c == b'\\')))
    });
    nat!(v, "std.path.file_name_in", |it, a, t| match path_file_name(&st(a, 1)?) {
        Some(s) => Ok(Value::string(s)),
        None => Err(it.not_found()),
    });
    nat!(v, "std.path.parent_in", |it, a, t| match path_parent(&st(a, 1)?) {
        Some(s) => Ok(Value::string(s)),
        None => Err(it.not_found()),
    });
    nat!(v, "std.path.OsPath.from_str", |it, a, t| {
        let s = arg(a, 0).clone();
        Ok(it.mk_struct("std.path.OsPath", vec![("text", s)]))
    });

    // ---- processes ----
    nat!(v, "std.sys.command", |it, a, t| {
        let p = arg(a, 0).clone();
        Ok(it.mk_struct("std.sys.Command", vec![("program", p)]))
    });
    nat!(v, "std.sys.argv_command", |it, a, t| {
        let l = strs(a, 0)?;
        let p = Value::string(l.first().cloned().unwrap_or_default());
        let rest = Value::list(l.iter().skip(1).map(|s| Value::str(s)).collect());
        Ok(it.mk_struct("std.sys.Command", vec![("program", p), ("args", rest)]))
    });
    nat!(v, "std.sys.arg", |it, a, t| {
        let x = arg(a, 1).clone();
        let prog = it.program();
        if let Value::Struct(o) = &mut a[0] {
            let i = prog.structs[o.ty as usize].field_idx[&intern("args")];
            let o = Rc::make_mut(o);
            if let Value::List(l) = &mut o.fields[i] {
                Rc::make_mut(l).push(x);
            }
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Process.run_status", |it, a, t| {
        let c = read_cmd(it, arg(a, 0));
        run_cmd(it, &c)
    });
    nat!(v, "std.sys.Process.run", |it, a, t| {
        let c = read_cmd(it, arg(a, 0));
        let out = run_cmd(it, &c)?;
        let status = it.sfield(&out, "status");
        let code = it.sfield(&status, "code").as_int();
        if code != Some(0) {
            return Err(it.io_err_kind("Invalid", &c.program));
        }
        Ok(out)
    });
    nat!(v, "svc:std.sys.Process.pid", |it, a, t| Ok(Value::u32(std::process::id())));
    nat!(v, "svc:std.sys.Process.self_path", |it, a, t| {
        if !it.self_path.is_empty() {
            return Ok(Value::str(&it.self_path));
        }
        match std::env::current_exe() {
            Ok(p) => Ok(Value::string(p.to_string_lossy().into_owned())),
            Err(e) => Err(it.from_io(e, "")),
        }
    });
    nat!(v, "svc:std.sys.Process.kill", |it, a, t| {
        if unsafe { libc::kill(int(a, 0)? as i32, int(a, 1)? as i32) } != 0 {
            return Err(it.errno_err(errno()));
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Process.ignore_sigpipe", |it, a, t| {
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Process.exit", |it, a, t| {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        Err(Ctrl::Exit(int(a, 0)? as i32))
    });
    nat!(v, "std.sys.wait_exit", |it, a, t| {
        let s = int(a, 0)? as i32;
        if libc::WIFEXITED(s) {
            Ok(it.mk_variant("std.sys.Exit", "Code", vec![Value::u8(libc::WEXITSTATUS(s) as u8)]))
        } else if libc::WIFSIGNALED(s) {
            Ok(it.mk_variant("std.sys.Exit", "Signal", vec![Value::u8(libc::WTERMSIG(s) as u8)]))
        } else {
            Ok(it.mk_variant("std.sys.Exit", "Unknown", vec![]))
        }
    });
    nat!(v, "std.sys.which", |it, a, t| Ok(Value::opt(find_in_path(&st(a, 0)?).map(Value::string))));
    nat!(v, "std.sys.spawn_stdin", |it, a, t| {
        use std::os::unix::process::CommandExt;
        let c = read_cmd(it, arg(a, 0));
        let mut cmd = build_command(&c);
        cmd.stdin(std::process::Stdio::piped());
        cmd.process_group(0);
        match cmd.spawn() {
            Ok(ch) => {
                let pid = ch.id();
                children(|m| m.insert(pid, ch));
                let cv = arg(a, 0).clone();
                Ok(it.mk_struct(
                    "std.sys.PipeChild",
                    vec![
                        ("pid", Value::u32(pid)),
                        ("stdin", Value::i32(-1)),
                        ("out_fd", Value::i32(-1)),
                        ("err_fd", Value::i32(-1)),
                        ("cmd", cv),
                    ],
                ))
            }
            Err(e) => Err(it.from_io(e, &c.program)),
        }
    });
    nat!(v, "std.sys.PipeChild.pid", |it, a, t| Ok(it.sfield(arg(a, 0), "pid")));
    nat!(v, "std.sys.PipeChild.write", |it, a, t| {
        use std::io::Write;
        let pid = it.sfield(arg(a, 0), "pid").as_int().unwrap_or(0) as u32;
        let d = bs(a, 1)?.into_owned();
        // write without holding the table: the child may be slow to read
        let stdin = children(|m| m.get_mut(&pid).and_then(|c| c.stdin.take()));
        let r = match stdin {
            Some(mut s) => {
                let r = crate::gil::blocking(|| s.write_all(&d).and_then(|_| s.flush()));
                children(|m| match m.get_mut(&pid) {
                    Some(c) => c.stdin = Some(s),
                    None => drop(s),
                });
                r
            }
            None => Err(std::io::Error::from_raw_os_error(libc::EPIPE)),
        };
        match r {
            Ok(_) => Ok(Value::Unit),
            Err(e) => Err(it.from_io(e, "")),
        }
    });
    nat!(v, "std.sys.PipeChild.close", |it, a, t| {
        let pid = it.sfield(arg(a, 0), "pid").as_int().unwrap_or(0) as u32;
        let ch = children(|m| m.remove(&pid));
        match ch {
            Some(ch) => match ch.wait_with_output() {
                Ok(o) => {
                    let ev = exit_value(it, o.status);
                    Ok(it.mk_struct(
                        "std.sys.Output",
                        vec![("status", ev), ("stdout", Value::Str(Rc::new(o.stdout))), ("stderr", Value::Str(Rc::new(o.stderr)))],
                    ))
                }
                Err(e) => Err(it.from_io(e, "")),
            },
            None => Err(it.io_err(libc::ECHILD, "")),
        }
    });
    nat!(v, "std.sys.Signal.number", |it, a, t| {
        let n = it.variant_name(arg(a, 0)).map(|s| s.to_string()).unwrap_or_default();
        Ok(Value::i32(match n.as_str() {
            "Hup" => 1,
            "Int" => 2,
            "Quit" => 3,
            "Term" => 15,
            "Usr1" => 10,
            "Usr2" => 12,
            "Chld" => 17,
            "Pipe" => 13,
            "Alrm" => 14,
            "Winch" => 28,
            _ => 0,
        }))
    });
    nat!(v, "svc:std.sys.Signals.open", |it, a, t| Ok(it.mk_struct("std.sys.SignalWatcher", vec![])));
    nat!(v, "svc:std.sys.Signals.try_recv", |it, a, t| Ok(Value::none()));
    nat!(v, "svc:std.sys.Signals.close", |it, a, t| Ok(Value::Unit));

    // ---- ProcSys ----
    nat!(v, "svc:std.sys.ProcSys.sigmask", |it, a, t| unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        words_to_mem(&struct_words(arg(a, 1), it), &mut set as *mut _ as *mut u8, std::mem::size_of::<libc::sigset_t>());
        let r = libc::pthread_sigmask(int(a, 0)? as i32, &set, &mut old);
        let w = mem_to_words(&old as *const _ as *const u8, 16);
        set_words(it, &mut a[2], &w);
        Ok(Value::i32(r))
    });
    nat!(v, "svc:std.sys.ProcSys.sigpending", |it, a, t| unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let r = libc::sigpending(&mut set);
        let w = mem_to_words(&set as *const _ as *const u8, 16);
        set_words(it, &mut a[0], &w);
        Ok(Value::i32(r))
    });
    nat!(v, "svc:std.sys.ProcSys.actions_init", |it, a, t| procsys_words(it, a, 0, 12, |p, _| unsafe {
        libc::posix_spawn_file_actions_init(p as *mut _)
    }));
    nat!(v, "svc:std.sys.ProcSys.actions_destroy", |it, a, t| procsys_words(it, a, 0, 12, |p, _| unsafe {
        libc::posix_spawn_file_actions_destroy(p as *mut _)
    }));
    nat!(v, "svc:std.sys.ProcSys.actions_dup", |it, a, t| procsys_words(it, a, 0, 12, |p, a| unsafe {
        libc::posix_spawn_file_actions_adddup2(p as *mut _, int(a, 1).unwrap_or(0) as i32, int(a, 2).unwrap_or(0) as i32)
    }));
    nat!(v, "svc:std.sys.ProcSys.actions_close", |it, a, t| procsys_words(it, a, 0, 12, |p, a| unsafe {
        libc::posix_spawn_file_actions_addclose(p as *mut _, int(a, 1).unwrap_or(0) as i32)
    }));
    nat!(v, "svc:std.sys.ProcSys.actions_open", |it, a, t| {
        let path = cpath(&st(a, 2)?);
        procsys_words(it, a, 0, 12, |p, a| unsafe {
            libc::posix_spawn_file_actions_addopen(
                p as *mut _,
                int(a, 1).unwrap_or(0) as i32,
                path.as_ptr(),
                int(a, 3).unwrap_or(0) as i32,
                u(a, 4).unwrap_or(0) as libc::mode_t,
            )
        })
    });
    nat!(v, "svc:std.sys.ProcSys.actions_dir", |it, a, t| {
        let path = cpath(&st(a, 1)?);
        unsafe extern "C" {
            fn posix_spawn_file_actions_addchdir_np(a: *mut libc::posix_spawn_file_actions_t, p: *const libc::c_char) -> i32;
        }
        let r = procsys_words(it, a, 0, 12, |p, _| unsafe { posix_spawn_file_actions_addchdir_np(p as *mut _, path.as_ptr()) })?;
        if r.as_int() != Some(0) {
            return Err(it.errno_err(r.as_int().unwrap_or(0) as i32));
        }
        Ok(r)
    });
    nat!(v, "svc:std.sys.ProcSys.attrs_init", |it, a, t| procsys_words(it, a, 0, 48, |p, _| unsafe {
        libc::posix_spawnattr_init(p as *mut _)
    }));
    nat!(v, "svc:std.sys.ProcSys.attrs_destroy", |it, a, t| procsys_words(it, a, 0, 48, |p, _| unsafe {
        libc::posix_spawnattr_destroy(p as *mut _)
    }));
    nat!(v, "svc:std.sys.ProcSys.attrs_flags", |it, a, t| procsys_words(it, a, 0, 48, |p, a| unsafe {
        libc::posix_spawnattr_setflags(p as *mut _, int(a, 1).unwrap_or(0) as libc::c_short)
    }));
    nat!(v, "svc:std.sys.ProcSys.attrs_pgroup", |it, a, t| procsys_words(it, a, 0, 48, |p, a| unsafe {
        libc::posix_spawnattr_setpgroup(p as *mut _, int(a, 1).unwrap_or(0) as i32)
    }));
    nat!(v, "svc:std.sys.ProcSys.attrs_sigmask", |it, a, t| {
        let w = struct_words(arg(a, 1), it);
        procsys_words(it, a, 0, 48, |p, _| unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            words_to_mem(&w, &mut set as *mut _ as *mut u8, std::mem::size_of::<libc::sigset_t>());
            libc::posix_spawnattr_setsigmask(p as *mut _, &set)
        })
    });
    nat!(v, "svc:std.sys.ProcSys.attrs_sigdefault", |it, a, t| {
        let w = struct_words(arg(a, 1), it);
        procsys_words(it, a, 0, 48, |p, _| unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            words_to_mem(&w, &mut set as *mut _ as *mut u8, std::mem::size_of::<libc::sigset_t>());
            libc::posix_spawnattr_setsigdefault(p as *mut _, &set)
        })
    });
    nat!(v, "svc:std.sys.ProcSys.spawn_attrs", |it, a, t| unsafe {
        let path = st(a, 1)?;
        let acts = arg(a, 2).as_option().and_then(|x| x.cloned());
        let attrs = arg(a, 3).as_option().and_then(|x| x.cloned());
        let argv = strs(a, 4)?;
        let env = strs(a, 5)?;
        let mut abuf = vec![0u64; 12];
        let mut tbuf = vec![0u64; 48];
        let ap = match &acts {
            Some(x) => {
                let w = struct_words(x, it);
                abuf[..w.len().min(12)].copy_from_slice(&w[..w.len().min(12)]);
                abuf.as_mut_ptr() as *const libc::posix_spawn_file_actions_t
            }
            None => std::ptr::null(),
        };
        let tp = match &attrs {
            Some(x) => {
                let w = struct_words(x, it);
                tbuf[..w.len().min(48)].copy_from_slice(&w[..w.len().min(48)]);
                tbuf.as_mut_ptr() as *const libc::posix_spawnattr_t
            }
            None => std::ptr::null(),
        };
        let (_c1, argvp) = cstrs(&argv);
        let (_c2, envp) = cstrs(&env);
        let cpath_ = cpath(&path);
        let mut pid: libc::pid_t = 0;
        let r = if path.contains('/') {
            libc::posix_spawn(
                &mut pid,
                cpath_.as_ptr(),
                ap,
                tp,
                argvp.as_ptr() as *const *mut libc::c_char,
                envp.as_ptr() as *const *mut libc::c_char,
            )
        } else {
            libc::posix_spawnp(
                &mut pid,
                cpath_.as_ptr(),
                ap,
                tp,
                argvp.as_ptr() as *const *mut libc::c_char,
                envp.as_ptr() as *const *mut libc::c_char,
            )
        };
        if r != 0 {
            return Err(it.errno_err(r));
        }
        set_field(it, &mut a[0], "value", Value::i32(pid));
        Ok(Value::i32(0))
    });
    nat!(v, "svc:std.sys.ProcSys.wait", |it, a, t| unsafe {
        let mut st: i32 = 0;
        let (pid, flags) = (int(a, 0)? as i32, int(a, 2)? as i32);
        // a wait that can block lets other tasks run meanwhile
        let r = if flags & libc::WNOHANG != 0 {
            libc::waitpid(pid, &mut st, flags)
        } else {
            crate::gil::blocking(|| libc::waitpid(pid, &mut st, flags))
        };
        if r < 0 {
            return Err(it.errno_err(errno()));
        }
        set_field(it, &mut a[1], "value", Value::i32(st));
        Ok(Value::i32(r))
    });
    nat!(v, "svc:std.sys.ProcSys.kill", |it, a, t| Ok(Value::i32(unsafe { libc::kill(int(a, 0)? as i32, int(a, 1)? as i32) })));
    nat!(v, "svc:std.sys.ProcSys.signal", |it, a, t| Ok(Value::u64(unsafe {
        libc::signal(int(a, 0)? as i32, u(a, 1)? as libc::sighandler_t)
    } as u64)));
    nat!(v, "svc:std.sys.ProcSys.pipe", |it, a, t| unsafe {
        let mut fds = [0i32; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(it.errno_err(errno()));
        }
        set_field(it, &mut a[0], "read", Value::i32(fds[0]));
        set_field(it, &mut a[0], "write", Value::i32(fds[1]));
        Ok(Value::i32(0))
    });
    nat!(v, "svc:std.sys.ProcSys.pipe2", |it, a, t| unsafe {
        let mut fds = [0i32; 2];
        if libc::pipe2(fds.as_mut_ptr(), int(a, 1)? as i32) != 0 {
            return Err(it.errno_err(errno()));
        }
        set_field(it, &mut a[0], "read", Value::i32(fds[0]));
        set_field(it, &mut a[0], "write", Value::i32(fds[1]));
        Ok(Value::i32(0))
    });

    // ---- Net / Dns / Poll ----
    nat!(v, "svc:std.sys.Dns.resolve", |it, a, t| {
        use std::net::ToSocketAddrs;
        let h = st(a, 0)?;
        match (h.as_str(), 0u16).to_socket_addrs() {
            Ok(addrs) => {
                let mut out: Vec<Value> = vec![];
                for ad in addrs {
                    let s = Value::string(ad.ip().to_string());
                    if !out.iter().any(|x| values_eq(&it.prog, x, &s)) {
                        out.push(s);
                    }
                }
                Ok(Value::list(out))
            }
            Err(e) => Err(it.from_io(e, &h)),
        }
    });
    nat!(v, "svc:std.sys.Net.connect", |it, a, t| unsafe {
        let addr = u(a, 0)? as u32;
        let port = u(a, 1)? as u16;
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(it.io_err(errno(), ""));
        }
        if let Some(Some(ts)) = arg(a, 2).as_option() {
            let ts = ts.clone();
            let tv = libc::timeval {
                tv_sec: it.sfield(&ts, "sec").as_int().unwrap_or(0) as i64,
                tv_usec: (it.sfield(&ts, "nsec").as_int().unwrap_or(0) / 1000) as i64,
            };
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                &tv as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as u32,
            );
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDTIMEO,
                &tv as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as u32,
            );
        }
        let mut sa: libc::sockaddr_in = std::mem::zeroed();
        sa.sin_family = libc::AF_INET as u16;
        sa.sin_port = port.to_be();
        sa.sin_addr.s_addr = addr.to_be();
        if libc::connect(fd, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as u32) != 0 {
            let e = errno();
            libc::close(fd);
            if e == libc::EINPROGRESS || e == libc::EAGAIN {
                return Err(it.io_err_kind("TimedOut", ""));
            }
            return Err(it.io_err(e, ""));
        }
        Ok(it.fd_val(fd))
    });
    nat!(v, "svc:std.sys.Net.listen", |it, a, t| unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        let one: i32 = 1;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one as *const _ as *const libc::c_void, 4);
        let mut sa: libc::sockaddr_in = std::mem::zeroed();
        sa.sin_family = libc::AF_INET as u16;
        sa.sin_port = (u(a, 1)? as u16).to_be();
        sa.sin_addr.s_addr = (u(a, 0)? as u32).to_be();
        if libc::bind(fd, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as u32) != 0 {
            let e = errno();
            libc::close(fd);
            return Err(it.io_err(e, ""));
        }
        if libc::listen(fd, int(a, 2)? as i32) != 0 {
            let e = errno();
            libc::close(fd);
            return Err(it.io_err(e, ""));
        }
        Ok(it.fd_val(fd))
    });
    nat!(v, "svc:std.sys.Net.local_port", |it, a, t| unsafe {
        let fd = fd_raw(it, arg(a, 0));
        let mut sa: libc::sockaddr_in = std::mem::zeroed();
        let mut l = std::mem::size_of::<libc::sockaddr_in>() as u32;
        if libc::getsockname(fd, &mut sa as *mut _ as *mut libc::sockaddr, &mut l) != 0 {
            return Err(it.io_err(errno(), ""));
        }
        Ok(Value::Int(u16::from_be(sa.sin_port) as u64, IntTy::U16))
    });
    nat!(v, "svc:std.sys.Net.accept", |it, a, t| unsafe {
        let fd = fd_raw(it, arg(a, 0));
        let c = libc::accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC);
        if c < 0 {
            return Err(it.io_err(errno(), ""));
        }
        Ok(it.fd_val(c))
    });
    nat!(v, "svc:std.sys.Net.recv", |it, a, t| net_recv(it, a, 65536));
    nat!(v, "svc:std.sys.Net.recv_upto", |it, a, t| {
        let max = u(a, 2)? as usize;
        net_recv(it, a, max)
    });
    nat!(v, "svc:std.sys.Net.send", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        let d = bs(a, 1)?.into_owned();
        let mut off = 0;
        while off < d.len() {
            let r = unsafe { libc::send(fd, d[off..].as_ptr() as *const libc::c_void, d.len() - off, libc::MSG_NOSIGNAL) };
            if r < 0 {
                let e = errno();
                if e == libc::EINTR {
                    continue;
                }
                if e == libc::EAGAIN {
                    return Err(it.io_err_kind("TimedOut", ""));
                }
                return Err(it.io_err(e, ""));
            }
            off += r as usize;
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Net.close", |it, a, t| {
        let fd = fd_raw(it, arg(a, 0));
        unsafe { libc::close(fd) };
        Ok(Value::Unit)
    });
    nat!(v, "std.sys.interest", |it, a, t| Ok(it.mk_struct("std.sys.Interest", vec![("bits", Value::u32(u(a, 0)? as u32))])));
    nat!(v, "svc:std.sys.Poll.open", |it, a, t| Ok(it.mk_struct("std.sys.Poller", vec![])));
    nat!(v, "svc:std.sys.Poll.register", |it, a, t| {
        let fd = int(a, 1)? as i32;
        let tok = it.sfield(arg(a, 2), "raw");
        let bits = it.sfield(arg(a, 3), "bits");
        let prog = it.program();
        if let Value::Struct(o) = &mut a[0] {
            let sd = &prog.structs[o.ty as usize];
            let o = Rc::make_mut(o);
            for (name, val) in [("fds", Value::i32(fd)), ("tokens", tok), ("interests", bits)] {
                if let Value::List(l) = &mut o.fields[sd.field_idx[&intern(name)]] {
                    Rc::make_mut(l).push(val);
                }
            }
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Poll.deregister", |it, a, t| {
        let fd = int(a, 1)?;
        let prog = it.program();
        if let Value::Struct(o) = &mut a[0] {
            let sd = &prog.structs[o.ty as usize];
            let o = Rc::make_mut(o);
            let fi = sd.field_idx[&intern("fds")];
            let pos = match &o.fields[fi] {
                Value::List(l) => l.iter().position(|x| x.as_int() == Some(fd)),
                _ => None,
            };
            if let Some(p) = pos {
                for name in ["fds", "tokens", "interests"] {
                    if let Value::List(l) = &mut o.fields[sd.field_idx[&intern(name)]] {
                        Rc::make_mut(l).remove(p);
                    }
                }
            }
        }
        Ok(Value::Unit)
    });
    nat!(v, "svc:std.sys.Poll.wait", |it, a, t| {
        let p = arg(a, 0).clone();
        let fds = list(&[it.sfield(&p, "fds")], 0)?;
        let toks = list(&[it.sfield(&p, "tokens")], 0)?;
        let ints = list(&[it.sfield(&p, "interests")], 0)?;
        let timeout_ms: i32 = match arg(a, 2).as_option() {
            Some(Some(ns)) => ((ns.as_int().unwrap_or(0) + 999_999) / 1_000_000).min(i32::MAX as i128) as i32,
            _ => -1,
        };
        let mut pfds: Vec<libc::pollfd> = fds
            .iter()
            .zip(ints.iter())
            .map(|(f, i)| {
                let bits = i.as_int().unwrap_or(0);
                let mut ev = 0;
                if bits & 1 != 0 {
                    ev |= libc::POLLIN;
                }
                if bits & 2 != 0 {
                    ev |= libc::POLLOUT;
                }
                libc::pollfd { fd: f.as_int().unwrap_or(-1) as i32, events: ev, revents: 0 }
            })
            .collect();
        let r = if timeout_ms == 0 {
            unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 0) }
        } else {
            crate::gil::blocking(|| unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) })
        };
        if r < 0 {
            let e = errno();
            if e != libc::EINTR {
                return Err(it.io_err(e, ""));
            }
        }
        let mut evs = vec![];
        for (k, pf) in pfds.iter().enumerate() {
            if pf.revents != 0 {
                let tok = it.mk_struct("std.sys.Token", vec![("raw", toks[k].clone())]);
                let hup = pf.revents & (libc::POLLHUP) != 0;
                evs.push(it.mk_struct(
                    "std.sys.PollEvent",
                    vec![
                        ("token", tok),
                        ("readable", Value::Bool(pf.revents & libc::POLLIN != 0 || hup)),
                        ("writable", Value::Bool(pf.revents & libc::POLLOUT != 0)),
                        ("hangup", Value::Bool(hup)),
                        ("error", Value::Bool(pf.revents & (libc::POLLERR | libc::POLLNVAL) != 0)),
                    ],
                ));
            }
        }
        let n = evs.len();
        a[1] = Value::list(evs);
        Ok(Value::u64(n as u64))
    });
    nat!(v, "svc:std.sys.Poll.close", |it, a, t| Ok(Value::Unit));
    nat!(v, "svc:std.sys.Tty.winsize", |it, a, t| Ok(
        it.mk_struct("std.sys.Winsize", vec![("rows", Value::Int(24, IntTy::U16)), ("cols", Value::Int(80, IntTy::U16))])
    ));
    nat!(v, "svc:std.sys.Tty.raw_mode", |it, a, t| Ok(it.mk_struct("std.sys.TtyMode", vec![])));
    nat!(v, "svc:std.sys.Tty.restore", |it, a, t| Ok(Value::Unit));

    // ---- ffi ----
    nat!(v, "std.ffi.CStr.from_str", |it, a, t| {
        let b = bs(a, 0)?;
        if let Some(i) = b.iter().position(|c| *c == 0) {
            return Err(it.malformed(i as u64));
        }
        Ok(Value::CStr(Rc::new(b.into_owned())))
    });
    nat!(v, "std.ffi.CNfds.from_u64", |it, a, t| Ok(Value::u64(u(a, 0)?)));

    // ---- sync / tasks / hot ----
    nat!(v, "std.sync.Shared.new_mutex", |it, a, t| Ok(Value::Native(Rc::new(RefCell::new(NativeObj::Shared(arg(a, 0).clone()))))));
    nat!(v, "std.sync.Shared.new", |it, a, t| Ok(Value::Native(Rc::new(RefCell::new(NativeObj::Shared(arg(a, 0).clone()))))));
    nat!(v, "std.sync.Shared.with_mutex", |it, a, t| with_shared(it, a));
    nat!(v, "std.sync.Shared.with", |it, a, t| with_shared(it, a));
    nat!(v, "std.sync.Channel.unbounded", |it, a, t| Ok(Value::Native(Rc::new(RefCell::new(NativeObj::Channel(
        Default::default(),
        false
    ))))));
    nat!(v, "std.sync.Channel.bounded", |it, a, t| Ok(Value::Native(Rc::new(RefCell::new(NativeObj::Channel(Default::default(), false))))));
    nat!(v, "std.sync.WaitFlag.new", |it, a, t| Ok(Value::Native(Rc::new(RefCell::new(NativeObj::Other(
        "flag".into(),
        Value::Bool(false)
    ))))));
    nat!(v, "std.tasks.Task.join", |it, a, t| task_join(it, arg(a, 0)));
    nat!(v, "std.hot.box_new_shared", |it, a, t| {
        let h = it.hot_next;
        it.hot_next += 1;
        let x = arg(a, 0).clone();
        it.hot.insert(h, x);
        Ok(Value::u64(h))
    });
    nat!(v, "std.hot.try_box_take", |it, a, t| {
        let h = u(a, 0)?;
        match it.hot.get_mut(&h) {
            Some(x) => {
                if let Value::Native(_) = x {
                    if matches!(x, Value::Native(n) if matches!(&*n.borrow(), NativeObj::Other(k, _) if k == "taken")) {
                        return Ok(Value::none());
                    }
                }
                let v = std::mem::replace(x, Value::Native(Rc::new(RefCell::new(NativeObj::Other("taken".into(), Value::Unit)))));
                Ok(Value::some(v))
            }
            None => Ok(Value::none()),
        }
    });
    nat!(v, "std.hot.try_box_put", |it, a, t| {
        let h = u(a, 0)?;
        let x = arg(a, 1).clone();
        match it.hot.get_mut(&h) {
            Some(slot) => {
                *slot = x;
                Ok(Value::none())
            }
            None => Ok(Value::some(x)),
        }
    });
    nat!(v, "std.hot.try_box_into_inner", |it, a, t| {
        let h = u(a, 0)?;
        Ok(Value::opt(it.hot.remove(&h).filter(|x| !is_taken(x))))
    });
    nat!(v, "std.hot.box_drop", |it, a, t| {
        let h = u(a, 0)?;
        it.hot.remove(&h);
        Ok(Value::Unit)
    });
    nat!(v, "std.hot.try_with_box", |it, a, t| {
        let h = u(a, 0)?;
        let x = match it.hot.get(&h) {
            Some(x) if !is_taken(x) => x.clone(),
            _ => return Ok(Value::none()),
        };
        let f = arg(a, 1).clone();
        Ok(Value::some(it.call1(&f, vec![x])?))
    });
    nat!(v, "std.hot.try_with_box_mut", |it, a, t| {
        let h = u(a, 0)?;
        let x = match it.hot.get(&h) {
            Some(x) if !is_taken(x) => x.clone(),
            _ => return Ok(Value::none()),
        };
        let f = arg(a, 1).clone();
        let (r, params) = it.call_value(&f, vec![x])?;
        if let Some(nx) = params.into_iter().next() {
            it.hot.insert(h, nx);
        }
        Ok(Value::some(r))
    });
}

fn is_taken(x: &Value) -> bool {
    matches!(x, Value::Native(n) if matches!(&*n.borrow(), NativeObj::Other(k, _) if k == "taken"))
}

fn with_shared(it: &mut Interp, a: &mut Vec<Value>) -> R<Value> {
    let cell = match arg(a, 0) {
        Value::Native(n) => n.clone(),
        _ => return trap("with_mutex on non-shared value"),
    };
    // Take the value and mark the cell busy (by this thread) until the closure returns; other
    // threads wait. A nested call from the same thread sees the value already taken.
    let me = thread_tag();
    let since = std::time::Instant::now();
    let mut told = false;
    let cur = loop {
        let got = match &mut *cell.borrow_mut() {
            slot @ NativeObj::Shared(_) => match std::mem::replace(slot, NativeObj::Other("shared-busy".into(), Value::u64(me))) {
                NativeObj::Shared(v) => Some(v),
                _ => unreachable!(),
            },
            NativeObj::Other(k, Value::Int(owner, _)) if k == "shared-busy" => {
                if *owner as u64 == me {
                    return trap("with_mutex: the value is already borrowed by this task");
                }
                None
            }
            _ => return trap("with_mutex on non-shared value"),
        };
        if let Some(v) = got {
            break v;
        }
        it.trace_wait("with_mutex", since, &mut told);
        crate::gil::wait(None);
    };
    let f = arg(a, 1).clone();
    let r = it.call_value(&f, vec![cur.clone()]);
    match r {
        Ok((v, params)) => {
            *cell.borrow_mut() = NativeObj::Shared(params.into_iter().next().unwrap_or(cur));
            crate::gil::notify();
            Ok(v)
        }
        Err(e) => {
            *cell.borrow_mut() = NativeObj::Shared(cur);
            crate::gil::notify();
            Err(e)
        }
    }
}

/// A number naming the current thread.
fn thread_tag() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    thread_local! {
        static TAG: u64 = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    TAG.with(|t| *t)
}

pub fn task_join(it: &mut Interp, t: &Value) -> R<Value> {
    let cell = match t {
        Value::Native(n) => n.clone(),
        _ => return trap("join on non-task"),
    };
    it.await_task(&cell);
    let r = match &mut *cell.borrow_mut() {
        NativeObj::Task(r) => r.take(),
        _ => return trap("join on non-task"),
    };
    match r {
        Some(Ok(v)) => Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 0, fields: vec![v] }))),
        Some(Err(Value::Str(m))) if m.starts_with(b"\0TRAP:") => trap(String::from_utf8_lossy(&m[6..]).into_owned()),
        Some(Err(e)) => Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 1, fields: vec![e] }))),
        None => trap("task joined twice"),
    }
}

fn net_recv(it: &mut Interp, a: &mut Vec<Value>, max: usize) -> R<Value> {
    let fd = fd_raw(it, arg(a, 0));
    let mut buf = vec![0u8; max.max(1)];
    loop {
        let r = crate::gil::blocking(|| unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, max, 0) });
        if r < 0 {
            let e = errno();
            if e == libc::EINTR {
                continue;
            }
            if e == libc::EAGAIN {
                return Err(it.io_err_kind("TimedOut", ""));
            }
            return Err(it.io_err(e, ""));
        }
        crate::methods::push_bytes(&mut a[1], &buf[..r as usize]);
        return Ok(Value::u64(r as u64));
    }
}

pub fn fd_raw(it: &Interp, v: &Value) -> i32 {
    match v {
        Value::Int(b, t) => int_val(*b, *t) as i32,
        Value::Struct(_) => it.sfield(v, "raw").as_int().unwrap_or(-1) as i32,
        _ => -1,
    }
}

fn open_how(it: &mut Interp, p: &str, how: &str, mode: u32) -> R<Value> {
    let flags = match how {
        "Read" => libc::O_RDONLY,
        "Write" | "Truncate" => libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
        "Append" => libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT,
        "CreateNew" => libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        "ReadWrite" => libc::O_RDWR | libc::O_CREAT,
        _ => libc::O_RDONLY,
    } | libc::O_CLOEXEC;
    let c = cpath(p);
    let fd = unsafe { libc::open(c.as_ptr(), flags, mode as libc::c_uint) };
    if fd < 0 {
        return Err(it.io_err(errno(), p));
    }
    Ok(it.fd_val(fd))
}

fn write_all_fd(it: &mut Interp, fd: i32, d: &[u8]) -> R<Value> {
    let mut off = 0;
    while off < d.len() {
        let r = unsafe { libc::write(fd, d[off..].as_ptr() as *const libc::c_void, d.len() - off) };
        if r < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return Err(it.io_err(errno(), ""));
        }
        off += r as usize;
    }
    Ok(Value::Unit)
}

unsafe fn words_to_mem(w: &[u64], p: *mut u8, size: usize) {
    for (i, x) in w.iter().enumerate() {
        let bytes = x.to_le_bytes();
        for k in 0..8 {
            if i * 8 + k < size {
                unsafe { *p.add(i * 8 + k) = bytes[k] };
            }
        }
    }
}

unsafe fn mem_to_words(p: *const u8, n: usize) -> Vec<u64> {
    let mut out = vec![];
    for i in 0..n {
        let mut b = [0u8; 8];
        for k in 0..8 {
            b[k] = unsafe { *p.add(i * 8 + k) };
        }
        out.push(u64::from_le_bytes(b));
    }
    out
}

fn procsys_words(it: &mut Interp, a: &mut Vec<Value>, idx: usize, n: usize, f: impl FnOnce(*mut u64, &[Value]) -> i32) -> R<Value> {
    let mut w = struct_words(arg(a, idx), it);
    w.resize(n, 0);
    let r = f(w.as_mut_ptr(), a);
    set_words(it, &mut a[idx], &w);
    Ok(Value::i32(r))
}

pub fn native_obj_method(it: &mut Interp, recv: &mut Value, name: &str, a: &mut Vec<Value>, line: u32) -> R<Value> {
    let cell = match recv {
        Value::Native(n) => n.clone(),
        _ => unreachable!(),
    };
    let kind = match &*cell.borrow() {
        NativeObj::Shared(_) => "shared",
        NativeObj::Channel(..) => "channel",
        NativeObj::Task(_) => "task",
        NativeObj::Other(k, _) => {
            if k == "flag" {
                "flag"
            } else if k == "fnref" {
                "fnref"
            } else if k == "running" {
                "task"
            } else {
                "other"
            }
        }
    };
    if kind == "channel" && std::env::var_os("BLOOD_TRACE_CHAN").is_some() {
        eprintln!(
            "[{:?}] chan {:p} {} (in {})",
            std::thread::current().id(),
            Rc::as_ptr(&cell),
            name,
            it.stack.last().map(|f| it.prog.fns[*f as usize].name.clone()).unwrap_or_default()
        );
    }
    match (kind, name) {
        ("task", "join") => task_join(it, recv),
        ("task", "join_ok") => {
            // the task's value when it finished normally; none when it failed or trapped
            match task_join(it, recv) {
                Ok(Value::Enum(e)) if e.ty == RESULT_ID => Ok(if e.var == 0 { Value::some(e.fields[0].clone()) } else { Value::none() }),
                Ok(v) => Ok(Value::some(v)),
                Err(Ctrl::Trap(_)) => Ok(Value::none()),
                Err(e) => Err(e),
            }
        }
        ("channel", "send") | ("channel", "push") => {
            let x = std::mem::take(&mut a[0]);
            if let NativeObj::Channel(q, closed) = &mut *cell.borrow_mut() {
                if *closed {
                    let e = it.mk_variant("std.sync.SendError", "Closed", vec![x]);
                    return Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 1, fields: vec![e] })));
                }
                q.push_back(x);
            }
            crate::gil::notify();
            Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 0, fields: vec![Value::Unit] })))
        }
        ("channel", "recv") => {
            let since = std::time::Instant::now();
            let mut told = false;
            loop {
                it.trace_wait("channel recv", since, &mut told);
                let r = if let NativeObj::Channel(q, closed) = &mut *cell.borrow_mut() { (q.pop_front(), *closed) } else { (None, true) };
                match r {
                    (Some(v), _) => return Ok(v),
                    (None, false) if crate::gil::wait(None) => continue,
                    (None, _) => {
                        let e = it.mk_struct("std.sync.ChannelClosed", vec![]);
                        return fail(e);
                    }
                }
            }
        }
        ("channel", "try_recv") => {
            let r = if let NativeObj::Channel(q, _) = &mut *cell.borrow_mut() { q.pop_front() } else { None };
            match r {
                Some(v) => Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 0, fields: vec![v] }))),
                None => {
                    let e = it.mk_struct("std.sync.ChannelClosed", vec![]);
                    Ok(Value::Enum(Rc::new(EnumObj { ty: RESULT_ID, var: 1, fields: vec![e] })))
                }
            }
        }
        ("channel", "close") | ("channel", "release") => {
            if let NativeObj::Channel(_, closed) = &mut *cell.borrow_mut() {
                *closed = true;
            }
            crate::gil::notify();
            Ok(Value::Unit)
        }
        ("channel", "sink") | ("channel", "clone") => Ok(recv.clone()),
        ("channel", "len") => {
            let n = if let NativeObj::Channel(q, _) = &*cell.borrow() { q.len() } else { 0 };
            Ok(Value::u64(n as u64))
        }
        ("channel", "into_vec") | ("channel", "close_drain") => {
            let items: Vec<Value> = if let NativeObj::Channel(q, closed) = &mut *cell.borrow_mut() {
                *closed = true;
                q.drain(..).collect()
            } else {
                vec![]
            };
            if name == "close_drain" {
                let f = a[0].clone();
                for x in items {
                    it.call1(&f, vec![x])?;
                }
                return Ok(Value::Unit);
            }
            Ok(Value::list(items))
        }
        ("flag", "notify_all") | ("flag", "notify") | ("flag", "set") => {
            if let NativeObj::Other(_, v) = &mut *cell.borrow_mut() {
                *v = Value::Bool(true);
            }
            crate::gil::notify();
            Ok(Value::Unit)
        }
        ("flag", "wait_timeout") | ("flag", "wait") => {
            let ns = if name == "wait" { u64::MAX } else { u(a, 0)? };
            let end = std::time::Instant::now().checked_add(std::time::Duration::from_nanos(ns));
            loop {
                if matches!(&*cell.borrow(), NativeObj::Other(_, Value::Bool(true))) {
                    return Ok(Value::Bool(true));
                }
                let left = match end {
                    Some(e) => {
                        let now = std::time::Instant::now();
                        if now >= e {
                            return Ok(Value::Bool(false));
                        }
                        Some(e - now)
                    }
                    None => None,
                };
                if !crate::gil::wait(left) {
                    return Ok(Value::Bool(false));
                }
            }
        }
        ("flag", "is_set") => Ok(Value::Bool(matches!(&*cell.borrow(), NativeObj::Other(_, Value::Bool(true))))),
        ("flag", "close") => Ok(Value::Unit),
        (_, "clone") => Ok(recv.clone()),
        _ => trap(format!("line {}: no method {} on {}", line, name, kind)),
    }
}
