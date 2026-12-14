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
const MAX_LZ4_BLOCK_SIZE: usize = 4 * 1024 * 1024;

#[inline]
fn select_block_size(len: usize) -> (usize, u8) {
    if len > 1024 * 1024 {
        (MAX_LZ4_BLOCK_SIZE, 7 << 4)
    } else if len > 256 * 1024 {
        (1024 * 1024, 6 << 4)
    } else if len > 64 * 1024 {
        (256 * 1024, 5 << 4)
    } else {
        (64 * 1024, 4 << 4)
    }
}

/// Minimum single-block payload length that compresses directly into an empty
/// destination buffer to avoid allocating an extra scratch buffer.
pub(crate) const DIRECT_COMPRESS_MIN_LEN: usize = 256 * 1024;

pub fn compress(w: &mut Vec<u8>, data: &[u8], compression_type: CompressionType) {
    compress_with_trailer_cap(w, data, compression_type, 0);
}

/// Like [`compress`], but reserves space for `trailer_bytes` of caller-appended
/// framing when taking the direct single-block fast path into an empty buffer.
pub(crate) fn compress_with_trailer_cap(
    w: &mut Vec<u8>,
    data: &[u8],
    compression_type: CompressionType,
    trailer_bytes: usize,
) {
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
            let direct =
                w.is_empty() && (DIRECT_COMPRESS_MIN_LEN..=max_block_size).contains(&data.len());
            w.extend_from_slice(&LZ4F_MAGIC_NUMBER.to_le_bytes());
            w.push(FLG);
            w.push(bd);
            let hc = (xxhash_rust::xxh32::xxh32(&[FLG, bd], 0) >> 8) as u8;
            w.push(hc);

            if direct {
                // Single independent LZ4 block in a fresh destination: reserve
                // 4B block-length + compressed body + 4B EndMark + caller trailer.
                let offset = w.len();
                let max = lz4_flex::block::get_maximum_output_size(data.len());
                w.reserve_exact(4 + max + 4 + trailer_bytes);
                w.resize(offset + 4 + max, 0);
                let body = &mut w[offset + 4..];
                let (len, flag) = match lz4_flex::block::compress_into(data, body) {
                    Ok(n) if n < data.len() => (n, 0),
                    _ => {
                        body[..data.len()].copy_from_slice(data);
                        (data.len(), BLOCK_UNCOMPRESSED_SIZE_BIT)
                    }
                };
                w[offset..offset + 4].copy_from_slice(&(len as u32 | flag).to_le_bytes());
                w.truncate(offset + 4 + len);
                w.extend_from_slice(&0u32.to_le_bytes());
                return;
            }

            if !data.is_empty() {
                let first_len = data.len().min(max_block_size);
                let mut scratch = vec![0u8; lz4_flex::block::get_maximum_output_size(first_len)];
                for (index, chunk) in data.chunks(max_block_size).enumerate() {
                    match lz4_flex::block::compress_into(chunk, &mut scratch) {
                        Ok(comp_len) if comp_len < chunk.len() => {
                            // For a multi-block value, size the destination from
                            // the first compressed block, with room for framing.
                            // Bound the hint for values with nonuniform entropy.
                            if index == 0 && first_len < data.len() {
                                let blocks = data.len().div_ceil(first_len);
                                let hint = (comp_len + 4)
                                    .saturating_mul(blocks)
                                    .saturating_add(128)
                                    .min(16 * 1024 * 1024);
                                w.reserve_exact(hint);
                            }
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
    decompress_with_limit(out, data, compression_type, isize::MAX as usize)
}

pub(crate) fn decompress_with_limit(
    out: &mut Vec<u8>,
    data: &[u8],
    compression_type: CompressionType,
    max_len: usize,
) -> Result<(), LoroError> {
    match compression_type {
        CompressionType::None => {
            if data.len() > max_len {
                return Err(LoroError::DecodeError(
                    "Raw block exceeds size limit".into(),
                ));
            }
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
        CompressionType::LZ4 => {
            match try_decompress_independent_lz4_frame_with_limit(out, data, max_len as u64) {
                FastLz4Result::Decoded => Ok(()),
                FastLz4Result::Corrupt(msg) => Err(LoroError::DecodeError(msg.into())),
                FastLz4Result::Fallback => {
                    decompress_lz4_frame_fallback_with_limit(out, data, max_len as u64)
                }
            }
        }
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
        let Some((uncompressed, block)) = read_lz4_block(data, &mut pos, header.max_block_size)
            .map_err(FastLz4Result::Corrupt)?
        else {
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
        };
        let block_len = block.len();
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
    lz4_frame_tag(data).map(|tag| tag.is_some())
}

/// Outer None asks the caller to run the general decoder. A valid empty
/// frame returns Some(None). Independent blocks have no dictionary, so
/// their first nonempty sequence must start with a literal.
pub(crate) fn lz4_frame_tag(data: &[u8]) -> Option<Option<u8>> {
    let mut tag = None;
    visit_independent_lz4_frame_with_limit(data, isize::MAX as u64, |block| {
        if tag.is_none() {
            let mut at = 0;
            if !block.uncompressed {
                at = 1;
                let n = (block.data[0] >> 4) as usize;
                read_lz4_ext_len(block.data, &mut at, n, n).ok_or(FastLz4Result::Fallback)?;
            }
            tag = Some(*block.data.get(at).ok_or(FastLz4Result::Fallback)?);
        }
        Ok(())
    })
    .ok()?;
    Some(tag)
}

// An external block normally needs an input buffer *and* an output
// buffer. For a single, large, incompressible LZ4 block they are nearly
// the same size. Place the input at the end of one allocation instead.
// If any step would overwrite unread input, drop the workspace and use
// the regular decoder on a new read from the immutable source.
pub(crate) fn large_external_value(payload: &crate::SnapshotSlice) -> Option<Bytes> {
    if !(MAX_LZ4_BLOCK_SIZE / 2..=MAX_LZ4_BLOCK_SIZE).contains(&payload.len()) {
        return None;
    }
    // A long literal tail takes a length byte per 255 literal bytes.
    // Slack is just a hint. The cursor checks below enforce disjointness.
    let mut workspace = vec![0; MAX_LZ4_BLOCK_SIZE + 32 * 1024];
    let from = workspace.len() - payload.len();
    payload.read_exact(0, &mut workspace[from..]);
    let len = decode_one_at_end(&mut workspace, from)?;
    workspace.truncate(len);
    Some(Bytes::from(workspace.into_boxed_slice()))
}

fn decode_one_at_end(buffer: &mut [u8], from: usize) -> Option<usize> {
    let frame = buffer.get(from..)?;
    let frame_base = frame.as_ptr() as usize;
    let mut block_range = None;
    let len = visit_independent_lz4_frame_with_limit(frame, buffer.len() as u64, |b| {
        if block_range.is_some() || b.uncompressed {
            return Err(FastLz4Result::Fallback);
        }
        let rel_start = b.data.as_ptr() as usize - frame_base;
        block_range = Some((rel_start, b.data.len()));
        Ok(())
    })
    .ok()? as usize;
    let (rel_start, block_len) = block_range?;
    let mut src = from + rel_start;
    let end = src + block_len;
    if end > buffer.len() {
        return None;
    }
    let mut dst = 0usize;
    loop {
        let token = *buffer.get(src)?;
        src += 1;
        let high = (token >> 4) as usize;
        let n = read_lz4_ext_len(&buffer[..end], &mut src, high, high)?;
        let stop = src.checked_add(n)?;
        if stop > end || dst > src || n > len.checked_sub(dst)? {
            return None;
        }
        buffer.copy_within(src..stop, dst);
        dst += n;
        src = stop;
        if src == end {
            return (dst == len).then_some(len);
        }
        let distance = u16::from_le_bytes(buffer.get(src..src + 2)?.try_into().ok()?) as usize;
        src += 2;
        let low = (token & 15) as usize;
        let n = read_lz4_ext_len(&buffer[..end], &mut src, low + 4, low)?;
        let stop = dst.checked_add(n)?;
        if distance == 0 || distance > dst || stop > src || stop > len {
            return None;
        }
        // Matches can overlap their own output. Double the already
        // initialized prefix until the repeated pattern is complete.
        let start = dst - distance;
        while dst < stop {
            let n = (dst - start).min(stop - dst);
            buffer.copy_within(start..start + n, dst);
            dst += n;
        }
    }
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

fn read_lz4_block<'a>(
    data: &'a [u8],
    pos: &mut usize,
    max_block_size: usize,
) -> Result<Option<(bool, &'a [u8])>, &'static str> {
    let raw_size = read_le_u32(data, pos).ok_or("LZ4 unexpected end of frame")?;
    if raw_size == 0 {
        return Ok(None);
    }
    let uncompressed = raw_size & BLOCK_UNCOMPRESSED_SIZE_BIT != 0;
    let block_len = (raw_size & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
    // LZ4 Frame spec: 0x0000_0000 is EndMark, while 0x8000_0000 is a valid 0-byte uncompressed block.
    if (!uncompressed && block_len == 0) || block_len > max_block_size {
        return Err("LZ4 invalid block size");
    }
    let block_end = pos
        .checked_add(block_len)
        .filter(|&end| end <= data.len())
        .ok_or("LZ4 truncated block")?;
    let block = &data[*pos..block_end];
    *pos = block_end;
    Ok(Some((uncompressed, block)))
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

        while let Some((uncompressed, block)) =
            read_lz4_block(data, &mut pos, hdr.max_block_size).map_err(err)?
        {
            if hdr.block_checksums {
                let expected_bc =
                    read_le_u32(data, &mut pos).ok_or_else(|| err("LZ4 missing block checksum"))?;
                if xxhash_rust::xxh32::xxh32(block, 0) != expected_bc {
                    return Err(err("LZ4 block checksum mismatch"));
                }
            }

            let dict_len = if uncompressed || hdr.independent_blocks {
                0
            } else {
                (out.len() - frame_out_start).min(MAX_DICT_SIZE)
            };
            let block_out_len = if uncompressed {
                if block.is_empty() {
                    continue;
                }
                block.len()
            } else {
                lz4_block_uncompressed_len(block, hdr.max_block_size, dict_len)
                    .ok_or_else(|| err("LZ4 corrupt block"))?
            };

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
            let block_dst = out.len();
            let new_len = block_dst
                .checked_add(block_out_len)
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or_else(|| err("LZ4 block size overflow"))?;
            out.try_reserve(block_out_len)
                .map_err(|_| err("LZ4 output allocation failed"))?;

            if uncompressed {
                debug_assert!(new_len <= isize::MAX as usize);
                out.extend_from_slice(block);
            } else {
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
    use std::io::Read;

    use lz4_flex::frame::{BlockMode, BlockSize, FrameDecoder, FrameInfo};

    use super::*;
    use crate::test_support::{encode_lz4_frame, raw_lz4_frame};

    fn compress_lz4(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        compress(&mut out, data, CompressionType::LZ4);
        out
    }

    fn decompress_lz4(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        decompress_slice(&mut out, data, CompressionType::LZ4).unwrap();
        out
    }

    fn decode_ref(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        FrameDecoder::new(data).read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn separate_frame_and_appended_frame_are_identical() {
        for n in [256 * 1024, 1024 * 1024 + 1, 4 * 1024 * 1024] {
            let mut input = vec![b'a'; n];
            for noise in [false, true] {
                if noise {
                    let mut x = 73u32;
                    for byte in &mut input {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        *byte = x as u8;
                    }
                }
                let mut normal = vec![42];
                compress(&mut normal, &input, CompressionType::LZ4);
                let direct = compress_lz4(&input);
                assert_eq!(direct.len(), normal.len() - 1);
                assert!(direct == normal[1..]);
                assert!(decode_ref(&direct) == input);
            }
        }
    }

    #[test]
    fn one_block_reuses_the_input_space_and_matches_the_standard_decoder() {
        // Both short overlapping matches and long, nearly incompressible
        // literal runs, covering extended lengths, multi-window matches, and
        // the `large_external_value` range.
        let mut seed = 137u32;
        for n in [255, 4097, DIRECT_COMPRESS_MIN_LEN, 4 * 1024 * 1024] {
            let mut plain = vec![0u8; n];
            for x in plain.iter_mut().take(n * 3 / 4) {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *x = seed as u8;
            }
            for x in plain[n * 3 / 4..].chunks_mut(7) {
                for (i, b) in x.iter_mut().enumerate() {
                    *b = i as u8;
                }
            }
            let frame = compress_lz4(&plain);
            if n >= DIRECT_COMPRESS_MIN_LEN {
                // Direct single-block encoding into an empty Vec must match appended encoding.
                let mut appended = vec![42];
                compress(&mut appended, &plain, CompressionType::LZ4);
                assert_eq!(frame, appended[1..]);
            }
            let mut oracle = vec![];
            decompress_slice(&mut oracle, &frame, CompressionType::LZ4).unwrap();
            let mut scratch = vec![0u8; n + 32768];
            let start = scratch.len() - frame.len();
            scratch[start..].copy_from_slice(&frame);
            assert_eq!(decode_one_at_end(&mut scratch, start), Some(n));
            assert_eq!(scratch[..n], oracle);
            if n == 4 * 1024 * 1024 {
                let source = crate::SnapshotSlice::from(Bytes::from(frame.clone()));
                assert_eq!(large_external_value(&source).unwrap(), oracle);
                // Inadequate workspace must let the caller retry from source.
                assert!(decode_one_at_end(&mut frame.clone(), 0).is_none());
            }
            let last = frame.len() - 1;
            for i in [0, 6, last] {
                let mut invalid = frame.clone();
                invalid[i] ^= 0x80;
                scratch[start..].copy_from_slice(&invalid);
                assert_eq!(decode_one_at_end(&mut scratch, start), None);
            }
        }
    }

    fn corrupt_second_block(frame: &[u8], hdr_len: usize) -> (Vec<u8>, usize) {
        let b1_raw = u32::from_le_bytes(frame[hdr_len..hdr_len + 4].try_into().unwrap());
        let b1_len = (b1_raw & !BLOCK_UNCOMPRESSED_SIZE_BIT) as usize;
        let b2_off = hdr_len + 4 + b1_len;
        let mut corrupt = frame.to_vec();
        corrupt[b2_off..b2_off + 4].copy_from_slice(&0x0000_FFFFu32.to_le_bytes());
        (corrupt, b2_off)
    }

    #[test]
    fn decompress_slice_matches_frame_decoder_for_empty_small_and_multi_block() {
        // Empty payload
        let empty_compressed = compress_lz4(b"");
        assert_eq!(lz4_frame_is_non_empty_fast(&empty_compressed), Some(false));
        assert!(decompress_lz4(&empty_compressed).is_empty());
        assert!(decode_ref(&empty_compressed).is_empty());

        // Small compressible payload
        let small = b"hello world ".repeat(100);
        let small_compressed = compress_lz4(&small);
        assert_eq!(lz4_frame_is_non_empty_fast(&small_compressed), Some(true));
        let out = decompress_lz4(&small_compressed);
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
        let mixed_compressed = compress_lz4(&mixed);
        assert_eq!(decode_ref(&mixed_compressed), mixed);
        assert_eq!(decompress_lz4(&mixed_compressed), mixed);

        // Multi-block payload (Max64KB) mixing compressible runs and incompressible PRNG chunks
        let mut multi = Vec::with_capacity(150 * 1024 + 123);
        multi.extend(std::iter::repeat_n(b'k', 70 * 1024 + 17));
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..(80 * 1024 + 106) {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            multi.push((state >> 56) as u8);
        }
        let multi_compressed =
            encode_lz4_frame(FrameInfo::new().block_size(BlockSize::Max64KB), &multi);
        assert_eq!(lz4_frame_is_non_empty_fast(&multi_compressed), Some(true));
        let mut out = Vec::new();
        assert!(matches!(
            try_decompress_independent_lz4_frame_with_limit(
                &mut out,
                &multi_compressed,
                isize::MAX as u64,
            ),
            FastLz4Result::Decoded
        ));
        assert_eq!(out, multi);
        assert_eq!(out.capacity(), multi.len());
    }

    #[test]
    fn decompress_slice_handles_linked_and_corrupt_frames_via_fallback() {
        let mut payload = b"linked-mode-payload-".repeat(4000);
        payload.extend(b"second-64k-window-backref-".repeat(2000));
        let linked = encode_lz4_frame(
            FrameInfo::new()
                .block_size(BlockSize::Max64KB)
                .block_mode(BlockMode::Linked)
                .block_checksums(true)
                .content_size(Some(payload.len() as u64))
                .content_checksum(true),
            &payload,
        );
        assert_eq!(lz4_frame_is_non_empty_fast(&linked), None);
        assert_eq!(decompress_lz4(&linked), payload);

        // Concatenated frames (including skippable frame)
        let mut concat = Vec::new();
        concat.extend_from_slice(&LZ4F_SKIPPABLE_MAGIC_START.to_le_bytes());
        concat.extend_from_slice(&3u32.to_le_bytes());
        concat.extend_from_slice(b"abc");
        compress(&mut concat, b"frame1-", CompressionType::LZ4);
        compress(&mut concat, b"frame2", CompressionType::LZ4);
        assert_eq!(decompress_lz4(&concat), b"frame1-frame2");

        // Corrupt frame must still error cleanly
        let mut bad = Vec::new();
        assert!(decompress_slice(&mut bad, b"not-lz4-at-all", CompressionType::LZ4).is_err());

        // Multi-block frame where block 1 is valid non-empty but block 2 is corrupt
        // (or declared content_size mismatches): fast check must return None so
        // callers fall back to full decoding and report corruption.
        let two_block = encode_lz4_frame(
            FrameInfo::new()
                .block_size(BlockSize::Max64KB)
                .content_size(Some(128 * 1024)),
            &vec![b'a'; 128 * 1024],
        );
        assert_eq!(lz4_frame_is_non_empty_fast(&two_block), Some(true));
        // Header is 4 magic + 1 flg + 1 bd + 8 csize + 1 hc = 15 bytes; corrupt block 2 length past EOF
        let (corrupt_b2, b2_off) = corrupt_second_block(&two_block, 15);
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
            let malformed = raw_lz4_frame(Some(claimed_size), false, &[]);
            assert_eq!(malformed.len(), 19);

            let mut out = b"keep".to_vec();
            let err = decompress_slice(&mut out, &malformed, CompressionType::LZ4)
                .expect_err("oversized header content_size must fail without OOM");
            assert!(matches!(err, LoroError::DecodeError(_)));
            assert_eq!(out, b"keep");
        }

        // Subsequent valid round-trip must recover cleanly.
        let compressed = compress_lz4(b"hello after malformed");
        assert_eq!(decompress_lz4(&compressed), b"hello after malformed");
    }

    #[test]
    fn compression_hint_handles_a_less_compressible_final_block() {
        let mut raw = vec![b'a'; 4 * 1024 * 1024];
        let mut state = 1_u32;
        raw.extend((0..65_537).map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        }));
        let mut out = b"prefix".to_vec();
        compress(&mut out, &raw, CompressionType::LZ4);
        assert_eq!(&out[..6], b"prefix");
        assert_eq!(decompress_lz4(&out[6..]), raw);
        assert_eq!(decode_ref(&out[6..]), raw);
    }

    #[test]
    fn compresses_large_cross_64k_repetitive_payload_with_adaptive_block_tiers() {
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

            let compressed = compress_lz4(&raw);
            assert_eq!(compressed[5], expected_bd);
            if repeats >= 20 {
                assert!(
                    compressed.len() < raw.len() / 5,
                    "expected cross-64K repetition compression, got {} of {} bytes",
                    compressed.len(),
                    raw.len()
                );
            }

            assert_eq!(decompress_lz4(&compressed), raw);
            assert_eq!(decode_ref(&compressed), raw);
        }
    }

    #[test]
    fn decompress_slice_handles_empty_uncompressed_block_and_enforces_limits_without_oom() {
        // 1. LZ4-spec-valid `0x8000_0000` (0-byte uncompressed block), both fast path and checksummed fallback.
        for block_checksums in [false, true] {
            let frame = raw_lz4_frame(None, block_checksums, &[(BLOCK_UNCOMPRESSED_SIZE_BIT, &[])]);
            if !block_checksums {
                assert_eq!(lz4_frame_is_non_empty_fast(&frame), Some(false));
            }
            assert!(decompress_lz4(&frame).is_empty());
        }

        // 2. Small declared `content_size = Some(4)` followed by 256 KiB of data must fail before allocating > 4 bytes.
        for block_checksums in [false, true] {
            let payload_block = vec![b'z'; 64 * 1024];
            let compressed_block = lz4_flex::block::compress(&payload_block);
            let block = (compressed_block.len() as u32, compressed_block.as_slice());
            let malformed = raw_lz4_frame(Some(4), block_checksums, &[block, block, block, block]);

            let mut out = Vec::new();
            let err = decompress_slice(&mut out, &malformed, CompressionType::LZ4).unwrap_err();
            assert!(matches!(err, LoroError::DecodeError(_)));
            assert_eq!(out.capacity(), 0);
        }

        // 3. Independent frame corrupt in block 2 returns Corrupt directly from fast path without fallback allocation,
        // and both fast path & fallback cleanly enforce `max_total` without OOM/panic.
        let two_block = encode_lz4_frame(
            FrameInfo::new().block_size(BlockSize::Max64KB),
            &vec![b'x'; 128 * 1024],
        );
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

        let (corrupt_b2, _) = corrupt_second_block(&two_block, 7);
        let mut out_corrupt = Vec::new();
        assert!(matches!(
            try_decompress_independent_lz4_frame_with_limit(
                &mut out_corrupt,
                &corrupt_b2,
                isize::MAX as u64,
            ),
            FastLz4Result::Corrupt(_)
        ));
        assert_eq!(out_corrupt.capacity(), 0);
    }
}
