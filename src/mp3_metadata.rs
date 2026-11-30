//! Bounded inspection and copy-on-write removal of leading ID3 and trailing
//! APE tags in MP3 files. This parser does not decode MPEG audio frames.

use localwright_core::{write_new, Error, ErrorKind, Job, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAX_TAG_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FRAMES: usize = 8192;
const MAX_TEXT_FRAMES: usize = 256;
const MAX_APE_ITEMS: usize = 8192;
const MAX_APE_TEXT_ITEMS: usize = 256;
const MAX_TEXT_BYTES: usize = 4096;
const COPY_BUFFER: usize = 64 * 1024;

struct Id3v2 {
    version: u8,
    flags: u8,
    size: u64,
    end: u64,
}

struct ApeV2 {
    version: u32,
    size: u32,
    items: usize,
    has_header: bool,
    start: u64,
    fields: Vec<Value>,
}

pub fn process(input: &Path, output: Option<&Path>, job: &Job) -> Result<Value> {
    if output.is_some_and(|path| {
        !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
    }) {
        return Err(Error::input("Choose an .mp3 output"));
    }
    let path_before = fs::symlink_metadata(input)?;
    if !path_before.is_file() || path_before.file_type().is_symlink() {
        return Err(Error::input("Expected a regular non-symlink MP3 file"));
    }
    let path_id = path_identity(input);
    let mut source = File::open(input)?;
    let opened = source.metadata()?;
    if opened.len() != path_before.len()
        || opened.modified().ok() != path_before.modified().ok()
        || (path_id.is_some() && path_identity(input) != path_id)
    {
        return Err(Error::input("MP3 changed while it was being opened"));
    }
    let size = opened.len();
    let tag = parse_header(&mut source, size, job)?;
    let id3v1 = parse_id3v1(&mut source, size, job)?;
    let trailing_tag_start = if id3v1.is_some() { size - 128 } else { size };
    let ape = parse_apev2(&mut source, trailing_tag_start, job)?;
    let id3v2_fields = match tag.as_ref() {
        Some(tag) => parse_text_frames(&mut source, tag, job)?,
        None => Vec::new(),
    };
    let first_audio = tag.as_ref().map_or(0, |tag| tag.end);
    let audio_end = ape.as_ref().map_or(trailing_tag_start, |tag| tag.start);
    if first_audio > audio_end {
        return Err(Error::input("MP3 tags overlap or exceed the file"));
    }
    validate_audio_header(&mut source, first_audio, audio_end, job)?;
    let path_after = fs::symlink_metadata(input)?;
    let opened_after = source.metadata()?;
    if path_after.file_type().is_symlink()
        || path_after.len() != path_before.len()
        || path_after.modified().ok() != path_before.modified().ok()
        || opened_after.len() != opened.len()
        || opened_after.modified().ok() != opened.modified().ok()
        || (path_id.is_some() && path_identity(input) != path_id)
    {
        return Err(Error::input("MP3 changed during metadata inspection"));
    }

    let mut output_bytes = None;
    if let Some(output) = output {
        let mut output_size = 0u64;
        write_new(output, |target| {
            let mut buffer = [0u8; COPY_BUFFER];
            source.seek(SeekFrom::Start(first_audio))?;
            let mut remaining = audio_end - first_audio;
            while remaining > 0 {
                job.check()?;
                let count = usize::try_from(remaining.min(buffer.len() as u64))
                    .map_err(|_| Error::input("MP3 copy size overflow"))?;
                source.read_exact(&mut buffer[..count])?;
                target.write_all(&buffer[..count])?;
                remaining -= count as u64;
                output_size = output_size.saturating_add(count as u64);
            }
            let current = source.metadata()?;
            let path_current = fs::symlink_metadata(input)?;
            if path_current.file_type().is_symlink()
                || current.len() != opened.len()
                || current.modified().ok() != opened.modified().ok()
                || path_current.len() != path_before.len()
                || path_current.modified().ok() != path_before.modified().ok()
                || (path_id.is_some() && path_identity(input) != path_id)
            {
                return Err(Error::input(
                    "MP3 changed while its sanitized copy was being written",
                ));
            }
            Ok(())
        })?;
        output_bytes = Some(output_size);
    }
    let mut warnings = Vec::new();
    if tag
        .as_ref()
        .is_some_and(|tag| !frame_parsing_supported(tag))
    {
        warnings.push("This ID3v2 version or flags combination is safely bounded but its frames were not decoded".to_owned());
    }
    Ok(json!({
        "schema_version":1,
        "format":"MP3",
        "id3v2":tag.as_ref().map(|tag| json!({"version":tag.version,"flags":tag.flags,"tag_bytes":tag.end,"text_frames":id3v2_fields.len()})),
        "id3v2_text":id3v2_fields,
        "id3v1":id3v1,
        "apev2":ape.as_ref().map(|tag| json!({"version":tag.version,"tag_bytes":tag.size,"items":tag.items,"header":tag.has_header,"fields":tag.fields})),
        "removed":{"id3v2":output.is_some() && tag.is_some(),"id3v1":output.is_some() && id3v1.is_some(),"apev2":output.is_some() && ape.is_some()},
        "output_audio_bytes":output_bytes,
        "warnings":warnings,
        "limits":{"tag_bytes":MAX_TAG_BYTES,"frames":MAX_FRAMES,"text_frames":MAX_TEXT_FRAMES,"text_bytes":MAX_TEXT_BYTES},
        "limitations":["Only a leading ID3v2 tag, a trailing APEv2 tag and a trailing ID3v1 tag are detected or removed. Nonstandard tag locations and other metadata may remain.","Text frames are decoded only for uncompressed ID3v2.3/v2.4 tags without extended-header or unsynchronization flags; other tags are removed when their bounds are valid but not interpreted.","APEv2 text items are decoded as UTF-8; binary and external items are reported by key and type only.","MPEG audio frames are copied, not decoded or fully validated. Metadata cleanup does not remove filesystem attributes or information encoded in audio and is not a guarantee of anonymity."]
    }))
}

/// Parse a trailing APEv2 tag immediately before an optional ID3v1 tag.
/// APEv2's size includes its footer but excludes its optional 32-byte header.
fn parse_apev2(file: &mut File, end: u64, job: &Job) -> Result<Option<ApeV2>> {
    if end < 32 {
        return Ok(None);
    }
    job.check()?;
    let footer = end - 32;
    file.seek(SeekFrom::Start(footer))?;
    let mut bytes = [0u8; 32];
    file.read_exact(&mut bytes)?;
    if &bytes[..8] != b"APETAGEX" {
        return Ok(None);
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let size = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let count = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    let flags = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
    if version != 2000
        || bytes[24..].iter().any(|byte| *byte != 0)
        || flags & !0xe000_0000 != 0
        || flags & 0x4000_0000 == 0
        || flags & 0x2000_0000 != 0
    {
        return Err(Error::input("Malformed or unsupported APEv2 footer"));
    }
    if size < 32 || u64::from(size) > MAX_TAG_BYTES {
        return Err(Error::new(
            ErrorKind::Limit,
            "APEv2 tag is outside the supported size limits",
        ));
    }
    let items_start = footer
        .checked_add(32)
        .and_then(|value| value.checked_sub(u64::from(size)))
        .ok_or_else(|| Error::input("APEv2 tag length exceeds the file"))?;
    let has_header = flags & 0x8000_0000 != 0;
    let tag_start = if has_header {
        items_start
            .checked_sub(32)
            .ok_or_else(|| Error::input("APEv2 header is missing"))?
    } else {
        items_start
    };
    if has_header {
        file.seek(SeekFrom::Start(tag_start))?;
        let mut header = [0u8; 32];
        file.read_exact(&mut header)?;
        if &header[..8] != b"APETAGEX"
            || header[8..20] != bytes[8..20]
            || u32::from_le_bytes(header[20..24].try_into().unwrap())
                != ((flags & !0x4000_0000) | 0x2000_0000)
            || header[24..].iter().any(|byte| *byte != 0)
        {
            return Err(Error::input("APEv2 header does not match its footer"));
        }
    }
    if count as usize > MAX_APE_ITEMS {
        return Err(Error::new(
            ErrorKind::Limit,
            "APEv2 item count exceeds the supported limit",
        ));
    }
    let items_end = footer;
    let mut cursor = items_start;
    let mut fields = Vec::new();
    for _ in 0..count {
        job.check()?;
        if items_end.saturating_sub(cursor) < 9 {
            return Err(Error::input("Truncated APEv2 item"));
        }
        let mut item_header = [0u8; 8];
        file.seek(SeekFrom::Start(cursor))?;
        file.read_exact(&mut item_header)?;
        let value_len = u32::from_le_bytes(item_header[..4].try_into().unwrap()) as u64;
        let item_flags = u32::from_le_bytes(item_header[4..].try_into().unwrap());
        if item_flags & !0x7 != 0 {
            return Err(Error::input("APEv2 item contains reserved flag bits"));
        }
        let key_start = cursor + 8;
        let key_limit = items_end.min(key_start.saturating_add(256));
        let mut key = Vec::new();
        let mut position = key_start;
        let mut terminator_found = false;
        while position < key_limit {
            let mut byte = [0u8; 1];
            file.seek(SeekFrom::Start(position))?;
            file.read_exact(&mut byte)?;
            position += 1;
            if byte[0] == 0 {
                terminator_found = true;
                break;
            }
            if !(0x20..=0x7e).contains(&byte[0]) || byte[0] == b'=' {
                return Err(Error::input("APEv2 item key is malformed"));
            }
            key.push(byte[0]);
        }
        if !terminator_found || key.len() < 2 {
            return Err(Error::input("APEv2 item key is missing or too long"));
        }
        let value_start = position;
        let value_end = value_start
            .checked_add(value_len)
            .filter(|end| *end <= items_end)
            .ok_or_else(|| Error::input("APEv2 item exceeds its tag"))?;
        let key = String::from_utf8(key).map_err(|_| Error::input("APEv2 key is not ASCII"))?;
        if ["ID3", "TAG", "OGGS", "MP+"]
            .iter()
            .any(|reserved| key.eq_ignore_ascii_case(reserved))
        {
            return Err(Error::input("APEv2 item uses a reserved key"));
        }
        let value_type = (item_flags >> 1) & 0x3;
        if value_type == 3 {
            return Err(Error::input("APEv2 item uses a reserved value type"));
        }
        if value_type == 0 && fields.len() < MAX_APE_TEXT_ITEMS {
            let amount = usize::try_from(value_len.min(MAX_TEXT_BYTES as u64))
                .map_err(|_| Error::input("APEv2 text length overflow"))?;
            let mut value = vec![0u8; amount];
            file.seek(SeekFrom::Start(value_start))?;
            file.read_exact(&mut value)?;
            let text = match std::str::from_utf8(&value) {
                Ok(text) => text,
                Err(error) if value_len > amount as u64 && error.error_len().is_none() => {
                    std::str::from_utf8(&value[..error.valid_up_to()])
                        .map_err(|_| Error::input("APEv2 text item is not valid UTF-8"))?
                }
                Err(_) => return Err(Error::input("APEv2 text item is not valid UTF-8")),
            };
            fields.push(
                json!({"key":key,"type":"text","value":text,"truncated":value_len > amount as u64}),
            );
        } else if fields.len() < MAX_APE_TEXT_ITEMS {
            fields.push(
                json!({"key":key,"type":if value_type == 1 { "binary" } else { "external" }}),
            );
        }
        cursor = value_end;
    }
    if cursor != items_end {
        return Err(Error::input("APEv2 item count does not match tag contents"));
    }
    Ok(Some(ApeV2 {
        version,
        size,
        items: count as usize,
        has_header,
        start: tag_start,
        fields,
    }))
}

fn parse_header(file: &mut File, total: u64, job: &Job) -> Result<Option<Id3v2>> {
    if total < 10 {
        return Ok(None);
    }
    job.check()?;
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; 10];
    file.read_exact(&mut header)?;
    if &header[..3] != b"ID3" {
        return Ok(None);
    }
    let version = header[3];
    let revision = header[4];
    let flags = header[5];
    if !(2..=4).contains(&version) || revision == 0xff {
        return Err(Error::input("Unsupported or malformed ID3v2 header"));
    }
    let size = synchsafe(&header[6..10])? as u64;
    if size > MAX_TAG_BYTES {
        return Err(Error::new(
            ErrorKind::Limit,
            "ID3v2 tag exceeds the 32 MiB limit",
        ));
    }
    let allowed_flags = match version {
        2 => 0xc0,
        3 => 0xe0,
        4 => 0xf0,
        _ => 0,
    };
    if flags & !allowed_flags != 0 {
        return Err(Error::input("ID3v2 header contains reserved flag bits"));
    }
    let footer = u64::from(version == 4 && flags & 0x10 != 0) * 10;
    let end = 10u64
        .checked_add(size)
        .and_then(|value| value.checked_add(footer))
        .ok_or_else(|| Error::input("ID3v2 tag length overflow"))?;
    if end > total {
        return Err(Error::input("ID3v2 tag exceeds the MP3 file"));
    }
    if footer > 0 {
        file.seek(SeekFrom::Start(10 + size))?;
        let mut bytes = [0u8; 10];
        file.read_exact(&mut bytes)?;
        if &bytes[..3] != b"3DI" || bytes[3] != version || bytes[5..10] != header[5..10] {
            return Err(Error::input("Invalid ID3v2.4 footer"));
        }
    }
    Ok(Some(Id3v2 {
        version,
        flags,
        size,
        end,
    }))
}

fn parse_text_frames(file: &mut File, tag: &Id3v2, job: &Job) -> Result<Vec<Value>> {
    if !frame_parsing_supported(tag) || tag.version == 2 {
        return Ok(Vec::new());
    }
    let mut cursor = 10u64;
    let content_end = 10 + tag.size;
    let mut fields = Vec::new();
    let mut frames = 0usize;
    while cursor < content_end {
        job.check()?;
        if content_end - cursor < 10 {
            let mut padding = vec![0u8; (content_end - cursor) as usize];
            file.seek(SeekFrom::Start(cursor))?;
            file.read_exact(&mut padding)?;
            if padding.iter().any(|byte| *byte != 0) {
                return Err(Error::input("Truncated or malformed ID3v2 frame header"));
            }
            break;
        }
        let mut frame = [0u8; 10];
        file.seek(SeekFrom::Start(cursor))?;
        file.read_exact(&mut frame)?;
        if frame[..4].iter().all(|byte| *byte == 0) {
            break;
        }
        if !frame[..4]
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            return Err(Error::input("Invalid ID3v2 frame identifier"));
        }
        frames += 1;
        if frames > MAX_FRAMES {
            return Err(Error::new(
                ErrorKind::Limit,
                "ID3v2 frame count exceeds limit",
            ));
        }
        let frame_size = if tag.version == 3 {
            u32::from_be_bytes(
                frame[4..8]
                    .try_into()
                    .map_err(|_| Error::input("Invalid frame size"))?,
            ) as u64
        } else {
            synchsafe(&frame[4..8])? as u64
        };
        let start = cursor + 10;
        let end = start
            .checked_add(frame_size)
            .filter(|end| *end <= content_end)
            .ok_or_else(|| Error::input("ID3v2 frame exceeds its tag"))?;
        let frame_id = std::str::from_utf8(&frame[..4])
            .map_err(|_| Error::input("Invalid frame identifier"))?;
        let unsupported_format_flags = if tag.version == 3 {
            frame[9] & 0xe0 != 0
        } else {
            frame[9] & 0x4f != 0
        };
        if frame_id.starts_with('T')
            && !unsupported_format_flags
            && frame_size > 0
            && fields.len() < MAX_TEXT_FRAMES
        {
            let available = usize::try_from(frame_size)
                .map_err(|_| Error::input("Text frame size overflow"))?;
            let mut payload = vec![0u8; available];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut payload)?;
            if let Some(text) = decode_text(&payload)? {
                fields.push(json!({"frame":frame_id,"value":text}));
            }
        }
        cursor = end;
    }
    Ok(fields)
}

fn frame_parsing_supported(tag: &Id3v2) -> bool {
    tag.version >= 3 && tag.flags & 0xc0 == 0
}

fn synchsafe(bytes: &[u8]) -> Result<u32> {
    if bytes.len() != 4 || bytes.iter().any(|byte| byte & 0x80 != 0) {
        return Err(Error::input("Invalid ID3v2 synchsafe integer"));
    }
    Ok((u32::from(bytes[0]) << 21)
        | (u32::from(bytes[1]) << 14)
        | (u32::from(bytes[2]) << 7)
        | u32::from(bytes[3]))
}

fn decode_text(bytes: &[u8]) -> Result<Option<String>> {
    let Some((&encoding, content)) = bytes.split_first() else {
        return Ok(None);
    };
    let decoded = match encoding {
        0 => content
            .iter()
            .map(|byte| char::from(*byte))
            .collect::<String>(),
        3 => std::str::from_utf8(content)
            .map_err(|_| Error::input("ID3v2 text frame is not valid UTF-8"))?
            .to_owned(),
        1 | 2 => {
            let bytes = if encoding == 1
                && (content.starts_with(&[0xff, 0xfe]) || content.starts_with(&[0xfe, 0xff]))
            {
                &content[2..]
            } else if encoding == 1 {
                return Err(Error::input(
                    "ID3 UTF-16 text frame has no byte-order marker",
                ));
            } else {
                content
            };
            if bytes.len() % 2 != 0 {
                return Err(Error::input("ID3 UTF-16 text frame has an odd byte length"));
            }
            let little_endian = encoding == 1 && content.starts_with(&[0xff, 0xfe]);
            let words = bytes.chunks_exact(2).map(|pair| {
                if little_endian {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            });
            std::char::decode_utf16(words)
                .map(|item| item.map_err(|_| Error::input("Invalid ID3 UTF-16 text")))
                .collect::<Result<String>>()?
        }
        _ => return Ok(None),
    };
    let value = decoded.trim_matches('\0');
    let value = truncate_utf8(value, MAX_TEXT_BYTES);
    Ok(Some(value.to_owned()))
}

fn truncate_utf8(value: &str, limit: usize) -> &str {
    if value.len() <= limit {
        value
    } else {
        let mut end = limit;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        &value[..end]
    }
}

fn parse_id3v1(file: &mut File, size: u64, job: &Job) -> Result<Option<Value>> {
    if size < 128 {
        return Ok(None);
    }
    job.check()?;
    file.seek(SeekFrom::Start(size - 128))?;
    let mut tag = [0u8; 128];
    file.read_exact(&mut tag)?;
    if &tag[..3] != b"TAG" {
        return Ok(None);
    }
    let decode = |bytes: &[u8]| -> String {
        let end = bytes
            .iter()
            .rposition(|byte| *byte != 0 && *byte != b' ')
            .map_or(0, |index| index + 1);
        bytes[..end].iter().map(|byte| char::from(*byte)).collect()
    };
    let track = if tag[125] == 0 && tag[126] != 0 {
        Some(tag[126])
    } else {
        None
    };
    Ok(Some(json!({
        "title":decode(&tag[3..33]),
        "artist":decode(&tag[33..63]),
        "album":decode(&tag[63..93]),
        "year":decode(&tag[93..97]),
        "comment":decode(&tag[97..125]),
        "track":track,
        "genre_code":tag[127]
    })))
}

fn validate_audio_header(file: &mut File, start: u64, end: u64, job: &Job) -> Result<()> {
    job.check()?;
    if end.saturating_sub(start) < 4 {
        return Err(Error::input(
            "MP3 file has no complete MPEG audio frame header",
        ));
    }
    file.seek(SeekFrom::Start(start))?;
    let mut header = [0u8; 4];
    file.read_exact(&mut header)?;
    let version = (header[1] >> 3) & 0x03;
    let layer = (header[1] >> 1) & 0x03;
    let bitrate = (header[2] >> 4) & 0x0f;
    let sample_rate = (header[2] >> 2) & 0x03;
    if header[0] != 0xff
        || header[1] & 0xe0 != 0xe0
        || version == 0x01
        || layer != 0x01
        || bitrate == 0x0f
        || sample_rate == 0x03
    {
        return Err(Error::input(
            "MP3 MPEG Layer III frame sync/header is invalid",
        ));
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

    fn frame(version: u8, id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        if version == 3 {
            bytes.extend((payload.len() as u32).to_be_bytes());
        } else {
            let size = payload.len() as u32;
            bytes.extend([
                ((size >> 21) & 0x7f) as u8,
                ((size >> 14) & 0x7f) as u8,
                ((size >> 7) & 0x7f) as u8,
                (size & 0x7f) as u8,
            ]);
        }
        bytes.extend([0, 0]);
        bytes.extend(payload);
        bytes
    }

    fn sync_size(size: u32) -> [u8; 4] {
        [
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]
    }

    fn fixture() -> Vec<u8> {
        let mut body = frame(4, b"TIT2", &[3, b'C', b'a', b'f', 0xc3, 0xa9]);
        body.extend(frame(4, b"TPE1", &[0, b'A', b'r', b't', b'i', b's', b't']));
        let size = sync_size(body.len() as u32);
        let mut file = b"ID3".to_vec();
        file.extend([4, 0, 0]);
        file.extend(size);
        file.extend(body);
        file.extend([0xff, 0xfb, 0x90, 0x64]);
        file.extend(b"MP3FRAMEBYTES");
        let mut v1 = [0u8; 128];
        v1[..3].copy_from_slice(b"TAG");
        v1[3..7].copy_from_slice(b"Song");
        v1[127] = 17;
        file.extend(v1);
        file
    }

    fn ape_item(key: &str, value: &[u8], flags: u32) -> Vec<u8> {
        let mut item = Vec::new();
        item.extend((value.len() as u32).to_le_bytes());
        item.extend(flags.to_le_bytes());
        item.extend(key.as_bytes());
        item.push(0);
        item.extend(value);
        item
    }

    fn append_ape(file: &mut Vec<u8>, items: &[u8], count: u32, with_header: bool) {
        let size = items.len() as u32 + 32;
        let flags = 0x4000_0000u32 | if with_header { 0x8000_0000 } else { 0 };
        let mut block = Vec::new();
        block.extend(b"APETAGEX");
        block.extend(2000u32.to_le_bytes());
        block.extend(size.to_le_bytes());
        block.extend(count.to_le_bytes());
        block.extend(flags.to_le_bytes());
        block.extend([0; 8]);
        if with_header {
            let mut header = block.clone();
            header[20..24].copy_from_slice(&((flags & !0x4000_0000) | 0x2000_0000).to_le_bytes());
            file.extend(header);
        }
        file.extend(items);
        file.extend(block);
    }

    #[test]
    fn reads_common_text_frames_and_id3v1_then_strips_copy_only() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp3");
        let output = dir.path().join("clean.mp3");
        let bytes = fixture();
        fs::write(&source, &bytes).unwrap();
        let report = process(&source, None, &Job::new()).unwrap();
        assert_eq!(report["id3v2_text"][0]["frame"], "TIT2");
        assert_eq!(report["id3v2_text"][0]["value"], "Café");
        assert_eq!(report["id3v1"]["title"], "Song");
        process(&source, Some(&output), &Job::new()).unwrap();
        assert_eq!(fs::read(&source).unwrap(), bytes);
        let cleaned = fs::read(&output).unwrap();
        assert_eq!(
            cleaned,
            [vec![0xff, 0xfb, 0x90, 0x64], b"MP3FRAMEBYTES".to_vec()].concat()
        );
        assert!(process(&source, Some(&output), &Job::new()).is_err());
    }

    #[test]
    fn rejects_invalid_syncsafe_sizes_and_tag_extent() {
        assert!(synchsafe(&[0, 0, 0x80, 0]).is_err());
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bad.mp3");
        fs::write(&source, b"ID3\x04\x00\x00\x7f\x7f\x7f\x7f").unwrap();
        assert!(process(&source, None, &Job::new()).is_err());
    }

    #[test]
    fn inspects_and_removes_trailing_apev2_without_changing_audio_or_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("ape.mp3");
        let output = dir.path().join("clean.mp3");
        let mut bytes = fixture();
        let id3v1 = bytes.split_off(bytes.len() - 128);
        let items = ape_item("Title", "Café".as_bytes(), 0);
        append_ape(&mut bytes, &items, 1, true);
        bytes.extend(id3v1);
        fs::write(&source, &bytes).unwrap();

        let report = process(&source, None, &Job::new()).unwrap();
        assert_eq!(report["apev2"]["version"], 2000);
        assert_eq!(report["apev2"]["items"], 1);
        assert_eq!(report["apev2"]["fields"][0]["key"], "Title");
        assert_eq!(report["apev2"]["fields"][0]["value"], "Café");
        process(&source, Some(&output), &Job::new()).unwrap();
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert_eq!(
            fs::read(&output).unwrap(),
            [vec![0xff, 0xfb, 0x90, 0x64], b"MP3FRAMEBYTES".to_vec()].concat()
        );
        assert!(process(&source, Some(&output), &Job::new()).is_err());

        let mut bytes = fixture();
        let id3v1 = bytes.split_off(bytes.len() - 128);
        append_ape(&mut bytes, &items, 1, false);
        bytes.extend(id3v1);
        fs::write(&source, &bytes).unwrap();
        let report = process(&source, None, &Job::new()).unwrap();
        assert_eq!(report["apev2"]["header"], false);
        assert_eq!(report["apev2"]["fields"][0]["value"], "Café");
    }

    #[test]
    fn rejects_malformed_apev2_item_counts_and_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bad-ape.mp3");
        let mut bytes = fixture();
        let id3v1 = bytes.split_off(bytes.len() - 128);
        append_ape(&mut bytes, &ape_item("Title", b"ok", 0), 2, false);
        bytes.extend(id3v1);
        fs::write(&source, &bytes).unwrap();
        assert!(process(&source, None, &Job::new()).is_err());

        let mut bytes = fixture();
        let id3v1 = bytes.split_off(bytes.len() - 128);
        append_ape(&mut bytes, &ape_item("Title", &[0xff], 0), 1, false);
        bytes.extend(id3v1);
        fs::write(&source, &bytes).unwrap();
        assert!(process(&source, None, &Job::new()).is_err());

        let mut bytes = fixture();
        let id3v1 = bytes.split_off(bytes.len() - 128);
        append_ape(&mut bytes, &ape_item("MP+", b"reserved", 0), 1, false);
        bytes.extend(id3v1);
        fs::write(&source, &bytes).unwrap();
        assert!(process(&source, None, &Job::new()).is_err());
    }
}
