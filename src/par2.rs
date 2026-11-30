//! Bounded PAR2 recovery workflows backed by the `parmesan-par2` implementation.
//!
//! This module deliberately keeps PAR2 behind a small application boundary:
//! the toolkit does not implement Reed-Solomon arithmetic or packet parsing.
//! Repair output is always staged and copied to a newly created destination;
//! source files and PAR2 sets are never modified.

use localwright_core::{Error, ErrorKind, Job, Result};
use parmesan::{
    create::{self, CreateCancellation, CreateEvent, CreateRequest, OutputPolicy, Recovery},
    recovery_set::RecoverySet,
    repair::{self, RepairOptions},
    verify::{self, FileStatus},
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

const MAX_PAR2_SET_FILES: usize = 256;
const MAX_PAR2_SET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_RECOVERED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CREATE_MEMORY: usize = 256 * 1024 * 1024;
const COPY_BUFFER_BYTES: usize = 1024 * 1024;

/// Create a PAR2 recovery set from either a regular file or a flat directory.
/// Directories may contain regular files only; subdirectories, symlinks and
/// special files are rejected so the stored member names remain unambiguous.
pub fn create_for_input(
    input: &Path,
    output_dir: &Path,
    parameter: &str,
    job: &Job,
) -> Result<Value> {
    job.check()?;
    let metadata = fs::symlink_metadata(input)?;
    if metadata.file_type().is_symlink() {
        return Err(Error::input(
            "Choose a regular file or non-symlink directory",
        ));
    }
    if metadata.is_dir() {
        create_for_directory(input, output_dir, parameter, job)
    } else {
        create_for_file(input, output_dir, parameter, job)
    }
}

/// Create an interoperable PAR2 recovery set for one regular file.
pub fn create_for_file(
    input: &Path,
    output_dir: &Path,
    parameter: &str,
    job: &Job,
) -> Result<Value> {
    job.check()?;
    let metadata = fs::symlink_metadata(input)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(Error::input("Choose one regular, non-symlink source file"));
    }
    let recovery_percent = parse_recovery_percent(parameter)?;
    validate_output_directory(output_dir)?;
    if metadata.len() > MAX_PAR2_SET_BYTES {
        return Err(Error::new(
            ErrorKind::Limit,
            "PAR2 input exceeds the 512 MiB limit",
        ));
    }
    create_set(vec![input.to_path_buf()], output_dir, recovery_percent, job)
}

/// Create one PAR2 set for the regular files directly inside a directory.
/// Nested directories are rejected; PAR2 names are basenames and flattening a
/// nested tree could otherwise create ambiguous members or restore paths.
pub fn create_for_directory(
    input_dir: &Path,
    output_dir: &Path,
    parameter: &str,
    job: &Job,
) -> Result<Value> {
    job.check()?;
    validate_directory(input_dir, "Choose a non-symlink directory of regular files")?;
    validate_output_directory(output_dir)?;
    let root = fs::canonicalize(input_dir)?;
    let output = fs::canonicalize(output_dir)?;
    if output.starts_with(&root) || root.starts_with(&output) {
        return Err(Error::input(
            "Choose a PAR2 output directory outside the selected source directory",
        ));
    }

    let mut entries = fs::read_dir(&root)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut paths = Vec::new();
    let mut names = HashSet::new();
    let mut total_bytes = 0u64;
    for entry in entries {
        job.check()?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(Error::input(
                "PAR2 source directory contains a symbolic link",
            ));
        }
        if metadata.is_dir() {
            return Err(Error::input(
                "PAR2 directory creation accepts direct files only; nested directories are not included",
            ));
        }
        if !metadata.is_file() {
            return Err(Error::input(
                "PAR2 source directory contains a special file",
            ));
        }
        let filename = entry.file_name();
        let filename = filename
            .to_str()
            .ok_or_else(|| Error::input("PAR2 source filenames must be Unicode"))?;
        super::portable_relative(Path::new(filename))?;
        if !names.insert(filename.to_lowercase()) {
            return Err(Error::input(
                "PAR2 source filenames collide without regard to case",
            ));
        }
        total_bytes = total_bytes
            .checked_add(metadata.len())
            .filter(|bytes| *bytes <= MAX_PAR2_SET_BYTES)
            .ok_or_else(|| Error::new(ErrorKind::Limit, "PAR2 input exceeds the 512 MiB limit"))?;
        paths.push(path);
        if paths.len() > MAX_PAR2_SET_FILES {
            return Err(Error::new(
                ErrorKind::Limit,
                "PAR2 source directory exceeds the 256-file limit",
            ));
        }
    }
    if paths.is_empty() {
        return Err(Error::input(
            "PAR2 source directory contains no regular files",
        ));
    }
    let recovery_percent = parse_recovery_percent(parameter)?;
    create_set(paths, output_dir, recovery_percent, job)
}

fn create_set(
    paths: Vec<PathBuf>,
    output_dir: &Path,
    recovery_percent: u8,
    job: &Job,
) -> Result<Value> {
    if paths.is_empty() || paths.len() > MAX_PAR2_SET_FILES {
        return Err(Error::new(
            ErrorKind::Limit,
            "PAR2 sets support from 1 to 256 regular files",
        ));
    }
    validate_output_directory(output_dir)?;
    let mut input_bytes = 0u64;
    for path in &paths {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(Error::input(
                "PAR2 inputs must be regular, non-symlink files",
            ));
        }
        input_bytes = input_bytes
            .checked_add(metadata.len())
            .filter(|bytes| *bytes <= MAX_PAR2_SET_BYTES)
            .ok_or_else(|| Error::new(ErrorKind::Limit, "PAR2 input exceeds the 512 MiB limit"))?;
    }
    let input_files = paths.len();
    let request = CreateRequest::from_paths(paths)
        .output_dir(output_dir)
        .recovery(Recovery::Percentage(recovery_percent))
        .memory_limit(MAX_CREATE_MEMORY)
        .output_policy(OutputPolicy::FailIfExists);
    // Creating the runtime can fail in constrained hosts. Do this before the
    // cancellation watcher starts so a setup error cannot leak a waiting thread.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| Error::engine(format!("Could not initialize PAR2 runtime: {error}")))?;
    let cancellation = CreateCancellation::new();
    let watch_done = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&watch_done);
    let watched_job = job.clone();
    let watched_cancellation = cancellation.clone();
    let watcher = thread::spawn(move || {
        while !done.load(Ordering::Acquire) {
            if watched_job.check().is_err() {
                watched_cancellation.cancel();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });

    let result = runtime.block_on(create::create_with_progress_and_cancellation(
        request,
        &cancellation,
        |event| match event {
            CreateEvent::Planned { input_bytes, .. } => {
                job.progress(0, input_bytes.saturating_mul(2))
            }
            CreateEvent::BytesRead { bytes_read, .. } => {
                job.progress(bytes_read, 0);
            }
            CreateEvent::IndexWritten { .. } | CreateEvent::VolumeWritten { .. } => {
                // Output publication is tracked as indeterminate because a
                // low-memory set may require multiple complete input passes.
                job.progress(0, 0);
            }
            _ => {}
        },
    ));
    watch_done.store(true, Ordering::Release);
    let _ = watcher.join();
    let report = result.map_err(|error| {
        if job.check().is_err() {
            Error::new(ErrorKind::Cancelled, "PAR2 creation cancelled")
        } else {
            Error::engine(format!("PAR2 creation failed: {error}"))
        }
    })?;
    Ok(json!({
        "schema_version": 1,
        "recovery_set_id": hex(&report.recovery_set_id),
        "slice_size_bytes": report.geometry.slice_size,
        "input_slices": report.geometry.input_slices,
        "recovery_blocks": report.geometry.recovery_blocks,
        "input_files": input_files,
        "input_bytes": input_bytes,
        "index": report.index_path,
        "volumes": report.volume_paths,
        "memory_budget_bytes": MAX_CREATE_MEMORY,
    }))
}

fn validate_output_directory(output_dir: &Path) -> Result<()> {
    let output_metadata = fs::symlink_metadata(output_dir)
        .map_err(|error| Error::input(format!("Choose an existing output directory: {error}")))?;
    if !output_metadata.is_dir() || output_metadata.file_type().is_symlink() {
        return Err(Error::input(
            "Choose an existing, non-symlink output directory",
        ));
    }
    Ok(())
}

/// Verify a PAR2 set against a directory without writing any files.
pub fn verify_set(index_path: &Path, source_dir: &Path, job: &Job) -> Result<Value> {
    validate_index_and_set_size(index_path)?;
    validate_directory(source_dir, "Choose a regular directory to verify against")?;
    job.check()?;
    let set = RecoverySet::load_metadata(index_path)
        .map_err(|error| Error::engine(format!("Could not read PAR2 recovery set: {error}")))?;
    validate_source_members(&set, source_dir)?;
    let report = verify::verify_with_progress(&set, source_dir, |progress| {
        job.progress(progress.slices_done as u64, progress.total_slices as u64);
    })
    .map_err(|error| Error::engine(format!("PAR2 verification failed: {error}")))?;
    job.check()?;
    Ok(verification_json(&report))
}

/// Verify a PAR2 set and restore damaged or missing files into a new directory.
/// The original input tree is read only. The destination must not already exist.
pub fn recover_to_new_directory(
    index_path: &Path,
    source_dir: &Path,
    destination: &Path,
    job: &Job,
) -> Result<Value> {
    validate_index_and_set_size(index_path)?;
    validate_directory(source_dir, "Choose a regular source directory")?;
    validate_new_destination(destination)?;
    job.check()?;

    // Metadata parsing is bounded above, and all recovered files together are
    // capped before loading recovery blocks or allocating reconstructed data.
    let mut set = RecoverySet::load_metadata(index_path)
        .map_err(|error| Error::engine(format!("Could not read PAR2 recovery set: {error}")))?;
    validate_source_members(&set, source_dir)?;
    let expected_bytes = set.files.iter().try_fold(0u64, |sum, file| {
        sum.checked_add(file.length)
            .ok_or_else(|| Error::new(ErrorKind::Limit, "PAR2 file sizes overflow"))
    })?;
    if expected_bytes > MAX_RECOVERED_BYTES {
        return Err(Error::new(
            ErrorKind::Limit,
            "This recovery route is limited to 512 MiB total source data",
        ));
    }
    let recovery_bytes = set.recovery_index.values().try_fold(0u64, |sum, block| {
        sum.checked_add(block.len as u64)
            .ok_or_else(|| Error::new(ErrorKind::Limit, "PAR2 recovery size overflow"))
    })?;
    if recovery_bytes > MAX_PAR2_SET_BYTES {
        return Err(Error::new(
            ErrorKind::Limit,
            "PAR2 recovery data exceeds the 512 MiB memory budget",
        ));
    }
    set.load_recovery_blocks(None)
        .map_err(|error| Error::engine(format!("Could not load PAR2 recovery data: {error}")))?;
    job.check()?;

    let report = verify::verify_with_progress(&set, source_dir, |progress| {
        job.progress(progress.slices_done as u64, progress.total_slices as u64);
    })
    .map_err(|error| Error::engine(format!("PAR2 verification failed: {error}")))?;
    job.check()?;
    if report.is_ok() {
        return Ok(json!({
            "schema_version": 1,
            "status": "already_valid",
            "files": [],
            "destination_created": false,
        }));
    }
    if !report.is_repairable() {
        return Err(Error::input(format!(
            "Recovery needs {} blocks, but only {} are available",
            report.total_bad_slices(),
            report.available_recovery_blocks
        )));
    }

    // Run repair in a private sibling staging directory first, so malformed
    // or incompatible PAR2 data cannot leave a partially populated destination.
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = tempfile::Builder::new()
        .prefix(".file-studio-par2-")
        .tempdir_in(parent)?;
    // The engine writes restored members beneath this directory. Create only
    // validated parent directories up front so nested names work without
    // allowing a recovery set to escape the staging root.
    for entry in &set.files {
        let staged_path = safe_recovery_path(stage.path(), &entry.name)?;
        if let Some(parent) = staged_path.parent() {
            fs::create_dir_all(parent)?;
        }
    }

    // Repair engines usually emit only files that needed reconstruction. A
    // recovery destination is a complete restored set, so first stage copies
    // of every source member that verification marked intact. The complete
    // staging tree is verified again below to catch source races or bad repair
    // output before anything is published.
    for file in &report.files {
        job.check()?;
        if matches!(file.status, FileStatus::Ok) {
            let source = safe_recovery_path(source_dir, &file.name)?;
            let target = safe_recovery_path(stage.path(), &file.name)?;
            copy_new_file(&source, &target, job)?;
        }
    }

    let plan = repair::repair(
        &set,
        &report,
        source_dir,
        &RepairOptions {
            out_dir: Some(stage.path().to_path_buf()),
            dry_run: false,
        },
    )
    .map_err(|error| Error::engine(format!("PAR2 recovery failed: {error}")))?;
    job.check()?;

    let staged_report = verify::verify_with_progress(&set, stage.path(), |progress| {
        job.progress(progress.slices_done as u64, progress.total_slices as u64);
    })
    .map_err(|error| Error::engine(format!("Could not verify staged PAR2 recovery: {error}")))?;
    job.check()?;
    if !staged_report.is_ok() {
        return Err(Error::engine(
            "PAR2 recovery staging did not produce a complete verified set",
        ));
    }

    // Atomic create_dir rejects an existing path, including a dangling symlink.
    fs::create_dir(destination).map_err(|error| {
        Error::input(format!(
            "Could not create a new recovery destination (it may already exist): {error}"
        ))
    })?;
    let mut published = Vec::new();
    let publish_result = (|| -> Result<()> {
        for entry in &set.files {
            job.check()?;
            let source = safe_recovery_path(stage.path(), &entry.name)?;
            let target = safe_recovery_path(destination, &entry.name)?;
            copy_new_file(&source, &target, job)?;
            published.push(target);
        }
        Ok(())
    })();
    if let Err(error) = publish_result {
        for path in published {
            if path
                .parent()
                .is_some_and(|parent| is_real_directory_beneath(destination, parent))
            {
                let _ = fs::remove_file(path);
            }
        }
        remove_empty_recovery_directories(
            destination,
            &set.files
                .iter()
                .map(|file| file.name.clone())
                .collect::<Vec<_>>(),
        );
        return Err(error);
    }

    let repaired_by_name = plan
        .repaired_files
        .iter()
        .map(|file| (file.name.as_str(), file))
        .collect::<std::collections::HashMap<_, _>>();

    Ok(json!({
        "schema_version": 1,
        "status": "recovered",
        "files": set.files.iter().map(|file| {
            let repaired = repaired_by_name.get(file.name.as_str());
            json!({
                "name": file.name,
                "bytes": file.length,
                "slices_repaired": repaired.map(|entry| entry.slices_repaired).unwrap_or(0),
                "verified": true,
                "source_status": if repaired.is_some() { "recovered" } else { "copied_verified" },
            })
        })
        .collect::<Vec<_>>(),
        "destination": destination,
        "warning": "PAR2 verifies repaired blocks against the recovery-set checksums. The recovery set does not authenticate who created it.",
    }))
}

/// Roll back only empty, real directories under a destination created by this
/// recovery operation. `remove_dir` fails on non-empty directories. Every
/// ancestor is checked with `symlink_metadata` first so a static symlink in
/// the destination tree is not traversed; concurrent replacement races can
/// still prevent cleanup, in which case the directory is left in place.
fn remove_empty_recovery_directories(destination: &Path, names: &[String]) {
    let mut directories = BTreeSet::new();
    for name in names {
        let Ok(path) = safe_recovery_path(destination, name) else {
            continue;
        };
        let Some(mut directory) = path.parent().map(Path::to_path_buf) else {
            continue;
        };
        loop {
            directories.insert(directory.clone());
            if directory == destination {
                break;
            }
            let Some(parent) = directory.parent() else {
                break;
            };
            directory = parent.to_path_buf();
        }
    }
    let mut directories = directories.into_iter().collect::<Vec<_>>();
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in directories {
        if is_real_directory_beneath(destination, &directory) {
            let _ = fs::remove_dir(directory);
        }
    }
}

fn is_real_directory_beneath(root: &Path, path: &Path) -> bool {
    let Ok(root_metadata) = fs::symlink_metadata(root) else {
        return false;
    };
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return false;
    }
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return false;
        }
        current.push(component.as_os_str());
        let Ok(metadata) = fs::symlink_metadata(&current) else {
            return false;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return false;
        }
    }
    true
}

fn parse_recovery_percent(parameter: &str) -> Result<u8> {
    let value = if parameter.trim().is_empty() {
        10
    } else {
        parameter
            .trim()
            .parse::<u8>()
            .map_err(|_| Error::input("Recovery percentage must be an integer from 1 to 50"))?
    };
    if !(1..=50).contains(&value) {
        return Err(Error::input("Recovery percentage must be from 1 to 50"));
    }
    Ok(value)
}

fn validate_directory(path: &Path, message: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(Error::input(message));
    }
    Ok(())
}

fn validate_index_and_set_size(index_path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(index_path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(Error::input(
            "Choose a regular, non-symlink .par2 index file",
        ));
    }
    if !index_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("par2"))
    {
        return Err(Error::input("Choose a .par2 index file"));
    }
    let parent = index_path.parent().unwrap_or_else(|| Path::new("."));
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let path = entry.path();
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("par2"))
        {
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(Error::input(
                    "PAR2 directories cannot contain symlinked or special .par2 entries",
                ));
            }
            count += 1;
            bytes = bytes
                .checked_add(metadata.len())
                .ok_or_else(|| Error::new(ErrorKind::Limit, "PAR2 set size overflow"))?;
            if count > MAX_PAR2_SET_FILES || bytes > MAX_PAR2_SET_BYTES {
                return Err(Error::new(
                    ErrorKind::Limit,
                    "PAR2 set is limited to 256 files and 512 MiB of recovery data",
                ));
            }
        }
    }
    Ok(())
}

fn validate_new_destination(path: &Path) -> Result<()> {
    if path.file_name().is_none() {
        return Err(Error::input("Choose a new recovery directory"));
    }
    match fs::symlink_metadata(path) {
        Ok(_) => Err(Error::input(
            "Recovery destination already exists; choose a new directory",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn safe_recovery_path(root: &Path, name: &str) -> Result<PathBuf> {
    let relative = safe_member_relative_path(name)?;
    Ok(root.join(relative))
}

fn safe_member_relative_path(name: &str) -> Result<PathBuf> {
    // Validate the serialized string before `Path` parses it. On Windows a
    // backslash is a separator and would otherwise be indistinguishable from
    // a slash-normalized PAR2 member after parsing.
    if name.contains(['\\', ':', '\0']) {
        return Err(Error::input("PAR2 set contains an unsafe member path"));
    }
    let relative = Path::new(name);
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(Error::input("PAR2 set contains an unsafe output path"));
    }
    // PAR2 sets are portable across Windows and Unix. Applying the archive
    // path policy also rejects drive-like names, backslashes, reserved device
    // names and components that would be unsafe when moved to another target.
    super::portable_relative(relative)
        .map_err(|_| Error::input("PAR2 set contains an unsafe output path"))?;
    Ok(relative.to_path_buf())
}

fn validate_source_members(set: &RecoverySet, source_dir: &Path) -> Result<()> {
    for entry in &set.files {
        let relative = safe_member_relative_path(&entry.name)
            .map_err(|_| Error::input("PAR2 set contains an unsafe source path"))?;
        let mut current = source_dir.to_path_buf();
        let components = relative.components().collect::<Vec<_>>();
        for (index, component) in components.iter().enumerate() {
            current.push(component.as_os_str());
            let metadata = match fs::symlink_metadata(&current) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            };
            if metadata.file_type().is_symlink() {
                return Err(Error::input(
                    "PAR2 source members cannot traverse symbolic links",
                ));
            }
            if index + 1 == components.len() {
                if !metadata.is_file() {
                    return Err(Error::input(
                        "An existing PAR2 source member is not a regular file",
                    ));
                }
            } else if !metadata.is_dir() {
                return Err(Error::input("PAR2 source path contains a non-directory"));
            }
        }
    }
    Ok(())
}

fn copy_new_file(source: &Path, target: &Path, job: &Job) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(Error::input(
            "PAR2 engine produced a non-regular staged file",
        ));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut input = File::open(source)?;
    let parent = target
        .parent()
        .ok_or_else(|| Error::input("Recovery output has no parent directory"))?;
    let mut output = tempfile::NamedTempFile::new_in(parent)?;
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        job.check()?;
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
    }
    output.as_file().sync_all()?;
    output
        .persist_noclobber(target)
        .map_err(|error| Error::from(error.error))?;
    Ok(())
}

fn verification_json(report: &verify::VerifyReport) -> Value {
    json!({
        "schema_version": 1,
        "valid": report.is_ok(),
        "repairable": report.is_repairable(),
        "bad_slices": report.total_bad_slices(),
        "available_recovery_blocks": report.available_recovery_blocks,
        "files": report.files.iter().map(|file| json!({
            "name": file.name,
            "status": match file.status {
                FileStatus::Ok => "ok",
                FileStatus::Damaged => "damaged",
                FileStatus::Missing => "missing",
            },
            "total_slices": file.total_slices,
            "bad_slices": file.bad_slices,
        })).collect::<Vec<_>>(),
        "warning": "PAR2 checksums detect data changes but do not authenticate the source or the recovery-set creator.",
    })
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::OpenOptions,
        io::{Seek, SeekFrom},
    };

    #[cfg(target_os = "linux")]
    use std::process::Command;

    #[test]
    fn recovery_percentage_is_bounded() {
        assert_eq!(parse_recovery_percent("").unwrap(), 10);
        assert_eq!(parse_recovery_percent(" 25 ").unwrap(), 25);
        for invalid in ["0", "51", "-1", "1.5", "100", "abc"] {
            assert!(parse_recovery_percent(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn recovery_paths_reject_traversal_and_absolute_names() {
        let root = Path::new("restore");
        for name in [
            "../escape",
            "a/../../escape",
            "/absolute",
            "C:\\outside.bin",
            "a\\b.bin",
            "nested/CON.txt",
            "bad.",
            "",
            ".",
        ] {
            assert!(safe_recovery_path(root, name).is_err(), "{name}");
        }
        assert_eq!(
            safe_recovery_path(root, "nested/file.bin").unwrap(),
            root.join("nested/file.bin")
        );
    }

    #[test]
    fn copy_never_overwrites_existing_recovery_output() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("stage.bin");
        let target = temp.path().join("existing.bin");
        fs::write(&source, b"verified recovery").unwrap();
        fs::write(&target, b"keep existing").unwrap();
        let result = copy_new_file(&source, &target, &Job::new());
        assert!(result.is_err());
        assert_eq!(fs::read(target).unwrap(), b"keep existing");
    }

    #[test]
    fn rollback_removes_empty_nested_dirs_but_preserves_unrelated_files() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("restore");
        let nested = destination.join("nested/deeper");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("recovered.bin"), b"partial output").unwrap();
        fs::write(destination.join("unrelated.txt"), b"preserve").unwrap();

        fs::remove_file(nested.join("recovered.bin")).unwrap();
        remove_empty_recovery_directories(&destination, &["nested/deeper/recovered.bin".into()]);

        assert!(!destination.join("nested").exists());
        assert_eq!(
            fs::read(destination.join("unrelated.txt")).unwrap(),
            b"preserve"
        );

        let empty_destination = root.path().join("complete-rollback");
        fs::create_dir_all(empty_destination.join("nested/deeper")).unwrap();
        remove_empty_recovery_directories(
            &empty_destination,
            &["nested/deeper/recovered.bin".into()],
        );
        assert!(!empty_destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rollback_does_not_follow_symlinked_directories() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("restore");
        let external = root.path().join("external");
        fs::create_dir_all(&destination).unwrap();
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("keep.txt"), b"preserve").unwrap();
        std::os::unix::fs::symlink(&external, destination.join("nested")).unwrap();

        remove_empty_recovery_directories(&destination, &["nested/recovered.bin".into()]);

        assert_eq!(fs::read(external.join("keep.txt")).unwrap(), b"preserve");
        assert!(fs::symlink_metadata(destination.join("nested"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn par2_set_detects_damage_and_restores_to_new_directory() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("source");
        let set_dir = root.path().join("parity");
        fs::create_dir(&source_dir).unwrap();
        fs::create_dir(&set_dir).unwrap();
        let source = source_dir.join("sample.bin");
        let original = (0usize..2 * 1024 * 1024)
            .map(|index| (index.wrapping_mul(37) % 251) as u8)
            .collect::<Vec<_>>();
        fs::write(&source, &original).unwrap();

        let created = create_for_file(&source, &set_dir, "30", &Job::new()).unwrap();
        let index = PathBuf::from(created["index"].as_str().unwrap());
        assert!(index.is_file());
        assert!(
            verify_set(&index, &source_dir, &Job::new()).unwrap()["valid"]
                .as_bool()
                .unwrap()
        );

        let mut damaged = OpenOptions::new().write(true).open(&source).unwrap();
        damaged.seek(SeekFrom::Start(32 * 1024)).unwrap();
        damaged.write_all(b"damaged!").unwrap();
        drop(damaged);
        let verification = verify_set(&index, &source_dir, &Job::new()).unwrap();
        assert!(!verification["valid"].as_bool().unwrap());
        assert!(verification["repairable"].as_bool().unwrap());

        let destination = root.path().join("restored");
        let recovered =
            recover_to_new_directory(&index, &source_dir, &destination, &Job::new()).unwrap();
        assert_eq!(recovered["status"], "recovered");
        assert_eq!(fs::read(destination.join("sample.bin")).unwrap(), original);
        assert_ne!(fs::read(&source).unwrap(), original);
        assert!(recover_to_new_directory(&index, &source_dir, &destination, &Job::new()).is_err());
    }

    #[test]
    fn flat_directory_set_recovers_multiple_damaged_and_missing_files() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("source");
        let set_dir = root.path().join("parity");
        fs::create_dir(&source_dir).unwrap();
        fs::create_dir(&set_dir).unwrap();
        let originals = ["alpha.bin", "beta.bin", "gamma.bin"]
            .into_iter()
            .enumerate()
            .map(|(seed, name)| {
                let bytes = (0usize..512 * 1024)
                    .map(|index| ((index.wrapping_mul(37) + seed * 19) % 251) as u8)
                    .collect::<Vec<_>>();
                fs::write(source_dir.join(name), &bytes).unwrap();
                (name, bytes)
            })
            .collect::<Vec<_>>();

        let created = create_for_input(&source_dir, &set_dir, "50", &Job::new()).unwrap();
        assert_eq!(created["input_files"], 3);
        let index = PathBuf::from(created["index"].as_str().unwrap());
        assert!(
            verify_set(&index, &source_dir, &Job::new()).unwrap()["valid"]
                .as_bool()
                .unwrap()
        );
        let index_before_collision = fs::read(&index).unwrap();
        assert!(create_for_input(&source_dir, &set_dir, "50", &Job::new()).is_err());
        assert_eq!(fs::read(&index).unwrap(), index_before_collision);
        #[cfg(target_os = "linux")]
        {
            // par2cmdline resolves member files beside the index by default.
            // Keep the test's separate source and recovery directories, but
            // make a disposable interoperable layout for the independent CLI.
            let interoperability_dir = root.path().join("par2cmdline-check");
            fs::create_dir(&interoperability_dir).unwrap();
            for (name, bytes) in &originals {
                fs::write(interoperability_dir.join(name), bytes).unwrap();
            }
            for entry in fs::read_dir(&set_dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("par2"))
                {
                    fs::copy(&path, interoperability_dir.join(entry.file_name())).unwrap();
                }
            }
            let interoperability_index = interoperability_dir.join(index.file_name().unwrap());
            let external = Command::new("par2")
                .current_dir(&interoperability_dir)
                .arg("verify")
                .arg(interoperability_index.file_name().unwrap())
                .output()
                .expect("Linux CI installs par2cmdline for interoperability tests");
            assert!(
                external.status.success(),
                "par2cmdline rejected a multi-file Rust set: stdout={}, stderr={}",
                String::from_utf8_lossy(&external.stdout),
                String::from_utf8_lossy(&external.stderr),
            );
        }

        let beta_path = source_dir.join("beta.bin");
        let mut damaged = OpenOptions::new().write(true).open(&beta_path).unwrap();
        damaged.seek(SeekFrom::Start(8192)).unwrap();
        damaged.write_all(b"deliberate damage").unwrap();
        drop(damaged);
        fs::remove_file(source_dir.join("gamma.bin")).unwrap();
        let verification = verify_set(&index, &source_dir, &Job::new()).unwrap();
        assert!(!verification["valid"].as_bool().unwrap());
        assert!(verification["repairable"].as_bool().unwrap());

        let destination = root.path().join("restored");
        let recovered =
            recover_to_new_directory(&index, &source_dir, &destination, &Job::new()).unwrap();
        assert_eq!(recovered["status"], "recovered");
        let restored_members = recovered["files"].as_array().unwrap();
        assert_eq!(restored_members.len(), originals.len());
        assert!(restored_members.iter().any(|file| {
            file["name"] == "alpha.bin" && file["source_status"] == "copied_verified"
        }));
        assert!(restored_members
            .iter()
            .any(|file| { file["name"] == "beta.bin" && file["source_status"] == "recovered" }));
        assert!(restored_members
            .iter()
            .any(|file| { file["name"] == "gamma.bin" && file["source_status"] == "recovered" }));
        for (name, bytes) in &originals {
            assert_eq!(
                fs::read(destination.join(name)).unwrap().as_slice(),
                bytes.as_slice()
            );
        }
        assert!(
            verify_set(&index, &destination, &Job::new()).unwrap()["valid"]
                .as_bool()
                .unwrap()
        );
        let damaged_source_beta = fs::read(beta_path).unwrap();
        assert_ne!(damaged_source_beta.as_slice(), originals[1].1.as_slice());
        assert!(!source_dir.join("gamma.bin").exists());
        assert!(recover_to_new_directory(&index, &source_dir, &destination, &Job::new()).is_err());
    }

    #[test]
    fn insufficient_recovery_leaves_sources_and_destination_untouched() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("source");
        let set_dir = root.path().join("parity");
        fs::create_dir(&source_dir).unwrap();
        fs::create_dir(&set_dir).unwrap();
        let original = (0usize..256 * 1024)
            .map(|index| (index.wrapping_mul(53) % 251) as u8)
            .collect::<Vec<_>>();
        fs::write(source_dir.join("sample.bin"), &original).unwrap();
        let created =
            create_for_file(&source_dir.join("sample.bin"), &set_dir, "1", &Job::new()).unwrap();
        let index = PathBuf::from(created["index"].as_str().unwrap());
        fs::remove_file(source_dir.join("sample.bin")).unwrap();

        let destination = root.path().join("must-not-be-created");
        assert!(recover_to_new_directory(&index, &source_dir, &destination, &Job::new()).is_err());
        assert!(!destination.exists());
        assert!(!source_dir.join("sample.bin").exists());
        assert!(!root
            .path()
            .read_dir()
            .unwrap()
            .filter_map(std::result::Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".file-studio-par2-")));
    }

    #[test]
    fn directory_creation_rejects_nested_dirs_symlinks_and_output_overlap() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let parity = root.path().join("parity");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&parity).unwrap();
        fs::write(source.join("regular.bin"), b"payload").unwrap();

        fs::create_dir(source.join("nested")).unwrap();
        assert!(create_for_directory(&source, &parity, "10", &Job::new()).is_err());
        assert!(fs::read_dir(&parity).unwrap().next().is_none());
        fs::remove_dir(source.join("nested")).unwrap();
        assert!(create_for_directory(&source, &source, "10", &Job::new()).is_err());
        let cancelled = Job::new();
        cancelled.cancel();
        assert!(create_for_directory(&source, &parity, "10", &cancelled).is_err());
        assert!(fs::read_dir(&parity).unwrap().next().is_none());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path().join("outside"), source.join("link")).unwrap();
            assert!(create_for_directory(&source, &parity, "10", &Job::new()).is_err());
        }
    }

    /// Exercise both interoperability directions against the independent
    /// `par2cmdline` implementation. The CLI is installed only in Linux CI;
    /// application distributions use the Rust `parmesan-par2` engine.
    #[cfg(target_os = "linux")]
    #[test]
    fn interoperates_with_par2cmdline_in_both_directions() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("source");
        fs::create_dir(&source_dir).unwrap();
        let source = source_dir.join("sample.bin");
        let bytes = (0usize..512 * 1024)
            .map(|index| (index.wrapping_mul(19) % 251) as u8)
            .collect::<Vec<_>>();
        fs::write(&source, &bytes).unwrap();

        let external_index = source_dir.join("external.par2");
        let created_by_cli = Command::new("par2")
            .current_dir(&source_dir)
            .args(["create", "-r10", "external.par2"])
            .arg("sample.bin")
            .output()
            .expect("Linux CI installs par2cmdline for interoperability tests");
        assert!(
            created_by_cli.status.success(),
            "par2cmdline create failed (par2 create -r10 external.par2 sample.bin): stdout={}, stderr={}",
            String::from_utf8_lossy(&created_by_cli.stdout),
            String::from_utf8_lossy(&created_by_cli.stderr),
        );
        assert!(
            verify_set(&external_index, &source_dir, &Job::new()).unwrap()["valid"]
                .as_bool()
                .unwrap(),
            "Rust verifier must accept a par2cmdline set"
        );

        let mut damaged = OpenOptions::new().write(true).open(&source).unwrap();
        damaged.seek(SeekFrom::Start(4096)).unwrap();
        damaged.write_all(b"external-damage").unwrap();
        drop(damaged);
        let restored = root.path().join("restored");
        recover_to_new_directory(&external_index, &source_dir, &restored, &Job::new()).unwrap();
        assert_eq!(fs::read(restored.join("sample.bin")).unwrap(), bytes);
        fs::write(&source, &bytes).unwrap();

        let report = create_for_file(&source, &source_dir, "10", &Job::new()).unwrap();
        let rust_index = PathBuf::from(report["index"].as_str().unwrap());
        let verified_by_cli = Command::new("par2")
            .current_dir(&source_dir)
            .arg("verify")
            .arg(rust_index.file_name().unwrap())
            .output()
            .expect("par2cmdline must remain available in Linux CI");
        assert!(
            verified_by_cli.status.success(),
            "par2cmdline verify rejected Rust-generated set: stdout={}, stderr={}",
            String::from_utf8_lossy(&verified_by_cli.stdout),
            String::from_utf8_lossy(&verified_by_cli.stderr)
        );
    }

    /// External PAR2 sets may contain relative member paths. Verify that the
    /// native recovery workflow preserves those paths, handles duplicate
    /// basenames, rejects links along the selected path, and never modifies
    /// the damaged/missing source tree.
    #[cfg(target_os = "linux")]
    #[test]
    fn recovers_nested_par2_members_to_safe_new_tree() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir_all(source.join("nested/deeper")).unwrap();
        fs::create_dir_all(source.join("other")).unwrap();

        let first = source.join("nested/deeper/report.bin");
        let second = source.join("other/report.bin");
        let first_bytes = (0usize..1024 * 1024)
            .map(|index| (index.wrapping_mul(31) % 251) as u8)
            .collect::<Vec<_>>();
        let second_bytes = (0usize..1024 * 1024)
            .map(|index| (index.wrapping_mul(47) % 239) as u8)
            .collect::<Vec<_>>();
        fs::write(&first, &first_bytes).unwrap();
        fs::write(&second, &second_bytes).unwrap();

        // par2cmdline ignores inputs outside the index base path. Keeping the
        // disposable index beside this fixture preserves the relative member
        // names recorded in the set.
        let external_index = source.join("nested-set.par2");
        let created = Command::new("par2")
            .current_dir(&source)
            .args(["create", "-r75"])
            .arg(&external_index)
            .args(["nested/deeper/report.bin", "other/report.bin"])
            .output()
            .expect("Linux CI installs par2cmdline for interoperability tests");
        assert!(
            created.status.success(),
            "par2cmdline could not create nested set: stdout={}, stderr={}",
            String::from_utf8_lossy(&created.stdout),
            String::from_utf8_lossy(&created.stderr),
        );
        let valid = verify_set(&external_index, &source, &Job::new()).unwrap();
        assert_eq!(valid["valid"], true);
        assert!(valid["files"][0]["name"].as_str().unwrap().contains('/'));

        // Symlink traversal on a PAR2 member path must be rejected before the
        // library opens or writes through the link.
        #[cfg(unix)]
        {
            let external = root.path().join("outside");
            fs::create_dir(&external).unwrap();
            fs::write(external.join("report.bin"), b"outside data").unwrap();
            fs::rename(source.join("nested"), source.join("nested.saved")).unwrap();
            std::os::unix::fs::symlink(&external, source.join("nested")).unwrap();
            assert!(verify_set(&external_index, &source, &Job::new()).is_err());
            let symlink_destination = root.path().join("must-not-follow-link");
            assert!(recover_to_new_directory(
                &external_index,
                &source,
                &symlink_destination,
                &Job::new()
            )
            .is_err());
            assert!(!symlink_destination.exists());
            fs::remove_file(source.join("nested")).unwrap();
            fs::rename(source.join("nested.saved"), source.join("nested")).unwrap();
        }

        let mut damaged = OpenOptions::new().write(true).open(&first).unwrap();
        damaged.seek(SeekFrom::Start(8192)).unwrap();
        damaged.write_all(b"controlled damage").unwrap();
        drop(damaged);
        fs::remove_file(&second).unwrap();

        let destination = root.path().join("restored");
        let report =
            recover_to_new_directory(&external_index, &source, &destination, &Job::new()).unwrap();
        assert_eq!(report["status"], "recovered");
        assert_eq!(
            fs::read(destination.join("nested/deeper/report.bin")).unwrap(),
            first_bytes
        );
        assert_eq!(
            fs::read(destination.join("other/report.bin")).unwrap(),
            second_bytes
        );
        let restored_check = verify_set(&external_index, &destination, &Job::new()).unwrap();
        assert!(restored_check["valid"].as_bool().unwrap());
        assert_ne!(fs::read(&first).unwrap(), first_bytes);
        assert!(!second.exists());
        assert!(
            recover_to_new_directory(&external_index, &source, &destination, &Job::new()).is_err()
        );
    }
}
