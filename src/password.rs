//! Passwords the keeper makes for bridges, and their hashes.

use serde::{Deserialize, Serialize};

use crate::random;

/// The user name every protected bridge asks for.
pub const USER: &str = "bifrost";

const ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ";

/// Twelve letters of the alphabet are 69 bits, which no cost has to make up for.
const COST: u32 = 6;

/// A bcrypt hash, as the proxy takes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PasswordHash(String);

impl PasswordHash {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A new password, like `k7Hq-wP2m-xR9d`, and its hash.
pub fn mint() -> Result<(String, PasswordHash), String> {
    let part = || random::letters(ALPHABET, 4);
    let password = format!("{}-{}-{}", part()?, part()?, part()?);
    let hash = bcrypt::hash(&password, COST)
        .map_err(|error| format!("cannot hash a password: {error}"))?;
    Ok((password, PasswordHash(hash)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_opens_its_own_hash_alone() {
        let (password, hash) = mint().unwrap();
        let (other, _) = mint().unwrap();
        assert_eq!(password.len(), 14, "{password}");
        assert!(hash.as_str().starts_with("$2b$06$"));
        assert!(bcrypt::verify(&password, hash.as_str()).unwrap());
        assert!(!bcrypt::verify(&other, hash.as_str()).unwrap());
    }
}
