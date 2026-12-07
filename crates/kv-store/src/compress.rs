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

const MAX_DICT_SIZE: usize = 64 * 1024;

#[inline]
fn select_block_size(len: usize) -> (usize, u8) {
    if len > 1024 * 1024 {
        (4 * 1024 * 1024, 7 << 4)
    } else if len > 256 * 1024 {
        (1024 * 1024, 6 << 4)
    } else if len > 64 * 1024 {
        (256 * 1024, 5 << 4)
    } else {
        (64 * 1024, 4 << 4)
    }
}

pub fn compress(w: &mut Vec<u8>, data: &[u8], compression_type: CompressionType) {
    match compression_type {
        CompressionType::None => {
            w.extend_from_slice(data);
        }
        CompressionType::LZ4 => {
            // Standard LZ4 frame header matching `lz4_flex::frame::FrameEncoder::new`
            // (`BlockSize::from_buf_length` selects 64 KiB / 256 KiB / 1 MiB / 4 MiB blocks):
            // magic (4B LE), FLG = 0x60 (v01 + independent blocks), BD = block size code,
            // HC = (xxh32([FLG, BD], 0) >> 8) as u8.
            const FLG: u8 = FLG_SUPPORTED_VERSION_BITS | FLG_INDEPENDENT_BLOCKS;
            let (max_block_size, bd) = select_block_size(data.len());
            w.extend_from_slice(&LZ4F_MAGIC_NUMBER.to_le_bytes());
            w.push(FLG);
            w.push(bd);
            let hc = (xxhash_rust::xxh32::xxh32(&[FLG, bd], 0) >> 8) as u8;
            w.push(hc);

            if !data.is_empty() {
                let first_len = data.len().min(max_block_size);
                let mut scratch = vec![0u8; lz4_flex::block::get_maximum_output_size(first_len)];
                for chunk in data.chunks(max_block_size) {
                    let needed = lz4_flex::block::get_maximum_output_size(chunk.len());
                    if scratch.len() < needed {
                        scratch.resize(needed, 0);
                    }
                    match lz4_flex::block::compress_into(chunk, &mut scratch) {
                        Ok(comp_len) if comp_len < chunk.len() => {
                            w.extend_from_slice(&(comp_len as u32).to_le_bytes());
                            w.extend_from_slice(&scratch[..comp_len]);
                        }
                        _ => {
                            w.extend_from_slice(
                                &((chunk.len() as u32) | BLOCK_UNCOMPRESSED_SIZE_BIT).to_le_bytes(),
                            );
                            w.extend_from_slice(chunk);
                        }
                    }
                }
            }

            // EndMark
            w.extend_from_slice(&0u32.to_le_bytes());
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

/// Decompress `data` into `out` using an exact `reserve_exact` allocation so multi-MiB
/// `LargeValueBlock` payloads never incur `Vec` doubling, shrink copies, or `FrameDecoder`'s
/// 8 MiB scratch buffers.
pub(crate) fn decompress_slice(
    out: &mut Vec<u8>,
    data: &[u8],
    compression_type: CompressionType,
) -> Result<(), LoroError> {
    match compression_type {
        CompressionType::None => {
            let new_len = out
                .len()
                .checked_add(data.len())
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or_else(|| LoroError::DecodeError("Raw block size overflow".into()))?;
            out.try_reserve_exact(data.len())
                .map_err(|_| LoroError::DecodeError("Output allocation failed".into()))?;
            debug_assert!(new_len <= isize::MAX as usize);
            out.extend_from_slice(data);
            Ok(())
        }
        CompressionType::LZ4 => match try_decompress_independent_lz4_frame(out, data) {
            FastLz4Result::Decoded => Ok(()),
            FastLz4Result::Corrupt(msg) => Err(LoroError::DecodeError(msg.into())),
            FastLz4Result::Fallback => decompress_lz4_frame_fallback(out, data),
        },
    }
}

const LZ4F_MAGIC_NUMBER: u32 = 0x184D_2204;
const LZ4F_SKIPPABLE_MAGIC_START: u32 = 0x184D_2A50;
const LZ4F_SKIPPABLE_MAGIC_END: u32 = 0x184D_2A5F;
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

struct Lz4FrameHeader {
    data_offset: usize,
    max_block_size: usize,
    independent_blocks: bool,
    block_checksums: bool,
    content_checksum: bool,
    content_size: Option<u64>,
}

fn decode_max_block_size(bd: u8) -> Option<usize> {
    match (bd & BD_BLOCK_SIZE_MASK) >> 4 {
        4 => Some(64 * 1024),
        5 => Some(256 * 1024),
        6 => Some(1024 * 1024),
        7 => Some(4 * 1024 * 1024),
        _ => None,
    }
}

fn parse_lz4_frame_header(data: &[u8]) -> Result<Lz4FrameHeader, &'static str> {
    if data.len() < 7 {
        return Err("LZ4 frame header truncated");
    }
    let magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if magic != LZ4F_MAGIC_NUMBER {
        return Err("Invalid LZ4 magic number");
    }
    let flg = data[4];
    let bd = data[5];
    if flg & FLG_VERSION_MASK != FLG_SUPPORTED_VERSION_BITS {
        return Err("Unsupported LZ4 frame version");
    }
    if flg & FLG_RESERVED_MASK != 0 || bd & BD_RESERVED_MASK != 0 {
        return Err("LZ4 reserved bits set");
    }
    if flg & FLG_DICTIONARY_ID != 0 {
        return Err("LZ4 dictionary id unsupported");
    }
    let max_block_size = decode_max_block_size(bd).ok_or("Unsupported LZ4 block size")?;
    let mut pos = 6usize;
    let content_size = if flg & FLG_CONTENT_SIZE != 0 {
        let raw = data.get(pos..pos + 8).ok_or("LZ4 content size truncated")?;
        pos += 8;
        Some(u64::from_le_bytes(raw.try_into().unwrap()))
    } else {
        None
    };
    let expected_hc = *data.get(pos).ok_or("LZ4 header checksum truncated")?;
    let actual_hc = (xxhash_rust::xxh32::xxh32(&data[4..pos], 0) >> 8) as u8;
    if actual_hc != expected_hc {
        return Err("LZ4 header checksum mismatch");
    }
    Ok(Lz4FrameHeader {
        data_offset: pos + 1,
        max_block_size,
        independent_blocks: flg & FLG_INDEPENDENT_BLOCKS != 0,
        block_checksums: flg & FLG_BLOCK_CHECKSUMS != 0,
        content_checksum: flg & FLG_CONTENT_CHECKSUM != 0,
        content_size,
    })
}

enum FastLz4Result {
    Decoded,
    Fallback,
    Corrupt(&'static str),
}

struct Lz4Block<'a> {
    data: &'a [u8],
    uncompressed: bool,
    out_len: usize,
}

fn read_lz4_ext_len(input: &[u8], p: &mut usize, base: usize, nibble: usize) -> Option<usize> {
    if nibble != 15 {
        return Some(base);
    }
    let mut extra_sum = 0u32;
    loop {
        let extra = *input.get(*p)?;
        *p += 1;
        extra_sum = extra_sum.checked_add(extra as u32)?;
        if extra != 0xFF {
            break;
        }
    }
    base.checked_add(usize::try_from(extra_sum).ok()?)
}

/// Compute the exact uncompressed byte length of an LZ4 block by walking its token stream
/// without allocating or materializing any output bytes. Mirrors every structural check of
/// `lz4_flex::block::decompress_into` (including rejecting blocks that terminate after a match).
fn lz4_block_uncompressed_len(
    input: &[u8],
    max_block_size: usize,
    dict_len: usize,
) -> Option<usize> {
    let mut p = 0usize;
    let mut out_len = 0usize;
    loop {
        let token = *input.get(p)?;
        p += 1;
        let lit_nibble = (token >> 4) as usize;
        let lit_len = read_lz4_ext_len(input, &mut p, lit_nibble, lit_nibble)?;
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
        if offset == 0 || offset > out_len + dict_len {
            return None;
        }
        let match_nibble = (token & 0x0F) as usize;
        let match_len = read_lz4_ext_len(input, &mut p, match_nibble + 4, match_nibble)?;
        out_len = out_len.checked_add(match_len)?;
        if out_len > max_block_size {
            return None;
        }
    }
    Some(out_len)
}

/// Validate a complete independent LZ4 frame through its `EndMark`, trailing-byte check,
/// declared `content_size`, and output size ceiling, invoking `on_block` for each non-empty
/// validated block and returning the total uncompressed byte length.
fn visit_independent_lz4_frame_with_limit<'a>(
    data: &'a [u8],
    max_total: u64,
    mut on_block: impl FnMut(Lz4Block<'a>) -> Result<(), FastLz4Result>,
) -> Result<u64, FastLz4Result> {
    if data.is_empty() {
        return Err(FastLz4Result::Corrupt("LZ4 input is empty"));
    }
    if data.len() >= 4 {
        let magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
        if (LZ4F_SKIPPABLE_MAGIC_START..=LZ4F_SKIPPABLE_MAGIC_END).contains(&magic) {
            return Err(FastLz4Result::Fallback);
        }
    }
    let header = parse_lz4_frame_header(data).map_err(FastLz4Result::Corrupt)?;
    if !header.independent_blocks || header.block_checksums || header.content_checksum {
        return Err(FastLz4Result::Fallback);
    }
    let mut pos = header.data_offset;
    let mut total = 0u64;
    loop {
        let raw_size = u32::from_le_bytes(
            data.get(pos..pos + 4)
                .and_then(|s| s.try_into().ok())
                .ok_or(FastLz4Result::Corrupt("LZ4 unexpected end of frame"))?,
        );
        pos += 4;
        if raw_size == 0 {
            if let Some(expected) = header.content_size {
                if expected != total {
                    return Err(FastLz4Result::Corrupt("LZ4 content size mismatch"));
                }
            }
            if pos != data.len() {
                if let Some(next_magic) = data.get(pos..pos + 4) {
                    let magic = u32::from_le_bytes(next_magic.try_into().unwrap());
                    if magic == LZ4F_MAGIC_NUMBER
                        || (LZ4F_SKIPPABLE_MAGIC_START..=LZ4F_SKIPPABLE_MAGIC_END).contains(&magic)
                    {
                        return Err(FastLz4Result::Fallback);
                    }
                }
                return Err(FastLz4Result::Corrupt("LZ4 trailing garbage after frame"));
            }
            return Ok(total);
        }
        let uncompressed = raw_size & BLOCK_UNCOMPRESSED_SIZE_BIT != 0;
        let block_len = (raw_size & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
        // LZ4 Frame spec: 0x0000_0000 is EndMark, while 0x8000_0000 is a valid 0-byte uncompressed block.
        if (!uncompressed && block_len == 0) || block_len > header.max_block_size {
            return Err(FastLz4Result::Corrupt("LZ4 invalid block size"));
        }
        let block_end = pos
            .checked_add(block_len)
            .filter(|&end| end <= data.len())
            .ok_or(FastLz4Result::Corrupt("LZ4 truncated block"))?;
        let block = &data[pos..block_end];
        pos = block_end;
        let out_len = if uncompressed {
            block_len
        } else {
            lz4_block_uncompressed_len(block, header.max_block_size, 0)
                .ok_or(FastLz4Result::Corrupt("LZ4 corrupt block"))?
        };
        total = total
            .checked_add(out_len as u64)
            .ok_or(FastLz4Result::Corrupt("LZ4 block size overflow"))?;
        if let Some(expected) = header.content_size {
            if total > expected {
                return Err(FastLz4Result::Corrupt("LZ4 content size mismatch"));
            }
        }
        if total > max_total {
            return Err(FastLz4Result::Corrupt("LZ4 block size overflow"));
        }
        if out_len > 0 {
            on_block(Lz4Block {
                data: block,
                uncompressed,
                out_len,
            })?;
        }
    }
}

/// Zero-allocation check for whether a complete, structurally valid independent LZ4 frame
/// decompresses to a non-empty payload.
///
/// Walks every block all the way through the `EndMark` and checks any declared `content_size`
/// so corrupted trailing blocks or truncated frames always return `None`, forcing callers to
/// take the full decode path and surface the same corruption failure as `get()`.
pub(crate) fn lz4_frame_is_non_empty_fast(data: &[u8]) -> Option<bool> {
    visit_independent_lz4_frame_with_limit(data, isize::MAX as u64, |_| Ok(()))
        .ok()
        .map(|total| total > 0)
}

/// Decompress a standard independent LZ4 frame directly into `out` with an exact single
/// allocation and zero intermediate `src`/`dst` frame buffers (avoiding `FrameDecoder`'s
/// 2x `max_block_size` = 8 MiB scratch buffers on 4 MiB frames).
fn try_decompress_independent_lz4_frame_with_limit(
    out: &mut Vec<u8>,
    data: &[u8],
    max_total: u64,
) -> FastLz4Result {
    let mut first_block: Option<Lz4Block<'_>> = None;
    let mut extra_blocks: Vec<Lz4Block<'_>> = Vec::new();
    let total_u64 = match visit_independent_lz4_frame_with_limit(data, max_total, |block| {
        if first_block.is_none() {
            first_block = Some(block);
        } else {
            extra_blocks.push(block);
        }
        Ok(())
    }) {
        Ok(total) => total,
        Err(err) => return err,
    };
    let Ok(total) = usize::try_from(total_u64) else {
        return FastLz4Result::Corrupt("LZ4 block size overflow");
    };

    let start = out.len();
    let Some(new_len) = start
        .checked_add(total)
        .filter(|&n| n <= isize::MAX as usize)
    else {
        return FastLz4Result::Corrupt("LZ4 block size overflow");
    };
    if out.try_reserve_exact(total).is_err() {
        return FastLz4Result::Corrupt("LZ4 output allocation failed");
    }
    out.resize(new_len, 0);
    let mut dst = start;
    for block in first_block.into_iter().chain(extra_blocks) {
        let target = &mut out[dst..dst + block.out_len];
        if block.uncompressed {
            target.copy_from_slice(block.data);
        } else {
            match lz4_flex::block::decompress_into_with_dict(block.data, target, &[]) {
                Ok(written) if written == block.out_len => {}
                _ => {
                    out.truncate(start);
                    return FastLz4Result::Corrupt("LZ4 block decompression failed");
                }
            }
        }
        dst += block.out_len;
    }
    debug_assert_eq!(dst, new_len);
    FastLz4Result::Decoded
}

fn try_decompress_independent_lz4_frame(out: &mut Vec<u8>, data: &[u8]) -> FastLz4Result {
    try_decompress_independent_lz4_frame_with_limit(out, data, isize::MAX as u64)
}

fn decompress_lz4_frame_fallback(out: &mut Vec<u8>, data: &[u8]) -> Result<(), LoroError> {
    decompress_lz4_frame_fallback_with_limit(out, data, isize::MAX as u64)
}

fn decompress_lz4_frame_fallback_with_limit(
    out: &mut Vec<u8>,
    data: &[u8],
    max_total: u64,
) -> Result<(), LoroError> {
    let orig_len = out.len();
    let res = decompress_lz4_frames_inner(out, data, max_total);
    if res.is_err() {
        out.truncate(orig_len);
    }
    res
}

fn read_le_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    let bytes = data.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn decompress_lz4_frames_inner(
    out: &mut Vec<u8>,
    data: &[u8],
    max_total: u64,
) -> Result<(), LoroError> {
    let err = |msg: &'static str| LoroError::DecodeError(msg.into());
    if data.is_empty() {
        return Err(err("LZ4 input is empty"));
    }
    let out_start = out.len();
    let mut total_written = 0u64;
    let mut pos = 0usize;
    while pos < data.len() {
        let magic = u32::from_le_bytes(
            data.get(pos..pos + 4)
                .ok_or_else(|| err("LZ4 frame header truncated"))?
                .try_into()
                .unwrap(),
        );
        if (LZ4F_SKIPPABLE_MAGIC_START..=LZ4F_SKIPPABLE_MAGIC_END).contains(&magic) {
            pos += 4;
            let skip_len = read_le_u32(data, &mut pos)
                .ok_or_else(|| err("LZ4 skippable frame truncated"))?
                as usize;
            let next = pos
                .checked_add(skip_len)
                .filter(|&end| end <= data.len())
                .ok_or_else(|| err("LZ4 skippable frame truncated"))?;
            pos = next;
            continue;
        }

        let hdr = parse_lz4_frame_header(&data[pos..]).map_err(err)?;
        pos += hdr.data_offset;
        let frame_out_start = out.len();
        let mut frame_written = 0u64;

        loop {
            let raw_size =
                read_le_u32(data, &mut pos).ok_or_else(|| err("LZ4 unexpected end of frame"))?;
            if raw_size == 0 {
                break;
            }
            let uncompressed = raw_size & BLOCK_UNCOMPRESSED_SIZE_BIT != 0;
            let block_len = (raw_size & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
            if (!uncompressed && block_len == 0) || block_len > hdr.max_block_size {
                return Err(err("LZ4 invalid block size"));
            }
            let block_end = pos
                .checked_add(block_len)
                .filter(|&end| end <= data.len())
                .ok_or_else(|| err("LZ4 truncated block"))?;
            let block = &data[pos..block_end];
            pos = block_end;

            if hdr.block_checksums {
                let expected_bc =
                    read_le_u32(data, &mut pos).ok_or_else(|| err("LZ4 missing block checksum"))?;
                if xxhash_rust::xxh32::xxh32(block, 0) != expected_bc {
                    return Err(err("LZ4 block checksum mismatch"));
                }
            }

            if uncompressed {
                if block_len > 0 {
                    frame_written = frame_written
                        .checked_add(block_len as u64)
                        .ok_or_else(|| err("LZ4 block size overflow"))?;
                    if let Some(expected_len) = hdr.content_size {
                        if frame_written > expected_len {
                            return Err(err("LZ4 content size mismatch"));
                        }
                    }
                    total_written = total_written
                        .checked_add(block_len as u64)
                        .filter(|&n| n <= max_total)
                        .ok_or_else(|| err("LZ4 block size overflow"))?;
                    let new_len = out
                        .len()
                        .checked_add(block_len)
                        .filter(|&n| n <= isize::MAX as usize)
                        .ok_or_else(|| err("LZ4 block size overflow"))?;
                    out.try_reserve(block_len)
                        .map_err(|_| err("LZ4 output allocation failed"))?;
                    debug_assert!(new_len <= isize::MAX as usize);
                    out.extend_from_slice(block);
                }
            } else {
                let block_dst = out.len();
                let dict_len = if hdr.independent_blocks {
                    0
                } else {
                    (block_dst - frame_out_start).min(MAX_DICT_SIZE)
                };
                let block_out_len = lz4_block_uncompressed_len(block, hdr.max_block_size, dict_len)
                    .ok_or_else(|| err("LZ4 corrupt block"))?;
                frame_written = frame_written
                    .checked_add(block_out_len as u64)
                    .ok_or_else(|| err("LZ4 block size overflow"))?;
                if let Some(expected_len) = hdr.content_size {
                    if frame_written > expected_len {
                        return Err(err("LZ4 content size mismatch"));
                    }
                }
                total_written = total_written
                    .checked_add(block_out_len as u64)
                    .filter(|&n| n <= max_total)
                    .ok_or_else(|| err("LZ4 block size overflow"))?;
                let new_len = block_dst
                    .checked_add(block_out_len)
                    .filter(|&n| n <= isize::MAX as usize)
                    .ok_or_else(|| err("LZ4 block size overflow"))?;
                out.try_reserve(block_out_len)
                    .map_err(|_| err("LZ4 output allocation failed"))?;
                out.resize(new_len, 0);
                let (prev, target) = out.split_at_mut(block_dst);
                let dict = if dict_len == 0 {
                    &[][..]
                } else {
                    &prev[block_dst - dict_len..block_dst]
                };
                let written = lz4_flex::block::decompress_into_with_dict(block, target, dict)
                    .map_err(|_| err("LZ4 block decompression failed"))?;
                if written != block_out_len {
                    return Err(err("LZ4 decoded length mismatch"));
                }
            }
        }

        let frame_bytes = &out[frame_out_start..];
        if let Some(expected_len) = hdr.content_size {
            if frame_bytes.len() as u64 != expected_len {
                return Err(err("LZ4 content size mismatch"));
            }
        }
        if hdr.content_checksum {
            let expected_cc =
                read_le_u32(data, &mut pos).ok_or_else(|| err("LZ4 missing content checksum"))?;
            if xxhash_rust::xxh32::xxh32(frame_bytes, 0) != expected_cc {
                return Err(err("LZ4 content checksum mismatch"));
            }
        }
    }
    debug_assert_eq!(out.len() as u64 - out_start as u64, total_written);

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn decompress_slice_matches_frame_decoder_for_empty_small_and_multi_block() {
        // Empty payload
        let mut empty_compressed = Vec::new();
        compress(&mut empty_compressed, b"", CompressionType::LZ4);
        assert_eq!(lz4_frame_is_non_empty_fast(&empty_compressed), Some(false));
        let mut out = Vec::new();
        decompress_slice(&mut out, &empty_compressed, CompressionType::LZ4).unwrap();
        assert!(out.is_empty());
        let mut dec = lz4_flex::frame::FrameDecoder::new(empty_compressed.as_slice());
        let mut ref_out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut ref_out).unwrap();
        assert!(ref_out.is_empty());

        // Small compressible payload
        let small = b"hello world ".repeat(100);
        let mut small_compressed = Vec::new();
        compress(&mut small_compressed, &small, CompressionType::LZ4);
        assert_eq!(lz4_frame_is_non_empty_fast(&small_compressed), Some(true));
        let mut out = Vec::new();
        decompress_slice(&mut out, &small_compressed, CompressionType::LZ4).unwrap();
        assert_eq!(out, small);
        assert_eq!(out.capacity(), small.len());

        // Multi-block compress() roundtrips through reference FrameDecoder (mixed compressible + incompressible)
        let mut mixed = Vec::with_capacity(140 * 1024);
        mixed.extend(std::iter::repeat_n(b'm', 66 * 1024));
        let mut s: u64 = 0xdead_beef_cafe_babe;
        for _ in 0..(74 * 1024) {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            mixed.push((s >> 56) as u8);
        }
        let mut mixed_compressed = Vec::new();
        compress(&mut mixed_compressed, &mixed, CompressionType::LZ4);
        let mut dec = lz4_flex::frame::FrameDecoder::new(mixed_compressed.as_slice());
        let mut ref_mixed = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut ref_mixed).unwrap();
        assert_eq!(ref_mixed, mixed);
        let mut dec2 = Vec::new();
        decompress_slice(&mut dec2, &mixed_compressed, CompressionType::LZ4).unwrap();
        assert_eq!(dec2, mixed);

        // Multi-block payload (Max64KB) mixing compressible runs and incompressible PRNG chunks
        let mut multi = Vec::with_capacity(150 * 1024 + 123);
        multi.extend(std::iter::repeat_n(b'k', 70 * 1024 + 17));
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..(80 * 1024 + 106) {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            multi.push((state >> 56) as u8);
        }
        let mut multi_compressed = Vec::new();
        {
            let info =
                lz4_flex::frame::FrameInfo::new().block_size(lz4_flex::frame::BlockSize::Max64KB);
            let mut enc =
                lz4_flex::frame::FrameEncoder::with_frame_info(info, &mut multi_compressed);
            enc.write_all(&multi).unwrap();
            enc.finish().unwrap();
        }
        assert_eq!(lz4_frame_is_non_empty_fast(&multi_compressed), Some(true));
        let mut out = Vec::new();
        assert!(matches!(
            try_decompress_independent_lz4_frame(&mut out, &multi_compressed),
            FastLz4Result::Decoded
        ));
        assert_eq!(out, multi);
        assert_eq!(out.capacity(), multi.len());
    }

    #[test]
    fn decompress_slice_handles_linked_and_corrupt_frames_via_fallback() {
        let mut payload = b"linked-mode-payload-".repeat(4000);
        payload.extend(b"second-64k-window-backref-".repeat(2000));
        let mut linked = Vec::new();
        {
            let info = lz4_flex::frame::FrameInfo::new()
                .block_size(lz4_flex::frame::BlockSize::Max64KB)
                .block_mode(lz4_flex::frame::BlockMode::Linked)
                .block_checksums(true)
                .content_size(Some(payload.len() as u64))
                .content_checksum(true);
            let mut enc = lz4_flex::frame::FrameEncoder::with_frame_info(info, &mut linked);
            enc.write_all(&payload).unwrap();
            enc.finish().unwrap();
        }
        assert_eq!(lz4_frame_is_non_empty_fast(&linked), None);
        let mut out = Vec::new();
        decompress_slice(&mut out, &linked, CompressionType::LZ4).unwrap();
        assert_eq!(out, payload);

        // Concatenated frames (including skippable frame)
        let mut concat = Vec::new();
        concat.extend_from_slice(&LZ4F_SKIPPABLE_MAGIC_START.to_le_bytes());
        concat.extend_from_slice(&3u32.to_le_bytes());
        concat.extend_from_slice(b"abc");
        compress(&mut concat, b"frame1-", CompressionType::LZ4);
        compress(&mut concat, b"frame2", CompressionType::LZ4);
        let mut concat_out = Vec::new();
        decompress_slice(&mut concat_out, &concat, CompressionType::LZ4).unwrap();
        assert_eq!(concat_out, b"frame1-frame2");

        // Corrupt frame must still error cleanly
        let mut bad = Vec::new();
        assert!(decompress_slice(&mut bad, b"not-lz4-at-all", CompressionType::LZ4).is_err());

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
        let mut bad_out = b"prefix".to_vec();
        assert!(decompress_slice(&mut bad_out, &corrupt_b2, CompressionType::LZ4).is_err());
        assert_eq!(bad_out, b"prefix");

        // Truncate right after block 1 (missing EndMark)
        assert_eq!(lz4_frame_is_non_empty_fast(&two_block[..b2_off]), None);

        // Trailing garbage after EndMark
        let mut trailing = two_block.clone();
        trailing.push(0xAA);
        assert_eq!(lz4_frame_is_non_empty_fast(&trailing), None);

        // Compressed block terminating immediately after a match (missing trailing literals)
        assert_eq!(
            lz4_block_uncompressed_len(&[0x10, b'a', 1, 0], 64 * 1024, 0),
            None
        );
    }

    #[test]
    fn rejects_oversized_content_size_header_without_oom() {
        for claimed_size in [u64::MAX, 1u64 << 30] {
            let mut malformed = Vec::new();
            let flg = FLG_SUPPORTED_VERSION_BITS | FLG_INDEPENDENT_BLOCKS | FLG_CONTENT_SIZE;
            let bd = 4u8 << 4;
            malformed.extend_from_slice(&LZ4F_MAGIC_NUMBER.to_le_bytes());
            malformed.push(flg);
            malformed.push(bd);
            malformed.extend_from_slice(&claimed_size.to_le_bytes());
            let hc = (xxhash_rust::xxh32::xxh32(&malformed[4..], 0) >> 8) as u8;
            malformed.push(hc);
            // 4-byte EndMark = 0 (total 19 bytes)
            malformed.extend_from_slice(&0u32.to_le_bytes());
            assert_eq!(malformed.len(), 19);

            let mut out = b"keep".to_vec();
            let err = decompress_slice(&mut out, &malformed, CompressionType::LZ4)
                .expect_err("oversized header content_size must fail without OOM");
            assert!(matches!(err, LoroError::DecodeError(_)));
            assert_eq!(out, b"keep");
        }

        // Subsequent valid round-trip must recover cleanly.
        let mut compressed = Vec::new();
        compress(
            &mut compressed,
            b"hello after malformed",
            CompressionType::LZ4,
        );
        let mut ok_out = Vec::new();
        decompress_slice(&mut ok_out, &compressed, CompressionType::LZ4).unwrap();
        assert_eq!(ok_out, b"hello after malformed");
    }

    #[test]
    fn compresses_large_cross_64k_repetitive_payload_with_adaptive_block_tiers() {
        use std::io::Read;

        // 48 KiB incompressible pattern repeated across block-size tiers:
        // 64 KiB independent blocks only compress 16 KiB of each 64 KiB slice before
        // resetting, whereas 1 MiB (960 KiB payload) and 4 MiB (> 1 MiB payload)
        // match repeats within LZ4's 64 KiB offset window.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut pattern = vec![0u8; 48 * 1024];
        for b in &mut pattern {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = (state >> 24) as u8;
        }

        for (repeats, expected_bd) in [
            (1usize, 4 << 4),  // 48 KiB -> 64 KiB tier
            (4usize, 5 << 4),  // 192 KiB -> 256 KiB tier
            (20usize, 6 << 4), // 960 KiB -> 1 MiB tier
            (24usize, 7 << 4), // 1,152 KiB -> 4 MiB tier
        ] {
            let raw: Vec<u8> = std::iter::repeat_n(&pattern, repeats)
                .flat_map(|s| s.iter().copied())
                .collect();

            let mut compressed = Vec::new();
            compress(&mut compressed, &raw, CompressionType::LZ4);
            assert_eq!(compressed[5], expected_bd);
            if repeats >= 20 {
                assert!(
                    compressed.len() < raw.len() / 5,
                    "expected cross-64K repetition compression, got {} of {} bytes",
                    compressed.len(),
                    raw.len()
                );
            }

            let mut fast_out = Vec::new();
            decompress_slice(&mut fast_out, &compressed, CompressionType::LZ4).unwrap();
            assert_eq!(fast_out, raw);

            let mut ref_out = Vec::new();
            lz4_flex::frame::FrameDecoder::new(compressed.as_slice())
                .read_to_end(&mut ref_out)
                .unwrap();
            assert_eq!(ref_out, raw);
        }
    }

    #[test]
    fn decompress_slice_handles_empty_uncompressed_block_and_enforces_limits_without_oom() {
        // 1. LZ4-spec-valid `0x8000_0000` (0-byte uncompressed block), both fast path and checksummed fallback.
        for block_checksums in [false, true] {
            let flg = FLG_SUPPORTED_VERSION_BITS
                | FLG_INDEPENDENT_BLOCKS
                | if block_checksums {
                    FLG_BLOCK_CHECKSUMS
                } else {
                    0
                };
            let bd = 4u8 << 4;
            let mut frame = Vec::new();
            frame.extend_from_slice(&LZ4F_MAGIC_NUMBER.to_le_bytes());
            frame.push(flg);
            frame.push(bd);
            frame.push((xxhash_rust::xxh32::xxh32(&[flg, bd], 0) >> 8) as u8);
            frame.extend_from_slice(&BLOCK_UNCOMPRESSED_SIZE_BIT.to_le_bytes());
            if block_checksums {
                frame.extend_from_slice(&xxhash_rust::xxh32::xxh32(&[], 0).to_le_bytes());
            }
            frame.extend_from_slice(&0u32.to_le_bytes());
            if !block_checksums {
                assert_eq!(lz4_frame_is_non_empty_fast(&frame), Some(false));
            }
            let mut out = Vec::new();
            decompress_slice(&mut out, &frame, CompressionType::LZ4).unwrap();
            assert!(out.is_empty());
        }

        // 2. Small declared `content_size = Some(4)` followed by 256 KiB of data must fail before allocating > 4 bytes.
        for block_checksums in [false, true] {
            let payload_block = vec![b'z'; 64 * 1024];
            let compressed_block = lz4_flex::block::compress(&payload_block);
            let flg = FLG_SUPPORTED_VERSION_BITS
                | FLG_INDEPENDENT_BLOCKS
                | FLG_CONTENT_SIZE
                | if block_checksums {
                    FLG_BLOCK_CHECKSUMS
                } else {
                    0
                };
            let bd = 4u8 << 4;
            let mut malformed = Vec::new();
            malformed.extend_from_slice(&LZ4F_MAGIC_NUMBER.to_le_bytes());
            malformed.push(flg);
            malformed.push(bd);
            malformed.extend_from_slice(&4u64.to_le_bytes());
            malformed.push((xxhash_rust::xxh32::xxh32(&malformed[4..], 0) >> 8) as u8);
            for _ in 0..4 {
                malformed.extend_from_slice(&(compressed_block.len() as u32).to_le_bytes());
                malformed.extend_from_slice(&compressed_block);
                if block_checksums {
                    malformed.extend_from_slice(
                        &xxhash_rust::xxh32::xxh32(&compressed_block, 0).to_le_bytes(),
                    );
                }
            }
            malformed.extend_from_slice(&0u32.to_le_bytes());

            let mut out = Vec::new();
            let err = decompress_slice(&mut out, &malformed, CompressionType::LZ4).unwrap_err();
            assert!(matches!(err, LoroError::DecodeError(_)));
            assert_eq!(out.capacity(), 0);
        }

        // 3. Independent frame corrupt in block 2 returns Corrupt directly from fast path without fallback allocation,
        // and both fast path & fallback cleanly enforce `max_total` without OOM/panic.
        let mut two_block = Vec::new();
        {
            let info =
                lz4_flex::frame::FrameInfo::new().block_size(lz4_flex::frame::BlockSize::Max64KB);
            let mut enc = lz4_flex::frame::FrameEncoder::with_frame_info(info, &mut two_block);
            enc.write_all(&vec![b'x'; 128 * 1024]).unwrap();
            enc.finish().unwrap();
        }
        let mut out_fast = Vec::new();
        assert!(matches!(
            try_decompress_independent_lz4_frame_with_limit(&mut out_fast, &two_block, 100 * 1024),
            FastLz4Result::Corrupt("LZ4 block size overflow")
        ));
        assert_eq!(out_fast.capacity(), 0);

        let mut out_fallback = Vec::new();
        let err =
            decompress_lz4_frame_fallback_with_limit(&mut out_fallback, &two_block, 100 * 1024)
                .unwrap_err();
        assert!(matches!(err, LoroError::DecodeError(_)));
        assert!(out_fallback.is_empty());

        let b1_len = (u32::from_le_bytes(two_block[7..11].try_into().unwrap())
            & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
        let b2_off = 11 + b1_len;
        let mut corrupt_b2 = two_block;
        corrupt_b2[b2_off..b2_off + 4].copy_from_slice(&0x0000_FFFFu32.to_le_bytes());
        let mut out_corrupt = Vec::new();
        assert!(matches!(
            try_decompress_independent_lz4_frame(&mut out_corrupt, &corrupt_b2),
            FastLz4Result::Corrupt(_)
        ));
        assert_eq!(out_corrupt.capacity(), 0);
    }
}
