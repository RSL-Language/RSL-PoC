//! `std.io` — the `Read` / `Write` / `Seek` / `BufRead` trait contracts, an
//! in-memory `Cursor`, the standard streams, and the `Error` / `ErrorKind`
//! surface, aligned with Rust's `std::io`.
//!
//! Deliberate deviations forced by the rsl FFI (documented per item):
//!  * `read` returns an owned `Vec<Int>` rather than filling a `&mut [u8]`
//!    out-parameter — the FFI 2-list convention writes back only `&mut self`.
//!  * `#[rsl_trait]` carries no executable default bodies, so every
//!    `#[rsl_impl]` is total; shared crate-private helpers stand in for the
//!    methods Rust derives from defaults.
//!  * `write_fmt` is dropped — formatting happens before `write_str`.
//!
//! Bytes are `Vec<Int>` (each element 0–255); the text API uses `str`.
//! `io::Result<T>` is `Result<T, Error>` from `std.result`.

#![allow(dead_code)]

use rsl_abi::{SAdt, SAdtShape, SValue};
use rsl_abi_derive::{rsl_impl, rsl_trait, RSLExtern};

// ===========================================================================
// Types
// ===========================================================================

/// The category of an I/O error — every Rust `std::io::ErrorKind` variant.
#[derive(RSLExtern)]
#[repr(u8)]
pub enum ErrorKind {
    NotFound,
    PermissionDenied,
    ConnectionRefused,
    ConnectionReset,
    HostUnreachable,
    NetworkUnreachable,
    ConnectionAborted,
    NotConnected,
    AddrInUse,
    AddrNotAvailable,
    NetworkDown,
    BrokenPipe,
    AlreadyExists,
    WouldBlock,
    NotADirectory,
    IsADirectory,
    DirectoryNotEmpty,
    ReadOnlyFilesystem,
    FilesystemLoop,
    StaleNetworkFileHandle,
    InvalidInput,
    InvalidData,
    TimedOut,
    WriteZero,
    StorageFull,
    NotSeekable,
    QuotaExceeded,
    FileTooLarge,
    ResourceBusy,
    ExecutableFileBusy,
    Deadlock,
    CrossesDevices,
    TooManyLinks,
    InvalidFilename,
    ArgumentListTooLong,
    Interrupted,
    Unsupported,
    UnexpectedEof,
    OutOfMemory,
    InProgress,
    Other,
    Uncategorized,
}

/// An I/O error: a `kind` plus a human-readable `message`.
#[derive(RSLExtern)]
#[repr(C)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

/// Reference point for a `Seek` operation. Offsets are `Int` (`i64`).
#[derive(RSLExtern)]
#[repr(C, u8)]
pub enum SeekFrom {
    Start(i64),
    End(i64),
    Current(i64),
}

/// An in-memory cursor over a byte buffer — implements every I/O trait
/// without touching the OS, so it is the workhorse for testing.
#[derive(RSLExtern)]
#[repr(C)]
pub struct Cursor {
    pub data: Vec<i64>,
    pub pos: i64,
}

/// Handle to the process standard input.
#[derive(RSLExtern)]
pub struct Stdin;

/// Handle to the process standard output.
#[derive(RSLExtern)]
pub struct Stdout;

/// Handle to the process standard error.
#[derive(RSLExtern)]
pub struct Stderr;

/// A reader/writer that is always at end-of-stream / discards all writes.
#[derive(RSLExtern)]
pub struct Empty;

/// A writer that discards everything written to it.
#[derive(RSLExtern)]
pub struct Sink;

/// A reader that yields the same byte endlessly.
#[derive(RSLExtern)]
#[repr(C)]
pub struct Repeat {
    pub byte: i64,
}

// ===========================================================================
// Trait contracts
// ===========================================================================

/// The byte-oriented + text reader contract.
#[rsl_trait]
trait Read {
    /// Read up to `n` bytes; returns the bytes actually read (empty at EOF).
    fn read(&mut self, n: Int) -> Result<Vec<Int>, Error>;
    /// Read exactly `n` bytes, or `Err(UnexpectedEof)`.
    fn read_exact(&mut self, n: Int) -> Result<Vec<Int>, Error>;
    /// Read every remaining byte.
    fn read_to_end(&mut self) -> Result<Vec<Int>, Error>;
    /// Read every remaining byte and decode it as UTF-8 text.
    fn read_to_string(&mut self) -> Result<str, Error>;
}

/// The byte-oriented + text writer contract.
#[rsl_trait]
trait Write {
    /// Write some of `buf`; returns the number of bytes written.
    fn write(&mut self, buf: Vec<Int>) -> Result<Int, Error>;
    /// Write all of `buf`.
    fn write_all(&mut self, buf: Vec<Int>) -> Result<(), Error>;
    /// Write the UTF-8 bytes of `s`.
    fn write_str(&mut self, s: str) -> Result<(), Error>;
    /// Flush any buffered output.
    fn flush(&mut self) -> Result<(), Error>;
}

/// Cursor repositioning.
#[rsl_trait]
trait Seek {
    /// Move to `pos`; returns the new absolute offset.
    fn seek(&mut self, pos: SeekFrom) -> Result<Int, Error>;
    /// Return the current absolute offset.
    fn stream_position(&mut self) -> Result<Int, Error>;
    /// Move back to the start of the stream.
    fn rewind(&mut self) -> Result<(), Error>;
}

/// A buffered reader exposing line- and delimiter-oriented reads.
#[rsl_trait]
trait BufRead {
    /// Read bytes up to and including the next `byte`, or to EOF.
    fn read_until(&mut self, byte: Int) -> Result<Vec<Int>, Error>;
    /// Read the next line of UTF-8 text, including the trailing `\n`.
    fn read_line(&mut self) -> Result<str, Error>;
}

// ===========================================================================
// Crate-private runtime helpers
// ===========================================================================

/// Pull a record field out of an `SAdt`'s fields by name.
fn field<'a>(fields: &'a [(String, SValue)], name: &str) -> Option<&'a SValue> {
    fields.iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

fn as_int(v: &SValue) -> i64 {
    match v {
        SValue::Int(i) => *i,
        _ => 0,
    }
}

/// Decode an `SValue::List` of `Int`s into a Rust byte vector.
fn bytes_of(v: &SValue) -> Vec<i64> {
    match v {
        SValue::List(items) => items.as_slice().iter().map(as_int).collect(),
        _ => Vec::new(),
    }
}

/// Encode a Rust byte slice as an `SValue::List` of `Int`s.
fn bytes_to_value(bytes: &[u8]) -> SValue {
    SValue::list(bytes.iter().map(|b| SValue::Int(*b as i64)).collect())
}

fn ints_to_value(bytes: &[i64]) -> SValue {
    SValue::list(bytes.iter().map(|b| SValue::Int(*b)).collect())
}

/// `Result::Ok(v)`.
fn ok(v: SValue) -> SValue {
    SValue::enum_tuple("Result", "Ok", vec![v])
}

/// `Result::Err(Error { kind, message })`.
fn err(kind: &str, message: &str) -> SValue {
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

/// The `&mut self` FFI return: `[new_self, result]`.
fn ret(new_self: SValue, result: SValue) -> SValue {
    SValue::list(vec![new_self, result])
}

/// Rebuild a `Cursor` value from its parts.
fn make_cursor(data: Vec<i64>, pos: i64) -> SValue {
    SValue::adt(SAdt::new(
        "Cursor",
        "",
        SAdtShape::Record,
        vec![
            ("data".to_string(), ints_to_value(&data)),
            ("pos".to_string(), SValue::Int(pos)),
        ],
    ))
}

/// Decompose a `Cursor` `SValue` into `(data, pos)`.
fn cursor_parts(v: SValue) -> (Vec<i64>, i64) {
    match v.into_adt() {
        Some(adt) => {
            let fields = adt.into_fields();
            let data = field(&fields, "data").map(bytes_of).unwrap_or_default();
            let pos = field(&fields, "pos").map(as_int).unwrap_or(0);
            (data, pos)
        }
        None => (Vec::new(), 0),
    }
}

/// Validate a byte buffer (each element 0–255). Returns the bytes or an Err.
fn checked_bytes(buf: &[i64]) -> Result<Vec<u8>, SValue> {
    let mut out = Vec::with_capacity(buf.len());
    for b in buf {
        if *b < 0 || *b > 255 {
            return Err(err(
                "InvalidInput",
                "byte value out of range 0..=255",
            ));
        }
        out.push(*b as u8);
    }
    Ok(out)
}

// ---- Cursor primitives ----------------------------------------------------

/// `Cursor::read` — slice `n` bytes from `data[pos..]`, advance `pos`.
fn cursor_read(v: SValue, n: i64) -> SValue {
    let (data, pos) = cursor_parts(v);
    let start = pos.max(0) as usize;
    let avail = data.len().saturating_sub(start);
    let take = (n.max(0) as usize).min(avail);
    let chunk: Vec<i64> = data[start..start + take].to_vec();
    let new_pos = (start + take) as i64;
    ret(make_cursor(data, new_pos), ok(ints_to_value(&chunk)))
}

fn cursor_read_to_end(v: SValue) -> SValue {
    let (data, pos) = cursor_parts(v);
    let start = (pos.max(0) as usize).min(data.len());
    let chunk: Vec<i64> = data[start..].to_vec();
    let len = data.len() as i64;
    ret(make_cursor(data, len), ok(ints_to_value(&chunk)))
}

fn cursor_write(v: SValue, buf: &[i64]) -> SValue {
    let bytes = match checked_bytes(buf) {
        Ok(b) => b,
        Err(e) => {
            let (data, pos) = cursor_parts(v);
            return ret(make_cursor(data, pos), e);
        }
    };
    let (mut data, pos) = cursor_parts(v);
    let start = pos.max(0) as usize;
    for (i, b) in bytes.iter().enumerate() {
        let idx = start + i;
        if idx < data.len() {
            data[idx] = *b as i64;
        } else {
            data.push(*b as i64);
        }
    }
    let written = bytes.len() as i64;
    ret(make_cursor(data, start as i64 + written), ok(SValue::Int(written)))
}

// ===========================================================================
// impl Read / Write / Seek / BufRead for Cursor
// ===========================================================================

#[rsl_impl]
impl Read for Cursor {
    fn read(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let n = match n {
            SValue::Int(i) => i,
            _ => 0,
        };
        cursor_read(self, n)
    }
    fn read_exact(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let want = match n {
            SValue::Int(i) => i.max(0) as usize,
            _ => 0,
        };
        let (data, pos) = cursor_parts(self);
        let start = (pos.max(0) as usize).min(data.len());
        if data.len() - start < want {
            let len = data.len() as i64;
            return ret(
                make_cursor(data, len),
                err("UnexpectedEof", "failed to fill whole buffer"),
            );
        }
        let chunk: Vec<i64> = data[start..start + want].to_vec();
        ret(
            make_cursor(data, (start + want) as i64),
            ok(ints_to_value(&chunk)),
        )
    }
    fn read_to_end(&mut self) -> Result<Vec<Int>, Error> {
        cursor_read_to_end(self)
    }
    fn read_to_string(&mut self) -> Result<str, Error> {
        let (data, pos) = cursor_parts(self);
        let start = (pos.max(0) as usize).min(data.len());
        let raw: Vec<u8> = data[start..].iter().map(|b| *b as u8).collect();
        let len = data.len() as i64;
        match String::from_utf8(raw) {
            Ok(s) => ret(make_cursor(data, len), ok(SValue::str(s))),
            Err(_) => ret(
                make_cursor(data, len),
                err("InvalidData", "stream did not contain valid UTF-8"),
            ),
        }
    }
}

#[rsl_impl]
impl Write for Cursor {
    fn write(&mut self, buf: Vec<Int>) -> Result<Int, Error> {
        let bytes = bytes_of(&buf);
        cursor_write(self, &bytes)
    }
    fn write_all(&mut self, buf: Vec<Int>) -> Result<(), Error> {
        let bytes = bytes_of(&buf);
        // `cursor_write` returns `[new_self, Result<Int,Error>]` — remap to
        // `Result<(),Error>`.
        match cursor_write(self, &bytes) {
            SValue::List(items) => {
                let mut v = items.take_all();
                let ns = v.remove(0);
                let r = unit_result(v.remove(0));
                ret(ns, r)
            }
            other => other,
        }
    }
    fn write_str(&mut self, s: str) -> Result<(), Error> {
        let text = svalue_str(s);
        let bytes: Vec<i64> = text.into_bytes().iter().map(|b| *b as i64).collect();
        match cursor_write(self, &bytes) {
            SValue::List(items) => {
                let mut v = items.take_all();
                let ns = v.remove(0);
                let r = unit_result(v.remove(0));
                ret(ns, r)
            }
            other => other,
        }
    }
    fn flush(&mut self) -> Result<(), Error> {
        ret(self, ok(SValue::Unit))
    }
}

#[rsl_impl]
impl Seek for Cursor {
    fn seek(&mut self, pos: SeekFrom) -> Result<Int, Error> {
        let (data, cur) = cursor_parts(self);
        let len = data.len() as i64;
        let (variant, off) = match pos.as_adt() {
            Some(adt) => {
                let var = adt.variant_name().to_string();
                let off = adt
                    .fields
                    .as_slice()
                    .first()
                    .map(|f| as_int(&f.value))
                    .unwrap_or(0);
                (var, off)
            }
            None => ("Start".to_string(), 0),
        };
        let target = match variant.as_str() {
            "Start" => off,
            "End" => len + off,
            "Current" => cur + off,
            _ => off,
        };
        if target < 0 {
            return ret(
                make_cursor(data, cur),
                err("InvalidInput", "seek to a negative position"),
            );
        }
        ret(make_cursor(data, target), ok(SValue::Int(target)))
    }
    fn stream_position(&mut self) -> Result<Int, Error> {
        let (data, cur) = cursor_parts(self);
        ret(make_cursor(data, cur), ok(SValue::Int(cur)))
    }
    fn rewind(&mut self) -> Result<(), Error> {
        let (data, _) = cursor_parts(self);
        ret(make_cursor(data, 0), ok(SValue::Unit))
    }
}

#[rsl_impl]
impl BufRead for Cursor {
    fn read_until(&mut self, byte: Int) -> Result<Vec<Int>, Error> {
        let delim = match byte {
            SValue::Int(i) => i,
            _ => 10,
        };
        let (data, pos) = cursor_parts(self);
        let start = (pos.max(0) as usize).min(data.len());
        let mut end = start;
        while end < data.len() {
            let b = data[end];
            end += 1;
            if b == delim {
                break;
            }
        }
        let chunk: Vec<i64> = data[start..end].to_vec();
        ret(make_cursor(data, end as i64), ok(ints_to_value(&chunk)))
    }
    fn read_line(&mut self) -> Result<str, Error> {
        let (data, pos) = cursor_parts(self);
        let start = (pos.max(0) as usize).min(data.len());
        let mut end = start;
        while end < data.len() {
            let b = data[end];
            end += 1;
            if b == 10 {
                break;
            }
        }
        let raw: Vec<u8> = data[start..end].iter().map(|b| *b as u8).collect();
        match String::from_utf8(raw) {
            Ok(s) => ret(make_cursor(data, end as i64), ok(SValue::str(s))),
            Err(_) => ret(
                make_cursor(data, end as i64),
                err("InvalidData", "stream did not contain valid UTF-8"),
            ),
        }
    }
}

// ===========================================================================
// impl Read for Stdin / Write for Stdout, Stderr, Sink / Read for Empty, Repeat
// ===========================================================================

#[rsl_impl]
impl Read for Stdin {
    fn read(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        use std::io::Read as _;
        let want = match n {
            SValue::Int(i) => i.max(0) as usize,
            _ => 0,
        };
        let mut buf = vec![0u8; want];
        match std::io::stdin().read(&mut buf) {
            Ok(got) => {
                buf.truncate(got);
                ret(self, ok(bytes_to_value(&buf)))
            }
            Err(e) => ret(self, err("Other", &e.to_string())),
        }
    }
    fn read_exact(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        use std::io::Read as _;
        let want = match n {
            SValue::Int(i) => i.max(0) as usize,
            _ => 0,
        };
        let mut buf = vec![0u8; want];
        match std::io::stdin().read_exact(&mut buf) {
            Ok(()) => ret(self, ok(bytes_to_value(&buf))),
            Err(_) => ret(self, err("UnexpectedEof", "failed to fill whole buffer")),
        }
    }
    fn read_to_end(&mut self) -> Result<Vec<Int>, Error> {
        use std::io::Read as _;
        let mut buf = Vec::new();
        match std::io::stdin().read_to_end(&mut buf) {
            Ok(_) => ret(self, ok(bytes_to_value(&buf))),
            Err(e) => ret(self, err("Other", &e.to_string())),
        }
    }
    fn read_to_string(&mut self) -> Result<str, Error> {
        use std::io::Read as _;
        let mut s = String::new();
        match std::io::stdin().read_to_string(&mut s) {
            Ok(_) => ret(self, ok(SValue::str(s))),
            Err(e) => ret(self, err("InvalidData", &e.to_string())),
        }
    }
}

#[rsl_impl]
impl BufRead for Stdin {
    fn read_until(&mut self, byte: Int) -> Result<Vec<Int>, Error> {
        use std::io::BufRead as _;
        let delim = match byte {
            SValue::Int(i) => i.clamp(0, 255) as u8,
            _ => 10,
        };
        let mut buf = Vec::new();
        let stdin = std::io::stdin();
        match stdin.lock().read_until(delim, &mut buf) {
            Ok(_) => ret(self, ok(bytes_to_value(&buf))),
            Err(e) => ret(self, err("Other", &e.to_string())),
        }
    }
    fn read_line(&mut self) -> Result<str, Error> {
        let mut s = String::new();
        match std::io::stdin().read_line(&mut s) {
            Ok(_) => ret(self, ok(SValue::str(s))),
            Err(e) => ret(self, err("Other", &e.to_string())),
        }
    }
}

/// Shared writer body for the standard streams: `to_err` picks stdout/stderr.
fn stream_write(recv: SValue, buf: &[i64], to_stderr: bool) -> SValue {
    use std::io::Write as _;
    let bytes = match checked_bytes(buf) {
        Ok(b) => b,
        Err(e) => return ret(recv, e),
    };
    let res = if to_stderr {
        std::io::stderr().write_all(&bytes)
    } else {
        std::io::stdout().write_all(&bytes)
    };
    match res {
        Ok(()) => ret(recv, ok(SValue::Int(bytes.len() as i64))),
        Err(e) => ret(recv, err("Other", &e.to_string())),
    }
}

fn svalue_str(s: SValue) -> String {
    match s {
        SValue::Str(ss) => ss.as_str().to_string(),
        _ => String::new(),
    }
}

#[rsl_impl]
impl Write for Stdout {
    fn write(&mut self, buf: Vec<Int>) -> Result<Int, Error> {
        let bytes = bytes_of(&buf);
        stream_write(self, &bytes, false)
    }
    fn write_all(&mut self, buf: Vec<Int>) -> Result<(), Error> {
        let bytes = bytes_of(&buf);
        match stream_write(self, &bytes, false) {
            SValue::List(items) => {
                let mut v = items.take_all();
                let ns = v.remove(0);
                let r = unit_result(v.remove(0));
                ret(ns, r)
            }
            other => other,
        }
    }
    fn write_str(&mut self, s: str) -> Result<(), Error> {
        let text = svalue_str(s);
        let bytes: Vec<i64> = text.into_bytes().iter().map(|b| *b as i64).collect();
        match stream_write(self, &bytes, false) {
            SValue::List(items) => {
                let mut v = items.take_all();
                let ns = v.remove(0);
                let r = unit_result(v.remove(0));
                ret(ns, r)
            }
            other => other,
        }
    }
    fn flush(&mut self) -> Result<(), Error> {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        ret(self, ok(SValue::Unit))
    }
}

#[rsl_impl]
impl Write for Stderr {
    fn write(&mut self, buf: Vec<Int>) -> Result<Int, Error> {
        let bytes = bytes_of(&buf);
        stream_write(self, &bytes, true)
    }
    fn write_all(&mut self, buf: Vec<Int>) -> Result<(), Error> {
        let bytes = bytes_of(&buf);
        match stream_write(self, &bytes, true) {
            SValue::List(items) => {
                let mut v = items.take_all();
                let ns = v.remove(0);
                let r = unit_result(v.remove(0));
                ret(ns, r)
            }
            other => other,
        }
    }
    fn write_str(&mut self, s: str) -> Result<(), Error> {
        let text = svalue_str(s);
        let bytes: Vec<i64> = text.into_bytes().iter().map(|b| *b as i64).collect();
        match stream_write(self, &bytes, true) {
            SValue::List(items) => {
                let mut v = items.take_all();
                let ns = v.remove(0);
                let r = unit_result(v.remove(0));
                ret(ns, r)
            }
            other => other,
        }
    }
    fn flush(&mut self) -> Result<(), Error> {
        use std::io::Write as _;
        let _ = std::io::stderr().flush();
        ret(self, ok(SValue::Unit))
    }
}

#[rsl_impl]
impl Write for Sink {
    fn write(&mut self, buf: Vec<Int>) -> Result<Int, Error> {
        let n = bytes_of(&buf).len() as i64;
        ret(self, ok(SValue::Int(n)))
    }
    fn write_all(&mut self, buf: Vec<Int>) -> Result<(), Error> {
        let _ = buf;
        ret(self, ok(SValue::Unit))
    }
    fn write_str(&mut self, s: str) -> Result<(), Error> {
        let _ = s;
        ret(self, ok(SValue::Unit))
    }
    fn flush(&mut self) -> Result<(), Error> {
        ret(self, ok(SValue::Unit))
    }
}

#[rsl_impl]
impl Read for Empty {
    fn read(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let _ = n;
        ret(self, ok(SValue::list(Vec::new())))
    }
    fn read_exact(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let want = match n {
            SValue::Int(i) => i,
            _ => 0,
        };
        if want == 0 {
            ret(self, ok(SValue::list(Vec::new())))
        } else {
            ret(self, err("UnexpectedEof", "failed to fill whole buffer"))
        }
    }
    fn read_to_end(&mut self) -> Result<Vec<Int>, Error> {
        ret(self, ok(SValue::list(Vec::new())))
    }
    fn read_to_string(&mut self) -> Result<str, Error> {
        ret(self, ok(SValue::str(String::new())))
    }
}

#[rsl_impl]
impl Read for Repeat {
    fn read(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let want = match n {
            SValue::Int(i) => i.max(0),
            _ => 0,
        };
        let b = repeat_byte(&self);
        let bytes: Vec<i64> = (0..want).map(|_| b).collect();
        ret(self, ok(ints_to_value(&bytes)))
    }
    fn read_exact(&mut self, n: Int) -> Result<Vec<Int>, Error> {
        let want = match n {
            SValue::Int(i) => i.max(0),
            _ => 0,
        };
        let b = repeat_byte(&self);
        let bytes: Vec<i64> = (0..want).map(|_| b).collect();
        ret(self, ok(ints_to_value(&bytes)))
    }
    fn read_to_end(&mut self) -> Result<Vec<Int>, Error> {
        // An infinite reader cannot be drained — surface a clear error.
        ret(self, err("Unsupported", "cannot read a Repeat reader to end"))
    }
    fn read_to_string(&mut self) -> Result<str, Error> {
        ret(self, err("Unsupported", "cannot read a Repeat reader to end"))
    }
}

fn repeat_byte(v: &SValue) -> i64 {
    v.as_adt()
        .and_then(|a| a.fields.as_slice().first())
        .map(|f| as_int(&f.value))
        .unwrap_or(0)
}

/// Coerce a `Result<Int,Error>` 2-list payload's result into `Result<(),Error>`.
fn unit_result(result: SValue) -> SValue {
    match result.into_adt() {
        Some(adt) if adt.variant_name() == "Ok" => ok(SValue::Unit),
        Some(adt) => SValue::enum_tuple(
            "Result",
            "Err",
            adt.into_fields().into_iter().map(|(_, x)| x).collect(),
        ),
        None => ok(SValue::Unit),
    }
}

// ===========================================================================
// Inherent Error API
// ===========================================================================

/// Take a named field out of an owned field list (no cloning).
fn take_field(fields: Vec<(String, SValue)>, name: &str) -> Option<SValue> {
    fields.into_iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

#[rsl_impl]
impl Error {
    /// The error's category.
    fn kind(&self) -> ErrorKind {
        match self.into_adt() {
            Some(adt) => take_field(adt.into_fields(), "kind")
                .unwrap_or_else(|| SValue::enum_unit("ErrorKind", "Other")),
            None => SValue::enum_unit("ErrorKind", "Other"),
        }
    }
    /// The error's human-readable message.
    fn message(&self) -> str {
        match self.into_adt() {
            Some(adt) => take_field(adt.into_fields(), "message")
                .unwrap_or_else(|| SValue::str(String::new())),
            None => SValue::str(String::new()),
        }
    }
    /// A `kind: message`-style rendering.
    fn to_string(&self) -> str {
        match self.into_adt() {
            Some(adt) => {
                let mut kind = "Other".to_string();
                let mut msg = String::new();
                for (n, v) in adt.into_fields() {
                    match n.as_str() {
                        "kind" => {
                            if let Some(a) = v.as_adt() {
                                kind = a.variant_name().to_string();
                            }
                        }
                        "message" => msg = svalue_str(v),
                        _ => {}
                    }
                }
                SValue::str(format!("{}: {}", kind, msg))
            }
            None => SValue::str(String::new()),
        }
    }
}

// ===========================================================================
// Associated constructors
// ===========================================================================
//
// The standard streams `Stdin` / `Stdout` / `Stderr` / `Empty` / `Sink` are
// unit structs — write the bare type name to get a handle. `Cursor`,
// `Error`, and `Repeat` carry data; construct them with these associated
// functions or directly with a struct literal.

#[rsl_impl]
impl Cursor {
    /// An empty `Cursor`.
    fn new() -> Cursor {
        make_cursor(Vec::new(), 0)
    }
    /// A `Cursor` over the given bytes (`Vec<Int>`, each 0–255).
    fn of_bytes(data: Vec<Int>) -> Cursor {
        make_cursor(bytes_of(&data), 0)
    }
    /// A `Cursor` over the UTF-8 bytes of `s`.
    fn from_str(s: str) -> Cursor {
        let data: Vec<i64> = svalue_str(s)
            .into_bytes()
            .iter()
            .map(|b| *b as i64)
            .collect();
        make_cursor(data, 0)
    }
}

#[rsl_impl]
impl Error {
    /// Construct an `Error` from a `kind` and `message`.
    fn new(kind: ErrorKind, message: str) -> Error {
        let kind = match kind.as_adt() {
            Some(_) => kind,
            None => SValue::enum_unit("ErrorKind", "Other"),
        };
        SValue::adt(SAdt::new(
            "Error",
            "",
            SAdtShape::Record,
            vec![
                ("kind".to_string(), kind),
                ("message".to_string(), SValue::str(svalue_str(message))),
            ],
        ))
    }
}

#[rsl_impl]
impl Repeat {
    /// A reader yielding `byte` endlessly.
    fn of(byte: Int) -> Repeat {
        SValue::adt(SAdt::new(
            "Repeat",
            "",
            SAdtShape::Record,
            vec![("byte".to_string(), byte)],
        ))
    }
}

rsl_abi::declare_root!(
    crate_name = "std-io",
    crate_version = env!("CARGO_PKG_VERSION"),
    imports = ["std.result", "std.option", "std.ops"],
);
