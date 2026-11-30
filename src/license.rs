//! The one-off unlock. A licence key is the buyer's email signed with
//! Ed25519 by the licence server; it is checked here offline against the
//! embedded public key, so the app never phones home.
//!
//! Key format: `BTT1.<base64url email>.<base64url signature>`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};

/// Where "Buy" sends people. While this is empty the app has no paid tier
/// at all: every device gets warnings, so a build can never ship a paywall that
/// nobody can pay.
pub const BUY_URL: &str = "https://battery.highbough.org/buy";

/// What the unlock costs, for the Buy button.
pub const PRICE: &str = "£2.99";

/// Public half of the licence server's signing key (base64url, 32 bytes).
const PUBLIC_KEY: &str = "o3lBokDFPWGWAa_lv5C6p3hpGni7FrnTwCNP13rk0fc";

const PREFIX: &str = "BTT1";

/// The paywall's switch. Off for now: everything is free, and the unlock,
/// its button and its notes are not shown. Keys people already bought
/// still verify, so turning this back on restores their unlock.
const PAID_TIER: bool = false;

pub fn paid_tier_enabled() -> bool {
    PAID_TIER && !BUY_URL.is_empty()
}

/// Returns the licensed email if `key` is genuine.
pub fn verify(key: &str) -> Option<String> {
    let public = URL_SAFE_NO_PAD.decode(PUBLIC_KEY).ok()?;
    verify_with(public.as_slice().try_into().ok()?, key)
}

fn verify_with(public_key: &[u8; 32], key: &str) -> Option<String> {
    // Keys get pasted from emails and web pages: tolerate stray whitespace.
    let key: String = key.chars().filter(|c| !c.is_whitespace()).collect();
    let mut parts = key.split('.');
    let (prefix, email, signature) = (parts.next()?, parts.next()?, parts.next()?);
    if prefix != PREFIX || parts.next().is_some() {
        return None;
    }
    let email = URL_SAFE_NO_PAD.decode(email).ok()?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let signature = Signature::from_slice(&signature).ok()?;
    let verifying_key = VerifyingKey::from_bytes(public_key).ok()?;
    verifying_key.verify_strict(&email, &signature).ok()?;
    String::from_utf8(email).ok()
}

/// Whether a low-battery warning is shown for `device`. Free: only for the
/// one device the tray icon shows. Unlocked: for every device. Levels
/// themselves are never limited.
pub fn warns_about(device: &str, tray_device: Option<&str>, licensed: bool) -> bool {
    licensed || !paid_tier_enabled() || tray_device == Some(device)
}

/// How many devices may have a tray icon of their own. Free: one.
pub fn icon_limit(licensed: bool) -> usize {
    if licensed || !paid_tier_enabled() { usize::MAX } else { 1 }
}

/// Whether the battery history graph and the time-left estimate show.
/// History is recorded either way, so it is there on the day of unlocking.
pub fn insights(licensed: bool) -> bool {
    licensed || !paid_tier_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn issue(signing_key: &SigningKey, email: &str) -> String {
        let signature = signing_key.sign(email.as_bytes());
        format!(
            "{PREFIX}.{}.{}",
            URL_SAFE_NO_PAD.encode(email),
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        )
    }

    #[test]
    fn accepts_a_genuine_key_and_returns_the_email() {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let public = signing_key.verifying_key().to_bytes();
        let key = issue(&signing_key, "buyer@example.com");
        assert_eq!(
            verify_with(&public, &key).as_deref(),
            Some("buyer@example.com")
        );
        // Pasted with line breaks and spaces.
        let messy = format!("  {}\n{} ", &key[..20], &key[20..]);
        assert_eq!(
            verify_with(&public, &messy).as_deref(),
            Some("buyer@example.com")
        );
    }

    #[test]
    fn rejects_forged_altered_and_malformed_keys() {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let public = signing_key.verifying_key().to_bytes();
        let other = SigningKey::from_bytes(&[8u8; 32]);
        assert_eq!(verify_with(&public, &issue(&other, "a@b.c")), None);

        let key = issue(&signing_key, "a@b.c");
        let signature = key.rsplit('.').next().unwrap();
        let swapped = format!(
            "{PREFIX}.{}.{signature}",
            URL_SAFE_NO_PAD.encode("z@b.c")
        );
        assert_eq!(verify_with(&public, &swapped), None);

        for bad in ["", "BTT1", "BTT1..", "HWC2.YQ.YQ", "not a key", &format!("{key}.x")] {
            assert_eq!(verify_with(&public, bad), None, "{bad}");
        }
    }

    #[test]
    fn embedded_public_key_is_well_formed() {
        let bytes = URL_SAFE_NO_PAD.decode(PUBLIC_KEY).unwrap();
        let bytes: [u8; 32] = bytes.as_slice().try_into().unwrap();
        assert!(VerifyingKey::from_bytes(&bytes).is_ok());
        assert_eq!(verify("BTT1.YQ.YQ"), None);
    }

    /// Set HWC_LICENSE_KEY to a key issued by the real licence server to
    /// prove the server's signing key matches the embedded public key.
    #[test]
    fn accepts_a_key_from_the_real_server_when_provided() {
        if let Ok(key) = std::env::var("HWC_LICENSE_KEY") {
            assert_eq!(verify(&key).as_deref(), Some("buyer@example.com"));
        }
    }

    #[test]
    fn free_has_one_tray_icon_and_no_insights_and_the_unlock_has_all() {
        assert_eq!(icon_limit(true), usize::MAX);
        assert!(insights(true));
        assert_eq!(icon_limit(false) == 1, paid_tier_enabled());
        assert_eq!(insights(false), !paid_tier_enabled());
    }

    #[test]
    fn free_warns_about_one_device_and_the_unlock_about_all() {
        assert!(warns_about("a", Some("a"), false));
        assert!(warns_about("b", Some("a"), true));
        assert!(warns_about("b", None, true));
        // Without a way to buy, nothing is held back.
        let free_gets_all = !paid_tier_enabled();
        assert_eq!(warns_about("b", Some("a"), false), free_gets_all);
        assert_eq!(warns_about("b", None, false), free_gets_all);
    }
}
