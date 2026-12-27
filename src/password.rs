//! Passwords the keeper makes for bridges, and their hashes.

use base64::Engine;
use base64::prelude::BASE64_STANDARD_NO_PAD;
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use crate::random;

const ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ";

/// The hash of a password. A fast one will do, and needs no salt: twelve random letters are 69
/// bits, which nobody goes through.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PasswordHash(String);

impl PasswordHash {
    fn of(password: &str) -> Self {
        Self(BASE64_STANDARD_NO_PAD.encode(digest(&SHA256, password.as_bytes())))
    }

    pub fn is_of(&self, password: &str) -> bool {
        *self == Self::of(password)
    }
}

/// A new password, like `k7Hq-wP2m-xR9d`, and its hash.
pub fn mint() -> Result<(String, PasswordHash), String> {
    let part = || random::letters(ALPHABET, 4);
    let password = format!("{}-{}-{}", part()?, part()?, part()?);
    let hash = PasswordHash::of(&password);
    Ok((password, hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_opens_its_own_hash_alone() {
        let (password, hash) = mint().unwrap();
        let (other, _) = mint().unwrap();
        assert_eq!(password.len(), 14, "{password}");
        assert!(hash.is_of(&password));
        assert!(!hash.is_of(&other));
        assert!(!hash.is_of(""));
        assert!(!hash.is_of(&hash.0));
    }
}
