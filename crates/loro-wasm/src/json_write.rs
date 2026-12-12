//! Lightweight RFC 8259 JSON formatting helpers that do not pull `serde_json`
//! into `loro-wasm` read paths.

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
pub(crate) fn write_json_i64(
    v: i64,
    emit: &mut dyn FnMut(&[u8]) -> Result<(), ()>,
) -> Result<(), ()> {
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

/// Write a finite `f64` as a JSON number via `emit`. Returns `Err(())` for NaN/Inf.
pub(crate) fn write_json_f64(
    v: f64,
    emit: &mut dyn FnMut(&[u8]) -> Result<(), ()>,
) -> Result<(), ()> {
    if !v.is_finite() {
        return Err(());
    }
    if v == 0.0 {
        return emit(if v.is_sign_negative() { b"-0" } else { b"0" });
    }
    const MAX_SAFE_INT_F64: f64 = 9_007_199_254_740_991.0; // 2^53 - 1
    if v.fract() == 0.0 && (-MAX_SAFE_INT_F64..=MAX_SAFE_INT_F64).contains(&v) {
        return write_json_i64(v as i64, emit);
    }
    let mut buf = ryu::Buffer::new();
    emit(buf.format_finite(v).as_bytes())
}

#[inline]
pub(crate) fn write_json_str_vec(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    if !bytes.iter().any(|&b| b < 0x20 || b == b'"' || b == b'\\') {
        out.reserve(bytes.len() + 2);
        out.push(b'"');
        out.extend_from_slice(bytes);
        out.push(b'"');
        return;
    }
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
