//! Lightweight RFC 8259 JSON formatting helpers that do not pull `serde_json`
//! into `loro-wasm` read paths.

#[cfg(not(target_arch = "wasm32"))]
use std::fmt::{self, Write};

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Write `s` as a JSON string literal through `emit` without pulling in `serde_json`.
pub(crate) fn write_json_str(
    s: &str,
    emit: &mut dyn FnMut(&[u8]) -> Result<(), ()>,
) -> Result<(), ()> {
    emit(b"\"")?;
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            0x08 => b"\\b",
            0x0c => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1f => {
                if start < i {
                    emit(&bytes[start..i])?;
                }
                let buf = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX_DIGITS[(b >> 4) as usize],
                    HEX_DIGITS[(b & 0x0f) as usize],
                ];
                emit(&buf)?;
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        if start < i {
            emit(&bytes[start..i])?;
        }
        emit(esc)?;
        start = i + 1;
    }
    if start < bytes.len() {
        emit(&bytes[start..])?;
    }
    emit(b"\"")
}

/// Write `v` in base 10 via `emit`.
pub(crate) fn write_json_i64(v: i64, emit: &mut dyn FnMut(&[u8]) -> Result<(), ()>) -> Result<(), ()> {
    if v == 0 {
        return emit(b"0");
    }
    let mut buf = [0u8; 24];
    let mut i = buf.len();
    let neg = v < 0;
    let mut n = v.unsigned_abs();
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    emit(&buf[i..])
}

#[cfg(not(target_arch = "wasm32"))]
struct EmitFmt<'a> {
    emit: &'a mut dyn FnMut(&[u8]) -> Result<(), ()>,
    err: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Write for EmitFmt<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.err {
            return Err(fmt::Error);
        }
        if (self.emit)(s.as_bytes()).is_err() {
            self.err = true;
            return Err(fmt::Error);
        }
        Ok(())
    }
}

/// Write a finite `f64` as a JSON number via `emit`. Returns `Err(())` for NaN/Inf.
pub(crate) fn write_json_f64(v: f64, emit: &mut dyn FnMut(&[u8]) -> Result<(), ()>) -> Result<(), ()> {
    if !v.is_finite() {
        return Err(());
    }
    #[cfg(target_arch = "wasm32")]
    {
        if v == 0.0 {
            return emit(if v.is_sign_negative() { b"-0" } else { b"0" });
        }
        let s: String = js_sys::Number::from(v)
            .to_string(10)
            .map_err(|_| ())?
            .into();
        emit(s.as_bytes())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut sink = EmitFmt { emit, err: false };
        fmt::write(&mut sink, format_args!("{v}")).map_err(|_| ())
    }
}

#[inline]
pub(crate) fn write_json_str_vec(out: &mut Vec<u8>, s: &str) {
    let _ = write_json_str(s, &mut |bytes| {
        out.extend_from_slice(bytes);
        Ok(())
    });
}

#[inline]
pub(crate) fn write_json_f64_vec(out: &mut Vec<u8>, v: f64) -> Result<(), ()> {
    write_json_f64(v, &mut |bytes| {
        out.extend_from_slice(bytes);
        Ok(())
    })
}
