//! Stateless guest tokens: `base64(label).hmac_sha256(secret, label)`.
//!
//! Ticket 07's decision, and the reason it beat a stored token: the daemon keeps
//! one secret, `cang` mints a token locally from it, and a daemon restart does
//! not invalidate every living guest because the secret outlives the process.

use crate::runtime::digest::{constant_time_eq, hmac_hex};

/// Mint the token a guest carrying `label` presents.
pub(crate) fn mint(secret: &[u8], label: &str) -> String {
    format!(
        "{}.{}",
        encode_label(label),
        hmac_hex(secret, label.as_bytes())
    )
}

/// The label a token proves, or `None` when it was not minted with `secret`.
pub(crate) fn verify(secret: &[u8], token: &str) -> Option<String> {
    let (encoded, mac) = token.split_once('.')?;
    let label = decode_label(encoded)?;
    let expected = mint(secret, &label);
    let (_, expected_mac) = expected.split_once('.')?;
    if constant_time_eq(mac.as_bytes(), expected_mac.as_bytes()) {
        Some(label)
    } else {
        None
    }
}

fn encode_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for byte in label.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => out.push(*byte as char),
            // A label is a hostname, so this never fires; the escape keeps the
            // token's first segment unambiguous if that ever changes.
            other => out.push_str(&format!("%{other:02x}")),
        }
    }
    out
}

fn decode_label(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = encoded.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"a-test-secret";

    #[test]
    fn a_minted_token_verifies_to_its_label() {
        let token = mint(SECRET, "cang-myrepo");
        assert_eq!(verify(SECRET, &token).as_deref(), Some("cang-myrepo"));
        assert!(
            token.starts_with("cang-myrepo."),
            "the label is readable so a client can debug without the secret: {token}"
        );
    }

    #[test]
    fn another_secret_does_not_verify() {
        let token = mint(SECRET, "cang-myrepo");
        assert_eq!(verify(b"a-different-secret", &token), None);
    }

    #[test]
    fn a_tampered_label_does_not_verify() {
        let token = mint(SECRET, "cang-myrepo");
        let (_, mac) = token.split_once('.').expect("token shape");
        let forged = format!("cang-other.{mac}");
        assert_eq!(verify(SECRET, &forged), None);
    }

    #[test]
    fn rubbish_is_rejected_rather_than_panicking() {
        assert_eq!(verify(SECRET, ""), None);
        assert_eq!(verify(SECRET, "no-dot"), None);
        assert_eq!(verify(SECRET, "label."), None);
        assert_eq!(verify(SECRET, "%zz.bad"), None);
    }

    #[test]
    fn a_label_needing_an_escape_round_trips() {
        let token = mint(SECRET, "cang a");
        assert_eq!(verify(SECRET, &token).as_deref(), Some("cang a"));
    }
}
