use std::io::{self, Read, Write};

use bytes::Bytes;
use loro_common::LoroError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionType {
    None,
    LZ4,
}

impl CompressionType {
    pub fn is_none(&self) -> bool {
        matches!(self, CompressionType::None)
    }
}

impl TryFrom<u8> for CompressionType {
    type Error = LoroError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(CompressionType::None),
            1 => Ok(CompressionType::LZ4),
            _ => Err(LoroError::DecodeError(
                format!("Invalid compression type: {value}").into(),
            )),
        }
    }
}

impl From<CompressionType> for u8 {
    fn from(value: CompressionType) -> Self {
        match value {
            CompressionType::None => 0,
            CompressionType::LZ4 => 1,
        }
    }
}

pub fn compress(w: &mut Vec<u8>, data: &[u8], compression_type: CompressionType) {
    match compression_type {
        CompressionType::None => {
            w.write_all(data).unwrap();
        }
        CompressionType::LZ4 => {
            let mut encoder = lz4_flex::frame::FrameEncoder::new(w);
            encoder.write_all(data).unwrap();
            let _w = encoder.finish().unwrap();
        }
    }
}

pub fn decompress(
    out: &mut Vec<u8>,
    data: Bytes,
    compression_type: CompressionType,
) -> Result<(), LoroError> {
    decompress_slice(out, &data, compression_type)
}

pub(crate) fn decompress_slice(
    out: &mut Vec<u8>,
    data: &[u8],
    compression_type: CompressionType,
) -> Result<(), LoroError> {
    match compression_type {
        CompressionType::None => {
            out.reserve_exact(data.len());
            out.write_all(data).unwrap();
            Ok(())
        }
        CompressionType::LZ4 => {
            if try_decompress_independent_lz4_frame(out, data) {
                return Ok(());
            }
            let mut decoder = lz4_flex::frame::FrameDecoder::new(data);
            io::copy(&mut decoder, out)
                .map_err(|e| LoroError::DecodeError(e.to_string().into()))?;
            Ok(())
        }
    }
}

const LZ4F_MAGIC_NUMBER: u32 = 0x184D_2204;
const FLG_VERSION_MASK: u8 = 0b1100_0000;
const FLG_SUPPORTED_VERSION_BITS: u8 = 0b0100_0000;
const FLG_INDEPENDENT_BLOCKS: u8 = 0b0010_0000;
const FLG_BLOCK_CHECKSUMS: u8 = 0b0001_0000;
const FLG_CONTENT_SIZE: u8 = 0b0000_1000;
const FLG_CONTENT_CHECKSUM: u8 = 0b0000_0100;
const FLG_RESERVED_MASK: u8 = 0b0000_0010;
const FLG_DICTIONARY_ID: u8 = 0b0000_0001;
const BD_BLOCK_SIZE_MASK: u8 = 0b0111_0000;
const BD_RESERVED_MASK: u8 = !BD_BLOCK_SIZE_MASK;
const BLOCK_UNCOMPRESSED_SIZE_BIT: u32 = 0x8000_0000;

struct IndependentLz4Header {
    data_offset: usize,
    max_block_size: usize,
    content_size: Option<u64>,
}

/// Parse a standard single-frame independent LZ4 header without checksums or dictionaries
/// (the exact format emitted by `lz4_flex::frame::FrameEncoder::new`).
/// Returns `None` for any exotic/malformed frame so callers can fall back to `FrameDecoder`.
fn parse_independent_lz4_header(data: &[u8]) -> Option<IndependentLz4Header> {
    if data.len() < 7 {
        return None;
    }
    let magic = u32::from_le_bytes(data[0..4].try_into().ok()?);
    if magic != LZ4F_MAGIC_NUMBER {
        return None;
    }
    let flg = data[4];
    let bd = data[5];
    if flg & FLG_VERSION_MASK != FLG_SUPPORTED_VERSION_BITS {
        return None;
    }
    if flg & FLG_RESERVED_MASK != 0 || bd & BD_RESERVED_MASK != 0 {
        return None;
    }
    if flg & FLG_INDEPENDENT_BLOCKS == 0
        || flg & FLG_BLOCK_CHECKSUMS != 0
        || flg & FLG_CONTENT_CHECKSUM != 0
        || flg & FLG_DICTIONARY_ID != 0
    {
        return None;
    }
    let max_block_size = match (bd & BD_BLOCK_SIZE_MASK) >> 4 {
        4 => 64 * 1024,
        5 => 256 * 1024,
        6 => 1024 * 1024,
        7 => 4 * 1024 * 1024,
        _ => return None,
    };
    let mut pos = 6usize;
    let content_size = if flg & FLG_CONTENT_SIZE != 0 {
        let raw = data.get(pos..pos + 8)?;
        pos += 8;
        Some(u64::from_le_bytes(raw.try_into().ok()?))
    } else {
        None
    };
    let expected_hc = *data.get(pos)?;
    let actual_hc = (xxhash_rust::xxh32::xxh32(&data[4..pos], 0) >> 8) as u8;
    if actual_hc != expected_hc {
        return None;
    }
    Some(IndependentLz4Header {
        data_offset: pos + 1,
        max_block_size,
        content_size,
    })
}

/// Compute the exact uncompressed byte length of an LZ4 block by walking its token stream
/// without allocating or materializing any output bytes. Mirrors every structural check of
/// `lz4_flex::block::decompress_into` (including rejecting blocks that terminate after a match).
fn lz4_block_uncompressed_len(input: &[u8], max_block_size: usize) -> Option<usize> {
    let mut p = 0usize;
    let mut out_len = 0usize;
    loop {
        let token = *input.get(p)?;
        p += 1;
        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            let mut extra_sum = 0u32;
            loop {
                let extra = *input.get(p)?;
                p += 1;
                extra_sum = extra_sum.checked_add(extra as u32)?;
                if extra != 0xFF {
                    break;
                }
            }
            lit_len = lit_len.checked_add(usize::try_from(extra_sum).ok()?)?;
        }
        p = p.checked_add(lit_len)?;
        if p > input.len() {
            return None;
        }
        out_len = out_len.checked_add(lit_len)?;
        if out_len > max_block_size {
            return None;
        }
        if p == input.len() {
            break;
        }
        let lo = *input.get(p)? as usize;
        let hi = *input.get(p + 1)? as usize;
        p += 2;
        let offset = lo | (hi << 8);
        if offset == 0 || offset > out_len {
            return None;
        }
        let mut match_len = ((token & 0x0F) as usize) + 4;
        if (token & 0x0F) == 15 {
            let mut extra_sum = 0u32;
            loop {
                let extra = *input.get(p)?;
                p += 1;
                extra_sum = extra_sum.checked_add(extra as u32)?;
                if extra != 0xFF {
                    break;
                }
            }
            match_len = match_len.checked_add(usize::try_from(extra_sum).ok()?)?;
        }
        out_len = out_len.checked_add(match_len)?;
        if out_len > max_block_size {
            return None;
        }
    }
    Some(out_len)
}

/// Zero-allocation check for whether a complete, structurally valid independent LZ4 frame
/// decompresses to a non-empty payload.
///
/// Walks every block all the way through the `EndMark` and checks any declared `content_size`
/// so corrupted trailing blocks or truncated frames always return `None`, forcing callers to
/// take the full decode path and surface the same corruption failure as `get()`.
pub(crate) fn lz4_frame_is_non_empty_fast(data: &[u8]) -> Option<bool> {
    let header = parse_independent_lz4_header(data)?;
    let mut pos = header.data_offset;
    let mut total = 0u64;
    loop {
        let raw_size = u32::from_le_bytes(data.get(pos..pos + 4)?.try_into().ok()?);
        pos += 4;
        if raw_size == 0 {
            if pos != data.len() {
                return None;
            }
            if let Some(expected) = header.content_size {
                if expected != total {
                    return None;
                }
            }
            return Some(total > 0);
        }
        let uncompressed = raw_size & BLOCK_UNCOMPRESSED_SIZE_BIT != 0;
        let block_len = (raw_size & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
        if block_len == 0 || block_len > header.max_block_size {
            return None;
        }
        let block = data.get(pos..pos + block_len)?;
        pos += block_len;
        let out_len = if uncompressed {
            block_len
        } else {
            lz4_block_uncompressed_len(block, header.max_block_size)?
        };
        total = total.checked_add(out_len as u64)?;
    }
}

/// Decompress a standard independent LZ4 frame directly into `out` with an exact single
/// allocation and zero intermediate `src`/`dst` frame buffers (avoiding `FrameDecoder`'s
/// 2x `max_block_size` = 8 MiB scratch buffers on 4 MiB frames).
fn try_decompress_independent_lz4_frame(out: &mut Vec<u8>, data: &[u8]) -> bool {
    let Some(header) = parse_independent_lz4_header(data) else {
        return false;
    };
    let mut pos = header.data_offset;
    let mut blocks: Vec<(usize, usize, bool, usize)> = Vec::new();
    let mut total = 0usize;
    loop {
        let Some(raw_bytes) = data.get(pos..pos + 4) else {
            return false;
        };
        let raw_size = u32::from_le_bytes(raw_bytes.try_into().unwrap());
        pos += 4;
        if raw_size == 0 {
            if pos != data.len() {
                return false;
            }
            break;
        }
        let uncompressed = raw_size & BLOCK_UNCOMPRESSED_SIZE_BIT != 0;
        let block_len = (raw_size & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
        if block_len == 0 || block_len > header.max_block_size {
            return false;
        }
        let Some(block_end) = pos.checked_add(block_len) else {
            return false;
        };
        let Some(block_slice) = data.get(pos..block_end) else {
            return false;
        };
        let out_len = if uncompressed {
            block_len
        } else {
            let Some(n) = lz4_block_uncompressed_len(block_slice, header.max_block_size) else {
                return false;
            };
            n
        };
        let Some(next_total) = total.checked_add(out_len) else {
            return false;
        };
        total = next_total;
        blocks.push((pos, block_end, uncompressed, out_len));
        pos = block_end;
    }
    if let Some(expected) = header.content_size {
        if expected != total as u64 {
            return false;
        }
    }

    let start = out.len();
    out.reserve_exact(total);
    out.resize(start + total, 0);
    let mut dst = start;
    for (block_start, block_end, uncompressed, expected_len) in blocks {
        let src = &data[block_start..block_end];
        let target = &mut out[dst..dst + expected_len];
        if uncompressed {
            target.copy_from_slice(src);
        } else {
            match lz4_flex::block::decompress_into(src, target) {
                Ok(written) if written == expected_len => {}
                _ => {
                    out.truncate(start);
                    return false;
                }
            }
        }
        dst += expected_len;
    }
    debug_assert_eq!(dst, start + total);
    true
}

/// Decompress into `out` using an exact `reserve_exact` allocation so multi-MiB
/// `LargeValueBlock` payloads never incur `Vec` doubling (2x-3x transient peak),
/// `into_boxed_slice()` shrink copies, or `FrameDecoder`'s 8 MiB scratch buffers.
pub(crate) fn decompress_slice_exact(
    out: &mut Vec<u8>,
    data: &[u8],
    compression_type: CompressionType,
) -> Result<(), LoroError> {
    match compression_type {
        CompressionType::None => {
            out.reserve_exact(data.len());
            out.extend_from_slice(data);
            Ok(())
        }
        CompressionType::LZ4 => {
            if try_decompress_independent_lz4_frame(out, data) {
                return Ok(());
            }
            let total = {
                let mut counter = lz4_flex::frame::FrameDecoder::new(data);
                let mut scratch = [0u8; 8 * 1024];
                let mut total = 0usize;
                loop {
                    let n = counter
                        .read(&mut scratch)
                        .map_err(|e| LoroError::DecodeError(e.to_string().into()))?;
                    if n == 0 {
                        break;
                    }
                    total = total
                        .checked_add(n)
                        .ok_or_else(|| LoroError::DecodeError("LZ4 block size overflow".into()))?;
                }
                total
            };
            out.reserve_exact(total);
            let mut decoder = lz4_flex::frame::FrameDecoder::new(data);
            io::copy(&mut decoder, out)
                .map_err(|e| LoroError::DecodeError(e.to_string().into()))?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompress_slice_exact_matches_frame_decoder_for_empty_small_and_multi_block() {
        // Empty payload
        let mut empty_compressed = Vec::new();
        compress(&mut empty_compressed, b"", CompressionType::LZ4);
        assert_eq!(lz4_frame_is_non_empty_fast(&empty_compressed), Some(false));
        let mut out = Vec::new();
        decompress_slice_exact(&mut out, &empty_compressed, CompressionType::LZ4).unwrap();
        assert!(out.is_empty());

        // Small compressible payload
        let small = b"hello world ".repeat(100);
        let mut small_compressed = Vec::new();
        compress(&mut small_compressed, &small, CompressionType::LZ4);
        assert_eq!(lz4_frame_is_non_empty_fast(&small_compressed), Some(true));
        let mut out = Vec::new();
        decompress_slice_exact(&mut out, &small_compressed, CompressionType::LZ4).unwrap();
        assert_eq!(out, small);
        assert_eq!(out.capacity(), small.len());

        // Multi-4MiB-block payload mixing compressible runs and incompressible PRNG chunks
        let mut large = Vec::with_capacity(9 * 1024 * 1024 + 123);
        large.extend(std::iter::repeat_n(b'k', 4 * 1024 * 1024 + 17));
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..(5 * 1024 * 1024 + 106) {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            large.push((state >> 56) as u8);
        }
        let mut large_compressed = Vec::new();
        compress(&mut large_compressed, &large, CompressionType::LZ4);
        assert_eq!(lz4_frame_is_non_empty_fast(&large_compressed), Some(true));
        let mut out = Vec::new();
        assert!(try_decompress_independent_lz4_frame(
            &mut out,
            &large_compressed
        ));
        assert_eq!(out, large);
        assert_eq!(out.capacity(), large.len());
    }

    #[test]
    fn decompress_slice_exact_handles_linked_and_corrupt_frames_via_fallback() {
        let payload = b"linked-mode-payload-".repeat(1000);
        let mut linked = Vec::new();
        {
            let info = lz4_flex::frame::FrameInfo::new()
                .block_mode(lz4_flex::frame::BlockMode::Linked)
                .content_checksum(true);
            let mut enc = lz4_flex::frame::FrameEncoder::with_frame_info(info, &mut linked);
            enc.write_all(&payload).unwrap();
            enc.finish().unwrap();
        }
        assert_eq!(lz4_frame_is_non_empty_fast(&linked), None);
        let mut out = Vec::new();
        decompress_slice_exact(&mut out, &linked, CompressionType::LZ4).unwrap();
        assert_eq!(out, payload);

        // Corrupt frame must still error cleanly
        let mut bad = Vec::new();
        assert!(decompress_slice_exact(&mut bad, b"not-lz4-at-all", CompressionType::LZ4).is_err());

        // Multi-block frame where block 1 is valid non-empty but block 2 is corrupt
        // (or declared content_size mismatches): fast check must return None so
        // callers fall back to full decoding and report corruption.
        let mut two_block = Vec::new();
        {
            let info = lz4_flex::frame::FrameInfo::new()
                .block_size(lz4_flex::frame::BlockSize::Max64KB)
                .content_size(Some(128 * 1024));
            let mut enc = lz4_flex::frame::FrameEncoder::with_frame_info(info, &mut two_block);
            enc.write_all(&vec![b'a'; 128 * 1024]).unwrap();
            enc.finish().unwrap();
        }
        assert_eq!(lz4_frame_is_non_empty_fast(&two_block), Some(true));
        // Locate block 2 header (header is 4 magic + 1 flg + 1 bd + 8 csize + 1 hc = 15 bytes)
        let b1_raw = u32::from_le_bytes(two_block[15..19].try_into().unwrap());
        let b1_len = (b1_raw & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
        let b2_off = 19 + b1_len;
        let mut corrupt_b2 = two_block.clone();
        // Corrupt block 2 length to extend past EOF
        corrupt_b2[b2_off..b2_off + 4].copy_from_slice(&0x0000_FFFFu32.to_le_bytes());
        assert_eq!(lz4_frame_is_non_empty_fast(&corrupt_b2), None);

        // Truncate right after block 1 (missing EndMark)
        assert_eq!(lz4_frame_is_non_empty_fast(&two_block[..b2_off]), None);

        // Trailing garbage after EndMark
        let mut trailing = two_block.clone();
        trailing.push(0xAA);
        assert_eq!(lz4_frame_is_non_empty_fast(&trailing), None);

        // Compressed block terminating immediately after a match (missing trailing literals)
        assert_eq!(
            lz4_block_uncompressed_len(&[0x10, b'a', 1, 0], 64 * 1024),
            None
        );
    }
}
