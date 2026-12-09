//! Pairing token generation and constant-time comparison.

/// Generates a fresh pairing token: 32 bytes of CSPRNG output as 64 lowercase
/// hex characters.
///
/// Two UUIDv4s supply 244 random bits from the OS CSPRNG (the UUID variant and
/// version bits are fixed), which is the same order of entropy as 32 random
/// bytes and never blocks on entropy sources.
pub fn generate_token() -> String {
    let mut token = String::with_capacity(64);
    for _ in 0..2 {
        token.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    token
}

/// Returns `existing` when it is already a valid token, otherwise mints one.
///
/// A corrupt stored value can never reach the server as a weak secret.
pub fn ensure_token(existing: &str) -> String {
    if is_valid_token(existing) {
        existing.to_string()
    } else {
        generate_token()
    }
}

fn is_valid_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Constant-time token comparison.
///
/// The length check is unavoidable, but the byte comparison is an XOR fold so
/// a timing side channel cannot recover the secret one byte at a time. Never
/// replace this with `==`.
pub(crate) fn token_matches(provided: &str, expected: &str) -> bool {
    let provided = provided.as_bytes();
    let expected = expected.as_bytes();
    if provided.len() != expected.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in provided.iter().zip(expected) {
        difference |= left ^ right;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_64_lowercase_hex_chars() {
        let token = generate_token();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(token, token.to_ascii_lowercase());
        assert_ne!(token, generate_token());
    }

    #[test]
    fn ensure_token_keeps_valid_values_and_replaces_invalid_ones() {
        let valid = "a".repeat(64);
        assert_eq!(ensure_token(&valid), valid);
        // Uppercase hex is not the canonical form the Rust server uses.
        assert_ne!(ensure_token(&"A".repeat(64)), "A".repeat(64));
        assert_eq!(ensure_token("short").len(), 64);
        assert_eq!(ensure_token("").len(), 64);
    }

    #[test]
    fn token_comparison_is_exact() {
        let token = "0123456789abcdef".repeat(4);
        assert!(token_matches(&token, &token));
        assert!(!token_matches(&token, &"0".repeat(64)));
        assert!(!token_matches("short", &token));
        assert!(!token_matches("", &token));
    }
}
