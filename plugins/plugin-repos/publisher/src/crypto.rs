use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoMeta {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    #[serde(default)]
    pub description: String,
    pub url: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPluginEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub min_contracts_version: String,
    pub wasm_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_wasm_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_accept: Option<String>,
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub source_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoBundleEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoIndexPayload {
    pub format_version: u32,
    pub repo: RepoMeta,
    pub generated_at: String,
    #[serde(default)]
    pub plugins: Vec<RepoPluginEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoBundlesPayload {
    pub format_version: u32,
    pub repo_url: String,
    pub public_key: String,
    pub generated_at: String,
    pub bundles: Vec<RepoBundleEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRepoIndex {
    pub format_version: u32,
    pub repo: RepoMeta,
    pub generated_at: String,
    #[serde(default)]
    pub plugins: Vec<RepoPluginEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundles: Vec<RepoBundleEntry>,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundles_signature: Option<String>,
}

pub fn generate_keypair() -> Result<(String, String, String), String> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).map_err(|err| format!("rng failed: {err}"))?;
    let signing = SigningKey::from_bytes(&seed);
    let verifying = signing.verifying_key();
    let priv_hex = encode_hex(&signing.to_bytes());
    let pub_hex = encode_hex(verifying.as_bytes());
    let fp = fingerprint(verifying.as_bytes());
    Ok((priv_hex, pub_hex, fp))
}

pub fn signing_key_from_hex(hex_str: &str) -> Result<SigningKey, String> {
    let bytes = decode_hex(hex_str.trim())?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "signing key must be 32 bytes (64 hex chars)".to_owned())?;
    Ok(SigningKey::from_bytes(&arr))
}

pub fn sign_payload(
    payload: RepoIndexPayload,
    bundles: Vec<RepoBundleEntry>,
    key: &SigningKey,
) -> Result<SignedRepoIndex, String> {
    let canonical =
        serde_json::to_vec(&payload).map_err(|err| format!("canonical encode: {err}"))?;
    let sig = key.sign(&canonical);
    let bundles_signature = if bundles.is_empty() {
        None
    } else {
        let bundles_payload = RepoBundlesPayload {
            format_version: payload.format_version,
            repo_url: payload.repo.url.clone(),
            public_key: payload.repo.public_key.clone(),
            generated_at: payload.generated_at.clone(),
            bundles: bundles.clone(),
        };
        let bundles_canonical = serde_json::to_vec(&bundles_payload)
            .map_err(|err| format!("bundles canonical encode: {err}"))?;
        Some(encode_hex(&key.sign(&bundles_canonical).to_bytes()))
    };
    Ok(SignedRepoIndex {
        format_version: payload.format_version,
        repo: payload.repo,
        generated_at: payload.generated_at,
        plugins: payload.plugins,
        bundles,
        signature: encode_hex(&sig.to_bytes()),
        bundles_signature,
    })
}

pub fn verify_signed(index: &SignedRepoIndex) -> Result<String, String> {
    let pub_bytes = decode_hex(index.repo.public_key.trim())?;
    let pub_arr: [u8; 32] = pub_bytes
        .try_into()
        .map_err(|_| "public key must be 32 bytes".to_owned())?;
    let verifying =
        VerifyingKey::from_bytes(&pub_arr).map_err(|err| format!("invalid public key: {err}"))?;
    let sig_bytes = decode_hex(index.signature.trim())?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "signature must be 64 bytes".to_owned())?;
    let signature = Signature::from_bytes(&sig_arr);
    let payload = RepoIndexPayload {
        format_version: index.format_version,
        repo: index.repo.clone(),
        generated_at: index.generated_at.clone(),
        plugins: index.plugins.clone(),
    };
    let canonical =
        serde_json::to_vec(&payload).map_err(|err| format!("canonical encode: {err}"))?;
    verifying
        .verify_strict(&canonical, &signature)
        .map_err(|err| format!("signature verification failed: {err}"))?;
    verify_bundles_sig(index, &verifying)?;
    Ok(fingerprint(&pub_arr))
}

fn verify_bundles_sig(index: &SignedRepoIndex, verifying: &VerifyingKey) -> Result<(), String> {
    if index.bundles.is_empty() && index.bundles_signature.is_none() {
        return Ok(());
    }
    let sig_hex = index
        .bundles_signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing bundles_signature".to_owned())?;
    let sig_bytes = decode_hex(sig_hex)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "bundles signature must be 64 bytes".to_owned())?;
    let signature = Signature::from_bytes(&sig_arr);
    let bundles_payload = RepoBundlesPayload {
        format_version: index.format_version,
        repo_url: index.repo.url.clone(),
        public_key: index.repo.public_key.clone(),
        generated_at: index.generated_at.clone(),
        bundles: index.bundles.clone(),
    };
    let canonical = serde_json::to_vec(&bundles_payload)
        .map_err(|err| format!("bundles canonical encode: {err}"))?;
    verifying
        .verify_strict(&canonical, &signature)
        .map_err(|err| format!("bundles signature verification failed: {err}"))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex(&digest)
}

pub fn fingerprint(pubkey_bytes: &[u8]) -> String {
    let digest = Sha256::digest(pubkey_bytes);
    let hex = encode_hex(&digest[..16]).to_ascii_uppercase();
    hex.as_bytes()
        .chunks(4)
        .filter_map(|chunk| std::str::from_utf8(chunk).ok())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn decode_hex(input: &str) -> Result<Vec<u8>, String> {
    if !input.len().is_multiple_of(2) {
        return Err("hex string must have even length".to_owned());
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    let bytes = input.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(ch: u8) -> Result<u8, String> {
    match ch {
        b'0'..=b'9' => Ok(ch - b'0'),
        b'a'..=b'f' => Ok(ch - b'a' + 10),
        b'A'..=b'F' => Ok(ch - b'A' + 10),
        _ => Err(format!("invalid hex char: {}", ch as char)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_and_verifies_auth_metadata_and_omits_none_fields() {
        let key = SigningKey::from_bytes(&[3u8; 32]);
        let pub_hex = encode_hex(key.verifying_key().as_bytes());
        let plain = RepoIndexPayload {
            format_version: 1,
            repo: RepoMeta {
                name: "Public".to_owned(),
                owner: String::new(),
                description: String::new(),
                url: "https://pub.test".to_owned(),
                public_key: pub_hex.clone(),
                auth: None,
            },
            generated_at: "1".to_owned(),
            plugins: vec![],
        };
        let signed_plain = sign_payload(plain, vec![], &key).expect("sign plain");
        let plain_json = serde_json::to_string(&signed_plain).expect("json");
        assert!(!plain_json.contains("\"auth\""));
        assert!(!plain_json.contains("\"bundles\""));
        assert!(!plain_json.contains("\"bundles_signature\""));
        verify_signed(&signed_plain).expect("verify plain");

        let authed = RepoIndexPayload {
            format_version: 1,
            repo: RepoMeta {
                name: "Private".to_owned(),
                owner: "Acme Corp".to_owned(),
                description: String::new(),
                url: "https://priv.test".to_owned(),
                public_key: pub_hex,
                auth: Some(serde_json::json!({
                    "required_for": "artifacts",
                    "allowed_hosts": ["api.github.com"],
                    "methods": [{ "kind": "account_provider", "label": "GitHub", "account_id": "github" }]
                })),
            },
            generated_at: "1".to_owned(),
            plugins: vec![RepoPluginEntry {
                id: "acme.p".to_owned(),
                name: "P".to_owned(),
                version: "1.0.0".to_owned(),
                summary: String::new(),
                category: "tools".to_owned(),
                provides: vec![],
                requires: vec![],
                min_contracts_version: "0.1.0".to_owned(),
                wasm_url: "https://github.com/a/b/releases/download/v1/p.wasm".to_owned(),
                auth_wasm_url: Some("https://api.github.com/repos/a/b/releases/assets/1".to_owned()),
                auth_accept: Some("application/octet-stream".to_owned()),
                sha256: sha256_hex(b"wasm"),
                size_bytes: 4,
                source_url: String::new(),
            }],
        };
        let signed_authed = sign_payload(authed, vec![], &key).expect("sign authed");
        verify_signed(&signed_authed).expect("verify authed");
    }

    #[test]
    fn signs_and_verifies_bundles_preserving_pre_pr_index_signature() {
        let key = SigningKey::from_bytes(&[4u8; 32]);
        let pub_hex = encode_hex(key.verifying_key().as_bytes());
        let payload = RepoIndexPayload {
            format_version: 1,
            repo: RepoMeta {
                name: "Bundles".to_owned(),
                owner: "Acme".to_owned(),
                description: String::new(),
                url: "https://bundles.test".to_owned(),
                public_key: pub_hex,
                auth: None,
            },
            generated_at: "1".to_owned(),
            plugins: vec![],
        };
        let bundles = vec![RepoBundleEntry {
            id: "acme.bundle".to_owned(),
            name: "Acme Bundle".to_owned(),
            version: "1.0.0".to_owned(),
            summary: "Bundle".to_owned(),
            category: "tools".to_owned(),
            plugins: vec!["acme.p".to_owned()],
            source_url: String::new(),
        }];
        let signed = sign_payload(payload.clone(), bundles, &key).expect("sign bundles");
        let json = serde_json::to_string(&signed).expect("json");
        assert!(json.contains("\"bundles\""));
        assert!(json.contains("\"bundles_signature\""));
        verify_signed(&signed).expect("verify bundles");

        let pre_pr_bytes = serde_json::to_vec(&payload).expect("pre-pr bytes");
        let sig_arr: [u8; 64] = decode_hex(&signed.signature)
            .expect("hex")
            .try_into()
            .expect("64 bytes");
        key.verifying_key()
            .verify_strict(&pre_pr_bytes, &Signature::from_bytes(&sig_arr))
            .expect("pre-pr client must verify index with bundles");
    }
}
