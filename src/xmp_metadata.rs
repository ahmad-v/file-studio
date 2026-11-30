//! Bounded inspection of standalone XMP sidecar packets.
//!
//! This reports XML element and attribute values without interpreting every
//! XMP namespace or RDF datatype. It does not modify the input and does not
//! claim to find metadata embedded in unrelated files.

use crate::jpeg_metadata;
use localwright_core::{Error, Job, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FIELDS: usize = 256;

pub fn inspect(input: &Path, job: &Job) -> Result<Value> {
    if !input
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xmp"))
    {
        return Err(Error::input("Choose an .xmp sidecar file"));
    }
    let before = fs::symlink_metadata(input)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(Error::input("Expected a regular, non-symlink XMP sidecar"));
    }
    if before.len() > MAX_BYTES {
        return Err(Error::input(
            "XMP sidecar exceeds the 8 MiB inspection limit",
        ));
    }
    let before_identity = path_identity(input);
    let mut source = File::open(input)?;
    let opened = source.metadata()?;
    if !opened.is_file()
        || opened.len() != before.len()
        || opened.modified().ok() != before.modified().ok()
        || !same_identity(before_identity, path_identity(input))
    {
        return Err(Error::input("XMP sidecar changed while it was opened"));
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    source
        .by_ref()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::input(
            "XMP sidecar exceeds the 8 MiB inspection limit",
        ));
    }
    job.check()?;
    let fields = jpeg_metadata::parse_xmp(&bytes, job)?;
    let after = fs::symlink_metadata(input)?;
    if !after.is_file()
        || after.file_type().is_symlink()
        || after.len() != before.len()
        || after.modified().ok() != before.modified().ok()
        || !same_identity(before_identity, path_identity(input))
        || source.metadata()?.len() != before.len()
        || source.metadata()?.modified().ok() != before.modified().ok()
    {
        return Err(Error::input("XMP sidecar changed during inspection"));
    }
    let field_limit_reached = fields.len() == MAX_FIELDS;
    Ok(json!({
        "schema_version": 1,
        "format": "XMP sidecar XML",
        "fields": fields,
        "field_limit_reached": field_limit_reached,
        "limits": {"input_bytes": MAX_BYTES, "fields": MAX_FIELDS, "field_value_bytes": 2048},
        "warning": "Properties are reported as bounded XML values. Namespace-specific semantics, sidecar associations, other embedded metadata, and filesystem metadata are outside this inspection."
    }))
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

fn same_identity<T: PartialEq>(before: Option<T>, after: Option<T>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => before == after,
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn inspects_xmp_sidecar_without_changing_source() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("metadata.xmp");
        let original = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" dc:creator="Mira Author"><dc:title><rdf:Alt><rdf:li xml:lang="x-default">Field notes — 東京</rdf:li></rdf:Alt></dc:title></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        fs::write(&input, original.as_bytes()).unwrap();

        let report = inspect(&input, &Job::new()).unwrap();
        let fields = report["fields"].as_array().unwrap();
        assert!(fields.iter().any(|field| field["value"] == "Mira Author"));
        assert!(fields
            .iter()
            .any(|field| field["value"] == "Field notes — 東京"));
        assert_eq!(fs::read(input).unwrap(), original.as_bytes());
    }

    #[test]
    fn rejects_malformed_wrong_extension_and_oversized_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let malformed = temp.path().join("malformed.xmp");
        fs::write(&malformed, b"<xmp broken>").unwrap();
        assert!(inspect(&malformed, &Job::new()).is_err());

        let wrong_extension = temp.path().join("metadata.xml");
        fs::write(&wrong_extension, b"<x/> ").unwrap();
        assert!(inspect(&wrong_extension, &Job::new()).is_err());

        let oversized = temp.path().join("large.xmp");
        let file = fs::File::create(&oversized).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();
        assert!(inspect(&oversized, &Job::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_sidecars() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target.xmp");
        fs::write(&target, b"<x/> ").unwrap();
        let link = temp.path().join("linked.xmp");
        symlink(target, &link).unwrap();
        assert!(inspect(&link, &Job::new()).is_err());
    }
}
