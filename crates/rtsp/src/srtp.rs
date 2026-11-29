//! SRTP keying (SDES) support.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use webrtc_srtp::context::Context;
use webrtc_srtp::protection_profile::ProtectionProfile;

use crate::error::RtspError;

/// Master key length for `AES_CM_128_HMAC_SHA1_80`.
const KEY_LEN: usize = 16;
/// Master salt length for `AES_CM_128_HMAC_SHA1_80`.
const SALT_LEN: usize = 14;

/// Per-session SRTP keying material advertised through SDP.
#[derive(Clone)]
pub struct CryptoOffer {
    key: [u8; KEY_LEN],
    salt: [u8; SALT_LEN],
    inline: String,
}

impl CryptoOffer {
    /// Generates fresh keying material from the OS CSPRNG.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::Internal`] when the system RNG fails.
    pub fn generate() -> Result<Self, RtspError> {
        let mut material = [0_u8; KEY_LEN + SALT_LEN];
        getrandom::fill(&mut material)
            .map_err(|error| RtspError::Internal(format!("no entropy for SRTP key: {error}")))?;

        let mut key = [0_u8; KEY_LEN];
        key.copy_from_slice(&material[..KEY_LEN]);
        let mut salt = [0_u8; SALT_LEN];
        salt.copy_from_slice(&material[KEY_LEN..]);

        Ok(Self {
            key,
            salt,
            inline: BASE64.encode(material),
        })
    }

    /// The `a=crypto` SDP attribute (without the trailing CRLF).
    #[must_use]
    pub fn sdp_attribute(&self) -> String {
        format!("a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{}", self.inline)
    }

    /// Creates an SRTP context used for the outbound stream.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::Internal`] if the keying material is rejected.
    pub fn context(&self) -> Result<Context, RtspError> {
        Context::new(
            &self.key,
            &self.salt,
            ProtectionProfile::Aes128CmHmacSha1_80,
            None,
            None,
        )
        .map_err(|error| RtspError::Internal(format!("SRTP context: {error}")))
    }
}

impl std::fmt::Debug for CryptoOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CryptoOffer(***)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdp_attribute_has_expected_shape() {
        let crypto = CryptoOffer::generate().expect("crypto");
        let attribute = crypto.sdp_attribute();
        assert!(attribute.starts_with("a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:"));
        // 30 bytes of keying material encode to exactly 40 base64 characters.
        assert_eq!(attribute.rsplit(':').next().map(str::len), Some(40));
    }

    #[test]
    fn each_offer_is_unique() {
        let a = CryptoOffer::generate().expect("crypto");
        let b = CryptoOffer::generate().expect("crypto");
        assert_ne!(a.sdp_attribute(), b.sdp_attribute());
    }

    #[test]
    fn encrypts_and_decrypts_rtp() {
        let offer = CryptoOffer::generate().expect("crypto");
        let mut sender = offer.context().expect("sender");
        let mut receiver = offer.context().expect("receiver");

        let mut packet = vec![0x80, 96, 0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 9];
        packet.extend_from_slice(&[1, 2, 3, 4, 5]);

        let encrypted = sender.encrypt_rtp(&packet).expect("encrypt");
        assert_ne!(&encrypted[..], &packet[..]);
        let decrypted = receiver.decrypt_rtp(&encrypted).expect("decrypt");
        assert_eq!(&decrypted[..], &packet[..]);
    }
}
