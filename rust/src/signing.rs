//! Friction-free Ed25519 constraint signing & key hygiene (`signing.rs`).
//!
//! Threat model (be honest about boundaries):
//! - On a single-user laptop where the same OS user owns `~/.memnos/owner.key` and Postgres,
//!   an unrestricted shell can read the key or write SQL directly; TTY prompts and agent-env checks
//!   guard against accidental self-approval, not a hostile same-user shell.
//! - Signatures provide real cryptographic guarantees in two settings:
//!   1. Shared or remote Memnos servers where `owner.key` stays on the owner's laptop and only
//!      the public key lives in `memnos_control.trusted_pubkeys` (write-admin registered).
//!   2. Read-time protection against row injection or content tampering (`pinned_constraints` +
//!      `enforce_cache`) when `signed_only = true`. Note: DB-level row deletion or rollback of
//!      `constraint_retired_at` is out of scope until signed tombstones are added.

use crate::config::config_dir;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub const RULE_SIG_PREFIX: &str = "ed25519:v1:";

pub fn owner_key_path() -> PathBuf {
    config_dir().join("owner.key")
}

pub fn owner_pub_path() -> PathBuf {
    config_dir().join("owner.pub")
}

pub fn pubkey_fingerprint(pk_bytes: &[u8; 32]) -> String {
    let digest = hex::encode(Sha256::digest(pk_bytes));
    format!("ed25519:{}", &digest[..16])
}

pub fn fingerprint_from_b64(public_key_b64: &str) -> Result<String, String> {
    let bytes = decode_pubkey_bytes(public_key_b64)?;
    Ok(pubkey_fingerprint(&bytes))
}

fn decode_pubkey_bytes(public_key_b64: &str) -> Result<[u8; 32], String> {
    let raw = public_key_b64
        .trim()
        .strip_prefix("ed25519:")
        .unwrap_or(public_key_b64.trim());
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|e| format!("invalid base64 public key: {}", e))?;
    if decoded.len() != 32 {
        return Err(format!(
            "invalid Ed25519 public key length {} (expected 32 bytes)",
            decoded.len()
        ));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&decoded);
    // Validate point decompression
    VerifyingKey::from_bytes(&arr).map_err(|e| format!("invalid Ed25519 public key: {}", e))?;
    Ok(arr)
}

fn validate_single_line_field(name: &str, value: &str) -> Result<(), String> {
    if value.contains('\n') || value.contains('\r') || value.contains('\0') {
        return Err(format!(
            "{} must not contain newlines or NUL bytes in signed canonical payload",
            name
        ));
    }
    Ok(())
}

/// Length-prefixed, newline-safe canonical bytes for signing a constraint rule.
/// Signs the EXACT stored bytes of `text` (no trimming or CRLF normalization).
pub fn canonical_rule_bytes(
    namespace: &str,
    subject: &str,
    text: &str,
) -> Result<Vec<u8>, String> {
    validate_single_line_field("namespace", namespace)?;
    validate_single_line_field("constraint_subject", subject)?;
    let mut buf = Vec::with_capacity(64 + namespace.len() + subject.len() + text.len());
    buf.extend_from_slice(b"memnos:rule:v1\n");
    buf.extend_from_slice(format!("{}:{}\n", namespace.len(), namespace).as_bytes());
    buf.extend_from_slice(format!("{}:{}\n", subject.len(), subject).as_bytes());
    buf.extend_from_slice(format!("{}:", text.len()).as_bytes());
    buf.extend_from_slice(text.as_bytes());
    Ok(buf)
}

/// Content-hash-bound canonical bytes for retiring/deleting a signed constraint rule.
/// Binding `sha256(exact_text)` prevents replay across ID reuse or DB restores.
pub fn canonical_retire_bytes(
    namespace: &str,
    id: &str,
    exact_text: &str,
) -> Result<Vec<u8>, String> {
    validate_single_line_field("namespace", namespace)?;
    validate_single_line_field("id", id)?;
    let content_hash = hex::encode(Sha256::digest(exact_text.as_bytes()));
    let mut buf = Vec::with_capacity(96 + namespace.len() + id.len());
    buf.extend_from_slice(b"memnos:retire:v1\n");
    buf.extend_from_slice(format!("{}:{}\n", namespace.len(), namespace).as_bytes());
    buf.extend_from_slice(format!("{}:{}\n", id.len(), id).as_bytes());
    buf.extend_from_slice(content_hash.as_bytes());
    Ok(buf)
}

pub struct OwnerKey {
    signing_key: SigningKey,
}

impl OwnerKey {
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        Self { signing_key }
    }

    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        Self {
            signing_key: SigningKey::from_bytes(&bytes),
        }
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn public_key_b64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.public_key_bytes())
    }

    pub fn fingerprint(&self) -> String {
        pubkey_fingerprint(&self.public_key_bytes())
    }

    pub fn sign_rule(&self, namespace: &str, subject: &str, text: &str) -> Result<String, String> {
        let msg = canonical_rule_bytes(namespace, subject, text)?;
        let sig: Signature = self.signing_key.sign(&msg);
        Ok(format!(
            "{}{}",
            RULE_SIG_PREFIX,
            base64::engine::general_purpose::STANDARD.encode(sig.to_bytes())
        ))
    }

    pub fn sign_retire(
        &self,
        namespace: &str,
        id: &str,
        exact_text: &str,
    ) -> Result<String, String> {
        let msg = canonical_retire_bytes(namespace, id, exact_text)?;
        let sig: Signature = self.signing_key.sign(&msg);
        Ok(format!(
            "{}{}",
            RULE_SIG_PREFIX,
            base64::engine::general_purpose::STANDARD.encode(sig.to_bytes())
        ))
    }

    pub fn save_at(&self, key_path: &Path, pub_path: &Path) -> Result<(), String> {
        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        let sec_b64 = base64::engine::general_purpose::STANDARD.encode(self.signing_key.to_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(key_path)
                .map_err(|e| format!("write {}: {}", key_path.display(), e))?;
            f.write_all(format!("ed25519-secret-v1:{}\n", sec_b64).as_bytes())
                .map_err(|e| format!("write {}: {}", key_path.display(), e))?;
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(key_path, fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        {
            fs::write(key_path, format!("ed25519-secret-v1:{}\n", sec_b64))
                .map_err(|e| format!("write {}: {}", key_path.display(), e))?;
        }
        fs::write(
            pub_path,
            format!("{} {}\n", self.fingerprint(), self.public_key_b64()),
        )
        .map_err(|e| format!("write {}: {}", pub_path.display(), e))?;
        Ok(())
    }

    /// Load existing owner key, refusing to load if group/world-readable on Unix.
    pub fn load_at(key_path: &Path) -> Result<Self, String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(key_path)
                .map_err(|e| format!("stat {}: {}", key_path.display(), e))?;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(format!(
                    "refusing to load {} with unsafe permissions {:04o} (group/world accessible) — fix with: chmod 600 {}",
                    key_path.display(),
                    mode,
                    key_path.display()
                ));
            }
        }
        let raw = fs::read_to_string(key_path)
            .map_err(|e| format!("read {}: {}", key_path.display(), e))?;
        let trimmed = raw.trim();
        let b64 = trimmed
            .strip_prefix("ed25519-secret-v1:")
            .unwrap_or(trimmed);
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("corrupt key file {}: {}", key_path.display(), e))?;
        if decoded.len() != 32 {
            return Err(format!(
                "corrupt key file {}: expected 32 bytes, got {}",
                key_path.display(),
                decoded.len()
            ));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&decoded);
        Ok(Self::from_secret_bytes(arr))
    }

    pub fn load_or_create_at(key_path: &Path, pub_path: &Path) -> Result<(Self, bool), String> {
        if key_path.exists() {
            Ok((Self::load_at(key_path)?, false))
        } else {
            let k = Self::generate();
            k.save_at(key_path, pub_path)?;
            Ok((k, true))
        }
    }

    pub fn rotate_at(key_path: &Path, pub_path: &Path) -> Result<(Self, Option<PathBuf>), String> {
        let mut backup = None;
        if key_path.exists() {
            let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
            let bak = key_path.with_extension(format!("key.{}.bak", ts));
            fs::copy(key_path, &bak).map_err(|e| format!("backup key: {}", e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&bak, fs::Permissions::from_mode(0o600));
            }
            backup = Some(bak);
        }
        let fresh = Self::generate();
        fresh.save_at(key_path, pub_path)?;
        Ok((fresh, backup))
    }
}

fn decode_sig(sig_str: &str) -> Result<Signature, String> {
    let b64 = sig_str
        .trim()
        .strip_prefix(RULE_SIG_PREFIX)
        .ok_or_else(|| "unsupported signature format (expected ed25519:v1:<base64>)".to_string())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("invalid signature base64: {}", e))?;
    let arr: [u8; 64] = bytes
        .try_into()
        .map_err(|_| "invalid Ed25519 signature length (expected 64 bytes)".to_string())?;
    Ok(Signature::from_bytes(&arr))
}

pub fn verify_rule_signature(
    public_key_b64: &str,
    namespace: &str,
    subject: &str,
    text: &str,
    rule_sig: &str,
) -> bool {
    let Ok(pk_bytes) = decode_pubkey_bytes(public_key_b64) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk_bytes) else {
        return false;
    };
    let Ok(sig) = decode_sig(rule_sig) else {
        return false;
    };
    let Ok(msg) = canonical_rule_bytes(namespace, subject, text) else {
        return false;
    };
    vk.verify_strict(&msg, &sig).is_ok()
}

pub fn verify_retire_signature(
    public_key_b64: &str,
    namespace: &str,
    id: &str,
    exact_text: &str,
    retire_sig: &str,
) -> bool {
    let Ok(pk_bytes) = decode_pubkey_bytes(public_key_b64) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk_bytes) else {
        return false;
    };
    let Ok(sig) = decode_sig(retire_sig) else {
        return false;
    };
    let Ok(msg) = canonical_retire_bytes(namespace, id, exact_text) else {
        return false;
    };
    vk.verify_strict(&msg, &sig).is_ok()
}

/// Verify a stored constraint row against the map of active `trusted_pubkeys` (`fingerprint -> pubkey_b64`).
pub fn verify_rule_against_keyset(
    trusted_pubkeys: &HashMap<String, String>,
    signed_by: Option<&str>,
    rule_sig: Option<&str>,
    namespace: &str,
    subject: &str,
    text: &str,
) -> bool {
    let Some(sig) = rule_sig.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Some(fp) = signed_by.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(pk) = trusted_pubkeys.get(fp) {
            return verify_rule_signature(pk, namespace, subject, text, sig);
        }
        return false;
    }
    trusted_pubkeys
        .values()
        .any(|pk| verify_rule_signature(pk, namespace, subject, text, sig))
}

pub fn enforce_rule_subject(enforce_level: &str, tool_matcher: &str) -> String {
    format!("enforce:{}:{}", enforce_level.trim(), tool_matcher.trim())
}

pub fn check_not_agent_subprocess(claude_env: bool, codex_env: bool) -> Result<(), String> {
    if claude_env || codex_env {
        return Err(
            "refusing interactive rule signing inside an agent subprocess (CLAUDECODE/CODEX_CI detected) — run `memnos review` directly in your own terminal".to_string(),
        );
    }
    Ok(())
}

/// Prompt interactively via `/dev/tty` (NOT stdin) so non-interactive agent subprocesses without a
/// controlling terminal fail closed instead of self-approving rules.
pub fn prompt_on_tty(prompt: &str) -> Result<String, String> {
    check_not_agent_subprocess(
        std::env::var_os("CLAUDECODE").is_some(),
        std::env::var_os("CODEX_CI").is_some(),
    )?;
    #[cfg(unix)]
    {
        let mut tty_out = fs::OpenOptions::new()
            .write(true)
            .open("/dev/tty")
            .map_err(|_| {
                "interactive terminal (/dev/tty) required to approve/sign rules — run `memnos review` directly in your terminal".to_string()
            })?;
        tty_out
            .write_all(prompt.as_bytes())
            .and_then(|_| tty_out.flush())
            .map_err(|e| format!("tty write failed: {}", e))?;
        let tty_in = fs::File::open("/dev/tty").map_err(|_| {
            "interactive terminal (/dev/tty) required to approve/sign rules".to_string()
        })?;
        let mut line = String::new();
        BufReader::new(tty_in)
            .read_line(&mut line)
            .map_err(|e| format!("tty read failed: {}", e))?;
        Ok(line.trim().to_string())
    }
    #[cfg(not(unix))]
    {
        print!("{}", prompt);
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("stdin read failed: {}", e))?;
        Ok(line.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn ed25519_rule_and_retire_signatures_verify_and_reject_tampering() {
        let owner = OwnerKey::generate();
        let attacker = OwnerKey::generate();
        let mut trusted = HashMap::new();
        trusted.insert(owner.fingerprint(), owner.public_key_b64());

        let ns = "proj:payments";
        let subj = "db-backups";
        let text = "Always verify pg_dump before upgrades.\nNever skip pg_restore --list.";

        let sig = owner.sign_rule(ns, subj, text).unwrap();
        assert!(sig.starts_with(RULE_SIG_PREFIX));
        assert!(verify_rule_against_keyset(
            &trusted,
            Some(&owner.fingerprint()),
            Some(&sig),
            ns,
            subj,
            text
        ));

        // Tampering with text, subject, namespace, or trailing whitespace MUST fail
        assert!(!verify_rule_against_keyset(
            &trusted,
            Some(&owner.fingerprint()),
            Some(&sig),
            ns,
            subj,
            "Always verify pg_dump before upgrades."
        ));
        assert!(!verify_rule_against_keyset(
            &trusted,
            Some(&owner.fingerprint()),
            Some(&sig),
            "proj:other",
            subj,
            text
        ));
        assert!(!verify_rule_against_keyset(
            &trusted,
            Some(&owner.fingerprint()),
            Some(&sig),
            ns,
            "other-subject",
            text
        ));

        // Signature from untrusted key MUST fail
        let fake_sig = attacker.sign_rule(ns, subj, text).unwrap();
        assert!(!verify_rule_against_keyset(
            &trusted,
            Some(&attacker.fingerprint()),
            Some(&fake_sig),
            ns,
            subj,
            text
        ));

        // Newline injection in namespace or subject MUST be rejected (no canonical ambiguity)
        assert!(owner.sign_rule("a\nb", "c", text).is_err());
        assert!(owner.sign_rule("a", "b\nc", text).is_err());

        // Retire signature is content-hash-bound (prevents ID reuse / restore replay)
        let retire_sig = owner.sign_retire(ns, "turn:42", text).unwrap();
        assert!(verify_retire_signature(
            &owner.public_key_b64(),
            ns,
            "turn:42",
            text,
            &retire_sig
        ));
        assert!(
            !verify_retire_signature(
                &owner.public_key_b64(),
                ns,
                "turn:42",
                "Different rule text that reused id 42",
                &retire_sig
            ),
            "retire signature must bind to exact row content hash"
        );

        // Enforce rule subject includes enforce_level so block -> ask downgrade fails verification
        let enf_subj_block = enforce_rule_subject("block", "Bash(*rm -rf*)");
        let enf_subj_ask = enforce_rule_subject("ask", "Bash(*rm -rf*)");
        let enf_sig = owner.sign_rule(ns, &enf_subj_block, "Block destructive rm").unwrap();
        assert!(verify_rule_against_keyset(
            &trusted,
            Some(&owner.fingerprint()),
            Some(&enf_sig),
            ns,
            &enf_subj_block,
            "Block destructive rm"
        ));
        assert!(
            !verify_rule_against_keyset(
                &trusted,
                Some(&owner.fingerprint()),
                Some(&enf_sig),
                ns,
                &enf_subj_ask,
                "Block destructive rm"
            ),
            "downgrading enforce_level from block to ask must fail signature verification"
        );

        // Agent subprocess guard refuses interactive signing when CLAUDECODE or CODEX_CI is set
        assert!(check_not_agent_subprocess(true, false).is_err());
        assert!(check_not_agent_subprocess(false, true).is_err());
        assert!(check_not_agent_subprocess(false, false).is_ok());
    }

    #[test]
    fn owner_key_file_enforces_0600_and_refuses_loose_permissions() {
        let tmp = env::temp_dir().join(format!("memnos-key-test-{}", std::process::id()));
        let key_path = tmp.join("owner.key");
        let pub_path = tmp.join("owner.pub");

        let (k1, created) = OwnerKey::load_or_create_at(&key_path, &pub_path).unwrap();
        assert!(created);
        let (k2, created2) = OwnerKey::load_or_create_at(&key_path, &pub_path).unwrap();
        assert!(!created2);
        assert_eq!(k1.fingerprint(), k2.fingerprint());
        assert_eq!(k1.public_key_b64(), k2.public_key_b64());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            // Loosening permissions to 0644 MUST cause load_at to refuse loading
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
            let err = OwnerKey::load_at(&key_path).err().unwrap();
            assert!(
                err.contains("unsafe permissions"),
                "expected permission guard error, got: {}",
                err
            );

            // Restoring 0600 allows rotation and preserves backup at 0600
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
            let (k3, bak) = OwnerKey::rotate_at(&key_path, &pub_path).unwrap();
            assert_ne!(k3.fingerprint(), k1.fingerprint());
            let bak_path = bak.unwrap();
            assert!(bak_path.is_file());
            let bak_mode = fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(bak_mode, 0o600);
        }

        let _ = fs::remove_dir_all(&tmp);
    }
}
