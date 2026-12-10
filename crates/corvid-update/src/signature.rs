use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, VerifyingKey};

const MANIFEST_SIGNATURE_DOMAIN: &[u8] = b"corvid-release-manifest-v1\n";

pub fn parse_public_key_hex(hex_str: &str) -> Result<[u8; 32]> {
    let decoded = hex::decode(hex_str.trim()).context("decoding Ed25519 public key hex")?;
    decoded
        .try_into()
        .map_err(|_| anyhow::anyhow!("Ed25519 public key must be 32 bytes"))
}

pub fn verify_manifest_signature(
    manifest_bytes: &[u8],
    signature_hex: &str,
    public_key: &[u8; 32],
) -> Result<()> {
    let key = VerifyingKey::from_bytes(public_key)
        .map_err(|_| anyhow::anyhow!("invalid Ed25519 public key"))?;
    let sig_bytes: [u8; 64] = hex::decode(signature_hex.trim())
        .context("decoding release manifest signature hex")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("release manifest signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&sig_bytes);

    let mut message = Vec::with_capacity(MANIFEST_SIGNATURE_DOMAIN.len() + manifest_bytes.len());
    message.extend_from_slice(MANIFEST_SIGNATURE_DOMAIN);
    message.extend_from_slice(manifest_bytes);

    key.verify_strict(&message, &signature)
        .map_err(|_| anyhow::anyhow!("release manifest signature verification failed"))?;
    Ok(())
}

pub(crate) fn configured_release_public_key() -> Result<Option<[u8; 32]>> {
    if let Some(raw) = option_env!("CORVID_RELEASE_SIGNING_PUBLIC_KEY")
        && !raw.trim().is_empty()
    {
        return parse_public_key_hex(raw).map(Some);
    }
    match std::env::var("CORVID_RELEASE_SIGNING_PUBLIC_KEY") {
        Ok(raw) if !raw.trim().is_empty() => parse_public_key_hex(&raw).map(Some),
        Ok(_) => Ok(None),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => {
            ensure!(false, "invalid CORVID_RELEASE_SIGNING_PUBLIC_KEY: {error}");
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_domain_separated_ed25519_manifest_signature() {
        // RFC 8032 test key 1 (seed = 9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60)
        // Public key: d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a
        use ed25519_dalek::{Signer, SigningKey};

        let signing_key = SigningKey::from_bytes(&[
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec,
            0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03,
            0x1c, 0xae, 0x7f, 0x60,
        ]);
        let public_key = signing_key.verifying_key().to_bytes();
        let manifest = br#"{"schema_version":1,"version":"0.17.0"}"#;

        let mut msg = Vec::new();
        msg.extend_from_slice(MANIFEST_SIGNATURE_DOMAIN);
        msg.extend_from_slice(manifest);
        let sig_hex = hex::encode(signing_key.sign(&msg).to_bytes());

        verify_manifest_signature(manifest, &sig_hex, &public_key).unwrap();
        assert!(verify_manifest_signature(b"tampered", &sig_hex, &public_key).is_err());
        assert!(verify_manifest_signature(manifest, &sig_hex, &[0u8; 32]).is_err());
        assert!(parse_public_key_hex("not-hex").is_err());
    }
}
