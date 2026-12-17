//! The secret that binds a dashboard login to a device.

/// Length in raw bytes of the client-generated device binding secret.
pub(crate) const BINDING_SECRET_BYTES: usize = 32;

/// Decode a base64url-encoded device binding secret from the wire.
pub(crate) fn decode_binding_secret(s: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
    use base64::Engine;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| URL_SAFE.decode(trimmed))
        .ok()?;
    if decoded.len() == BINDING_SECRET_BYTES {
        Some(decoded)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_binding_secret_accepts_only_a_full_url_safe_secret() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let raw = [0xAB; BINDING_SECRET_BYTES];
        assert_eq!(
            decode_binding_secret(&URL_SAFE_NO_PAD.encode(raw)).as_deref(),
            Some(&raw[..])
        );
        for wrong_length in [
            URL_SAFE_NO_PAD.encode([0xAB; 16]),
            URL_SAFE_NO_PAD.encode([0xAB; 64]),
        ] {
            assert!(decode_binding_secret(&wrong_length).is_none());
        }
        for garbage in ["", "!@#$%^&*()"] {
            assert!(decode_binding_secret(garbage).is_none());
        }
    }
}
