// Blood-source part of the standard library: types, services and layers.
// The first three enums must stay in this order (fixed ids OPTION_ID, RESULT_ID, ORDERING_ID).
pub const PRELUDE: &str = r#"
namespace std;

pub enum Option { Some { value: T }, None }
pub enum Result { Ok { value: T }, Err { error: E } }
pub copy enum Ordering { Less, Equal, Greater }

pub struct NotFound {}
pub struct Malformed { at: u64 = 0 }
pub struct Empty {}

// ---------------- std.sys ----------------
pub struct sys.IoError { kind: sys.IoKind, path: str = "" }
pub copy enum sys.IoKind { NotFound, Denied, Exists, NotDir, IsDir, Invalid, NotEmpty, TimedOut, BrokenPipe, UnexpectedEof, Other { code: i32 } }
pub copy enum sys.FileKind { File, Dir, Symlink, Other }
pub struct time.Timestamp { ns: i64 = 0 }
pub struct time.Duration { ns: i64 = 0 }
pub struct time.Timer { start: u64 = 0 }
pub struct sys.Stat { kind: sys.FileKind, len: u64 = 0, mode: u16 = 0, modified: time.Timestamp, dev: u64 = 0, inode: u64 = 0 }
pub struct sys.DirEntry { name: str, kind: sys.FileKind }
pub struct os.Errno { code: i32 }
pub struct os.Timespec { sec: i64 = 0, nsec: i64 = 0 }
pub struct os.Fd { raw: i32 }
pub struct os.RawStat { mode: u16 = 0, size: i64 = 0, uid: u32 = 0, gid: u32 = 0, dev: u64 = 0, ino: u64 = 0, ctime: os.Timespec, mtime: os.Timespec }
pub copy enum os.Arch { X86_64, Aarch64 }
pub enum sys.Stream { Capture, Inherit, Null, File { path: str } }
pub struct sys.Command { program: str, args: Vec<str> = [], cwd: str = "", env: Option<Vec<str>> = .None, stdout: sys.Stream = .Capture, stderr: sys.Stream = .Capture, timeout_ns: u64 = 0 }
pub enum sys.Exit { Code { code: u8 }, Signal { number: u8 }, Unknown }
pub struct sys.Output { status: sys.Exit, stdout: str = "", stderr: str = "", timed_out: bool = false }
pub struct sys.PipeChild { pid: u32, stdin: i32, out_fd: i32, err_fd: i32, cmd: sys.Command }
pub copy enum sys.WhichMode { BinaryOnly, Any }
pub struct sys.SigSet { words: [u64; 16] }
pub struct sys.SpawnActions { words: [u64; 12] }
pub struct sys.SpawnAttrs { words: [u64; 48] }
pub struct sys.SpawnPid { value: i32 = 0 }
pub struct sys.SpawnStatus { value: i32 = 0 }
pub struct sys.PipePair { read: i32 = 0 - 1, write: i32 = 0 - 1 }
pub copy enum sys.OpenHow { Read, Write, Append, CreateNew, Truncate, ReadWrite }
pub copy enum sys.SyncMode { Stable, Data }
pub copy enum sys.LockMode { Shared, Exclusive, SharedNonBlocking, ExclusiveNonBlocking, Unlock }
pub copy enum sys.Overwrite { Replace, FailIfExists }
pub struct sys.CopyOptions { overwrite: sys.Overwrite = .Replace }
pub struct sys.Token { raw: u64 = 0 }
pub struct sys.PollEvent { token: sys.Token, readable: bool = false, writable: bool = false, hangup: bool = false, error: bool = false }
pub struct sys.Interest { bits: u32 = 0 }
pub struct sys.Poller { fds: Vec<i32> = [], tokens: Vec<u64> = [], interests: Vec<u32> = [] }
pub copy enum sys.Signal { Hup, Int, Quit, Term, Usr1, Usr2, Chld, Pipe, Alrm, Winch }
pub struct sys.SignalWatcher { id: u64 = 0 }
pub struct sys.Winsize { rows: u16 = 0, cols: u16 = 0 }
pub struct sys.TtyMode { raw: Vec<u8> = [] }
pub struct path.OsPath { text: str }
pub copy enum path.PathFlavor { Posix, Windows }
pub struct ffi.CNfds { value: u64 = 0 }

pub const sys.BATCH_GUARD_BITS: u64 = 16387;
pub const sys.SIG_BLOCK: i32 = 0;
pub const sys.SIG_UNBLOCK: i32 = 1;
pub const sys.SIG_SETMASK: i32 = 2;
pub const sys.WNOHANG: i32 = 1;
pub const sys.COPY_CHUNK: u64 = 69632;
pub const sys.READABLE: u32 = 1;
pub const sys.WRITABLE: u32 = 2;

pub const os.EPERM: i32 = 1;
pub const os.ENOENT: i32 = 2;
pub const os.EINTR: i32 = 4;
pub const os.EIO: i32 = 5;
pub const os.ECHILD: i32 = 10;
pub const os.EAGAIN: i32 = 11;
pub const os.EACCES: i32 = 13;
pub const os.EEXIST: i32 = 17;
pub const os.EINVAL: i32 = 22;
pub const os.ENOSYS: i32 = 38;
pub const os.ENOTSUP: i32 = 95;
pub const os.O_RDONLY: i32 = 0;
pub const os.O_WRONLY: i32 = 1;
pub const os.O_RDWR: i32 = 2;
pub const os.O_CREAT: i32 = 64;
pub const os.O_EXCL: i32 = 128;
pub const os.O_TRUNC: i32 = 512;
pub const os.O_APPEND: i32 = 1024;
pub const os.O_NONBLOCK: i32 = 2048;
pub const os.O_CLOEXEC: i32 = 524288;
pub const os.AT_FDCWD: i32 = 0 - 100;
pub const os.AT_SYMLINK_NOFOLLOW: i32 = 256;

pub service sys.Env {
    fn var(name: str) -> Option<str>;
    fn arg(i: u64) -> Option<str>;
    fn arg_bytes(i: u64) -> Option<std.bytes.Bytes>;
    fn hostname() -> str fails { std.sys.IoError };
}
pub service sys.Process {
    fn run_status(cmd: std.sys.Command) -> std.sys.Output fails { std.sys.IoError };
    fn pid() -> u32;
    fn self_path() -> str fails { std.sys.IoError };
    fn kill(pid: u64, sig: i32) fails { std.os.Errno };
    fn ignore_sigpipe();
    fn exit(code: u8);
}
pub service sys.Zone { fn offset(t: std.time.Timestamp) -> i64 fails { std.sys.IoError }; }
pub service sys.Tty {
    fn winsize(fd: std.os.Fd) -> std.sys.Winsize fails { std.sys.IoError };
    fn raw_mode(fd: std.os.Fd) -> std.sys.TtyMode fails { std.sys.IoError };
    fn restore(fd: std.os.Fd, mode: std.sys.TtyMode) fails { std.sys.IoError };
}
pub service sys.Fs {}
pub service sys.Stdio {}
pub service sys.Clock {}
pub service sys.Time {}
pub service sys.Random {}
pub service sys.Sleep {}
pub service sys.Net {}
pub service sys.Dns {}
pub service sys.Poll {}
pub service sys.Signals {}
pub service sys.ProcSys {}
pub service os.Libc {}
pub service mem.Arena {}
pub service tasks.Tasks {}
pub service r#test.Asserts {}

pub layer sys.SystemFs: sys.Fs {}
pub layer sys.SystemEnv: sys.Env {}
pub layer sys.SystemStdio: sys.Stdio {}
pub layer sys.SystemProcess: sys.Process {}
pub layer sys.SystemNet: sys.Net {}
pub layer sys.SystemClock: sys.Clock {}
pub layer sys.SystemTime: sys.Time {}
pub layer sys.SystemRandom: sys.Random {}
pub layer sys.SystemPoll: sys.Poll {}
pub layer sys.SystemDns: sys.Dns {}
pub layer sys.SystemSignals: sys.Signals {}
pub layer sys.SystemSleep: sys.Sleep {}
pub layer sys.SystemZone: sys.Zone {}
pub layer sys.SystemTty: sys.Tty {}
pub layer sys.Host = { sys.SystemFs, sys.SystemEnv, sys.SystemStdio, sys.SystemProcess, sys.SystemNet, sys.SystemClock, sys.SystemTime, sys.SystemRandom, sys.SystemPoll, sys.SystemDns, sys.SystemSignals, sys.SystemSleep, sys.SystemZone, sys.SystemTty }
pub layer tasks.BlockingTasks: tasks.Tasks {}

// ---------------- data ----------------
pub struct text.Pair { before: str, after: str }
pub struct text.Decoded { c: u32, len: u64 }
pub struct json.Bad { at: u64 = 0, field: str = "", message: str = "" }
pub struct json.Number { text: str }
pub enum json.Value {
    Null,
    Bool { value: bool },
    Number { value: json.Number },
    Str { value: str },
    List { items: Vec<json.Value> },
    Object { keys: Vec<str>, values: Vec<json.Value> },
}
pub struct json.ObjectBuilder { keys: Vec<str> = [], values: Vec<json.Value> = [] }
pub copy enum compress.gzip.GzipError { BadMagic, ChecksumMismatch, Corrupt, OutputTooLarge, Truncated }
pub struct compress.gzip.GzipOptions { max_out: u64 = 18446744073709551615 }
pub struct compress.gzip.GzipDecoder { max_out: u64 = 18446744073709551615, pending: Vec<u8> = [], members: u64 = 0, out_total: u64 = 0, emitted: u64 = 0 }
pub copy enum enc.Base64 { Standard, StandardNoPad, UrlSafe, UrlSafeNoPad }
pub copy enum crypto.Verify { Valid, Invalid }
pub struct crypto.Sha256 { data: Vec<u8> = [] }
pub struct crypto.Sha512 { data: Vec<u8> = [] }
pub struct sync.ChannelClosed {}
pub enum sync.SendError { Full { item: T }, Closed { item: T } }
pub struct tasks.TaskFailed {}
"#;
