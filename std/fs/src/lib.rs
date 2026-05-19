//! `std.fs` — filesystem access. The `File` handle implements the `std.io`
//! `Read` / `Write` / `Seek` traits and — crucially — `Drop`: the OS file
//! descriptor is released automatically when the rsl `File` value leaves
//! scope. No explicit `.close()` is required (RAII).
//!
//! A live `std::fs::File` cannot travel inside an `SValue`, so the real
//! handle lives in a crate-private registry; the rsl `File` ADT carries
//! only an integer key (`__fd`). `Drop` removes the registry entry, which
//! drops the underlying `std::fs::File` and closes the descriptor.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use rsl_abi::{SAdt, SAdtShape, SValue};
use rsl_abi_derive::{rsl_impl, RSLExtern};

// ===========================================================================
// Handle registry
// ===========================================================================

fn registry() -> &'static Mutex<HashMap<u64, std::fs::File>> {
    static R: OnceLock<Mutex<HashMap<u64, std::fs::File>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_FD: AtomicU64 = AtomicU64::new(1);

/// Store a live `File`, returning its registry key.
fn register(file: std::fs::File) -> i64 {
    let fd = NEXT_FD.fetch_add(1, Ordering::Relaxed);
    registry().lock().unwrap().insert(fd, file);
    fd as i64
}

/// Run `f` against the live `File` behind `fd`. `None` if the fd is unknown
/// (already closed). Keys are never reused, so a stale fd is always a no-op.
fn with_file<R>(fd: i64, f: impl FnOnce(&mut std::fs::File) -> R) -> Option<R> {
    let mut guard = registry().lock().unwrap();
    guard.get_mut(&(fd as u64)).map(f)
}

/// Drop the registry entry — closes the OS descriptor. Idempotent.
fn close_fd(fd: i64) -> bool {
    registry().lock().unwrap().remove(&(fd as u64)).is_some()
}

// ===========================================================================
// Types
// ===========================================================================

/// An open file. Carries only the registry key; the live `std::fs::File`
/// lives in the crate-private registry and is released by `Drop`.
#[derive(RSLExtern)]
#[repr(C)]
pub struct File {
    pub __fd: i64,
}

/// Filesystem metadata for a path.
#[derive(RSLExtern)]
#[repr(C)]
pub struct Metadata {
    pub len: i64,
    pub is_dir: bool,
    pub is_file: bool,
    pub readonly: bool,
}

/// Namespace handle for the free filesystem operations (`Fs.read_to_string`,
/// `Fs.write`, …). It is a unit struct — write the bare name `Fs`.
#[derive(RSLExtern)]
pub struct Fs;

// ===========================================================================
// Helpers
// ===========================================================================

fn as_i64(v: &SValue) -> i64 {
    match v {
        SValue::Int(i) => *i,
        _ => 0,
    }
}

fn svalue_str(v: &SValue) -> String {
    match v {
        SValue::Str(s) => s.as_str().to_string(),
        _ => String::new(),
    }
}

fn bytes_of(v: &SValue) -> Vec<u8> {
    match v {
        SValue::List(items) => items
            .as_slice()
            .iter()
            .map(|x| (as_i64(x).clamp(0, 255)) as u8)
            .collect(),
        _ => Vec::new(),
    }
}

fn bytes_to_value(bytes: &[u8]) -> SValue {
    SValue::list(bytes.iter().map(|b| SValue::Int(*b as i64)).collect())
}

/// Map a real `std::io::ErrorKind` to the `std.io::ErrorKind` variant name.
fn kind_name(k: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind as E;
    match k {
        E::NotFound => "NotFound",
        E::PermissionDenied => "PermissionDenied",
        E::ConnectionRefused => "ConnectionRefused",
        E::ConnectionReset => "ConnectionReset",
        E::ConnectionAborted => "ConnectionAborted",
        E::NotConnected => "NotConnected",
        E::AddrInUse => "AddrInUse",
        E::AddrNotAvailable => "AddrNotAvailable",
        E::BrokenPipe => "BrokenPipe",
        E::AlreadyExists => "AlreadyExists",
        E::WouldBlock => "WouldBlock",
        E::InvalidInput => "InvalidInput",
        E::InvalidData => "InvalidData",
        E::TimedOut => "TimedOut",
        E::WriteZero => "WriteZero",
        E::Interrupted => "Interrupted",
        E::Unsupported => "Unsupported",
        E::UnexpectedEof => "UnexpectedEof",
        E::OutOfMemory => "OutOfMemory",
        _ => "Other",
    }
}

/// `Result::Ok(v)`.
fn ok(v: SValue) -> SValue {
    SValue::enum_tuple("Result", "Ok", vec![v])
}

/// `Result::Err(Error { kind, message })` from a real I/O error.
fn err_io(e: std::io::Error) -> SValue {
    error_value(kind_name(e.kind()), &e.to_string())
}

fn error_value(kind: &str, message: &str) -> SValue {
    let e = SValue::adt(SAdt::new(
        "Error",
        "",
        SAdtShape::Record,
        vec![
            ("kind".to_string(), SValue::enum_unit("ErrorKind", kind)),
            ("message".to_string(), SValue::str(message.to_string())),
        ],
    ));
    SValue::enum_tuple("Result", "Err", vec![e])
}

/// The `&mut self` FFI return shape: `[new_self, result]`.
fn ret(new_self: SValue, result: SValue) -> SValue {
    SValue::list(vec![new_self, result])
}

fn file_fd(v: &SValue) -> i64 {
    v.as_adt()
        .and_then(|a| a.fields.as_slice().iter().find(|f| f.name.as_str() == "__fd"))
        .map(|f| as_i64(&f.value))
        .unwrap_or(0)
}

fn make_file(fd: i64) -> SValue {
    SValue::adt(SAdt::new(
        "File",
        "",
        SAdtShape::Record,
        vec![("__fd".to_string(), SValue::Int(fd))],
    ))
}

// ===========================================================================
// File: constructors, I/O traits, and Drop
// ===========================================================================

#[rsl_impl]
impl File {
    /// Open `path` for reading.
    fn open(path: str) -> Result<File, Error> {
        match std::fs::File::open(svalue_str(&path)) {
            Ok(f) => ok(make_file(register(f))),
            Err(e) => err_io(e),
        }
    }
    /// Create (or truncate) `path` for writing.
    fn create(path: str) -> Result<File, Error> {
        match std::fs::File::create(svalue_str(&path)) {
            Ok(f) => ok(make_file(register(f))),
            Err(e) => err_io(e),
        }
    }
    /// Open `path` for appending, creating it if absent.
    fn append(path: str) -> Result<File, Error> {
        match std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(svalue_str(&path))
        {
            Ok(f) => ok(make_file(register(f))),
            Err(e) => err_io(e),
        }
    }
    /// Explicitly close the file. Optional — `Drop` does this automatically.
    fn close(&mut self) -> Result<(), Error> {
        close_fd(file_fd(&self));
        ret(self, ok(SValue::Unit))
    }
}

#[rsl_impl]
impl Read for File {
    fn read(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let want = as_i64(&n).max(0) as usize;
        let fd = file_fd(&self);
        let outcome = with_file(fd, |f| {
            let mut buf = vec![0u8; want];
            f.read(&mut buf).map(|got| {
                buf.truncate(got);
                buf
            })
        });
        match outcome {
            Some(Ok(buf)) => ret(self, ok(bytes_to_value(&buf))),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn read_exact(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let want = as_i64(&n).max(0) as usize;
        let fd = file_fd(&self);
        let outcome = with_file(fd, |f| {
            let mut buf = vec![0u8; want];
            f.read_exact(&mut buf).map(|()| buf)
        });
        match outcome {
            Some(Ok(buf)) => ret(self, ok(bytes_to_value(&buf))),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn read_to_end(&mut self) -> Result<Vec<Int>, Error> {
        let fd = file_fd(&self);
        let outcome = with_file(fd, |f| {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).map(|_| buf)
        });
        match outcome {
            Some(Ok(buf)) => ret(self, ok(bytes_to_value(&buf))),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn read_to_string(&mut self) -> Result<str, Error> {
        let fd = file_fd(&self);
        let outcome = with_file(fd, |f| {
            let mut s = String::new();
            f.read_to_string(&mut s).map(|_| s)
        });
        match outcome {
            Some(Ok(s)) => ret(self, ok(SValue::str(s))),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
}

#[rsl_impl]
impl Write for File {
    fn write(&mut self, buf: Vec<Int>) -> Result<Int, Error> {
        let bytes = bytes_of(&buf);
        let fd = file_fd(&self);
        match with_file(fd, |f| f.write(&bytes)) {
            Some(Ok(n)) => ret(self, ok(SValue::Int(n as i64))),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn write_all(&mut self, buf: Vec<Int>) -> Result<(), Error> {
        let bytes = bytes_of(&buf);
        let fd = file_fd(&self);
        match with_file(fd, |f| f.write_all(&bytes)) {
            Some(Ok(())) => ret(self, ok(SValue::Unit)),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn write_str(&mut self, s: str) -> Result<(), Error> {
        let bytes = svalue_str(&s).into_bytes();
        let fd = file_fd(&self);
        match with_file(fd, |f| f.write_all(&bytes)) {
            Some(Ok(())) => ret(self, ok(SValue::Unit)),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn flush(&mut self) -> Result<(), Error> {
        let fd = file_fd(&self);
        match with_file(fd, |f| f.flush()) {
            Some(Ok(())) => ret(self, ok(SValue::Unit)),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
}

#[rsl_impl]
impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> Result<Int, Error> {
        let fd = file_fd(&self);
        let from = match pos.as_adt() {
            Some(adt) => {
                let off = adt
                    .fields
                    .as_slice()
                    .first()
                    .map(|f| as_i64(&f.value))
                    .unwrap_or(0);
                match adt.variant_name() {
                    "Start" => std::io::SeekFrom::Start(off.max(0) as u64),
                    "End" => std::io::SeekFrom::End(off),
                    "Current" => std::io::SeekFrom::Current(off),
                    _ => std::io::SeekFrom::Start(0),
                }
            }
            None => std::io::SeekFrom::Start(0),
        };
        match with_file(fd, |f| f.seek(from)) {
            Some(Ok(n)) => ret(self, ok(SValue::Int(n as i64))),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn stream_position(&mut self) -> Result<Int, Error> {
        let fd = file_fd(&self);
        match with_file(fd, |f| f.stream_position()) {
            Some(Ok(n)) => ret(self, ok(SValue::Int(n as i64))),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
    fn rewind(&mut self) -> Result<(), Error> {
        let fd = file_fd(&self);
        match with_file(fd, |f| f.rewind()) {
            Some(Ok(())) => ret(self, ok(SValue::Unit)),
            Some(Err(e)) => ret(self, err_io(e)),
            None => ret(self, error_value("NotFound", "file handle is closed")),
        }
    }
}

/// RAII: releasing the OS descriptor when the rsl `File` value dies. The
/// interpreter runs this at scope exit (or on the explicitly-moved owner).
#[rsl_impl]
impl Drop for File {
    fn drop(&mut self) {
        close_fd(file_fd(&self));
        ret(self, SValue::Unit)
    }
}

// ===========================================================================
// Fs: path-level filesystem operations
// ===========================================================================

#[rsl_impl]
impl Fs {
    /// Read the whole file at `path` as bytes.
    fn read(path: str) -> Result<Vec<Int>, Error> {
        match std::fs::read(svalue_str(&path)) {
            Ok(b) => ok(bytes_to_value(&b)),
            Err(e) => err_io(e),
        }
    }
    /// Read the whole file at `path` as UTF-8 text.
    fn read_to_string(path: str) -> Result<str, Error> {
        match std::fs::read_to_string(svalue_str(&path)) {
            Ok(s) => ok(SValue::str(s)),
            Err(e) => err_io(e),
        }
    }
    /// Write `content` to `path`, replacing any existing file.
    fn write(path: str, content: str) -> Result<(), Error> {
        match std::fs::write(svalue_str(&path), svalue_str(&content)) {
            Ok(()) => ok(SValue::Unit),
            Err(e) => err_io(e),
        }
    }
    /// True if `path` exists.
    fn exists(path: str) -> Bool {
        SValue::Bool(std::path::Path::new(&svalue_str(&path)).exists())
    }
    /// Remove the file at `path`.
    fn remove_file(path: str) -> Result<(), Error> {
        match std::fs::remove_file(svalue_str(&path)) {
            Ok(()) => ok(SValue::Unit),
            Err(e) => err_io(e),
        }
    }
    /// Create the directory at `path` (and any missing parents).
    fn create_dir_all(path: str) -> Result<(), Error> {
        match std::fs::create_dir_all(svalue_str(&path)) {
            Ok(()) => ok(SValue::Unit),
            Err(e) => err_io(e),
        }
    }
    /// Rename `from` to `to`.
    fn rename(from: str, to: str) -> Result<(), Error> {
        match std::fs::rename(svalue_str(&from), svalue_str(&to)) {
            Ok(()) => ok(SValue::Unit),
            Err(e) => err_io(e),
        }
    }
    /// Metadata for `path`.
    fn metadata(path: str) -> Result<Metadata, Error> {
        match std::fs::metadata(svalue_str(&path)) {
            Ok(m) => ok(SValue::adt(SAdt::new(
                "Metadata",
                "",
                SAdtShape::Record,
                vec![
                    ("len".to_string(), SValue::Int(m.len() as i64)),
                    ("is_dir".to_string(), SValue::Bool(m.is_dir())),
                    ("is_file".to_string(), SValue::Bool(m.is_file())),
                    (
                        "readonly".to_string(),
                        SValue::Bool(m.permissions().readonly()),
                    ),
                ],
            ))),
            Err(e) => err_io(e),
        }
    }
}

rsl_abi::declare_root!(
    crate_name = "std-fs",
    crate_version = env!("CARGO_PKG_VERSION"),
    imports = ["std.io", "std.result", "std.option", "std.ops"],
);
