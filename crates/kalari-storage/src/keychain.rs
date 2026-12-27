//! OS keychain adapter for the `SecretStore` port.

use kalari_core::{KalariError, Result, SecretRef, SecretStore};
use keyring::{Entry, Error};

const SERVICE: &str = "kalari";

/// Secrets in Windows Credential Manager, macOS Keychain, or a Linux Secret
/// Service, under service `kalari` and account `<server>/<var>`.
pub struct OsKeychainStore;

impl SecretStore for OsKeychainStore {
    fn get(&self, reference: &SecretRef) -> Result<Option<String>> {
        found(entry(reference)?.get_password())
    }

    fn set(&self, reference: &SecretRef, value: &str) -> Result<()> {
        entry(reference)?.set_password(value).map_err(unavailable)
    }

    fn delete(&self, reference: &SecretRef) -> Result<()> {
        found(entry(reference)?.delete_credential()).map(drop)
    }
}

fn entry(reference: &SecretRef) -> Result<Entry> {
    Entry::new(SERVICE, &reference.account()).map_err(unavailable)
}

fn found<T>(result: keyring::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::NoEntry) => Ok(None),
        Err(err) => Err(unavailable(err)),
    }
}

fn unavailable(err: Error) -> KalariError {
    // Some variants carry raw secret bytes, so only known-safe details are quoted.
    let detail = match &err {
        Error::PlatformFailure(_) | Error::NoStorageAccess(_) | Error::NoDefaultStore => {
            err.to_string()
        }
        _ => "the keychain entry could not be read".to_string(),
    };
    KalariError::KeychainUnavailable(format!(
        "{detail}; unlock the OS keychain (on headless Linux or WSL2, start a Secret Service daemon), then restart the agent session"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_entry_is_none_and_every_other_failure_is_unavailable() {
        assert_eq!(found::<String>(Err(Error::NoEntry)).unwrap(), None);
        assert_eq!(found(Ok("v".to_string())).unwrap().as_deref(), Some("v"));
        let err = found::<String>(Err(Error::NoDefaultStore)).unwrap_err();
        assert!(matches!(err, KalariError::KeychainUnavailable(_)));
        assert!(err.to_string().contains("unlock"), "{err}");
    }

    #[test]
    fn undecodable_secret_bytes_never_reach_the_error_text() {
        let err = found::<String>(Err(Error::BadEncoding(b"canary-bytes".to_vec()))).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("canary"));
        assert!(!format!("{err:?}").contains("99, 97, 110"));
    }

    /// Writes to the real OS keychain, so it is opt-in:
    /// `cargo test -p kalari-storage -- --ignored`
    #[test]
    #[ignore = "needs an unlocked OS keychain"]
    fn os_keychain_round_trip() {
        let reference = SecretRef::parse(&format!(
            "keychain:kalari-test/ROUND_TRIP_{}",
            std::process::id()
        ))
        .unwrap()
        .unwrap();
        let store = OsKeychainStore;

        assert_eq!(store.get(&reference).unwrap(), None);
        store.set(&reference, "round-trip-value").unwrap();
        let read = store.get(&reference);
        store.delete(&reference).unwrap();

        assert_eq!(read.unwrap().as_deref(), Some("round-trip-value"));
        assert_eq!(store.get(&reference).unwrap(), None);
        store.delete(&reference).unwrap();
    }
}
