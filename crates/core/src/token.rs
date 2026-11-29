//! Capability tokens embedded in stream URLs.
//!
//! A token is a bearer credential: anyone who knows it can read the stream.
//! That keeps URLs usable by players that do not support RTSP digest auth, at
//! the cost of treating logs and screenshots as sensitive.

use std::fmt;

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

/// Number of characters in a generated token.
pub const TOKEN_LEN: usize = 16;

/// Unambiguous alphanumeric alphabet (base62).
const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Largest multiple of [`ALPHABET`] length that fits in a byte. Bytes at or
/// above this value are rejected to avoid modulo bias.
const REJECTION_THRESHOLD: u8 = 248;

/// Opaque, URL-safe stream capability token.
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StreamToken(String);

impl StreamToken {
    /// Generates a token from the operating system CSPRNG.
    ///
    /// # Errors
    ///
    /// Returns an error if the system random number generator is unavailable.
    pub fn generate() -> Result<Self, TokenError> {
        let mut out = String::with_capacity(TOKEN_LEN);
        let mut buf = [0_u8; TOKEN_LEN * 2];

        while out.len() < TOKEN_LEN {
            getrandom::fill(&mut buf).map_err(|_| TokenError::NoEntropy)?;
            for &byte in &buf {
                if byte < REJECTION_THRESHOLD {
                    out.push(char::from(ALPHABET[usize::from(byte % 62)]));
                    if out.len() == TOKEN_LEN {
                        break;
                    }
                }
            }
        }

        Ok(Self(out))
    }

    /// Validates a token received from a configuration file or a request path.
    ///
    /// Tokens must be 8 to 64 characters long and purely alphanumeric.
    ///
    /// # Errors
    ///
    /// Returns [`TokenError::Invalid`] when the shape is not acceptable.
    pub fn parse(value: impl Into<String>) -> Result<Self, TokenError> {
        let value = value.into();
        let valid_len = (8..=64).contains(&value.len());
        let valid_chars = value.bytes().all(|b| b.is_ascii_alphanumeric());
        if valid_len && valid_chars {
            Ok(Self(value))
        } else {
            Err(TokenError::Invalid)
        }
    }

    /// Returns the token as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Compares a candidate token in constant time with respect to its contents.
    ///
    /// Length differences are not secret: they are observable in the request
    /// path anyway.
    pub fn verify(&self, candidate: &str) -> bool {
        let expected = self.0.as_bytes();
        let actual = candidate.as_bytes();
        if expected.len() != actual.len() {
            return false;
        }
        expected.ct_eq(actual).into()
    }
}

impl fmt::Display for StreamToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for StreamToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StreamToken(***)")
    }
}

impl PartialEq for StreamToken {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && bool::from(self.0.as_bytes().ct_eq(other.0.as_bytes()))
    }
}

impl Eq for StreamToken {}

impl TryFrom<String> for StreamToken {
    type Error = TokenError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<StreamToken> for String {
    fn from(value: StreamToken) -> Self {
        value.0
    }
}

impl AsRef<str> for StreamToken {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Errors produced while creating or validating a [`StreamToken`].
#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum TokenError {
    /// The token does not have the expected shape.
    #[error("token must be 8-64 alphanumeric ASCII characters")]
    Invalid,
    /// The operating system random number generator failed.
    #[error("no entropy available from the operating system")]
    NoEntropy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_have_expected_shape() {
        let token = StreamToken::generate().expect("rng must work");
        assert_eq!(token.as_str().len(), TOKEN_LEN);
        assert!(token.as_str().bytes().all(|b| b.is_ascii_alphanumeric()));
    }

    #[test]
    fn generated_tokens_are_not_repeated() {
        let a = StreamToken::generate().expect("rng must work");
        let b = StreamToken::generate().expect("rng must work");
        assert_ne!(a, b);
    }

    #[test]
    fn parse_rejects_short_values() {
        assert_eq!(StreamToken::parse("abc"), Err(TokenError::Invalid));
    }

    #[test]
    fn parse_rejects_path_separators() {
        assert_eq!(StreamToken::parse("abc/defgh"), Err(TokenError::Invalid));
    }

    #[test]
    fn parse_accepts_alphanumeric() {
        assert!(StreamToken::parse("hyL3UvKLhYoJeNSv").is_ok());
    }

    #[test]
    fn verify_accepts_only_the_exact_token() {
        let token = StreamToken::parse("hyL3UvKLhYoJeNSv").expect("valid");
        assert!(token.verify("hyL3UvKLhYoJeNSv"));
        assert!(!token.verify("hyL3UvKLhYoJeNSW"));
        assert!(!token.verify("hyL3UvKLhYoJeNS"));
    }

    #[test]
    fn debug_does_not_leak_the_token() {
        let token = StreamToken::parse("hyL3UvKLhYoJeNSv").expect("valid");
        assert!(!format!("{token:?}").contains("hyL3UvKLhYoJeNSv"));
    }

    #[test]
    fn serde_roundtrip_preserves_value() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Holder {
            token: StreamToken,
        }

        let holder = Holder {
            token: StreamToken::parse("hyL3UvKLhYoJeNSv").expect("valid"),
        };
        let encoded = toml::to_string(&holder).expect("serialize");
        let decoded: Holder = toml::from_str(&encoded).expect("deserialize");
        assert!(decoded.token.verify("hyL3UvKLhYoJeNSv"));
    }
}
