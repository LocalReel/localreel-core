//! One-time pairing codes.
//!
//! A person types a server address, a username and a password onto a phone
//! keyboard, over text that is a LAN IP — and when it fails they get a network
//! error that names none of it. Pairing replaces that with a code shown by the
//! console: the phone proves it can see the screen, and receives the same device
//! token a password sign-in would have produced.
//!
//! The code is a password with a very short life, so it is treated like one:
//! 120 seconds, one use, minted only by an administrator. Nothing else in the
//! system hands out a credential this way, so the rules live in one place.

use std::collections::HashMap;
use std::sync::Mutex;

/// How long a code stays valid. Long enough to scan, short enough that a
/// photograph of the screen is worthless by the time it is used.
pub const TTL_SECS: i64 = 120;

/// How many unused codes may be outstanding. Each mint is an administrator
/// action, but the map is bounded so a stuck client cannot grow it without end.
const MAX_CODES: usize = 64;

/// No `I`, `O`, `0` or `1`: the code is read aloud and typed by hand.
const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug)]
struct Pending {
    user_id: i64,
    username: String,
    expires_at: i64,
}

#[derive(Debug, Clone)]
pub struct Minted {
    /// `K7M2-QX9F`, grouped so it can be read off a screen.
    pub code: String,
    pub expires_at: i64,
}

#[derive(Debug, Default)]
pub struct PairingStore {
    codes: Mutex<HashMap<String, Pending>>,
}

impl PairingStore {
    /// Mint a code for `user_id`. Any earlier code for that account is dropped:
    /// asking twice should not leave two live credentials.
    pub fn mint(&self, user_id: i64, username: &str, now: i64) -> Minted {
        let mut codes = self.codes.lock().unwrap_or_else(|error| error.into_inner());
        codes.retain(|_, pending| pending.expires_at > now && pending.user_id != user_id);
        while codes.len() >= MAX_CODES {
            // Evict the soonest to expire; the map is at most 64 entries.
            let Some(oldest) = codes
                .iter()
                .min_by_key(|(_, pending)| pending.expires_at)
                .map(|(code, _)| code.clone())
            else {
                break;
            };
            codes.remove(&oldest);
        }

        let code = generate();
        let expires_at = now + TTL_SECS;
        codes.insert(
            normalise(&code),
            Pending {
                user_id,
                username: username.to_string(),
                expires_at,
            },
        );
        Minted {
            code: display(&code),
            expires_at,
        }
    }

    /// Spend a code. `None` when it is unknown, expired or already used.
    pub fn redeem(&self, code: &str, now: i64) -> Option<(i64, String)> {
        let key = normalise(code);
        let mut codes = self.codes.lock().unwrap_or_else(|error| error.into_inner());
        let pending = codes.remove(&key)?;
        if pending.expires_at <= now {
            return None;
        }
        Some((pending.user_id, pending.username))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.codes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

/// Eight characters from a 32-symbol alphabet: 40 bits. Brute force is also
/// bounded by the 120-second life and by the login limiter's per-IP budget.
fn generate() -> String {
    let bytes = uuid::Uuid::new_v4();
    bytes
        .as_bytes()
        .iter()
        .take(8)
        .map(|byte| ALPHABET[(*byte as usize) % ALPHABET.len()] as char)
        .collect()
}

fn normalise(code: &str) -> String {
    code.chars()
        .filter(|character| !matches!(character, '-' | ' ' | '_'))
        .flat_map(char::to_uppercase)
        .collect()
}

fn display(code: &str) -> String {
    let code = normalise(code);
    if code.len() == 8 {
        format!("{}-{}", &code[..4], &code[4..])
    } else {
        code
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_spent_once() {
        let store = PairingStore::default();
        let minted = store.mint(7, "owner", 1_000);
        assert_eq!(
            store.redeem(&minted.code, 1_010),
            Some((7, "owner".to_string()))
        );
        assert_eq!(store.redeem(&minted.code, 1_011), None, "a code works once");
    }

    #[test]
    fn a_code_expires() {
        let store = PairingStore::default();
        let minted = store.mint(7, "owner", 1_000);
        assert_eq!(store.redeem(&minted.code, 1_000 + TTL_SECS + 1), None);
    }

    #[test]
    fn the_typed_form_does_not_matter() {
        let store = PairingStore::default();
        let minted = store.mint(7, "owner", 1_000);
        let plain = minted.code.replace('-', "");
        assert!(store.redeem(&plain.to_lowercase(), 1_001).is_some());
        assert!(
            store
                .redeem(&format!(" {} ", minted.code.replace('-', " ")), 1_002)
                .is_none(),
            "already spent"
        );
    }

    #[test]
    fn minting_again_replaces_the_earlier_code() {
        let store = PairingStore::default();
        let first = store.mint(7, "owner", 1_000);
        let second = store.mint(7, "owner", 1_001);
        assert_eq!(store.len(), 1, "one live code per account");
        assert!(store.redeem(&first.code, 1_002).is_none());
        assert!(store.redeem(&second.code, 1_002).is_some());
    }

    #[test]
    fn the_map_is_bounded() {
        let store = PairingStore::default();
        for account in 0..(MAX_CODES as i64 + 10) {
            store.mint(account, "user", 1_000);
        }
        assert!(store.len() <= MAX_CODES);
    }

    #[test]
    fn codes_avoid_the_characters_people_misread() {
        for _ in 0..64 {
            let code = generate();
            assert!(
                !code.contains(['I', 'O', '0', '1']),
                "{code} contains a character that is read wrong"
            );
        }
    }
}
