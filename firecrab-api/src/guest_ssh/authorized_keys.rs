//! Validation of extra OpenSSH public keys a pool adds to its members.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// Most extra keys one pool may carry.
pub const MAX_POOL_SSH_KEYS: usize = 32;
/// Longest single authorized_keys line accepted.
const MAX_KEY_LINE_BYTES: usize = 16 * 1024;

/// Key types whose blob starts with the type name itself.
const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ssh-dss",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// Why a candidate key was refused. The message names the entry index but
/// never repeats key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKeyError {
    /// Zero-based index in the submitted list.
    pub index: usize,
    /// Human-readable reason.
    pub reason: String,
}

impl std::fmt::Display for SshKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "entry {}: {}", self.index, self.reason)
    }
}

fn err(index: usize, reason: impl Into<String>) -> SshKeyError {
    SshKeyError {
        index,
        reason: reason.into(),
    }
}

/// Reads the SSH wire string at OFFSET, returning it and the next offset.
fn wire_string(blob: &[u8], offset: usize) -> Option<(&[u8], usize)> {
    let len_bytes: [u8; 4] = blob.get(offset..offset + 4)?.try_into().ok()?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    let start = offset + 4;
    let end = start.checked_add(len)?;
    Some((blob.get(start..end)?, end))
}

/// Validates one authorized_keys line and returns its canonical form
/// (type, base64, optional comment) plus the decoded blob used for deduplication.
fn parse_one(index: usize, raw: &str) -> Result<(String, Vec<u8>), SshKeyError> {
    if raw.contains('\n') || raw.contains('\r') {
        return Err(err(index, "must be a single line"));
    }
    if raw.chars().any(char::is_control) {
        return Err(err(index, "must not contain control characters"));
    }
    if raw.len() > MAX_KEY_LINE_BYTES {
        return Err(err(index, "is too long"));
    }
    let line = raw.trim_matches([' ', '\t']);
    if line.is_empty() {
        return Err(err(index, "is empty"));
    }
    if line.contains("PRIVATE KEY") {
        return Err(err(index, "is a private key; supply the .pub public key"));
    }
    let key_type = line.split([' ', '\t']).next().unwrap_or_default();
    if !KEY_TYPES.contains(&key_type) {
        return Err(err(
            index,
            "must start with a supported key type (authorized_keys options are not allowed)",
        ));
    }
    let rest = line[key_type.len()..].trim_start_matches([' ', '\t']);
    let (encoded, comment) = match rest.find([' ', '\t']) {
        Some(at) => (&rest[..at], rest[at..].trim()),
        None => (rest, ""),
    };
    if encoded.is_empty() {
        return Err(err(index, "is missing the base64 key data"));
    }
    let blob = STANDARD
        .decode(encoded)
        .map_err(|_| err(index, "has invalid base64 key data"))?;
    let (inner_type, _) =
        wire_string(&blob, 0).ok_or_else(|| err(index, "has a truncated key blob"))?;
    if inner_type != key_type.as_bytes() {
        return Err(err(index, "key type does not match its key data"));
    }
    // Re-encode so padding variants of the same key compare equal.
    let canonical_blob = STANDARD.encode(&blob);
    let canonical = if comment.is_empty() {
        format!("{key_type} {canonical_blob}")
    } else {
        format!("{key_type} {canonical_blob} {comment}")
    };
    Ok((canonical, blob))
}

/// Validates a list of public keys, returning canonical lines with
/// duplicates (same key blob, any comment) removed, first occurrence kept.
pub fn normalize_public_keys(keys: &[String]) -> Result<Vec<String>, SshKeyError> {
    if keys.len() > MAX_POOL_SSH_KEYS {
        return Err(err(
            MAX_POOL_SSH_KEYS,
            format!("at most {MAX_POOL_SSH_KEYS} keys are allowed"),
        ));
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for (index, raw) in keys.iter().enumerate() {
        let (canonical, blob) = parse_one(index, raw)?;
        if !seen.contains(&blob) {
            seen.push(blob);
            out.push(canonical);
        }
    }
    Ok(out)
}

/// Appends pool keys after the operator key, each on its own line.
pub fn authorized_keys_file(operator_public: &[u8], extra: &[String]) -> Vec<u8> {
    let mut out = operator_public.to_vec();
    if extra.is_empty() {
        return out;
    }
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    for key in extra {
        out.extend_from_slice(key.as_bytes());
        out.push(b'\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob_for(inner_type: &str, fill: u8) -> Vec<u8> {
        let mut blob = Vec::new();
        blob.extend_from_slice(&(inner_type.len() as u32).to_be_bytes());
        blob.extend_from_slice(inner_type.as_bytes());
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&[fill; 32]);
        blob
    }

    fn ed25519(comment: &str, fill: u8) -> String {
        let line = format!(
            "ssh-ed25519 {}",
            STANDARD.encode(blob_for("ssh-ed25519", fill))
        );
        if comment.is_empty() {
            line
        } else {
            format!("{line} {comment}")
        }
    }

    #[test]
    fn accepts_a_valid_key_and_keeps_its_comment() {
        let key = ed25519("pecos-yeti-sandbox", 7);
        assert_eq!(
            normalize_public_keys(std::slice::from_ref(&key)).unwrap(),
            vec![key]
        );
    }

    #[test]
    fn rejects_newlines_inside_an_entry() {
        let key = format!("{A}\n{B}", A = ed25519("", 7), B = ed25519("", 8));
        let error = normalize_public_keys(&[key]).unwrap_err();
        assert!(error.reason.contains("single line"), "{error}");
    }

    #[test]
    fn rejects_option_injection() {
        let key = format!("command=\"id\" {K}", K = ed25519("", 7));
        let error = normalize_public_keys(&[key]).unwrap_err();
        assert!(error.reason.contains("options"), "{error}");
        let key = format!("no-pty,{K}", K = ed25519("", 7));
        assert!(normalize_public_keys(&[key]).is_err());
        let key = format!("from=\"*\" {K}", K = ed25519("", 7));
        assert!(normalize_public_keys(&[key]).is_err());
    }

    #[test]
    fn rejects_private_keys() {
        let error =
            normalize_public_keys(&["-----BEGIN OPENSSH PRIVATE KEY-----".to_owned()]).unwrap_err();
        assert!(error.reason.contains("private key"), "{error}");
    }

    #[test]
    fn rejects_mismatched_and_invalid_blobs() {
        let mismatched = format!("ssh-ed25519 {}", STANDARD.encode(blob_for("ssh-rsa", 1)));
        assert!(normalize_public_keys(&[mismatched]).is_err());
        assert!(normalize_public_keys(&["ssh-ed25519 !!!".to_owned()]).is_err());
        assert!(normalize_public_keys(&["ssh-ed25519".to_owned()]).is_err());
        assert!(normalize_public_keys(&["ssh-ed25519 AAAA".to_owned()]).is_err());
    }

    #[test]
    fn dedupes_the_same_key_with_different_comments() {
        let keys = vec![ed25519("one", 7), ed25519("two", 7), ed25519("", 8)];
        assert_eq!(
            normalize_public_keys(&keys).unwrap(),
            vec![ed25519("one", 7), ed25519("", 8)]
        );
    }

    #[test]
    fn rejects_more_keys_than_the_limit() {
        let keys: Vec<String> = (0..=MAX_POOL_SSH_KEYS)
            .map(|i| ed25519("", i as u8))
            .collect();
        assert!(normalize_public_keys(&keys).is_err());
    }

    #[test]
    fn appends_extra_keys_on_their_own_lines() {
        let file = authorized_keys_file(
            b"ssh-ed25519 AAAA operator",
            &["ssh-ed25519 BBBB pecos".into()],
        );
        assert_eq!(
            String::from_utf8(file).unwrap(),
            "ssh-ed25519 AAAA operator\nssh-ed25519 BBBB pecos\n"
        );
        assert_eq!(authorized_keys_file(b"op\n", &[]), b"op\n");
    }
}
