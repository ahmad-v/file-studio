//! Bounded inspection and copy-on-write cleanup for a deliberately narrow
//! subset of Office Open XML packages (transitional DOCX, XLSX, and PPTX).
//!
//! The operation replaces only the three standard `docProps` XML property
//! parts with empty schema roots. It preserves all other member payloads,
//! including document content, and refuses unsafe or unsupported ZIP layouts.

use localwright_core::{read_bounded, Error, ErrorKind, Job, Result};
use roxmltree::{Document, Node};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Write},
    path::Path,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

const MAX_ARCHIVE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_OUTPUT_BYTES: u64 = 160 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const MAX_XML_BYTES: u64 = 4 * 1024 * 1024;
const MAX_FIELDS: usize = 256;
const MAX_FIELD_BYTES: usize = 2048;
const MAX_PATH_BYTES: usize = 1024;
const MAX_PATH_DEPTH: usize = 64;

const CONTENT_TYPES_NS: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const CORE_NS: &str = "http://schemas.openxmlformats.org/package/2006/metadata/core-properties";
const APP_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/extended-properties";
const CUSTOM_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/custom-properties";

const CORE_EMPTY: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
    "<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" ",
    "xmlns:dc=\"http://purl.org/dc/elements/1.1/\" ",
    "xmlns:dcterms=\"http://purl.org/dc/terms/\" ",
    "xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"/>"
);
const APP_EMPTY: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
    "<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\"/>"
);
const CUSTOM_EMPTY: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
    "<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/custom-properties\" ",
    "xmlns:vt=\"http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes\"/>"
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Core,
    App,
    Custom,
}

impl Part {
    fn from_path(path: &str) -> Option<Self> {
        match path {
            "docProps/core.xml" => Some(Self::Core),
            "docProps/app.xml" => Some(Self::App),
            "docProps/custom.xml" => Some(Self::Custom),
            _ => None,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Core => "docProps/core.xml",
            Self::App => "docProps/app.xml",
            Self::Custom => "docProps/custom.xml",
        }
    }

    fn empty_xml(self) -> &'static [u8] {
        match self {
            Self::Core => CORE_EMPTY.as_bytes(),
            Self::App => APP_EMPTY.as_bytes(),
            Self::Custom => CUSTOM_EMPTY.as_bytes(),
        }
    }

    fn expected_root(self) -> (&'static str, &'static str) {
        match self {
            Self::Core => ("coreProperties", CORE_NS),
            Self::App => ("Properties", APP_NS),
            Self::Custom => ("Properties", CUSTOM_NS),
        }
    }
}

#[derive(Clone)]
struct EntryInfo {
    index: usize,
    name: String,
    is_dir: bool,
    size: u64,
    part: Option<Part>,
    comment_present: bool,
}

#[derive(Clone, Copy)]
struct PackageInfo {
    format: &'static str,
    main_part: &'static str,
    main_content_type: &'static str,
}

/// Inspect only standard core, extended, and custom properties in a
/// transitional DOCX/XLSX/PPTX package. Unsupported metadata locations are
/// reported as warnings instead of being described as sanitized.
pub fn inspect(input: &Path, job: &Job) -> Result<Value> {
    let mut archive = open(input, MAX_ARCHIVE_BYTES, job)?;
    let entries = preflight(&mut archive, job)?;
    let package = identify_package(&mut archive, &entries, input, job)?;
    inspect_archive(&mut archive, &entries, package, job)
}

/// Sanitize the recognized Office property parts into a new package, verify
/// that those fields are gone from the temporary result, then publish without
/// overwriting an existing file. The input package is never modified.
pub fn sanitize(input: &Path, output: &Path, job: &Job) -> Result<Value> {
    let input_extension = extension(input)?;
    if extension(output)? != input_extension {
        return Err(Error::input(
            "Choose an output with the same Office extension",
        ));
    }
    let before = fs::symlink_metadata(input)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(Error::input(
            "Expected a regular non-symlink Office package",
        ));
    }

    let bytes = read_bounded(input, MAX_ARCHIVE_BYTES)?;
    let mut archive = ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| Error::input(format!("Invalid Office ZIP package: {error}")))?;
    let entries = preflight(&mut archive, job)?;
    let package = identify_package(&mut archive, &entries, input, job)?;
    let report = inspect_archive(&mut archive, &entries, package, job)?;
    if report["unsupported_metadata_parts"]
        .as_array()
        .is_some_and(|parts| !parts.is_empty())
    {
        return Err(Error::input(
            "Package contains unsupported metadata structures; no sanitized output was created",
        ));
    }
    let properties_reported_before = report["property_count"].as_u64().unwrap_or(0);
    let field_limit_reached_before = report["field_limit_reached"] == true;
    let removable: Vec<_> = entries
        .iter()
        .filter(|entry| entry.part.is_some())
        .collect();
    if removable.is_empty() {
        return Err(Error::input(
            "No supported Office property parts were found; no output was created",
        ));
    }

    let after = fs::symlink_metadata(input)?;
    if after.len() != before.len() || after.modified()? != before.modified()? {
        return Err(Error::input("Office package changed during inspection"));
    }
    job.check()?;

    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Verification identifies the package from its extension. Keep the
    // validated input format on the temporary output so verification exercises
    // the same DOCX/XLSX/PPTX route as the final destination.
    let suffix = format!(".{input_extension}");
    let mut temporary = tempfile::Builder::new()
        .suffix(&suffix)
        .tempfile_in(parent)?;
    let mut writer = ZipWriter::new(temporary.as_file_mut());
    let mut total_written = 0u64;
    for info in &entries {
        job.check()?;
        let mut member = archive
            .by_index(info.index)
            .map_err(|error| Error::input(format!("Cannot read ZIP entry: {error}")))?;
        let method = member.compression();
        if !matches!(
            method,
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return Err(Error::input(format!(
                "Unsupported compression in Office package member {}",
                info.name
            )));
        }
        let mut options = SimpleFileOptions::default()
            .compression_method(method)
            .last_modified_time(member.last_modified().unwrap_or_default());
        if let Some(mode) = member.unix_mode() {
            options = options.unix_permissions(mode & 0o777);
        }
        if info.is_dir {
            writer
                .add_directory(&info.name, options)
                .map_err(|error| Error::input(format!("Cannot write ZIP directory: {error}")))?;
            continue;
        }
        writer
            .start_file(&info.name, options)
            .map_err(|error| Error::input(format!("Cannot write ZIP member: {error}")))?;
        if let Some(part) = info.part {
            let xml = part.empty_xml();
            writer.write_all(xml)?;
            total_written = total_written.saturating_add(xml.len() as u64);
        } else {
            total_written = copy_bounded(&mut member, &mut writer, info.size, total_written, job)?;
        }
        if total_written > MAX_TOTAL_BYTES {
            return Err(Error::new(
                ErrorKind::Limit,
                "Office package expanded-byte limit exceeded",
            ));
        }
    }
    writer
        .finish()
        .map_err(|error| Error::input(format!("Cannot finish Office package: {error}")))?;
    temporary.as_file_mut().flush()?;
    temporary.as_file().sync_all()?;

    let verified = inspect_with_limit(temporary.path(), MAX_OUTPUT_BYTES, job)?;
    if verified["property_count"].as_u64().unwrap_or(u64::MAX) != 0
        || verified["unsupported_metadata_parts"]
            .as_array()
            .is_some_and(|parts| !parts.is_empty())
    {
        return Err(Error::input(
            "Sanitized package did not pass metadata-removal verification; no output was published",
        ));
    }
    job.check()?;
    temporary.persist_noclobber(output).map_err(|error| {
        Error::new(
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                ErrorKind::Collision
            } else {
                ErrorKind::Io
            },
            error.error.to_string(),
        )
    })?;
    Ok(json!({
        "schema_version": 1,
        "format": package.format,
        "sanitized_parts": removable.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(),
        "properties_reported_before": properties_reported_before,
        "field_limit_reached_before": field_limit_reached_before,
        "verification": "recognized standard property fields absent from the new package",
        "output_bytes": fs::metadata(output)?.len(),
        "input_preserved": true
    }))
}

fn extension(path: &Path) -> Result<&'static str> {
    match path.extension().and_then(|value| value.to_str()) {
        Some(value) if value.eq_ignore_ascii_case("docx") => Ok("docx"),
        Some(value) if value.eq_ignore_ascii_case("xlsx") => Ok("xlsx"),
        Some(value) if value.eq_ignore_ascii_case("pptx") => Ok("pptx"),
        _ => Err(Error::input(
            "Supported formats are .docx, .xlsx, and .pptx",
        )),
    }
}

fn open(input: &Path, byte_limit: u64, job: &Job) -> Result<ZipArchive<std::io::Cursor<Vec<u8>>>> {
    let metadata = fs::symlink_metadata(input)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(Error::input(
            "Expected a regular non-symlink Office package",
        ));
    }
    job.check()?;
    let bytes = read_bounded(input, byte_limit)?;
    job.check()?;
    ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| Error::input(format!("Invalid Office ZIP package: {error}")))
}

fn inspect_with_limit(input: &Path, limit: u64, job: &Job) -> Result<Value> {
    let mut archive = open(input, limit, job)?;
    let entries = preflight(&mut archive, job)?;
    let package = identify_package(&mut archive, &entries, input, job)?;
    inspect_archive(&mut archive, &entries, package, job)
}

fn preflight<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    job: &Job,
) -> Result<Vec<EntryInfo>> {
    if archive.len() > MAX_ENTRIES {
        return Err(Error::new(
            ErrorKind::Limit,
            "Office ZIP entry limit exceeded",
        ));
    }
    archive
        .validate_header_consistency()
        .map_err(|error| Error::input(format!("Inconsistent Office ZIP headers: {error}")))?;
    if archive
        .has_overlapping_entries()
        .map_err(|error| Error::input(format!("Cannot validate ZIP entry boundaries: {error}")))?
    {
        return Err(Error::input("Office ZIP has overlapping member entries"));
    }
    let mut entries = Vec::with_capacity(archive.len());
    let mut names = HashSet::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        job.check()?;
        let member = archive
            .by_index_raw(index)
            .map_err(|error| Error::input(format!("Invalid ZIP entry: {error}")))?;
        let name = member
            .name()
            .map_err(|error| Error::input(format!("Invalid ZIP path: {error}")))?
            .into_owned();
        let is_dir = member.is_dir();
        validate_archive_name(&name, is_dir)?;
        if member.is_symlink()
            || member.encrypted()
            || member
                .unix_mode()
                .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000 | 0o040000))
        {
            return Err(Error::input(
                "Office ZIP contains a link, encrypted entry, or special file",
            ));
        }
        let normalized = name.trim_end_matches('/').to_ascii_lowercase();
        if !names.insert(normalized) {
            return Err(Error::input("Office ZIP contains duplicate paths"));
        }
        if is_dir {
            if member.size() != 0 {
                return Err(Error::input("Office ZIP directory entry has content"));
            }
        } else {
            if member.size() > MAX_ENTRY_BYTES || member.size() > MAX_TOTAL_BYTES - total {
                return Err(Error::new(
                    ErrorKind::Limit,
                    "Office ZIP expanded-byte limit exceeded",
                ));
            }
            total += member.size();
        }
        let normalized_name = name.trim_end_matches('/');
        let part = Part::from_path(normalized_name);
        entries.push(EntryInfo {
            index,
            name,
            is_dir,
            size: member.size(),
            part,
            comment_present: !member.comment().is_empty(),
        });
    }
    let file_names: HashSet<_> = entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| entry.name.to_ascii_lowercase())
        .collect();
    for entry in &entries {
        if entry.is_dir {
            continue;
        }
        let file = entry.name.trim_end_matches('/').to_ascii_lowercase();
        for (index, _) in file.match_indices('/') {
            if file_names.contains(&file[..index].to_owned()) {
                return Err(Error::input(
                    "Office ZIP file path conflicts with a nested entry",
                ));
            }
        }
    }
    Ok(entries)
}

fn validate_archive_name(name: &str, is_dir: bool) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_PATH_BYTES
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
        || name.starts_with('/')
    {
        return Err(Error::input(
            "Office ZIP contains an unsafe or oversized path",
        ));
    }
    if is_dir != name.ends_with('/') {
        return Err(Error::input(
            "Office ZIP entry path conflicts with its file type",
        ));
    }
    let path = if is_dir {
        &name[..name.len() - 1]
    } else {
        name
    };
    let components: Vec<_> = path.split('/').collect();
    if components.len() > MAX_PATH_DEPTH
        || components
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(Error::input("Office ZIP contains an unsafe or deep path"));
    }
    Ok(())
}

fn identify_package<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    entries: &[EntryInfo],
    path: &Path,
    job: &Job,
) -> Result<PackageInfo> {
    let format = extension(path)?;
    let package = match format {
        "docx" => PackageInfo {
            format: "docx-transitional-ooxml",
            main_part: "word/document.xml",
            main_content_type:
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
        },
        "xlsx" => PackageInfo {
            format: "xlsx-transitional-ooxml",
            main_part: "xl/workbook.xml",
            main_content_type:
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        },
        "pptx" => PackageInfo {
            format: "pptx-transitional-ooxml",
            main_part: "ppt/presentation.xml",
            main_content_type:
                "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
        },
        _ => unreachable!(),
    };
    if !entries.iter().any(|entry| entry.name == package.main_part) {
        return Err(Error::input(
            "Office package is missing its expected main document part",
        ));
    }
    let content_types = entries
        .iter()
        .find(|entry| entry.name == "[Content_Types].xml")
        .ok_or_else(|| Error::input("Office package is missing [Content_Types].xml"))?;
    let bytes = read_entry(archive, content_types, MAX_XML_BYTES, job)?;
    let xml = parse_xml(&bytes, "[Content_Types].xml")?;
    let root = xml.root_element();
    if root.tag_name().name() != "Types" || root.tag_name().namespace() != Some(CONTENT_TYPES_NS) {
        return Err(Error::input("Unsupported Office content-types namespace"));
    }
    let expected_part_name = format!("/{}", package.main_part);
    let has_main_type = root
        .children()
        .filter(|node| node.is_element())
        .any(|node| {
            node.tag_name().name() == "Override"
                && node.attribute("PartName") == Some(expected_part_name.as_str())
                && node.attribute("ContentType") == Some(package.main_content_type)
        });
    if !has_main_type {
        return Err(Error::input(
            "Office extension does not match a supported transitional OOXML package type",
        ));
    }
    job.check()?;
    Ok(package)
}

fn inspect_archive<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    entries: &[EntryInfo],
    package: PackageInfo,
    job: &Job,
) -> Result<Value> {
    let mut fields = Vec::new();
    let mut warnings = Vec::new();
    let mut unsupported_parts = Vec::new();
    let mut reached_limit = false;
    for entry in entries {
        job.check()?;
        let Some(part) = entry.part else {
            if !entry.is_dir
                && (entry.name.to_ascii_lowercase().starts_with("docprops/")
                    || entry.name.to_ascii_lowercase().starts_with("customxml/"))
            {
                unsupported_parts.push(entry.name.clone());
            }
            continue;
        };
        if entry.size > MAX_XML_BYTES {
            warnings.push(format!("{} exceeds the XML metadata limit", entry.name));
            unsupported_parts.push(entry.name.clone());
            continue;
        }
        let bytes = read_entry(archive, entry, MAX_XML_BYTES, job)?;
        match parse_office_property_xml(part, &bytes, job) {
            Ok((mut values, part_limit)) => {
                reached_limit |= part_limit;
                let remaining = MAX_FIELDS.saturating_sub(fields.len());
                reached_limit |= values.len() > remaining;
                values.truncate(remaining);
                fields.extend(values);
            }
            Err(error) => {
                warnings.push(format!("{}: {}", entry.name, error.message));
                unsupported_parts.push(entry.name.clone());
            }
        }
    }
    if entries.iter().any(|entry| entry.comment_present) {
        warnings.push("ZIP member comment is outside the Office property reader".into());
        unsupported_parts.push("ZIP member comment".into());
    }
    if reached_limit {
        warnings.push("Office property field limit reached; later values may be omitted".into());
    }
    let archive_comment_present = !archive.comment().is_empty();
    if archive_comment_present {
        warnings.push("ZIP archive comment is outside the Office property reader".into());
        unsupported_parts.push("ZIP archive comment".into());
    }
    let property_count = fields.len();
    Ok(json!({
        "schema_version": 1,
        "format": package.format,
        "supported_property_parts": entries
            .iter()
            .filter(|entry| entry.part.is_some())
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        "properties": fields,
        "property_count": property_count,
        "field_limit_reached": reached_limit,
        "unsupported_metadata_parts": unsupported_parts,
        "archive_comment_present": archive_comment_present,
        "warnings": warnings,
        "limits": {
            "archive_bytes": MAX_ARCHIVE_BYTES,
            "entries": MAX_ENTRIES,
            "entry_expanded_bytes": MAX_ENTRY_BYTES,
            "total_expanded_bytes": MAX_TOTAL_BYTES,
            "metadata_xml_bytes": MAX_XML_BYTES,
            "fields": MAX_FIELDS,
            "field_value_bytes": MAX_FIELD_BYTES,
            "path_bytes": MAX_PATH_BYTES,
            "path_depth": MAX_PATH_DEPTH
        }
    }))
}

fn parse_office_property_xml(part: Part, bytes: &[u8], job: &Job) -> Result<(Vec<Value>, bool)> {
    let document = parse_xml(bytes, part.path())?;
    let root = document.root_element();
    let (expected_name, expected_ns) = part.expected_root();
    if root.tag_name().name() != expected_name || root.tag_name().namespace() != Some(expected_ns) {
        return Err(Error::input("Unrecognized Office property XML root"));
    }
    let mut fields = Vec::new();
    let mut reached_limit = false;
    for node in document.descendants().filter(|node| node.is_element()) {
        if fields.len() >= MAX_FIELDS {
            reached_limit = true;
            break;
        }
        job.check()?;
        if node == root {
            continue;
        }
        // Custom properties wrap their typed value in a `<property>` element.
        // Reading both the wrapper and its value child reports the same
        // metadata twice, so report leaf values only.
        if node.children().any(|child| child.is_element()) {
            continue;
        }
        let text = node
            .children()
            .filter_map(|child| child.text())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            continue;
        }
        let path = property_path(node);
        fields.push(json!({
            "part": part.path(),
            "property": path,
            "value": bounded_value(&text),
        }));
    }
    Ok((fields, reached_limit))
}

fn property_path(node: Node<'_, '_>) -> String {
    let mut names = Vec::new();
    let mut current = Some(node);
    while let Some(part) = current {
        if part.is_element() {
            let mut name = part.tag_name().name().to_owned();
            if part.tag_name().name() == "property" {
                if let Some(custom_name) = part.attribute("name") {
                    name.push('[');
                    name.push_str(&bounded_value(custom_name));
                    name.push(']');
                }
            }
            names.push(name);
        }
        current = part.parent();
    }
    names.reverse();
    names.join("/")
}

fn parse_xml<'a>(bytes: &'a [u8], label: &str) -> Result<Document<'a>> {
    if bytes.len() as u64 > MAX_XML_BYTES {
        return Err(Error::new(
            ErrorKind::Limit,
            format!("{label} exceeds XML limit"),
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::input(format!("{label} is not UTF-8 XML")))?;
    Document::parse(text).map_err(|error| Error::input(format!("Malformed {label}: {error}")))
}

fn read_entry<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    entry: &EntryInfo,
    limit: u64,
    job: &Job,
) -> Result<Vec<u8>> {
    if entry.size > limit {
        return Err(Error::new(
            ErrorKind::Limit,
            "Office XML part exceeds its limit",
        ));
    }
    let mut member = archive
        .by_index(entry.index)
        .map_err(|error| Error::input(format!("Cannot read ZIP member: {error}")))?;
    let capacity = usize::try_from(entry.size).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut buffer = [0u8; 16 * 1024];
    loop {
        job.check()?;
        let count = member
            .read(&mut buffer)
            .map_err(|error| Error::input(format!("Cannot decode {}: {error}", entry.name)))?;
        if count == 0 {
            break;
        }
        if bytes.len() as u64 + count as u64 > limit {
            return Err(Error::new(
                ErrorKind::Limit,
                "Office XML part exceeds its limit",
            ));
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    if bytes.len() as u64 != entry.size {
        return Err(Error::input(format!(
            "{} size does not match ZIP declaration",
            entry.name
        )));
    }
    Ok(bytes)
}

fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    expected: u64,
    previous_total: u64,
    job: &Job,
) -> Result<u64> {
    if expected > MAX_ENTRY_BYTES || expected > MAX_TOTAL_BYTES - previous_total {
        return Err(Error::new(
            ErrorKind::Limit,
            "Office package expansion limit exceeded",
        ));
    }
    let mut copied = 0u64;
    let mut buffer = [0u8; 32 * 1024];
    loop {
        job.check()?;
        let count = reader
            .read(&mut buffer)
            .map_err(|error| Error::input(format!("Cannot verify ZIP entry data: {error}")))?;
        if count == 0 {
            break;
        }
        copied = copied.saturating_add(count as u64);
        if copied > expected || copied > MAX_ENTRY_BYTES {
            return Err(Error::input(
                "ZIP member expanded beyond its declared limit",
            ));
        }
        writer.write_all(&buffer[..count])?;
    }
    if copied != expected {
        return Err(Error::input(
            "ZIP member size does not match its declaration",
        ));
    }
    Ok(previous_total.saturating_add(copied))
}

fn bounded_value(value: &str) -> String {
    let mut end = value.len().min(MAX_FIELD_BYTES);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut output = value[..end].to_owned();
    if end < value.len() {
        output.push_str("…[truncated]");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Cursor;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn package(path: &Path) {
        package_as(path, "docx");
    }

    fn package_as(path: &Path, format: &str) {
        let (main_part, main_type) = match format {
            "docx" => (
                "word/document.xml",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
            ),
            "xlsx" => (
                "xl/workbook.xml",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
            ),
            "pptx" => (
                "ppt/presentation.xml",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
            ),
            _ => unreachable!(),
        };
        let content_types = format!(
            "<?xml version=\"1.0\"?><Types xmlns=\"{CONTENT_TYPES_NS}\"><Override PartName=\"/{main_part}\" ContentType=\"{main_type}\"/><Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/><Override PartName=\"/docProps/app.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/><Override PartName=\"/docProps/custom.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.custom-properties+xml\"/></Types>"
        );
        let mut writer = ZipWriter::new(File::create(path).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let entries: Vec<(&str, &[u8])> = vec![
            ("[Content_Types].xml", content_types.as_bytes()),
            (main_part, b"<document>keep document payload</document>".as_slice()),
            ("docProps/core.xml", b"<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:creator>Ada Author</dc:creator><dc:title>Private Title</dc:title></cp:coreProperties>".as_slice()),
            ("docProps/app.xml", b"<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\"><Company>Private Company</Company></Properties>".as_slice()),
            ("docProps/custom.xml", b"<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/custom-properties\" xmlns:vt=\"http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes\"><property name=\"EmployeeID\" pid=\"2\"><vt:lpwstr>Private 123</vt:lpwstr></property></Properties>".as_slice()),
        ];
        for (name, payload) in entries {
            writer.start_file(name, options).unwrap();
            writer.write_all(payload).unwrap();
        }
        writer.finish().unwrap();
    }

    fn package_with_custom_xml(path: &Path) {
        package_as(path, "docx");
        let original = fs::read(path).unwrap();
        let mut input = ZipArchive::new(Cursor::new(original)).unwrap();
        let mut writer = ZipWriter::new(File::create(path).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for index in 0..input.len() {
            let mut member = input.by_index(index).unwrap();
            let name = member.name().unwrap().to_owned();
            writer.start_file(name, options).unwrap();
            std::io::copy(&mut member, &mut writer).unwrap();
        }
        writer.start_file("customXml/data.xml", options).unwrap();
        writer.write_all(b"<custom/> ").unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn inspects_standard_office_properties_with_bounded_xml() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("private.docx");
        package(&input);
        let report = inspect(&input, &Job::new()).unwrap();
        assert_eq!(report["format"], "docx-transitional-ooxml");
        assert!(report["properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| {
                field["value"] == "Ada Author"
                    && field["property"].as_str().unwrap().ends_with("creator")
            }));
        assert!(report["properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| {
                field["value"] == "Private 123"
                    && field["property"].as_str().unwrap().contains("EmployeeID")
            }));
    }

    #[test]
    fn sanitation_preserves_source_and_document_payload_and_verifies_properties_gone() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("private.docx");
        let output = dir.path().join("clean.docx");
        package(&input);
        let original = fs::read(&input).unwrap();
        let result = sanitize(&input, &output, &Job::new()).unwrap();
        assert_eq!(result["properties_reported_before"], 4);
        assert_eq!(fs::read(&input).unwrap(), original);
        let report = inspect(&output, &Job::new()).unwrap();
        assert_eq!(report["property_count"], 0);
        let mut source_archive = ZipArchive::new(Cursor::new(original)).unwrap();
        let mut output_archive = ZipArchive::new(Cursor::new(fs::read(&output).unwrap())).unwrap();
        for name in ["[Content_Types].xml", "word/document.xml"] {
            let mut source_payload = Vec::new();
            source_archive
                .by_name(name)
                .unwrap()
                .read_to_end(&mut source_payload)
                .unwrap();
            let mut output_payload = Vec::new();
            output_archive
                .by_name(name)
                .unwrap()
                .read_to_end(&mut output_payload)
                .unwrap();
            assert_eq!(output_payload, source_payload, "{name}");
        }
        assert!(sanitize(&input, &output, &Job::new()).is_err());
    }

    #[test]
    fn inspects_and_sanitizes_core_app_custom_parts_for_each_supported_package() {
        let dir = tempfile::tempdir().unwrap();
        for format in ["docx", "xlsx", "pptx"] {
            let input = dir.path().join(format!("source.{format}"));
            let output = dir.path().join(format!("clean.{format}"));
            package_as(&input, format);
            let before = inspect(&input, &Job::new()).unwrap();
            assert_eq!(before["property_count"], 4, "{format}");
            assert_eq!(
                sanitize(&input, &output, &Job::new()).unwrap()["properties_reported_before"],
                4
            );
            assert_eq!(inspect(&output, &Job::new()).unwrap()["property_count"], 0);
        }
    }

    #[test]
    fn rejects_mismatched_extensions_unsafe_paths_and_malformed_xml() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("private.docx");
        let wrong_extension = dir.path().join("clean.xlsx");
        package(&input);
        assert!(sanitize(&input, &wrong_extension, &Job::new()).is_err());
        assert!(validate_archive_name("../outside", false).is_err());
        assert!(validate_archive_name("C:/outside", false).is_err());
        assert!(validate_archive_name("a\\b", false).is_err());
        assert!(parse_office_property_xml(Part::Core, b"<broken>", &Job::new()).is_err());
    }

    #[test]
    fn preflight_rejects_duplicate_and_file_directory_conflicts() {
        // ZIP writers reject identical member names. Case-folded collisions
        // are also ambiguous across common extraction tools, so preflight
        // rejects them as duplicate paths.
        for names in [
            ["docProps/core.xml", "docprops/CORE.XML"],
            ["one", "one/child"],
        ] {
            let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
            for name in names {
                writer
                    .start_file(name, SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(b"x").unwrap();
            }
            let bytes = writer.finish().unwrap().into_inner();
            let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
            assert!(preflight(&mut archive, &Job::new()).is_err());
        }
    }

    #[test]
    fn preflight_rejects_declared_expanded_size_over_limit() {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("large.bin", SimpleFileOptions::default())
            .unwrap();
        let block = vec![b'x'; 64 * 1024];
        for _ in 0..(MAX_ENTRY_BYTES as usize / block.len() + 1) {
            writer.write_all(&block).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert!(preflight(&mut archive, &Job::new()).is_err());
    }

    #[test]
    fn reports_unsupported_custom_xml_and_refuses_to_claim_sanitation() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("custom.docx");
        let output = dir.path().join("refused.docx");
        package_with_custom_xml(&input);
        let report = inspect(&input, &Job::new()).unwrap();
        assert!(report["unsupported_metadata_parts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|part| part == "customXml/data.xml"));
        assert!(sanitize(&input, &output, &Job::new()).is_err());
        assert!(!output.exists());
    }
}
