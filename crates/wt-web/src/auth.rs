//! Codes and credentials. Both are random and stored only as a hash.

use std::time::Duration;

use sha2::{Digest as _, Sha256};

/// How long a sign-in code works.
pub const CODE_LIFE: Duration = Duration::from_secs(10 * 60);
/// Letters and digits nobody mistakes for another one.
const CODE_LETTERS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
/// About 40 bits, for five tries in ten minutes.
const CODE_LENGTH: usize = 8;

pub(crate) fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A code as `wt web pair` shows it: `K7QM-4TXR`.
pub fn new_code() -> std::io::Result<String> {
    let mut code = String::new();
    while code.len() < CODE_LENGTH {
        let mut byte = [0];
        getrandom::fill(&mut byte).map_err(std::io::Error::other)?;
        // Bytes past the last whole multiple would favour the first letters.
        let limit = 256 / CODE_LETTERS.len() * CODE_LETTERS.len();
        if usize::from(byte[0]) < limit {
            code.push(char::from(
                CODE_LETTERS[usize::from(byte[0]) % CODE_LETTERS.len()],
            ));
        }
    }
    code.insert(CODE_LENGTH / 2, '-');
    Ok(code)
}

/// The stored form of a code, however it was typed: `k7qm 4txr` is the same.
pub fn pairing_code_hash(code: &str) -> String {
    let code: String = code
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|letter| letter.to_ascii_uppercase())
        .collect();
    digest(&format!("wt web code {code}"))
}

/// A phone's credential: 256 random bits.
pub(crate) fn new_token() -> std::io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_the_same_however_it_is_typed() {
        let code = new_code().unwrap();
        assert_eq!(code.len(), CODE_LENGTH + 1);
        let typed = format!(" {} ", code.to_lowercase().replace('-', " "));
        assert_eq!(pairing_code_hash(&typed), pairing_code_hash(&code));
        assert_ne!(new_code().unwrap(), code);
    }
}
