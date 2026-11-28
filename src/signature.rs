//! Detached Ed25519 signatures in OpenSSH's interoperable SSHSIG format.
//!
//! New signatures use the fixed `file-studio` namespace and SHA-512, so they
//! can be verified by OpenSSH `ssh-keygen -Y verify`. The earlier File Studio
//! JSON v1 format remains verification-only for backward compatibility. A
//! signature proves possession of a key; the fingerprint still needs to be
//! compared with a separately trusted value.

use age::{
    secrecy::{ExposeSecret, SecretString},
    Decryptor, Encryptor,
};
use ed25519_dalek::{Signature as Ed25519Signature, Signer, SigningKey, Verifier, VerifyingKey};
use localwright_core::{read_bounded, write_bytes, write_new, Error, Job, Result};
use rand_core::OsRng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256, Sha512};
use std::{
    fs::{self, File},
    io::{Cursor, Read, Write},
    path::Path,
};
use zeroize::{Zeroize, Zeroizing};

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_KEY_BYTES: u64 = 16 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 64 * 1024;
const MAX_PASSPHRASE_BYTES: usize = 4096;
const MESSAGE_DOMAIN: &[u8] = b"File Studio detached signature v1\0";
const SSHSIG_NAMESPACE: &str = "file-studio";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateKeyFile {
    schema_version: u8,
    algorithm: String,
    private_seed_hex: String,
}

impl Drop for PrivateKeyFile {
    fn drop(&mut self) {
        self.private_seed_hex.zeroize();
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectedPrivateKeyFile {
    schema_version: u8,
    algorithm: String,
    protection: String,
    public_key_hex: String,
    fingerprint_sha256: String,
    encrypted_seed_hex: String,
}

struct LoadedPrivateKey {
    signing: SigningKey,
    legacy_plaintext: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicKeyFile {
    schema_version: u8,
    algorithm: String,
    public_key_hex: String,
    fingerprint_sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignatureFile {
    schema_version: u8,
    algorithm: String,
    message_format: String,
    file_bytes: u64,
    sha256: String,
    public_key_hex: String,
    fingerprint_sha256: String,
    signature_hex: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyOptions {
    signature_path: String,
    #[serde(default)]
    trusted_public_key_path: Option<String>,
}

pub fn generate_key(output: &Path, passphrase: String) -> Result<Value> {
    ensure_private_output_parent(output)?;
    let signing = SigningKey::generate(&mut OsRng);
    let seed = Zeroizing::new(signing.to_bytes());
    let public = signing.verifying_key().to_bytes();
    let fingerprint = fingerprint(&public);
    let key_file = protect_seed(&seed, public, passphrase)?;
    let encoded = serde_json::to_vec_pretty(&key_file)?;
    write_bytes(output, &encoded)?;
    Ok(json!({
        "schema_version": 1,
        "algorithm": "Ed25519",
        "private_key_file": output,
        "public_key_hex": hex::encode(public),
        "fingerprint_sha256": fingerprint,
        "private_key_encrypted": true,
        "protection": "age scrypt passphrase encryption",
    }))
}

pub fn protect_legacy_key(private_path: &Path, output: &Path, passphrase: String) -> Result<Value> {
    ensure_private_output_parent(output)?;
    let loaded = load_private(private_path, String::new())?;
    if !loaded.legacy_plaintext {
        return Err(Error::input(
            "The selected private key is already protected; choose a legacy schema-v1 key to migrate",
        ));
    }
    let seed = Zeroizing::new(loaded.signing.to_bytes());
    let public = loaded.signing.verifying_key().to_bytes();
    let envelope = protect_seed(&seed, public, passphrase)?;
    write_bytes(output, &serde_json::to_vec_pretty(&envelope)?)?;
    Ok(json!({
        "schema_version": 2,
        "algorithm": "Ed25519",
        "protection": "age scrypt passphrase encryption",
        "protected_key_file": output,
        "fingerprint_sha256": envelope.fingerprint_sha256,
        "legacy_source_preserved": true,
    }))
}

pub fn export_public(private_path: &Path, output: &Path, passphrase: String) -> Result<Value> {
    let loaded = load_private(private_path, passphrase)?;
    let seed = Zeroizing::new(loaded.signing.to_bytes());
    let openssh = openssh_private_key(&seed)?;
    let public = openssh
        .public_key()
        .to_openssh()
        .map_err(|_| Error::engine("Could not encode OpenSSH public key"))?;
    let public_bytes = loaded.signing.verifying_key().to_bytes();
    let mut encoded = public.into_bytes();
    encoded.push(b'\n');
    write_new(output, |file| {
        file.write_all(&encoded)?;
        Ok(())
    })?;
    Ok(json!({
        "format": "OpenSSH authorized_keys public key",
        "algorithm": "Ed25519",
        "public_key_file": output,
        "fingerprint_sha256": fingerprint(&public_bytes),
        "legacy_plaintext_source": loaded.legacy_plaintext,
    }))
}

pub fn sign(
    input: &Path,
    output: &Path,
    key_path: &Path,
    passphrase: String,
    job: &Job,
) -> Result<Value> {
    let loaded = load_private(key_path, passphrase)?;
    let public = loaded.signing.verifying_key().to_bytes();
    let (sha256, sha512, bytes) = digest_file(input, job)?;
    let message = sshsig_message(SSHSIG_NAMESPACE, &sha512)?;
    let signature = loaded.signing.sign(&message);
    let seed = Zeroizing::new(loaded.signing.to_bytes());
    let ssh_private = openssh_private_key(&seed)?;
    let ssh_signature = ssh_key::SshSig::new(
        ssh_private.public_key().key_data().clone(),
        SSHSIG_NAMESPACE,
        ssh_key::HashAlg::Sha512,
        ssh_key::Signature::new(ssh_key::Algorithm::Ed25519, signature.to_bytes().to_vec())
            .map_err(|_| Error::engine("Could not encode Ed25519 signature"))?,
    )
    .map_err(|_| Error::engine("Could not construct OpenSSH detached signature"))?;
    let pem = ssh_signature
        .to_pem(ssh_key::LineEnding::LF)
        .map_err(|_| Error::engine("Could not encode OpenSSH detached signature"))?;
    job.check()?;
    write_new(output, |file| {
        file.write_all(pem.as_bytes())?;
        Ok(())
    })?;
    Ok(json!({
        "format": "OpenSSH SSHSIG v1",
        "namespace": SSHSIG_NAMESPACE,
        "algorithm": "Ed25519",
        "signed_file_bytes": bytes,
        "sha256": hex::encode(sha256),
        "signature_file": output,
        "signer_fingerprint_sha256": fingerprint(&public),
        "legacy_plaintext_key_used": loaded.legacy_plaintext,
    }))
}

fn validate_new_passphrase(passphrase: &str) -> Result<()> {
    if passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err(Error::input("Passphrase is too long (maximum 4 KiB)"));
    }
    if passphrase.chars().count() < 12 {
        return Err(Error::input(
            "Choose a passphrase of at least 12 characters for private-key protection",
        ));
    }
    Ok(())
}

fn protect_seed(
    seed: &[u8; 32],
    public: [u8; 32],
    passphrase: String,
) -> Result<ProtectedPrivateKeyFile> {
    let passphrase = SecretString::from(passphrase);
    validate_new_passphrase(passphrase.expose_secret())?;
    let encryptor = Encryptor::with_user_passphrase(passphrase);
    let mut ciphertext = Vec::new();
    let mut writer = encryptor
        .wrap_output(&mut ciphertext)
        .map_err(|_| Error::engine("Could not initialize private-key protection"))?;
    writer
        .write_all(seed)
        .map_err(|_| Error::engine("Could not encrypt the private key"))?;
    writer
        .finish()
        .map_err(|_| Error::engine("Could not finish private-key protection"))?;
    Ok(ProtectedPrivateKeyFile {
        schema_version: 2,
        algorithm: "Ed25519".into(),
        protection: "age-scrypt-v1".into(),
        public_key_hex: hex::encode(public),
        fingerprint_sha256: fingerprint(&public),
        encrypted_seed_hex: hex::encode(ciphertext),
    })
}

fn unlock_seed(
    envelope: ProtectedPrivateKeyFile,
    passphrase: SecretString,
) -> Result<Zeroizing<[u8; 32]>> {
    if passphrase.expose_secret().is_empty()
        || passphrase.expose_secret().len() > MAX_PASSPHRASE_BYTES
    {
        return Err(Error::input(
            "Enter the passphrase for this protected private key",
        ));
    }
    let public = decode_exact::<32>(&envelope.public_key_hex, "public key")?;
    if envelope.fingerprint_sha256 != fingerprint(&public) {
        return Err(Error::input(
            "Private-key public fingerprint does not match",
        ));
    }
    let ciphertext = hex::decode(&envelope.encrypted_seed_hex)
        .map_err(|_| Error::input("Protected private-key ciphertext is malformed"))?;
    if ciphertext.len() > MAX_KEY_BYTES as usize {
        return Err(Error::input(
            "Protected private-key ciphertext is too large",
        ));
    }
    let decryptor = Decryptor::new_buffered(Cursor::new(ciphertext))
        .map_err(|_| Error::input("Protected private-key file is invalid"))?;
    let mut identity = age::scrypt::Identity::new(passphrase);
    // Bound the CPU and memory cost even when opening a hostile age header.
    identity.set_max_work_factor(22);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as _))
        .map_err(|_| {
            Error::input("Could not unlock private key; check the passphrase and file integrity")
        })?;
    let mut seed = Zeroizing::new([0u8; 32]);
    reader.read_exact(&mut *seed).map_err(|_| {
        Error::input("Could not unlock private key; check the passphrase and file integrity")
    })?;
    let mut trailing = [0u8; 1];
    let trailing_bytes = reader.read(&mut trailing).map_err(|_| {
        Error::input("Could not unlock private key; check the passphrase and file integrity")
    })?;
    if trailing_bytes != 0 {
        return Err(Error::input(
            "Protected private key has an invalid seed length",
        ));
    }
    let derived_public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    if derived_public != public {
        return Err(Error::input(
            "Protected private-key seed does not match its public key",
        ));
    }
    Ok(seed)
}

pub fn verify(input: &Path, options_json: &str, job: &Job) -> Result<Value> {
    if options_json.len() > 16 * 1024 {
        return Err(Error::input(
            "Signature verification settings exceed 16 KiB",
        ));
    }
    let options: VerifyOptions = serde_json::from_str(options_json).map_err(|_| {
        Error::input(
            "Parameter must be JSON with signature_path and optional trusted_public_key_path",
        )
    })?;
    if options.signature_path.is_empty() {
        return Err(Error::input("Choose a detached signature file"));
    }
    let signature_bytes = read_bounded(Path::new(&options.signature_path), MAX_SIGNATURE_BYTES)?;
    if signature_bytes.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
        return verify_sshsig(
            input,
            &signature_bytes,
            options.trusted_public_key_path.as_deref(),
            job,
        );
    }
    verify_legacy_json(
        input,
        &signature_bytes,
        options.trusted_public_key_path.as_deref(),
        job,
    )
}

fn verify_sshsig(
    input: &Path,
    signature_bytes: &[u8],
    trusted_public_key_path: Option<&str>,
    job: &Job,
) -> Result<Value> {
    let signature = ssh_key::SshSig::from_pem(signature_bytes)
        .map_err(|_| Error::input("Detached signature is not a valid OpenSSH SSHSIG file"))?;
    if signature.version() != ssh_key::SshSig::VERSION
        || signature.namespace() != SSHSIG_NAMESPACE
        || signature.hash_alg() != ssh_key::HashAlg::Sha512
        || signature.algorithm() != ssh_key::Algorithm::Ed25519
        || !signature.reserved().is_empty()
    {
        return Err(Error::input(
            "Unsupported OpenSSH signature version, namespace, algorithm, or reserved data",
        ));
    }
    let public_bytes: [u8; 32] = signature
        .public_key()
        .ed25519()
        .ok_or_else(|| Error::input("OpenSSH signature does not contain an Ed25519 key"))?
        .as_ref()
        .try_into()
        .map_err(|_| Error::input("OpenSSH signature contains an invalid Ed25519 key"))?;
    let public = VerifyingKey::from_bytes(&public_bytes)
        .map_err(|_| Error::input("OpenSSH signature contains an invalid Ed25519 key"))?;
    if let Some(path) = trusted_public_key_path {
        let trusted = trusted_public_key(Path::new(path))?;
        if trusted != public_bytes {
            return Err(Error::input(
                "Signature key does not match the selected trusted public key",
            ));
        }
    }
    let (sha256, sha512, bytes) = digest_file(input, job)?;
    let message = sshsig_message(SSHSIG_NAMESPACE, &sha512)?;
    let signature_array: [u8; 64] = signature
        .signature_bytes()
        .try_into()
        .map_err(|_| Error::input("OpenSSH Ed25519 signature has an invalid length"))?;
    public
        .verify(&message, &Ed25519Signature::from_bytes(&signature_array))
        .map_err(|_| Error::input("Detached signature verification failed"))?;
    Ok(json!({
        "format": "OpenSSH SSHSIG v1",
        "namespace": SSHSIG_NAMESPACE,
        "algorithm": "Ed25519",
        "verified": true,
        "file_bytes": bytes,
        "sha256": hex::encode(sha256),
        "signer_fingerprint_sha256": fingerprint(&public_bytes),
        "trusted_key_matched": trusted_public_key_path.is_some(),
    }))
}

fn verify_legacy_json(
    input: &Path,
    signature_bytes: &[u8],
    trusted_public_key_path: Option<&str>,
    job: &Job,
) -> Result<Value> {
    let envelope: SignatureFile = serde_json::from_slice(&signature_bytes)
        .map_err(|_| Error::input("Detached signature is not a valid File Studio signature"))?;
    if envelope.schema_version != 1
        || envelope.algorithm != "Ed25519"
        || envelope.message_format != "file-studio-sha256-v1"
    {
        return Err(Error::input(
            "Unsupported detached signature version or algorithm",
        ));
    }
    let public_bytes = decode_exact::<32>(&envelope.public_key_hex, "public key")?;
    let public = VerifyingKey::from_bytes(&public_bytes)
        .map_err(|_| Error::input("Signature contains an invalid Ed25519 public key"))?;
    let actual_fingerprint = fingerprint(&public_bytes);
    if envelope.fingerprint_sha256 != actual_fingerprint {
        return Err(Error::input(
            "Signature public-key fingerprint does not match",
        ));
    }

    if let Some(path) = trusted_public_key_path {
        if trusted_public_key(Path::new(path))? != public_bytes {
            return Err(Error::input(
                "Signature key does not match the selected trusted public key",
            ));
        }
    }

    let signature_bytes = decode_exact::<64>(&envelope.signature_hex, "signature")?;
    let signature = Ed25519Signature::from_bytes(&signature_bytes);
    let (digest, _, bytes) = digest_file(input, job)?;
    if bytes != envelope.file_bytes || hex::encode(digest) != envelope.sha256 {
        return Err(Error::input(
            "Signed file size or SHA-256 digest does not match",
        ));
    }
    public
        .verify(&signed_message(bytes, &digest), &signature)
        .map_err(|_| Error::input("Detached signature verification failed"))?;
    Ok(json!({
        "format": "File Studio JSON signature v1",
        "schema_version": 1,
        "algorithm": "Ed25519",
        "verified": true,
        "file_bytes": bytes,
        "sha256": envelope.sha256,
        "signer_fingerprint_sha256": actual_fingerprint,
        "trusted_key_matched": trusted_public_key_path.is_some(),
    }))
}

fn trusted_public_key(path: &Path) -> Result<[u8; 32]> {
    let encoded = read_bounded(path, MAX_KEY_BYTES)?;
    if let Ok(openssh) = std::str::from_utf8(&encoded) {
        if openssh.trim_start().starts_with("ssh-ed25519 ") {
            let key = ssh_key::PublicKey::from_openssh(openssh)
                .map_err(|_| Error::input("Trusted OpenSSH public key is invalid"))?;
            return key
                .key_data()
                .ed25519()
                .ok_or_else(|| Error::input("Trusted OpenSSH key is not Ed25519"))?
                .as_ref()
                .try_into()
                .map_err(|_| Error::input("Trusted OpenSSH public key has an invalid length"));
        }
    }
    let trusted: PublicKeyFile = serde_json::from_slice(&encoded)
        .map_err(|_| Error::input("Trusted public-key file is invalid"))?;
    if trusted.schema_version != 1 || trusted.algorithm != "Ed25519" {
        return Err(Error::input("Unsupported trusted public-key format"));
    }
    let bytes = decode_exact::<32>(&trusted.public_key_hex, "trusted public key")?;
    if trusted.fingerprint_sha256 != fingerprint(&bytes) {
        return Err(Error::input(
            "Trusted public-key fingerprint does not match",
        ));
    }
    Ok(bytes)
}

fn digest_file(path: &Path, job: &Job) -> Result<([u8; 32], [u8; 64], u64)> {
    let before = fs::symlink_metadata(path)?;
    if !before.is_file() || before.file_type().is_symlink() || before.len() > MAX_FILE_BYTES {
        return Err(Error::input(
            "Choose a regular, non-symlink file up to 4 GiB",
        ));
    }
    let mut file = File::open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file()
        || opened.len() != before.len()
        || opened.modified()? != before.modified()?
    {
        return Err(Error::input("File changed while it was being opened"));
    }
    let mut hasher = Sha256::new();
    let mut hasher512 = Sha512::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        job.check()?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .ok_or_else(|| Error::input("File size overflow"))?;
        if total > before.len() || total > MAX_FILE_BYTES {
            return Err(Error::input("File grew while being processed"));
        }
        hasher.update(&buffer[..count]);
        hasher512.update(&buffer[..count]);
        job.progress(total, before.len());
    }
    let after = file.metadata()?;
    let path_after = fs::symlink_metadata(path)?;
    if total != before.len()
        || after.len() != before.len()
        || after.modified()? != before.modified()?
        || path_after.len() != before.len()
        || path_after.modified()? != before.modified()?
    {
        return Err(Error::input("File changed during signature processing"));
    }
    Ok((hasher.finalize().into(), hasher512.finalize().into(), total))
}

fn openssh_private_key(seed: &[u8; 32]) -> Result<ssh_key::PrivateKey> {
    let keypair = ssh_key::private::Ed25519Keypair::from_seed(seed);
    ssh_key::PrivateKey::new(
        ssh_key::private::KeypairData::Ed25519(keypair),
        "File Studio",
    )
    .map_err(|_| Error::engine("Could not construct OpenSSH Ed25519 key"))
}

/// Encode the OpenSSH PROTOCOL.sshsig signing preimage around the SHA-512
/// digest of the original file. Strings use RFC 4251's uint32-length prefix.
fn sshsig_message(namespace: &str, digest: &[u8; 64]) -> Result<Vec<u8>> {
    let namespace_len = u32::try_from(namespace.len())
        .map_err(|_| Error::input("OpenSSH signature namespace is too long"))?;
    let digest_len = u32::try_from(digest.len())
        .map_err(|_| Error::input("OpenSSH signature digest is too long"))?;
    let mut message = Vec::with_capacity(6 + 4 + namespace.len() + 4 + 4 + 6 + 4 + digest.len());
    message.extend_from_slice(b"SSHSIG");
    message.extend_from_slice(&namespace_len.to_be_bytes());
    message.extend_from_slice(namespace.as_bytes());
    message.extend_from_slice(&0u32.to_be_bytes()); // reserved
    message.extend_from_slice(&6u32.to_be_bytes());
    message.extend_from_slice(b"sha512");
    message.extend_from_slice(&digest_len.to_be_bytes());
    message.extend_from_slice(digest);
    Ok(message)
}

fn signed_message(bytes: u64, digest: &[u8; 32]) -> Vec<u8> {
    let mut message = Vec::with_capacity(MESSAGE_DOMAIN.len() + 8 + digest.len());
    message.extend_from_slice(MESSAGE_DOMAIN);
    message.extend_from_slice(&bytes.to_be_bytes());
    message.extend_from_slice(digest);
    message
}

fn fingerprint(public: &[u8; 32]) -> String {
    hex::encode(Sha256::digest(public))
}

fn decode_exact<const N: usize>(value: &str, label: &str) -> Result<[u8; N]> {
    let bytes =
        hex::decode(value).map_err(|_| Error::input(format!("Invalid {label} encoding")))?;
    bytes
        .try_into()
        .map_err(|_| Error::input(format!("Invalid {label} length")))
}

fn load_private(path: &Path, passphrase: String) -> Result<LoadedPrivateKey> {
    // Move user-entered secret text into age's zeroizing wrapper immediately.
    let passphrase = SecretString::from(passphrase);
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(Error::input(
            "Private key must be a regular, non-symlink file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(Error::input(
                "Private key permissions are too broad; restrict access to its owner",
            ));
        }
    }
    let encoded = Zeroizing::new(read_bounded(path, MAX_KEY_BYTES)?);
    let value: serde_json::Value = serde_json::from_slice(&encoded)
        .map_err(|_| Error::input("Private-key file is invalid"))?;
    let version = value["schema_version"].as_u64();
    match version {
        Some(1) => {
            let mut key: PrivateKeyFile = serde_json::from_value(value)
                .map_err(|_| Error::input("Legacy private-key file is invalid"))?;
            if key.algorithm != "Ed25519" {
                return Err(Error::input("Unsupported private-key algorithm"));
            }
            let seed_hex = Zeroizing::new(std::mem::take(&mut key.private_seed_hex));
            let mut seed = Zeroizing::new(decode_exact::<32>(&seed_hex, "private key")?);
            let signing = SigningKey::from_bytes(&seed);
            seed.zeroize();
            Ok(LoadedPrivateKey {
                signing,
                legacy_plaintext: true,
            })
        }
        Some(2) => {
            let envelope: ProtectedPrivateKeyFile = serde_json::from_value(value)
                .map_err(|_| Error::input("Protected private-key file is invalid"))?;
            if envelope.algorithm != "Ed25519" || envelope.protection != "age-scrypt-v1" {
                return Err(Error::input("Unsupported private-key protection format"));
            }
            let seed = unlock_seed(envelope, passphrase)?;
            Ok(LoadedPrivateKey {
                signing: SigningKey::from_bytes(&seed),
                legacy_plaintext: false,
            })
        }
        _ => Err(Error::input("Unsupported private-key schema version")),
    }
}

#[cfg(windows)]
fn ensure_private_output_parent(path: &Path) -> Result<()> {
    let profile = std::env::var_os("USERPROFILE").ok_or_else(|| {
        Error::input("Cannot locate the Windows user profile for private key output")
    })?;
    let profile = fs::canonicalize(profile)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent)?;
    if !parent.starts_with(profile) {
        return Err(Error::input(
            "Save private key files inside your Windows user profile",
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn ensure_private_output_parent(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn detached_ed25519_sign_and_verify_and_reject_tampering() {
        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("private.json");
        let public_path = directory.path().join("public.pub");
        let signature_path = directory.path().join("file.sig");
        let input = directory.path().join("payload.bin");
        let passphrase = "correct horse battery".to_owned();
        fs::write(&input, b"signed content\0\xff").unwrap();
        let generated = generate_key(&key_path, passphrase.clone()).unwrap();
        assert_eq!(generated["private_key_encrypted"], true);
        assert_eq!(generated["protection"], "age scrypt passphrase encryption");
        let key_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&key_path).unwrap()).unwrap();
        assert_eq!(key_json["schema_version"], 2);
        assert!(key_json.get("private_seed_hex").is_none());
        assert!(key_json.get("encrypted_seed_hex").is_some());
        assert!(!String::from_utf8_lossy(&fs::read(&key_path).unwrap()).contains(&passphrase));
        assert!(generate_key(&directory.path().join("short.json"), "short".into()).is_err());
        assert!(!directory.path().join("short.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        export_public(&key_path, &public_path, passphrase.clone()).unwrap();
        assert!(
            String::from_utf8_lossy(&fs::read(&public_path).unwrap()).starts_with("ssh-ed25519 ")
        );
        let exported_public = fs::read(&public_path).unwrap();
        assert!(export_public(&key_path, &public_path, passphrase.clone()).is_err());
        assert_eq!(fs::read(&public_path).unwrap(), exported_public);
        assert_eq!(fs::read(&input).unwrap(), b"signed content\0\xff");
        sign(
            &input,
            &signature_path,
            &key_path,
            passphrase.clone(),
            &Job::new(),
        )
        .unwrap();
        let options = serde_json::json!({"signature_path":signature_path,"trusted_public_key_path":public_path}).to_string();
        let verified = verify(&input, &options, &Job::new()).unwrap();
        assert_eq!(verified["verified"], true);
        assert_eq!(verified["trusted_key_matched"], true);
        assert!(sign(
            &input,
            &directory.path().join("wrong.sig"),
            &key_path,
            "incorrect passphrase".into(),
            &Job::new()
        )
        .is_err());
        fs::write(&input, b"tampered").unwrap();
        assert!(verify(&input, &options, &Job::new()).is_err());
    }

    #[test]
    fn signature_refuses_overwrite_and_wrong_trusted_key() {
        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("private.json");
        let other_key_path = directory.path().join("other.json");
        let public_path = directory.path().join("public.pub");
        let input = directory.path().join("payload.txt");
        let signature_path = directory.path().join("payload.sig");
        fs::write(&input, b"data").unwrap();
        let passphrase = "correct horse battery".to_owned();
        generate_key(&key_path, passphrase.clone()).unwrap();
        generate_key(&other_key_path, passphrase.clone()).unwrap();
        export_public(&key_path, &public_path, passphrase.clone()).unwrap();
        sign(
            &input,
            &signature_path,
            &key_path,
            passphrase.clone(),
            &Job::new(),
        )
        .unwrap();
        let original = fs::read(&signature_path).unwrap();
        assert!(sign(
            &input,
            &signature_path,
            &key_path,
            passphrase.clone(),
            &Job::new()
        )
        .is_err());
        assert_eq!(fs::read(&signature_path).unwrap(), original);
        export_public(
            &other_key_path,
            &directory.path().join("wrong.pub"),
            passphrase,
        )
        .unwrap();
        let wrong = serde_json::json!({"signature_path":signature_path,"trusted_public_key_path":directory.path().join("wrong.pub")}).to_string();
        assert!(verify(&input, &wrong, &Job::new()).is_err());
    }

    #[test]
    fn legacy_plaintext_keys_remain_readable_and_migrate_without_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let legacy_path = directory.path().join("legacy.json");
        let protected_path = directory.path().join("protected.json");
        let public_path = directory.path().join("public.json");
        let seed = [7u8; 32];
        let legacy = serde_json::json!({
            "schema_version": 1,
            "algorithm": "Ed25519",
            "private_seed_hex": hex::encode(seed),
        });
        let legacy_bytes = serde_json::to_vec(&legacy).unwrap();
        fs::write(&legacy_path, &legacy_bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&legacy_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let password = "migrate this signing key".to_owned();
        let migration =
            protect_legacy_key(&legacy_path, &protected_path, password.clone()).unwrap();
        assert_eq!(migration["schema_version"], 2);
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
        assert!(protect_legacy_key(&legacy_path, &protected_path, password.clone()).is_err());
        assert!(export_public(&protected_path, &public_path, password.clone()).is_ok());
        let loaded = load_private(&legacy_path, String::new()).unwrap();
        assert!(loaded.legacy_plaintext);
        let protected = load_private(&protected_path, password).unwrap();
        assert!(!protected.legacy_plaintext);
        assert_eq!(
            loaded.signing.verifying_key(),
            protected.signing.verifying_key()
        );
    }

    #[test]
    fn protected_key_rejects_wrong_passphrase_tampering_and_broad_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("private.json");
        let public_path = directory.path().join("public.json");
        let password = "correct horse battery".to_owned();
        generate_key(&key_path, password.clone()).unwrap();
        assert!(export_public(&key_path, &public_path, "wrong password here".into()).is_err());

        let mut encoded: serde_json::Value =
            serde_json::from_slice(&fs::read(&key_path).unwrap()).unwrap();
        let mut ciphertext = encoded["encrypted_seed_hex"].as_str().unwrap().to_owned();
        let first = ciphertext.as_bytes()[0];
        ciphertext.replace_range(0..1, if first == b'0' { "1" } else { "0" });
        encoded["encrypted_seed_hex"] = ciphertext.into();
        let corrupted = directory.path().join("corrupted.json");
        fs::write(&corrupted, serde_json::to_vec(&encoded).unwrap()).unwrap();
        assert!(load_private(&corrupted, password.clone()).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_private(&key_path, password).is_err());
            assert_eq!(
                fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
    }

    #[test]
    fn published_ssh_key_sshsig_vector_verifies() {
        // Published in ssh-key 0.6.7's MIT OR Apache-2.0 test suite at
        // tests/sshsig.rs (RustCrypto/SSH); this proves parsing and verification
        // against a vector not produced by this application.
        let public = ssh_key::PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti user@example.com",
        )
        .unwrap();
        let signature = ssh_key::SshSig::from_pem(
            "-----BEGIN SSH SIGNATURE-----\nU1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgsz6u836i33yqAQ3v3qNOJB9l8b\nUppPQ+0UMn9cVKq2IAAAAHZXhhbXBsZQAAAAAAAAAGc2hhNTEyAAAAUwAAAAtzc2gtZWQy\nNTUxOQAAAEBPEav+tMGNnox4MuzM7rlHyVBajCn8B0kAyiOWwPKprNsG3i6X+voz/WCSik\n/FowYwqhgCABUJSvRX3AERVBUP\n-----END SSH SIGNATURE-----\n",
        )
        .unwrap();
        assert_eq!(public.verify("example", b"testing", &signature), Ok(()));
        assert!(public.verify("example", b"tampered", &signature).is_err());
    }

    #[test]
    fn legacy_json_signature_v1_remains_verifiable() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("legacy-payload");
        let signature_path = directory.path().join("legacy.sig.json");
        let contents = b"legacy signed bytes";
        fs::write(&input, contents).unwrap();
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        let public = signing.verifying_key().to_bytes();
        let digest: [u8; 32] = Sha256::digest(contents).into();
        let old_signature = signing.sign(&signed_message(contents.len() as u64, &digest));
        let envelope = SignatureFile {
            schema_version: 1,
            algorithm: "Ed25519".into(),
            message_format: "file-studio-sha256-v1".into(),
            file_bytes: contents.len() as u64,
            sha256: hex::encode(digest),
            public_key_hex: hex::encode(public),
            fingerprint_sha256: fingerprint(&public),
            signature_hex: hex::encode(old_signature.to_bytes()),
        };
        fs::write(&signature_path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        let options = serde_json::json!({"signature_path":signature_path}).to_string();
        let report = verify(&input, &options, &Job::new()).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["format"], "File Studio JSON signature v1");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sshsig_roundtrips_with_openssh_ssh_keygen() {
        use std::process::{Command, Stdio};

        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("payload.txt");
        let protected_key = directory.path().join("file-studio-private.json");
        let public_key = directory.path().join("file-studio.pub");
        let signature = directory.path().join("payload.txt.sig");
        let allowed_signers = directory.path().join("allowed_signers");
        let passphrase = "correct horse battery".to_owned();
        fs::write(&file, "OpenSSH SSHSIG interoperability test\n").unwrap();
        generate_key(&protected_key, passphrase.clone()).unwrap();
        export_public(&protected_key, &public_key, passphrase.clone()).unwrap();
        sign(&file, &signature, &protected_key, passphrase, &Job::new()).unwrap();
        let public_line = fs::read_to_string(&public_key).unwrap();
        fs::write(
            &allowed_signers,
            format!("file-studio-test namespaces=\"{SSHSIG_NAMESPACE}\" {public_line}"),
        )
        .unwrap();
        let mut verify = Command::new("ssh-keygen")
            .args([
                "-Y",
                "verify",
                "-f",
                allowed_signers.to_str().unwrap(),
                "-I",
                "file-studio-test",
                "-n",
                SSHSIG_NAMESPACE,
                "-s",
                signature.to_str().unwrap(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hosted Linux check must provide OpenSSH ssh-keygen");
        verify
            .stdin
            .take()
            .unwrap()
            .write_all(&fs::read(&file).unwrap())
            .unwrap();
        let result = verify.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "OpenSSH rejected File Studio SSHSIG: {}",
            String::from_utf8_lossy(&result.stderr)
        );

        // Verify the reverse direction: OpenSSH produces the signature and
        // File Studio accepts it using its ordinary verification operation.
        let openssh_private = directory.path().join("openssh-ed25519");
        let external_file = directory.path().join("external-payload.txt");
        fs::write(&external_file, fs::read(&file).unwrap()).unwrap();
        let generated = Command::new("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "interop",
                "-f",
                openssh_private.to_str().unwrap(),
            ])
            .status()
            .expect("hosted Linux check must provide OpenSSH ssh-keygen");
        assert!(generated.success());
        let external_signature = Command::new("ssh-keygen")
            .args([
                "-Y",
                "sign",
                "-f",
                openssh_private.to_str().unwrap(),
                "-n",
                SSHSIG_NAMESPACE,
                external_file.to_str().unwrap(),
            ])
            .status()
            .expect("hosted Linux check must provide OpenSSH ssh-keygen");
        assert!(external_signature.success());
        let external_sig_path = directory.path().join("external-payload.txt.sig");
        let external_public = directory.path().join("openssh-ed25519.pub");
        let options = serde_json::json!({
            "signature_path": external_sig_path,
            "trusted_public_key_path": external_public,
        })
        .to_string();
        assert_eq!(
            verify(&external_file, &options, &Job::new()).unwrap()["verified"],
            true
        );
    }
}
