//! Bounded inspection and copy-on-write removal of FLAC Vorbis comments and
//! embedded pictures. Stream audio frames and unrecognized metadata unchanged.

use localwright_core::{write_new, Error, ErrorKind, Job, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAX_BLOCKS: usize = 16_384;
const MAX_METADATA_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FIELDS: usize = 256;
const MAX_FIELD_BYTES: usize = 4096;

#[derive(Clone, Copy)]
struct Block {
    header: [u8; 4],
    start: u64,
    kind: u8,
    size: u32,
}

/// Inspect Vorbis comments or strip comments and pictures into a new FLAC.
/// The encoded audio frame tail is copied byte-for-byte.
pub fn process(input: &Path, output: Option<&Path>, job: &Job) -> Result<Value> {
    if output.is_some_and(|p| {
        !p.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
    }) {
        return Err(Error::input("Choose a .flac output"));
    }
    let before = fs::symlink_metadata(input)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(Error::input("Expected a regular non-symlink FLAC file"));
    }
    let identity_before = path_identity(input);
    let mut source = File::open(input)?;
    let opened = source.metadata()?;
    if opened.len() != before.len() || opened.modified().ok() != before.modified().ok() {
        return Err(Error::input("FLAC changed while it was being opened"));
    }
    if identity_before.is_some() && path_identity(input) != identity_before {
        return Err(Error::input("FLAC path changed while it was being opened"));
    }
    let (blocks, audio_start) = parse_blocks(&mut source, opened.len(), job)?;
    let mut comments = Vec::new();
    let mut comment_blocks = 0usize;
    let mut picture_blocks = 0usize;
    let mut metadata_bytes = 0u64;
    let mut warnings: Vec<String> = Vec::new();
    for block in &blocks {
        job.check()?;
        if block.kind == 4 {
            comment_blocks += 1;
            if output.is_none() {
                if u64::from(block.size) > MAX_METADATA_BYTES.saturating_sub(metadata_bytes) {
                    warnings.push("Vorbis comments exceed the inspection byte limit".into());
                } else {
                    metadata_bytes += u64::from(block.size);
                    let mut bytes = vec![0; block.size as usize];
                    source.seek(SeekFrom::Start(block.start))?;
                    source.read_exact(&mut bytes)?;
                    let (vendor, fields, limited) = parse_comments(&bytes)?;
                    if append_limited(&mut comments, fields) {
                        warnings.push("Total FLAC comment result limit reached".into());
                    }
                    if !vendor.is_empty() {
                        if append_limited(
                            &mut comments,
                            vec![json!({"key":"VENDOR","value":vendor})],
                        ) {
                            warnings.push("Total FLAC comment result limit reached".into());
                        }
                    }
                    if limited {
                        warnings.push("Vorbis comment field or value limit reached".into());
                    }
                }
            }
        } else if block.kind == 6 {
            picture_blocks += 1;
        }
    }
    let path_after = fs::symlink_metadata(input)?;
    let opened_after = source.metadata()?;
    if path_after.file_type().is_symlink()
        || path_after.len() != before.len()
        || path_after.modified().ok() != before.modified().ok()
        || opened_after.len() != opened.len()
        || opened_after.modified().ok() != opened.modified().ok()
        || (identity_before.is_some() && path_identity(input) != identity_before)
    {
        return Err(Error::input("FLAC changed during metadata inspection"));
    }
    let mut removed = json!({"vorbis_comment_blocks":0,"picture_blocks":0});
    let mut output_bytes = None;
    if let Some(output) = output {
        let kept: Vec<_> = blocks
            .iter()
            .filter(|b| b.kind != 4 && b.kind != 6)
            .collect();
        if kept.first().is_none_or(|b| b.kind != 0) {
            return Err(Error::input(
                "FLAC stream does not retain required STREAMINFO",
            ));
        }
        let mut destination = None;
        write_new(output, |target| {
            target.write_all(b"fLaC")?;
            for (index, block) in kept.iter().enumerate() {
                job.check()?;
                let mut header = block.header;
                header[0] = (header[0] & 0x7f) | u8::from(index + 1 == kept.len()) << 7;
                target.write_all(&header)?;
                source.seek(SeekFrom::Start(block.start))?;
                copy_exact(&mut source, target, u64::from(block.size), job)?;
            }
            source.seek(SeekFrom::Start(audio_start))?;
            copy_exact(&mut source, target, opened.len() - audio_start, job)?;
            let current = source.metadata()?;
            let path_current = fs::symlink_metadata(input)?;
            if path_current.file_type().is_symlink()
                || current.len() != opened.len()
                || current.modified().ok() != opened.modified().ok()
                || path_current.len() != before.len()
                || path_current.modified().ok() != before.modified().ok()
                || (identity_before.is_some() && path_identity(input) != identity_before)
            {
                return Err(Error::input(
                    "FLAC changed while its sanitized copy was being written",
                ));
            }
            destination = Some(target.metadata()?.len());
            Ok(())
        })?;
        removed = json!({"vorbis_comment_blocks":comment_blocks,"picture_blocks":picture_blocks});
        output_bytes = destination;
    }
    let unrecognized: Vec<u8> = blocks
        .iter()
        .filter(|b| b.kind > 6 && b.kind < 127)
        .map(|b| b.kind)
        .collect();
    Ok(json!({
        "schema_version":1,
        "format":"FLAC",
        "metadata_blocks":blocks.len(),
        "vorbis_comment_blocks":comment_blocks,
        "picture_blocks":picture_blocks,
        "unrecognized_block_types":unrecognized,
        "comments":comments,
        "removed":removed,
        "output_bytes":output_bytes,
        "warnings":warnings,
        "inspection_limits":{"blocks":MAX_BLOCKS,"metadata_bytes":MAX_METADATA_BYTES,"fields":MAX_FIELDS,"field_bytes":MAX_FIELD_BYTES},
        "limitations":["Only Vorbis comments and FLAC picture block counts are interpreted. Application blocks and other metadata are retained and not inspected.","Selective metadata removal does not remove filesystem attributes or information embedded in audio frames and is not a guarantee of anonymity."]
    }))
}

fn parse_blocks(file: &mut File, total: u64, job: &Job) -> Result<(Vec<Block>, u64)> {
    if total < 8 {
        return Err(Error::input("Truncated FLAC stream"));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut marker = [0; 4];
    file.read_exact(&mut marker)?;
    if &marker != b"fLaC" {
        return Err(Error::input("Expected FLAC stream marker"));
    }
    let mut blocks = Vec::new();
    let mut cursor = 4u64;
    let mut metadata_bytes = 0u64;
    let mut saw_last = false;
    while !saw_last {
        job.check()?;
        if blocks.len() >= MAX_BLOCKS || cursor.checked_add(4).is_none_or(|end| end > total) {
            return Err(Error::new(
                ErrorKind::Limit,
                "FLAC metadata block limit exceeded or truncated",
            ));
        }
        file.seek(SeekFrom::Start(cursor))?;
        let mut header = [0; 4];
        file.read_exact(&mut header)?;
        let kind = header[0] & 0x7f;
        let size = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        let start = cursor + 4;
        let end = start
            .checked_add(u64::from(size))
            .ok_or_else(|| Error::input("FLAC metadata size overflow"))?;
        if end > total
            || (blocks.is_empty() && kind != 0)
            || kind == 127
            || (kind == 0 && !blocks.is_empty())
        {
            return Err(Error::input(
                "Invalid FLAC metadata block extent or missing STREAMINFO",
            ));
        }
        metadata_bytes = metadata_bytes
            .checked_add(u64::from(size))
            .ok_or_else(|| Error::input("FLAC metadata size overflow"))?;
        if metadata_bytes > MAX_METADATA_BYTES.saturating_mul(64) {
            return Err(Error::new(
                ErrorKind::Limit,
                "FLAC total metadata budget exceeded",
            ));
        }
        saw_last = header[0] & 0x80 != 0;
        blocks.push(Block {
            header,
            start,
            kind,
            size,
        });
        cursor = end;
    }
    if blocks.first().is_none_or(|b| b.size != 34) {
        return Err(Error::input("Invalid FLAC STREAMINFO length"));
    }
    if cursor >= total {
        return Err(Error::input("FLAC stream has no audio-frame data"));
    }
    Ok((blocks, cursor))
}

fn parse_comments(bytes: &[u8]) -> Result<(String, Vec<Value>, bool)> {
    let mut cursor = 0usize;
    let mut limited = false;
    let vendor = read_vorbis_string(bytes, &mut cursor)?;
    let vendor = truncate_field(&vendor, &mut limited).to_owned();
    let count = read_u32(bytes, &mut cursor)? as usize;
    if count > 65_536 {
        return Err(Error::new(
            ErrorKind::Limit,
            "Vorbis comment count exceeds limit",
        ));
    }
    let mut fields = Vec::new();
    limited |= count > MAX_FIELDS;
    for _ in 0..count {
        let field = read_vorbis_string(bytes, &mut cursor)?;
        if fields.len() < MAX_FIELDS {
            let split = field.find('=');
            let (key, value) =
                split.map_or(("", field.as_str()), |i| (&field[..i], &field[i + 1..]));
            let key = truncate_field(key, &mut limited);
            let value = truncate_field(value, &mut limited);
            fields.push(json!({"key":key,"value":value}));
        }
    }
    if cursor != bytes.len() {
        return Err(Error::input("Trailing bytes in Vorbis comment block"));
    }
    Ok((vendor, fields, limited))
}

fn truncate_field<'a>(value: &'a str, limited: &mut bool) -> &'a str {
    if value.len() <= MAX_FIELD_BYTES {
        value
    } else {
        *limited = true;
        let mut end = MAX_FIELD_BYTES;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        &value[..end]
    }
}

fn read_vorbis_string(bytes: &[u8], cursor: &mut usize) -> Result<String> {
    let len = read_u32(bytes, cursor)? as usize;
    let end = cursor
        .checked_add(len)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| Error::input("Truncated Vorbis comment string"))?;
    let text = std::str::from_utf8(&bytes[*cursor..end])
        .map_err(|_| Error::input("Vorbis comment is not valid UTF-8"))?
        .to_owned();
    *cursor = end;
    Ok(text)
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32> {
    let end = cursor
        .checked_add(4)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| Error::input("Truncated Vorbis comment length"))?;
    let value = u32::from_le_bytes(
        bytes[*cursor..end]
            .try_into()
            .map_err(|_| Error::input("Invalid Vorbis length"))?,
    );
    *cursor = end;
    Ok(value)
}

fn append_limited(target: &mut Vec<Value>, values: Vec<Value>) -> bool {
    let omitted = values.len() > MAX_FIELDS.saturating_sub(target.len());
    target.extend(
        values
            .into_iter()
            .take(MAX_FIELDS.saturating_sub(target.len())),
    );
    omitted
}

fn copy_exact(source: &mut File, target: &mut File, mut bytes: u64, job: &Job) -> Result<()> {
    let mut buffer = [0u8; 64 * 1024];
    while bytes > 0 {
        job.check()?;
        let count = usize::try_from(bytes.min(buffer.len() as u64))
            .map_err(|_| Error::input("FLAC copy size overflow"))?;
        source.read_exact(&mut buffer[..count])?;
        target.write_all(&buffer[..count])?;
        bytes -= count as u64;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    fn flac(with_comment: bool) -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend([0, 0, 0, 34]);
        bytes.extend([0u8; 34]);
        let mut blocks = Vec::new();
        if with_comment {
            let mut comment = Vec::new();
            let vendor = b"fixture";
            comment.extend((vendor.len() as u32).to_le_bytes());
            comment.extend(vendor);
            comment.extend(1u32.to_le_bytes());
            let field = b"TITLE=Field study";
            comment.extend((field.len() as u32).to_le_bytes());
            comment.extend(field);
            blocks.push((4u8, comment));
        }
        blocks.push((6u8, b"picture-fixture".to_vec()));
        // Preserve an unknown application block when sanitizing.
        blocks.push((2u8, b"APP".to_vec()));
        for (index, (kind, payload)) in blocks.iter().enumerate() {
            bytes.push(*kind | (u8::from(index + 1 == blocks.len()) << 7));
            let len = payload.len() as u32;
            bytes.extend(len.to_be_bytes()[1..].iter());
            bytes.extend(payload);
        }
        bytes.extend(b"AUDIOFRAMES");
        bytes
    }

    #[test]
    fn inspects_comments_and_sanitizes_copy_without_changing_audio_or_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.flac");
        let output = dir.path().join("clean.flac");
        let original = flac(true);
        fs::write(&source, &original).unwrap();
        let report = process(&source, None, &Job::new()).unwrap();
        assert_eq!(report["comments"][0]["key"], "TITLE");
        assert_eq!(report["comments"][0]["value"], "Field study");
        process(&source, Some(&output), &Job::new()).unwrap();
        assert_eq!(fs::read(&source).unwrap(), original);
        let cleaned = fs::read(&output).unwrap();
        assert!(cleaned.ends_with(b"AUDIOFRAMES"));
        assert!(cleaned.windows(3).any(|w| w == b"APP"));
        assert!(!cleaned.windows(7).any(|w| w == b"picture"));
        assert!(!cleaned.windows(7).any(|w| w == b"TITLE=F"));
        assert!(process(&source, Some(&output), &Job::new()).is_err());
    }

    #[test]
    fn rejects_truncated_lengths_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.flac");
        fs::write(&path, b"fLaC\x80\xff\xff\xff").unwrap();
        assert!(process(&path, None, &Job::new()).is_err());
        assert!(parse_comments(&[4, 0, 0, 0, b'x']).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = dir.path().join("link.flac");
            symlink(&path, &link).unwrap();
            assert!(process(&link, None, &Job::new()).is_err());
        }
    }
}
