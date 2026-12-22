use crate::{AnalysisError, check_cancel};
use preflate_rs::{PreflateConfig, preflate_whole_deflate_stream, recreate_whole_deflate_stream};
use std::{
    io::{self, Read, Write},
    panic::catch_unwind,
    sync::atomic::AtomicBool,
};

pub(crate) const SIGNATURE: &[u8; 8] = b"MZPNG\x01\r\n";
pub(crate) const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
pub(crate) const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

fn invalid() -> AnalysisError {
    io::Error::new(io::ErrorKind::InvalidData, "PNG arşiv verisi geçersiz.").into()
}

struct ImageData<'a> {
    before: &'a [u8],
    after: &'a [u8],
    zlib: Vec<u8>,
    // Keep original IDAT lengths and CRCs, including zero-length chunks.
    boundaries: Vec<u8>,
}

fn image_data<'a>(source: &'a [u8], cancel: &AtomicBool) -> Result<ImageData<'a>, AnalysisError> {
    if !source.starts_with(PNG_SIGNATURE) {
        return Err(invalid());
    }
    let mut start = None;
    let mut end = 0;
    let mut position = PNG_SIGNATURE.len();
    let mut zlib = Vec::new();
    let mut boundaries = Vec::new();
    loop {
        check_cancel(cancel)?;
        let header = source.get(position..position + 8).ok_or_else(invalid)?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let next = position
            .checked_add(12)
            .and_then(|offset| offset.checked_add(size))
            .ok_or_else(invalid)?;
        let chunk = source.get(position..next).ok_or_else(invalid)?;
        match &header[4..] {
            b"acTL" | b"fcTL" | b"fdAT" => {
                return Err(AnalysisError::InvalidOptions(
                    "Animasyonlu PNG için doğrudan Zstandard kullanılır.",
                ));
            }
            b"IDAT" => {
                if start.is_some() && end != position {
                    return Err(invalid());
                }
                start.get_or_insert(position);
                end = next;
                zlib.extend_from_slice(&chunk[8..8 + size]);
                boundaries.extend_from_slice(&header[..4]);
                boundaries.extend_from_slice(&chunk[8 + size..]);
            }
            b"IEND" if size == 0 => break,
            _ => {}
        }
        position = next;
    }
    let before = &source[..start.ok_or_else(invalid)?];
    if zlib.len() < 7
        || zlib[0] & 0x0f != 8
        || zlib[1] & 0x20 != 0
        || !u16::from_be_bytes([zlib[0], zlib[1]]).is_multiple_of(31)
    {
        return Err(invalid());
    }
    Ok(ImageData {
        before,
        after: &source[end..],
        zlib,
        boundaries,
    })
}

pub(crate) fn compress(
    input: impl Read,
    mut output: impl Write,
    level: i32,
    cancel: &AtomicBool,
) -> Result<(), AnalysisError> {
    let mut source = Vec::new();
    input
        .take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut source)?;
    if source.len() > MAX_SOURCE_BYTES {
        return Err(invalid());
    }
    let data = image_data(&source, cancel)?;
    let deflate = &data.zlib[2..data.zlib.len() - 4];
    let config = PreflateConfig {
        plain_text_limit: MAX_IMAGE_BYTES,
        verify_compression: false, // The complete PNG is independently round-trip verified.
        ..PreflateConfig::default()
    };
    let (state, scanlines) = catch_unwind(|| preflate_whole_deflate_stream(deflate, &config))
        .map_err(|_| invalid())?
        .map_err(|_| invalid())?;
    check_cancel(cancel)?;
    if state.compressed_size != deflate.len()
        || state.corrections.len() > MAX_SOURCE_BYTES
        || scanlines.len() > MAX_IMAGE_BYTES
    {
        return Err(invalid());
    }
    output.write_all(SIGNATURE)?;
    let mut encoder = zstd::stream::write::Encoder::new(output, level)?;
    encoder.include_checksum(true)?;
    encoder.write_all(blake3::hash(&source).as_bytes())?;
    encoder.write_all(&data.zlib[..2])?;
    encoder.write_all(&data.zlib[data.zlib.len() - 4..])?;
    for bytes in [
        data.before,
        data.after,
        &data.boundaries,
        &state.corrections,
        scanlines.text(),
    ] {
        check_cancel(cancel)?;
        encoder.write_all(&(bytes.len() as u32).to_le_bytes())?;
        encoder.write_all(bytes)?;
    }
    encoder.finish()?;
    Ok(())
}

fn read_part(input: &mut impl Read, limit: usize) -> Result<Vec<u8>, AnalysisError> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > limit {
        return Err(invalid());
    }
    let mut part = Vec::new();
    input.take(length as u64).read_to_end(&mut part)?;
    if part.len() != length {
        return Err(invalid());
    }
    Ok(part)
}

pub(crate) fn restore(mut input: impl Read, cancel: &AtomicBool) -> Result<Vec<u8>, AnalysisError> {
    check_cancel(cancel)?;
    let mut signature = [0; SIGNATURE.len()];
    input.read_exact(&mut signature)?;
    if &signature != SIGNATURE {
        return Err(invalid());
    }
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    decoder.window_log_max(23)?;
    let mut digest = [0; 32];
    let mut wrapper = [0; 6];
    decoder.read_exact(&mut digest)?;
    decoder.read_exact(&mut wrapper)?;
    let before = read_part(&mut decoder, MAX_SOURCE_BYTES)?;
    let after = read_part(&mut decoder, MAX_SOURCE_BYTES - before.len())?;
    let boundaries = read_part(&mut decoder, MAX_SOURCE_BYTES - before.len() - after.len())?;
    let (boundaries, remainder) = boundaries.as_chunks::<8>();
    let corrections = read_part(&mut decoder, MAX_SOURCE_BYTES)?;
    let scanlines = read_part(&mut decoder, MAX_IMAGE_BYTES)?;
    if decoder.read(&mut [0])? != 0
        || !before.starts_with(PNG_SIGNATURE)
        || boundaries.is_empty()
        || !remainder.is_empty()
    {
        return Err(invalid());
    }
    check_cancel(cancel)?;
    // Malformed correction data can trigger assertions in the upstream decoder.
    let deflate = catch_unwind(|| recreate_whole_deflate_stream(&scanlines, &corrections))
        .map_err(|_| invalid())?
        .map_err(|_| invalid())?;
    check_cancel(cancel)?;
    let total = before.len() + after.len() + boundaries.len() * 12 + deflate.len() + 6;
    if total > MAX_SOURCE_BYTES {
        return Err(invalid());
    }
    let mut zlib = Vec::with_capacity(deflate.len() + 6);
    zlib.extend_from_slice(&wrapper[..2]);
    zlib.extend_from_slice(&deflate);
    zlib.extend_from_slice(&wrapper[2..]);

    let mut output = before;
    output.reserve(total - output.len());
    let mut position = 0usize;
    for boundary in boundaries {
        check_cancel(cancel)?;
        let size = u32::from_be_bytes(boundary[..4].try_into().unwrap()) as usize;
        let next = position.checked_add(size).ok_or_else(invalid)?;
        let data = zlib.get(position..next).ok_or_else(invalid)?;
        output.write_all(&boundary[..4])?;
        output.write_all(b"IDAT")?;
        output.write_all(data)?;
        output.write_all(&boundary[4..])?;
        position = next;
    }
    output.extend_from_slice(&after);
    if position != zlib.len() || blake3::hash(&output).as_bytes() != &digest {
        return Err(AnalysisError::Verification);
    }
    Ok(output)
}
