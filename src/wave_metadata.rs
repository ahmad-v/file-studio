//! Bounded inspection and copy-on-write removal for the simple metadata
//! classes represented by RIFF/WAVE `LIST/INFO` and Broadcast Wave `bext`.
//! This is intentionally not a general audio metadata sanitizer.

use localwright_core::{write_new, Error, ErrorKind, Job, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAX_CHUNKS: usize = 16_384;
const MAX_METADATA_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FIELDS: usize = 256;
const MAX_FIELD_BYTES: usize = 4096;

#[derive(Clone, Copy)]
struct Chunk {
    id: [u8; 4],
    start: u64,
    size: u32,
    remove: bool,
}

/// Inspect WAV INFO/BWF properties, or remove those recognized chunks into a
/// new WAV. Other RIFF chunks, including audio data, are copied byte-for-byte.
pub fn process(input: &Path, output: Option<&Path>, job: &Job) -> Result<Value> {
    if output.is_some_and(|path| {
        !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
    }) {
        return Err(Error::input("Choose a .wav output"));
    }
    let before = fs::symlink_metadata(input)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(Error::input("Expected a regular non-symlink WAV file"));
    }
    let identity_before = path_identity(input);
    let mut source = File::open(input)?;
    let opened = source.metadata()?;
    if opened.len() != before.len() || opened.modified().ok() != before.modified().ok() {
        return Err(Error::input("WAV changed while it was being opened"));
    }
    if identity_before.is_some() && path_identity(input) != identity_before {
        return Err(Error::input("WAV path changed while it was being opened"));
    }
    let mut chunks = parse_chunks(&mut source, opened.len(), job)?;
    for chunk in &mut chunks {
        chunk.remove =
            chunk.id == *b"bext" || (chunk.id == *b"LIST" && is_info_list(&mut source, chunk)?);
    }
    let mut info = Vec::new();
    let mut broadcast = Vec::new();
    let mut removed_info = 0usize;
    let mut removed_bext = 0usize;
    let mut metadata_bytes = 0u64;
    let mut warnings = Vec::new();
    for chunk in &chunks {
        job.check()?;
        if chunk.id == *b"LIST" && chunk.remove {
            removed_info += 1;
            let fields = parse_info_list(&mut source, chunk, &mut metadata_bytes, job)?;
            append_limited(&mut info, fields, &mut warnings, "INFO");
        } else if chunk.id == *b"bext" {
            removed_bext += 1;
            if output.is_none() {
                if u64::from(chunk.size) > MAX_METADATA_BYTES.saturating_sub(metadata_bytes) {
                    warnings.push("BWF metadata exceeds the inspection byte limit".into());
                    continue;
                }
                metadata_bytes += u64::from(chunk.size);
                let fields = parse_bext(&mut source, chunk)?;
                append_limited(&mut broadcast, fields, &mut warnings, "BWF");
            }
        }
    }
    let inspected_source = source.metadata()?;
    let inspected_path = fs::symlink_metadata(input)?;
    if inspected_source.len() != opened.len()
        || inspected_source.modified().ok() != opened.modified().ok()
        || inspected_path.len() != before.len()
        || inspected_path.modified().ok() != before.modified().ok()
        || inspected_path.file_type().is_symlink()
        || (identity_before.is_some() && path_identity(input) != identity_before)
    {
        return Err(Error::input("WAV changed during metadata inspection"));
    }

    if let Some(output) = output {
        if input == output || fs::canonicalize(input).ok() == fs::canonicalize(output).ok() {
            return Err(Error::input(
                "Choose a different output path; the source is preserved",
            ));
        }
        let after = fs::symlink_metadata(input)?;
        if after.len() != before.len() || after.modified().ok() != before.modified().ok() {
            return Err(Error::input("WAV changed during metadata inspection"));
        }
        let kept = chunks.iter().filter(|chunk| !chunk.remove).count();
        job.check()?;
        write_new(output, |destination| {
            destination.write_all(b"RIFF\0\0\0\0WAVE")?;
            for chunk in &chunks {
                job.check()?;
                if chunk.remove {
                    continue;
                }
                let remaining = u64::from(chunk.size) + u64::from(chunk.size & 1);
                source.seek(SeekFrom::Start(chunk.start))?;
                destination.write_all(&chunk.id)?;
                destination.write_all(&chunk.size.to_le_bytes())?;
                copy_exact(&mut source, destination, remaining, job)?;
            }
            let end = destination.stream_position()?;
            let riff_size = end
                .checked_sub(8)
                .filter(|size| *size <= u64::from(u32::MAX))
                .ok_or_else(|| {
                    Error::new(ErrorKind::Limit, "Sanitized WAV exceeds RIFF size limits")
                })?;
            destination.seek(SeekFrom::Start(4))?;
            destination.write_all(
                &u32::try_from(riff_size)
                    .expect("RIFF size was bounded")
                    .to_le_bytes(),
            )?;
            let source_after = source.metadata()?;
            let path_after = fs::symlink_metadata(input)?;
            let identity_after = path_identity(input);
            if source_after.len() != opened.len()
                || source_after.modified().ok() != opened.modified().ok()
                || path_after.len() != before.len()
                || path_after.modified().ok() != before.modified().ok()
                || path_after.file_type().is_symlink()
                || (identity_before.is_some() && identity_after != identity_before)
            {
                return Err(Error::input("WAV changed while metadata was being copied"));
            }
            job.check()
        })?;
        Ok(json!({
            "schema_version": 1,
            "removed": {"list_info_chunks": removed_info, "broadcast_wave_bext_chunks": removed_bext},
            "retained_chunks": kept,
            "output_bytes": fs::metadata(output)?.len(),
            "warnings": ["Only RIFF LIST/INFO and BWF bext chunks were removed. iXML, ID3, cue, cart, proprietary metadata, filesystem attributes and other metadata may remain. Audio data chunks are copied unchanged; this selective operation is not a guarantee of anonymity."],
        }))
    } else {
        Ok(json!({
            "schema_version": 1,
            "format": "RIFF/WAVE",
            "chunks": chunks.len(),
            "info_fields": info,
            "broadcast_wave_fields": broadcast,
            "removable": {"list_info_chunks": removed_info, "broadcast_wave_bext_chunks": removed_bext},
            "inspection_limits": {"chunks": MAX_CHUNKS, "metadata_bytes": MAX_METADATA_BYTES, "fields": MAX_FIELDS, "field_bytes": MAX_FIELD_BYTES},
            "inspection_warnings": warnings,
            "warnings": ["Only LIST/INFO and known BWF bext fields are reported. Other metadata chunks may exist and are not interpreted."],
        }))
    }
}

fn parse_chunks(file: &mut File, length: u64, job: &Job) -> Result<Vec<Chunk>> {
    if length < 12 {
        return Err(Error::input("WAV header is truncated"));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0; 12];
    file.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return Err(Error::input(
            "Expected RIFF/WAVE; RF64 and other WAVE variants are not supported",
        ));
    }
    let declared = u64::from(u32::from_le_bytes(
        header[4..8].try_into().expect("four bytes"),
    )) + 8;
    if declared != length {
        return Err(Error::input("RIFF size does not match the file length"));
    }
    let mut position = 12u64;
    let mut chunks = Vec::new();
    while position < declared {
        job.check()?;
        if chunks.len() >= MAX_CHUNKS {
            return Err(Error::new(
                ErrorKind::Limit,
                "WAV chunk count limit exceeded",
            ));
        }
        if declared - position < 8 {
            return Err(Error::input("Truncated WAV chunk header"));
        }
        file.seek(SeekFrom::Start(position))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let size = u32::from_le_bytes(header[4..8].try_into().expect("four bytes"));
        let start = position + 8;
        let next = start
            .checked_add(u64::from(size) + u64::from(size & 1))
            .filter(|end| *end <= declared)
            .ok_or_else(|| Error::input("WAV chunk exceeds the declared RIFF boundary"))?;
        chunks.push(Chunk {
            id: header[..4].try_into().expect("four bytes"),
            start,
            size,
            remove: false,
        });
        position = next;
    }
    if position != declared {
        return Err(Error::input("Malformed WAV chunk alignment"));
    }
    if !chunks
        .iter()
        .any(|chunk| chunk.id == *b"fmt " && chunk.size >= 16)
        || !chunks.iter().any(|chunk| chunk.id == *b"data")
    {
        return Err(Error::input(
            "WAV is missing a valid format or audio data chunk",
        ));
    }
    Ok(chunks)
}

fn is_info_list(file: &mut File, chunk: &Chunk) -> Result<bool> {
    if chunk.size < 4 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(chunk.start))?;
    let mut kind = [0; 4];
    file.read_exact(&mut kind)?;
    Ok(&kind == b"INFO")
}

#[cfg(unix)]
fn path_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn path_identity(path: &Path) -> Option<file_id::FileId> {
    file_id::get_low_res_file_id(path).ok()
}

#[cfg(not(any(unix, windows)))]
fn path_identity(_path: &Path) -> Option<()> {
    None
}

fn parse_info_list(
    file: &mut File,
    chunk: &Chunk,
    budget: &mut u64,
    job: &Job,
) -> Result<Vec<Value>> {
    let size = u64::from(chunk.size).saturating_sub(4);
    charge_metadata(size, budget)?;
    let mut bytes = vec![
        0;
        usize::try_from(size)
            .map_err(|_| Error::new(ErrorKind::Limit, "INFO list is too large"))?
    ];
    file.seek(SeekFrom::Start(chunk.start + 4))?;
    file.read_exact(&mut bytes)?;
    let mut values = Vec::new();
    let mut position = 0usize;
    while position < bytes.len() {
        job.check()?;
        if bytes.len() - position < 8 {
            return Err(Error::input("Malformed RIFF INFO subchunk"));
        }
        let id = &bytes[position..position + 4];
        let length = usize::try_from(u32::from_le_bytes(
            bytes[position + 4..position + 8]
                .try_into()
                .expect("four bytes"),
        ))
        .expect("WAV chunk length fits supported address space");
        position += 8;
        let end = position
            .checked_add(length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| Error::input("Truncated RIFF INFO value"))?;
        if values.len() < MAX_FIELDS {
            let sample = &bytes[position..end.min(position + MAX_FIELD_BYTES)];
            let text = String::from_utf8_lossy(sample)
                .trim_end_matches(['\0', ' ', '\r', '\n'])
                .to_owned();
            values.push(json!({"id": String::from_utf8_lossy(id).to_string(), "value": text, "truncated": length > MAX_FIELD_BYTES}));
        }
        position = end
            .checked_add(length & 1)
            .ok_or_else(|| Error::input("RIFF INFO position overflow"))?;
        if position > bytes.len() {
            return Err(Error::input("Missing RIFF INFO padding byte"));
        }
    }
    Ok(values)
}

fn parse_bext(file: &mut File, chunk: &Chunk) -> Result<Vec<Value>> {
    const FIXED: usize = 602;
    if chunk.size < FIXED as u32 {
        return Err(Error::input(
            "BWF bext chunk is shorter than the standard fixed fields",
        ));
    }
    let mut bytes = [0u8; FIXED];
    file.seek(SeekFrom::Start(chunk.start))?;
    file.read_exact(&mut bytes)?;
    let text = |start: usize, end: usize| {
        String::from_utf8_lossy(&bytes[start..end])
            .trim_end_matches(['\0', ' '])
            .to_owned()
    };
    let reference = u64::from(u32::from_le_bytes(
        bytes[338..342].try_into().expect("four bytes"),
    )) | (u64::from(u32::from_le_bytes(
        bytes[342..346].try_into().expect("four bytes"),
    )) << 32);
    Ok(vec![
        json!({"key":"description","value":text(0,256)}),
        json!({"key":"originator","value":text(256,288)}),
        json!({"key":"originator_reference","value":text(288,320)}),
        json!({"key":"origination_date","value":text(320,330)}),
        json!({"key":"origination_time","value":text(330,338)}),
        json!({"key":"time_reference_samples","value":reference}),
        json!({"key":"version","value":u16::from_le_bytes(bytes[346..348].try_into().expect("two bytes"))}),
        json!({"key":"coding_history_bytes","value":chunk.size.saturating_sub(FIXED as u32)}),
    ])
}

fn charge_metadata(bytes: u64, budget: &mut u64) -> Result<()> {
    *budget = budget
        .checked_add(bytes)
        .filter(|total| *total <= MAX_METADATA_BYTES)
        .ok_or_else(|| Error::new(ErrorKind::Limit, "WAV metadata inspection budget exceeded"))?;
    Ok(())
}

fn append_limited(
    target: &mut Vec<Value>,
    values: Vec<Value>,
    warnings: &mut Vec<String>,
    label: &str,
) {
    let remaining = MAX_FIELDS.saturating_sub(target.len());
    let truncated = values.len() > remaining;
    target.extend(values.into_iter().take(remaining));
    if truncated {
        warnings.push(format!(
            "{label} field limit reached; later values may be omitted"
        ));
    }
}

fn copy_exact(
    source: &mut File,
    destination: &mut File,
    mut remaining: u64,
    job: &Job,
) -> Result<()> {
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        job.check()?;
        let buffer_len = u64::try_from(buffer.len()).expect("buffer length fits u64");
        let count = usize::try_from(remaining.min(buffer_len)).expect("bounded buffer");
        source.read_exact(&mut buffer[..count])?;
        destination.write_all(&buffer[..count])?;
        remaining -= u64::try_from(count).expect("copied byte count fits u64");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn chunk(id: &[u8; 4], bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(id);
        out.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
        out.extend_from_slice(bytes);
        if bytes.len() & 1 != 0 {
            out.push(0);
        }
        out
    }
    fn wav(chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = b"WAVE".to_vec();
        for part in chunks {
            body.extend_from_slice(part);
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&body);
        out
    }
    fn info_chunk() -> Vec<u8> {
        let mut info = b"INFO".to_vec();
        info.extend(chunk(b"INAM", b"Field recording\0"));
        chunk(b"LIST", &info)
    }
    fn format_chunk() -> Vec<u8> {
        chunk(
            b"fmt ",
            &[1, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x80, 0x3e, 0, 0, 2, 0, 16, 0],
        )
    }
    fn data_chunk() -> Vec<u8> {
        chunk(b"data", &[1, 2, 3, 4])
    }
    fn job() -> Job {
        Job::new()
    }

    #[test]
    fn inspects_wave_info_without_reading_audio_payload() {
        let d = tempdir().unwrap();
        let p = d.path().join("input.wav");
        fs::write(&p, wav(&[format_chunk(), info_chunk(), data_chunk()])).unwrap();
        let report = process(&p, None, &job()).unwrap();
        assert_eq!(report["info_fields"][0]["id"], "INAM");
        assert_eq!(report["info_fields"][0]["value"], "Field recording");
        assert_eq!(report["removable"]["list_info_chunks"], 1);
    }

    #[test]
    fn strips_info_copy_on_write_and_preserves_audio_chunks() {
        let d = tempdir().unwrap();
        let p = d.path().join("input.wav");
        let out = d.path().join("clean.wav");
        let original = wav(&[format_chunk(), info_chunk(), data_chunk()]);
        fs::write(&p, &original).unwrap();
        process(&p, Some(&out), &job()).unwrap();
        assert_eq!(fs::read(&p).unwrap(), original);
        let cleaned = fs::read(&out).unwrap();
        assert_eq!(&cleaned[..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(cleaned[4..8].try_into().unwrap()) as usize + 8,
            cleaned.len()
        );
        assert!(!cleaned.windows(4).any(|window| window == b"LIST"));
        assert!(cleaned.windows(4).any(|window| window == b"data"));
    }

    #[test]
    fn inspects_and_removes_standard_broadcast_wave_fields() {
        let d = tempdir().unwrap();
        let input = d.path().join("broadcast.wav");
        let output = d.path().join("broadcast-clean.wav");
        let mut bext = vec![0; 602];
        bext[..12].copy_from_slice(b"Field report");
        bext[256..264].copy_from_slice(b"Station1");
        bext[338..342].copy_from_slice(&1234u32.to_le_bytes());
        let original = wav(&[format_chunk(), chunk(b"bext", &bext), data_chunk()]);
        fs::write(&input, &original).unwrap();

        let report = process(&input, None, &job()).unwrap();
        assert_eq!(report["broadcast_wave_fields"][0]["value"], "Field report");
        assert_eq!(report["broadcast_wave_fields"][5]["value"], 1234);
        process(&input, Some(&output), &job()).unwrap();
        assert!(!fs::read(output)
            .unwrap()
            .windows(4)
            .any(|window| window == b"bext"));
        assert_eq!(fs::read(&input).unwrap(), original);
    }

    #[test]
    fn refuses_malformed_lengths_and_existing_output() {
        let d = tempdir().unwrap();
        let p = d.path().join("input.wav");
        let mut bytes = wav(&[format_chunk(), data_chunk()]);
        bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
        fs::write(&p, bytes).unwrap();
        assert!(process(&p, None, &job()).is_err());
        fs::write(&p, wav(&[format_chunk(), data_chunk()])).unwrap();
        assert!(process(&p, Some(&p), &job()).is_err());
        let existing = d.path().join("existing.wav");
        fs::write(&existing, b"keep").unwrap();
        assert!(process(&p, Some(&existing), &job()).is_err());
        assert_eq!(fs::read(existing).unwrap(), b"keep");
    }
}
