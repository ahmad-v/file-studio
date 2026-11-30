use localwright_core::{Job, Request};
use serde_json::Value;
use std::fs;

fn flac_fixture() -> Vec<u8> {
    let mut bytes = b"fLaC".to_vec();
    bytes.extend([0, 0, 0, 34]);
    bytes.extend([0u8; 34]);
    let vendor = b"fixture";
    let field = b"TITLE=Field study";
    let mut comments = Vec::new();
    comments.extend((vendor.len() as u32).to_le_bytes());
    comments.extend(vendor);
    comments.extend(1u32.to_le_bytes());
    comments.extend((field.len() as u32).to_le_bytes());
    comments.extend(field);
    bytes.push(0x84);
    let len = comments.len() as u32;
    bytes.extend(len.to_be_bytes()[1..].iter());
    bytes.extend(comments);
    bytes.extend(b"audio-frame-fixture");
    bytes
}

#[test]
fn flac_metadata_commands_inspect_and_copy_without_overwriting_source() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.flac");
    let clean = directory.path().join("clean.flac");
    let original = flac_fixture();
    fs::write(&source, &original).unwrap();
    assert!(file_studio::OPERATIONS
        .iter()
        .any(|operation| operation.id == "flac-metadata"));
    let inspection = file_studio::handle(
        Request {
            operation: "flac-metadata".into(),
            input: source.clone(),
            ..Request::default()
        },
        Job::new(),
    )
    .unwrap();
    let report: Value = serde_json::from_str(&inspection.preview).unwrap();
    assert_eq!(report["comments"][0]["key"], "TITLE");
    assert_eq!(report["comments"][0]["value"], "Field study");
    let outcome = file_studio::handle(
        Request {
            operation: "flac-strip-metadata".into(),
            input: source.clone(),
            output: clean.clone(),
            ..Request::default()
        },
        Job::new(),
    )
    .unwrap();
    assert_eq!(outcome.written, Some(clean.clone()));
    assert_eq!(fs::read(&source).unwrap(), original);
    let cleaned = fs::read(clean).unwrap();
    assert!(cleaned.ends_with(b"audio-frame-fixture"));
    assert!(!cleaned.windows(7).any(|window| window == b"TITLE=F"));
}
