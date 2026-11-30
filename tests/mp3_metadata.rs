use localwright_core::{Job, Request};
use serde_json::Value;
use std::fs;

fn fixture() -> Vec<u8> {
    let mut payload = vec![3, b'T', b'i', b't', b'l', b'e'];
    let mut body = b"TIT2".to_vec();
    let frame_size = payload.len() as u32;
    body.extend([
        ((frame_size >> 21) & 0x7f) as u8,
        ((frame_size >> 14) & 0x7f) as u8,
        ((frame_size >> 7) & 0x7f) as u8,
        (frame_size & 0x7f) as u8,
        0,
        0,
    ]);
    body.append(&mut payload);
    let size = body.len() as u32;
    let mut bytes = b"ID3\x04\x00\x00".to_vec();
    bytes.extend([
        ((size >> 21) & 0x7f) as u8,
        ((size >> 14) & 0x7f) as u8,
        ((size >> 7) & 0x7f) as u8,
        (size & 0x7f) as u8,
    ]);
    bytes.extend(body);
    bytes.extend([0xff, 0xfb, 0x90, 0x64, 0x11, 0x22]);
    let mut id3v1 = [0u8; 128];
    id3v1[..3].copy_from_slice(b"TAG");
    id3v1[3..8].copy_from_slice(b"Track");
    bytes.extend(id3v1);
    bytes
}

#[test]
fn mp3_metadata_operations_are_native_routes_and_preserve_source() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.mp3");
    let output = directory.path().join("clean.mp3");
    let original = fixture();
    fs::write(&source, &original).unwrap();
    assert!(file_studio::OPERATIONS
        .iter()
        .any(|operation| operation.id == "mp3-metadata"));
    let report = file_studio::handle(
        Request {
            operation: "mp3-metadata".into(),
            input: source.clone(),
            ..Request::default()
        },
        Job::new(),
    )
    .unwrap();
    let report: Value = serde_json::from_str(&report.preview).unwrap();
    assert_eq!(report["id3v2_text"][0]["value"], "Title");
    assert_eq!(report["id3v1"]["title"], "Track");
    let outcome = file_studio::handle(
        Request {
            operation: "mp3-strip-metadata".into(),
            input: source.clone(),
            output: output.clone(),
            ..Request::default()
        },
        Job::new(),
    )
    .unwrap();
    assert_eq!(outcome.written, Some(output.clone()));
    assert_eq!(fs::read(&source).unwrap(), original);
    assert_eq!(
        fs::read(output).unwrap(),
        vec![0xff, 0xfb, 0x90, 0x64, 0x11, 0x22]
    );
}
