use localwright_core::{read_bounded, write_new, Error, ErrorKind, Job, Result};
use serde_json::{json, Value};
use std::{fs, io::Write, path::Path};

const MAX_BYTES: u64 = 32 * 1024 * 1024;
const XMP_ID: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const PHOTOSHOP_ID: &[u8] = b"Photoshop 3.0\0";
const MAX_FIELDS: usize = 256;
const MAX_FIELD_BYTES: usize = 2048;

/// Inspect JPEG metadata-bearing APP segments, or remove the supported classes
/// into a new file. This deliberately does not decode image data.
pub fn process(input: &Path, output: Option<&Path>, job: &Job) -> Result<Value> {
    if output.is_some_and(|p| {
        !p.extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x.eq_ignore_ascii_case("jpg") || x.eq_ignore_ascii_case("jpeg"))
    }) {
        return Err(Error::input("Choose .jpg or .jpeg output"));
    }
    let before = fs::symlink_metadata(input)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(Error::input("Expected a regular non-symlink JPEG file"));
    }
    let bytes = read_bounded(input, MAX_BYTES)?;
    let segments = parse(&bytes, job)?;
    let mut exif = 0usize;
    let mut xmp = 0usize;
    let mut photoshop = 0usize;
    for segment in &segments {
        match segment.kind {
            Kind::Exif => exif += 1,
            Kind::Xmp => xmp += 1,
            Kind::Photoshop => photoshop += 1,
            Kind::Other => {}
            Kind::Tail => {}
        }
    }
    let removed = exif + xmp + photoshop;
    let mut xmp_fields = Vec::new();
    let mut iptc_fields = Vec::new();
    let mut metadata_warnings = Vec::new();
    let mut xmp_limit_reached = false;
    let mut iptc_limit_reached = false;
    if output.is_none() {
        for segment in &segments {
            job.check()?;
            let parsed = match segment.kind {
                Kind::Xmp => parse_xmp(
                    segment.payload.strip_prefix(XMP_ID).unwrap_or_default(),
                    job,
                ),
                Kind::Photoshop => parse_photoshop_iptc(segment.payload, job),
                _ => continue,
            };
            match parsed {
                Ok(mut fields) => match segment.kind {
                    Kind::Xmp => {
                        let parser_limit = fields.len() >= MAX_FIELDS;
                        let output_limit = append_bounded(&mut xmp_fields, &mut fields);
                        xmp_limit_reached |= parser_limit || output_limit;
                    }
                    Kind::Photoshop => {
                        let parser_limit = fields.len() >= MAX_FIELDS;
                        let output_limit = append_bounded(&mut iptc_fields, &mut fields);
                        iptc_limit_reached |= parser_limit || output_limit;
                    }
                    _ => unreachable!(),
                },
                Err(error) => metadata_warnings.push(error.message),
            }
        }
        if xmp_limit_reached {
            metadata_warnings
                .push("XMP property result limit reached; later values may be omitted".into());
        }
        if iptc_limit_reached {
            metadata_warnings
                .push("IPTC-IIM result limit reached; later values may be omitted".into());
        }
    }
    if let Some(output) = output {
        let after = fs::symlink_metadata(input)?;
        if after.len() != before.len() || after.modified()? != before.modified()? {
            return Err(Error::input("JPEG changed during metadata inspection"));
        }
        job.check()?;
        write_new(output, |file| {
            file.write_all(&bytes[..2])?;
            for s in &segments {
                job.check()?;
                if s.kind == Kind::Other || s.kind == Kind::Tail {
                    file.write_all(s.bytes)?;
                }
            }
            job.check()
        })?;
        Ok(
            json!({"schema_version":1,"removed":{"exif_app1":exif,"xmp_app1":xmp,"photoshop_iptc_app13":photoshop},"retained_app_segments":segments.iter().filter(|s| s.kind == Kind::Other).count()}),
        )
    } else {
        Ok(json!({
            "schema_version": 2,
            "segments": {
                "exif_app1": exif,
                "xmp_app1": xmp,
                "photoshop_iptc_app13": photoshop,
                "other_app_segments": segments.iter().filter(|s| s.kind == Kind::Other).count()
            },
            "xmp_fields": xmp_fields,
            "iptc_fields": iptc_fields,
            "metadata_warnings": metadata_warnings,
            "field_limit_reached": {"xmp": xmp_limit_reached, "iptc": iptc_limit_reached},
            "removable": removed,
            "limits": {"input_bytes": MAX_BYTES, "fields_per_kind": MAX_FIELDS, "field_bytes": MAX_FIELD_BYTES}
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Exif,
    Xmp,
    Photoshop,
    Other,
    Tail,
}
struct Segment<'a> {
    kind: Kind,
    bytes: &'a [u8],
    payload: &'a [u8],
}

fn parse<'a>(bytes: &'a [u8], job: &Job) -> Result<Vec<Segment<'a>>> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return Err(Error::input("Expected JPEG SOI signature"));
    }
    let mut pos = 2usize;
    let mut result = Vec::new();
    loop {
        job.check()?;
        if pos >= bytes.len() || bytes[pos] != 0xff {
            return Err(Error::input(
                "Malformed JPEG marker sequence before scan data",
            ));
        }
        let start = pos;
        while bytes.get(pos) == Some(&0xff) {
            pos += 1;
        }
        let marker = *bytes
            .get(pos)
            .ok_or_else(|| Error::input("Truncated JPEG marker"))?;
        pos += 1;
        if marker == 0x00 {
            return Err(Error::input(
                "Unexpected stuffed byte before JPEG scan data",
            ));
        }
        if marker == 0xda {
            // SOS: keep the scan header and all compressed data untouched.
            let len_bytes = bytes
                .get(pos..pos + 2)
                .ok_or_else(|| Error::input("Truncated JPEG scan header"))?;
            let length = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
            if length < 2
                || pos
                    .checked_add(length)
                    .filter(|end| *end <= bytes.len())
                    .is_none()
            {
                return Err(Error::input("Invalid JPEG scan header length"));
            }
            check_segment_limit(result.len())?;
            result.push(Segment {
                kind: Kind::Tail,
                bytes: &bytes[start..],
                payload: &[],
            });
            break;
        }
        if marker == 0xd9 {
            // EOI before scan is not a usable image for this operation.
            return Err(Error::input("JPEG has no scan data"));
        }
        // SOI, TEM and restart markers carry no length. A nested SOI is invalid.
        if marker == 0xd8 {
            return Err(Error::input("Unexpected nested JPEG SOI marker"));
        }
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            check_segment_limit(result.len())?;
            result.push(Segment {
                kind: Kind::Other,
                bytes: &bytes[start..pos],
                payload: &bytes[start..pos],
            });
            continue;
        }
        let len_bytes = bytes
            .get(pos..pos + 2)
            .ok_or_else(|| Error::input("Truncated JPEG segment length"))?;
        let length = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
        if length < 2 {
            return Err(Error::input("Invalid JPEG segment length"));
        }
        let end = pos
            .checked_add(length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| Error::input("Truncated JPEG segment"))?;
        let payload = &bytes[pos + 2..end];
        let kind = if marker == 0xe1 && payload.starts_with(b"Exif\0\0") {
            Kind::Exif
        } else if marker == 0xe1 && payload.starts_with(XMP_ID) {
            Kind::Xmp
        } else if marker == 0xed && payload.starts_with(b"Photoshop 3.0\0") {
            Kind::Photoshop
        } else {
            Kind::Other
        };
        check_segment_limit(result.len())?;
        result.push(Segment {
            kind,
            bytes: &bytes[start..end],
            payload,
        });
        pos = end;
    }
    Ok(result)
}

fn check_segment_limit(count: usize) -> Result<()> {
    if count >= 4096 {
        Err(Error::new(
            ErrorKind::Limit,
            "JPEG header segment limit exceeded",
        ))
    } else {
        Ok(())
    }
}

/// Read bounded XMP properties from the XML packet carried in a standard
/// JPEG APP1 segment. `roxmltree` handles XML syntax; this layer reports
/// element and attribute values without attempting to interpret every XMP
/// namespace or RDF datatype.
pub(crate) fn parse_xmp(packet: &[u8], job: &Job) -> Result<Vec<Value>> {
    if packet.is_empty() {
        return Ok(Vec::new());
    }
    let text = std::str::from_utf8(packet)
        .map_err(|_| Error::input("XMP packet is not valid UTF-8 XML"))?;
    let document = roxmltree::Document::parse(text)
        .map_err(|error| Error::input(format!("XMP XML is malformed: {error}")))?;
    let mut fields = Vec::new();
    for node in document.descendants().filter(|node| node.is_element()) {
        job.check()?;
        let tag = node.tag_name();
        let namespace = tag.namespace().unwrap_or_default();
        for attribute in node.attributes() {
            if fields.len() >= MAX_FIELDS {
                break;
            }
            let attribute_namespace = attribute.namespace().unwrap_or_default();
            let property = format!(
                "{}{}@{}{}",
                namespace,
                tag.name(),
                attribute_namespace,
                attribute.name()
            );
            fields.push(json!({
                "property": property,
                "value": bounded_value(attribute.value()),
                "source": "xmp"
            }));
        }
        if fields.len() < MAX_FIELDS {
            let value = node
                .children()
                .filter_map(|child| child.text())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !value.is_empty() {
                fields.push(json!({
                    "property": format!("{namespace}{}", tag.name()),
                    "value": bounded_value(&value),
                    "source": "xmp"
                }));
            }
        }
        if fields.len() >= MAX_FIELDS {
            break;
        }
    }
    Ok(fields)
}

/// Parse Photoshop Image Resource Blocks only far enough to locate IPTC-IIM
/// resource 0x0404, then decode bounded IIM datasets. Unknown resource blocks
/// are skipped, never rewritten by this reader.
fn parse_photoshop_iptc(payload: &[u8], job: &Job) -> Result<Vec<Value>> {
    let Some(mut cursor) = payload.strip_prefix(PHOTOSHOP_ID) else {
        return Ok(Vec::new());
    };
    let mut fields = Vec::new();
    let mut resources = 0usize;
    while !cursor.is_empty() {
        job.check()?;
        resources += 1;
        if resources > 4096 {
            return Err(Error::new(
                ErrorKind::Limit,
                "Photoshop resource count exceeded",
            ));
        }
        if cursor.len() < 4 || &cursor[..4] != b"8BIM" {
            return Err(Error::input("Malformed Photoshop image resource header"));
        }
        cursor = &cursor[4..];
        let resource_id = read_u16(cursor)?;
        cursor = &cursor[2..];
        let name_len = *cursor
            .first()
            .ok_or_else(|| Error::input("Truncated Photoshop resource name"))?
            as usize;
        cursor = cursor
            .get(1..)
            .ok_or_else(|| Error::input("Truncated Photoshop resource name"))?;
        // The Pascal name includes its length byte; that total is padded to even.
        let padded_name_len = (name_len + 1 + 1) & !1;
        cursor = cursor
            .get(padded_name_len.saturating_sub(1)..)
            .ok_or_else(|| Error::input("Truncated Photoshop resource name"))?;
        let data_len = read_u32(cursor)? as usize;
        cursor = &cursor[4..];
        let data = cursor
            .get(..data_len)
            .ok_or_else(|| Error::input("Truncated Photoshop resource data"))?;
        cursor = &cursor[data_len..];
        if data_len % 2 != 0 {
            cursor = cursor
                .get(1..)
                .ok_or_else(|| Error::input("Truncated Photoshop resource padding"))?;
        }
        if resource_id == 0x0404 {
            parse_iptc_iim(data, &mut fields, job)?;
            if fields.len() >= MAX_FIELDS {
                break;
            }
        }
    }
    Ok(fields)
}

fn parse_iptc_iim(data: &[u8], fields: &mut Vec<Value>, job: &Job) -> Result<()> {
    let mut cursor = data;
    let mut count = 0usize;
    while !cursor.is_empty() {
        job.check()?;
        count += 1;
        if count > 4096 {
            return Err(Error::new(ErrorKind::Limit, "IPTC dataset count exceeded"));
        }
        if cursor.len() < 5 || cursor[0] != 0x1c {
            return Err(Error::input("Malformed IPTC-IIM dataset"));
        }
        let record = cursor[1];
        let dataset = cursor[2];
        let short_len = u16::from_be_bytes([cursor[3], cursor[4]]);
        cursor = &cursor[5..];
        let length = if short_len & 0x8000 == 0 {
            short_len as usize
        } else {
            let byte_count = (short_len & 0x7fff) as usize;
            if byte_count == 0 || byte_count > 4 || cursor.len() < byte_count {
                return Err(Error::input("Invalid extended IPTC-IIM dataset length"));
            }
            let mut length = 0usize;
            for byte in &cursor[..byte_count] {
                length = length
                    .checked_mul(256)
                    .and_then(|value| value.checked_add(*byte as usize))
                    .ok_or_else(|| Error::input("IPTC-IIM dataset length overflow"))?;
            }
            cursor = &cursor[byte_count..];
            length
        };
        let value = cursor
            .get(..length)
            .ok_or_else(|| Error::input("Truncated IPTC-IIM dataset value"))?;
        cursor = &cursor[length..];
        if fields.len() < MAX_FIELDS {
            let (display, encoding) = match std::str::from_utf8(value) {
                Ok(text) => (bounded_value(text), "UTF-8"),
                Err(_) => (hex_bytes(value, MAX_FIELD_BYTES), "non-UTF-8; shown as hex"),
            };
            fields.push(json!({
                "record": record,
                "dataset": dataset,
                "name": iptc_dataset_name(record, dataset),
                "value": display,
                "encoding": encoding,
                "source": "iptc-iim"
            }));
        }
    }
    Ok(())
}

fn iptc_dataset_name(record: u8, dataset: u8) -> &'static str {
    match (record, dataset) {
        (2, 5) => "ObjectName",
        (2, 25) => "Keywords",
        (2, 40) => "SpecialInstructions",
        (2, 55) => "DateCreated",
        (2, 60) => "TimeCreated",
        (2, 80) => "By-line",
        (2, 85) => "By-lineTitle",
        (2, 90) => "City",
        (2, 95) => "ProvinceState",
        (2, 101) => "CountryName",
        (2, 105) => "Headline",
        (2, 110) => "Credit",
        (2, 115) => "Source",
        (2, 116) => "CopyrightNotice",
        (2, 120) => "CaptionAbstract",
        (2, 122) => "WriterEditor",
        _ => "UnknownDataset",
    }
}

fn append_bounded(destination: &mut Vec<Value>, source: &mut Vec<Value>) -> bool {
    let remaining = MAX_FIELDS.saturating_sub(destination.len());
    let take = remaining.min(source.len());
    let truncated = source.len() > take;
    destination.extend(source.drain(..take));
    truncated
}

fn bounded_value(value: &str) -> String {
    let mut end = value.len().min(MAX_FIELD_BYTES);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = value[..end].to_owned();
    if end < value.len() {
        bounded.push_str("…[truncated]");
    }
    bounded
}

fn hex_bytes(value: &[u8], maximum: usize) -> String {
    let mut output = String::new();
    for byte in value.iter().take(maximum / 2) {
        use std::fmt::Write;
        let _ = write!(output, "{byte:02x}");
    }
    if value.len().saturating_mul(2) > maximum {
        output.push_str("…[truncated]");
    }
    output
}

fn read_u16(bytes: &[u8]) -> Result<u16> {
    let pair = bytes
        .get(..2)
        .ok_or_else(|| Error::input("Truncated Photoshop resource identifier"))?;
    Ok(u16::from_be_bytes([pair[0], pair[1]]))
}

fn read_u32(bytes: &[u8]) -> Result<u32> {
    let quad = bytes
        .get(..4)
        .ok_or_else(|| Error::input("Truncated Photoshop resource length"))?;
    Ok(u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
        let n = (payload.len() + 2) as u16;
        [
            vec![0xff, marker],
            n.to_be_bytes().to_vec(),
            payload.to_vec(),
        ]
        .concat()
    }
    fn fixture() -> Vec<u8> {
        let mut b = vec![0xff, 0xd8];
        b.extend(seg(0xe1, b"Exif\0\0camera"));
        b.extend(seg(0xe1, b"http://ns.adobe.com/xap/1.0/\0xmp"));
        b.extend(seg(0xed, b"Photoshop 3.0\0iptc"));
        b.extend(seg(0xe2, b"ICC_PROFILE\0color"));
        b.extend(seg(0xda, b"scan-header"));
        b.extend([0x12, 0xff, 0, 0x34, 0xff, 0xd9]);
        b
    }
    #[test]
    fn strips_supported_jpeg_metadata_copy_on_write_and_preserves_scan_and_icc() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.jpg");
        let output = dir.path().join("out.jpg");
        let original = fixture();
        fs::write(&input, &original).unwrap();
        let report = process(&input, Some(&output), &Job::new()).unwrap();
        assert_eq!(report["removed"]["exif_app1"], 1);
        assert_eq!(report["removed"]["xmp_app1"], 1);
        assert_eq!(report["removed"]["photoshop_iptc_app13"], 1);
        let cleaned = fs::read(&output).unwrap();
        assert!(cleaned.windows(11).any(|w| w == b"ICC_PROFILE"));
        assert!(cleaned.ends_with(&[0x12, 0xff, 0, 0x34, 0xff, 0xd9]));
        assert_eq!(fs::read(input).unwrap(), original);
        let cleaned_path = dir.path().join("cleaned.jpg");
        fs::write(&cleaned_path, cleaned).unwrap();
        let cleaned_report = process(&cleaned_path, None, &Job::new()).unwrap();
        assert_eq!(cleaned_report["xmp_fields"].as_array().unwrap().len(), 0);
        assert_eq!(cleaned_report["iptc_fields"].as_array().unwrap().len(), 0);
        assert!(process(&dir.path().join("in.jpg"), Some(&output), &Job::new()).is_err());
    }

    #[test]
    fn inspects_bounded_xmp_properties_with_xml_parser() {
        let packet = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" dc:creator="Private Person"><dc:title><rdf:Alt><rdf:li xml:lang="x-default">Private title</rdf:li></rdf:Alt></dc:title></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let values = parse_xmp(packet, &Job::new()).unwrap();
        assert!(values.iter().any(|field| {
            field["property"].as_str().unwrap().ends_with("creator")
                && field["value"] == "Private Person"
        }));
        assert!(values.iter().any(|field| field["value"] == "Private title"));
        assert!(parse_xmp(b"<broken>", &Job::new()).is_err());
    }

    #[test]
    fn inspects_iptc_iim_caption_and_rejects_truncated_resource() {
        let mut iim = vec![0x1c, 2, 120, 0, 12];
        iim.extend_from_slice(b"Private note");
        let mut resource = b"Photoshop 3.0\0".to_vec();
        resource.extend_from_slice(b"8BIM");
        resource.extend_from_slice(&0x0404u16.to_be_bytes());
        resource.extend_from_slice(&[0, 0]); // Empty Pascal name plus pad.
        resource.extend_from_slice(&(iim.len() as u32).to_be_bytes());
        resource.extend_from_slice(&iim);
        if iim.len() % 2 != 0 {
            resource.push(0);
        }
        let fields = parse_photoshop_iptc(&resource, &Job::new()).unwrap();
        assert_eq!(fields[0]["name"], "CaptionAbstract");
        assert_eq!(fields[0]["value"], "Private note");

        resource.truncate(resource.len() - 1);
        assert!(parse_photoshop_iptc(&resource, &Job::new()).is_err());
    }

    #[test]
    fn reports_xmp_and_iptc_and_verifies_the_new_sanitized_copy() {
        let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" dc:creator="Private Person"/></rdf:RDF></x:xmpmeta>"#;
        let mut iim = vec![0x1c, 2, 120, 0, 12];
        iim.extend_from_slice(b"Private note");
        let mut photoshop = PHOTOSHOP_ID.to_vec();
        photoshop.extend_from_slice(b"8BIM");
        photoshop.extend_from_slice(&0x0404u16.to_be_bytes());
        photoshop.extend_from_slice(&[0, 0]);
        photoshop.extend_from_slice(&(iim.len() as u32).to_be_bytes());
        photoshop.extend_from_slice(&iim);
        if iim.len() % 2 != 0 {
            photoshop.push(0);
        }
        let mut jpeg = vec![0xff, 0xd8];
        let mut xmp_payload = XMP_ID.to_vec();
        xmp_payload.extend_from_slice(xmp);
        jpeg.extend(seg(0xe1, &xmp_payload));
        jpeg.extend(seg(0xed, &photoshop));
        jpeg.extend(seg(0xda, b"scan"));
        jpeg.extend([0x10, 0xff, 0, 0x20, 0xff, 0xd9]);

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.jpg");
        let output = dir.path().join("sanitized.jpg");
        fs::write(&input, &jpeg).unwrap();
        let report = process(&input, None, &Job::new()).unwrap();
        assert!(report["xmp_fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| { field["value"] == "Private Person" }));
        assert!(report["iptc_fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| { field["value"] == "Private note" }));
        let sanitation = process(&input, Some(&output), &Job::new()).unwrap();
        assert_eq!(sanitation["removed"]["xmp_app1"], 1);
        assert_eq!(sanitation["removed"]["photoshop_iptc_app13"], 1);
        assert_eq!(fs::read(&input).unwrap(), jpeg);
        let after = process(&output, None, &Job::new()).unwrap();
        assert_eq!(after["xmp_fields"].as_array().unwrap().len(), 0);
        assert_eq!(after["iptc_fields"].as_array().unwrap().len(), 0);
    }
    #[test]
    fn refuses_malformed_segments_without_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("bad.jpg");
        let out = dir.path().join("out.jpg");
        fs::write(&input, [0xff, 0xd8, 0xff, 0xe1, 0, 30, 1]).unwrap();
        assert!(process(&input, Some(&out), &Job::new()).is_err());
        assert!(!out.exists());
    }
}
