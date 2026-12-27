//! Secret references (`keychain:<server>/<var>`) and the `SecretStore` port.

use crate::types::{KalariError, Result, ServerLaunchSpec, ServerName};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};

const REFERENCE_PREFIX: &str = "keychain:";

/// A parsed `keychain:<server>/<var>` reference.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretRef {
    server: ServerName,
    var: String,
}

impl SecretRef {
    /// Returns `None` for ordinary values. A value that starts with `keychain:`
    /// but is malformed is an error, so it can never reach a child process as a literal.
    pub fn parse(value: &str) -> Result<Option<Self>> {
        let Some(account) = value.strip_prefix(REFERENCE_PREFIX) else {
            return Ok(None);
        };
        // The value may be a mistyped plaintext token, so it is never quoted.
        let invalid = || KalariError::InvalidSecretRef("a configured value".to_string());
        let (server, var) = account.split_once('/').ok_or_else(invalid)?;
        if var.is_empty() || var.contains('/') {
            return Err(invalid());
        }
        Ok(Some(Self {
            server: ServerName::parse(server).map_err(|_| invalid())?,
            var: var.to_string(),
        }))
    }

    /// The `<server>/<var>` account name used in the OS keychain.
    pub fn account(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.server, self.var)
    }
}

/// Port for secret storage. Implementations must fail closed with
/// `KeychainUnavailable` rather than fall back to plaintext.
pub trait SecretStore: Send + Sync {
    /// `Ok(None)` means the store works but holds no such secret.
    fn get(&self, reference: &SecretRef) -> Result<Option<String>>;
    fn set(&self, reference: &SecretRef, value: &str) -> Result<()>;
    fn delete(&self, reference: &SecretRef) -> Result<()>;
}

/// A launch spec with every reference replaced by its secret.
/// Holds plaintext, so it is deliberately not `Debug`.
pub struct ResolvedLaunch {
    pub spec: ServerLaunchSpec,
    pub secrets: Vec<String>,
}

/// Replace whole-value `keychain:` references in `env` and `args`.
/// Fails on the first reference that cannot be resolved.
pub fn resolve_secrets(spec: &ServerLaunchSpec, store: &dyn SecretStore) -> Result<ResolvedLaunch> {
    let mut spec = spec.clone();
    let mut secrets = Vec::new();
    let args = spec
        .args
        .iter_mut()
        .enumerate()
        .map(|(i, value)| (format!("argument {}", i + 1), value));
    let env = spec
        .env
        .iter_mut()
        .map(|(key, value)| (format!("env var {key}"), value));
    for (location, value) in args.chain(env) {
        let parsed =
            SecretRef::parse(value).map_err(|_| KalariError::InvalidSecretRef(location))?;
        if let Some(reference) = parsed {
            let secret = store
                .get(&reference)?
                .ok_or_else(|| KalariError::SecretNotFound(reference.account()))?;
            secrets.push(secret.clone());
            *value = secret;
        }
    }
    Ok(ResolvedLaunch { spec, secrets })
}

/// Process-local store for tests.
#[derive(Default)]
pub struct InMemorySecretStore {
    secrets: Mutex<HashMap<SecretRef, String>>,
}

impl InMemorySecretStore {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<SecretRef, String>> {
        self.secrets.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SecretStore for InMemorySecretStore {
    fn get(&self, reference: &SecretRef) -> Result<Option<String>> {
        Ok(self.entries().get(reference).cloned())
    }

    fn set(&self, reference: &SecretRef, value: &str) -> Result<()> {
        self.entries().insert(reference.clone(), value.to_string());
        Ok(())
    }

    fn delete(&self, reference: &SecretRef) -> Result<()> {
        self.entries().remove(reference);
        Ok(())
    }
}

/// A store that is always unavailable. Used in tests, and as the fail-closed
/// default when no store has been wired in.
pub struct LockedSecretStore;

impl LockedSecretStore {
    fn unavailable() -> KalariError {
        KalariError::KeychainUnavailable("secret store is locked".to_string())
    }
}

impl SecretStore for LockedSecretStore {
    fn get(&self, _reference: &SecretRef) -> Result<Option<String>> {
        Err(Self::unavailable())
    }

    fn set(&self, _reference: &SecretRef, _value: &str) -> Result<()> {
        Err(Self::unavailable())
    }

    fn delete(&self, _reference: &SecretRef) -> Result<()> {
        Err(Self::unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{KalariError, ServerLaunchSpec};
    use std::collections::BTreeMap;

    fn spec(args: &[&str], env: &[(&str, &str)]) -> ServerLaunchSpec {
        ServerLaunchSpec {
            command: "server".to_string(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn store_with(account: &str, value: &str) -> InMemorySecretStore {
        let store = InMemorySecretStore::default();
        let reference = SecretRef::parse(account).unwrap().unwrap();
        store.set(&reference, value).unwrap();
        store
    }

    #[test]
    fn resolves_references_in_env_and_args_and_reports_the_secret_values() {
        let store = store_with("keychain:demo/API_KEY", "s3cret-value");

        let resolved = resolve_secrets(
            &spec(
                &["--token", "keychain:demo/API_KEY", "plain"],
                &[("API_KEY", "keychain:demo/API_KEY"), ("MODE", "fast")],
            ),
            &store,
        )
        .unwrap();

        assert_eq!(resolved.spec.args, ["--token", "s3cret-value", "plain"]);
        assert_eq!(resolved.spec.env["API_KEY"], "s3cret-value");
        assert_eq!(resolved.spec.env["MODE"], "fast");
        assert!(resolved.secrets.iter().all(|s| s == "s3cret-value"));
        assert_eq!(resolved.secrets.len(), 2);
    }

    #[test]
    fn locked_store_fails_closed() {
        let err = resolve_secrets(
            &spec(&[], &[("API_KEY", "keychain:demo/API_KEY")]),
            &LockedSecretStore,
        )
        .err()
        .unwrap();

        assert!(matches!(err, KalariError::KeychainUnavailable(_)));
    }

    #[test]
    fn locked_store_is_never_touched_without_references() {
        let resolved =
            resolve_secrets(&spec(&["a"], &[("MODE", "x")]), &LockedSecretStore).unwrap();
        assert!(resolved.secrets.is_empty());
    }

    #[test]
    fn missing_secret_is_an_error_naming_the_account_only() {
        let err = resolve_secrets(
            &spec(&["keychain:demo/NOPE"], &[]),
            &InMemorySecretStore::default(),
        )
        .err()
        .unwrap();

        assert!(matches!(err, KalariError::SecretNotFound(ref a) if a == "demo/NOPE"));
    }

    #[test]
    fn malformed_references_are_rejected_instead_of_passed_through() {
        for bad in [
            "keychain:",
            "keychain:demo",
            "keychain:demo/",
            "keychain:/VAR",
            "keychain:Bad_Server/VAR",
            "keychain:demo/a/b",
        ] {
            assert!(
                matches!(SecretRef::parse(bad), Err(KalariError::InvalidSecretRef(_))),
                "expected '{bad}' to be rejected"
            );
        }
        assert!(SecretRef::parse("plain-value").unwrap().is_none());
    }

    #[test]
    fn malformed_reference_errors_name_where_it_is_but_not_what_it_holds() {
        for (spec, location) in [
            (spec(&["a", "keychain:canary-token"], &[]), "argument 2"),
            (
                spec(&[], &[("API_KEY", "keychain:canary-token")]),
                "env var API_KEY",
            ),
        ] {
            let message = resolve_secrets(&spec, &LockedSecretStore)
                .err()
                .unwrap()
                .to_string();
            assert!(message.contains(location), "{message}");
            assert!(!message.contains("canary"), "{message}");
        }
    }

    #[test]
    fn delete_removes_a_stored_secret() {
        let store = store_with("keychain:demo/K", "v");
        let reference = SecretRef::parse("keychain:demo/K").unwrap().unwrap();
        store.delete(&reference).unwrap();
        assert_eq!(store.get(&reference).unwrap(), None);
    }
}
