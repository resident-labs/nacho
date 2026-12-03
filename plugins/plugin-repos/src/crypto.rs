use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::host::HostError;
use crate::model::{RepoBundlesPayload, RepoIndexPayload, SignedRepoIndex};

pub(crate) fn verify_index(
    index: &SignedRepoIndex,
    pinned_key: Option<&str>,
    expected_fingerprint: Option<&str>,
) -> Result<(String, String), HostError> {
    if index.format_version != 1 {
        return Err(HostError::new(
            "unsupported_format",
            format!("unsupported repo index format {}", index.format_version),
        ));
    }
    let pub_hex = index.repo.public_key.trim().to_ascii_lowercase();
    if let Some(pinned) = pinned_key.map(str::trim).filter(|s| !s.is_empty())
        && !pinned.eq_ignore_ascii_case(&pub_hex)
    {
        return Err(HostError::new(
            "key_mismatch",
            "repository public key does not match pinned key",
        ));
    }
    let pub_bytes = decode_hex(&pub_hex)?;
    let pub_arr: [u8; 32] = pub_bytes
        .try_into()
        .map_err(|_| HostError::new("invalid_key", "public key must be 32 bytes"))?;
    let fp = fingerprint(&pub_arr);
    if let Some(expected) = expected_fingerprint
        .map(normalize_fingerprint)
        .filter(|s| !s.is_empty())
        && normalize_fingerprint(&fp) != expected
    {
        return Err(HostError::new(
            "fingerprint_mismatch",
            format!("repository fingerprint mismatch: got {fp}"),
        ));
    }
    let verifying = VerifyingKey::from_bytes(&pub_arr)
        .map_err(|err| HostError::new("invalid_key", err.to_string()))?;
    let sig_bytes = decode_hex(index.signature.trim())?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HostError::new("invalid_signature", "signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&sig_arr);
    let canonical = canonical_payload_bytes(index)?;
    verifying
        .verify_strict(&canonical, &signature)
        .map_err(|err| HostError::new("bad_signature", format!("signature rejected: {err}")))?;
    verify_bundles_signature(index, &verifying)?;
    Ok((pub_hex, fp))
}

fn verify_bundles_signature(
    index: &SignedRepoIndex,
    verifying: &VerifyingKey,
) -> Result<(), HostError> {
    if index.bundles.is_empty() && index.bundles_signature.is_none() {
        return Ok(());
    }
    let Some(sig_hex) = index
        .bundles_signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(HostError::new(
            "missing_bundles_signature",
            "repository index with bundles is missing bundles_signature",
        ));
    };
    let sig_bytes = decode_hex(sig_hex)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HostError::new("invalid_signature", "bundles signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&sig_arr);
    let canonical = canonical_bundles_payload_bytes(index)?;
    verifying
        .verify_strict(&canonical, &signature)
        .map_err(|err| {
            HostError::new("bad_signature", format!("bundles signature rejected: {err}"))
        })?;
    Ok(())
}

pub(crate) fn canonical_payload_bytes(index: &SignedRepoIndex) -> Result<Vec<u8>, HostError> {
    let payload = RepoIndexPayload {
        format_version: index.format_version,
        repo: index.repo.clone(),
        generated_at: index.generated_at.clone(),
        plugins: index.plugins.clone(),
    };
    serde_json::to_vec(&payload).map_err(|err| HostError::new("encode", err.to_string()))
}

pub(crate) fn canonical_bundles_payload_bytes(
    index: &SignedRepoIndex,
) -> Result<Vec<u8>, HostError> {
    let payload = RepoBundlesPayload {
        format_version: index.format_version,
        repo_url: index.repo.url.clone(),
        public_key: index.repo.public_key.clone(),
        generated_at: index.generated_at.clone(),
        bundles: index.bundles.clone(),
    };
    serde_json::to_vec(&payload).map_err(|err| HostError::new("encode", err.to_string()))
}

pub(crate) fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), HostError> {
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(HostError::new(
            "checksum_mismatch",
            format!("wasm sha256 mismatch: expected {}, got {actual}", expected_hex.trim()),
        ));
    }
    Ok(())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex(&digest)
}

pub(crate) fn fingerprint_from_hex(pubkey_hex: &str) -> String {
    decode_hex(pubkey_hex.trim())
        .map(|bytes| fingerprint(&bytes))
        .unwrap_or_default()
}

pub(crate) fn fingerprint(pubkey_bytes: &[u8]) -> String {
    let digest = Sha256::digest(pubkey_bytes);
    let hex = encode_hex(&digest[..16]).to_ascii_uppercase();
    hex.as_bytes()
        .chunks(4)
        .filter_map(|chunk| std::str::from_utf8(chunk).ok())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn normalize_fingerprint(input: &str) -> String {
    input
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .map(|ch| ch.to_ascii_uppercase())
        .collect()
}

pub(crate) fn is_compatible(min_required: &str, host_version: &str) -> bool {
    let min = min_required.trim();
    if min.is_empty() {
        return true;
    }
    parse_semver(host_version) >= parse_semver(min)
}

pub(crate) fn is_newer(candidate: &str, installed: &str) -> bool {
    parse_semver(candidate) > parse_semver(installed)
}

fn parse_semver(version: &str) -> (u64, u64, u64) {
    let core = version
        .trim()
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or_default();
    let mut parts = core.split('.').map(|part| part.parse::<u64>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    (major, minor, patch)
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn decode_hex(input: &str) -> Result<Vec<u8>, HostError> {
    if !input.len().is_multiple_of(2) {
        return Err(HostError::new("invalid_hex", "hex string must have even length"));
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    for pair in input.as_bytes().as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(ch: u8) -> Result<u8, HostError> {
    match ch {
        b'0'..=b'9' => Ok(ch - b'0'),
        b'a'..=b'f' => Ok(ch - b'a' + 10),
        b'A'..=b'F' => Ok(ch - b'A' + 10),
        _ => Err(HostError::new(
            "invalid_hex",
            format!("invalid hex char: {}", ch as char),
        )),
    }
}
