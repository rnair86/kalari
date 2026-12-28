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

const SECRET_WORDS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PAT",
    "AUTH",
    "AUTHORIZATION",
    "COOKIE",
    "CREDENTIAL",
    "CREDENTIALS",
];
const SECRET_SUFFIXES: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "APIKEY"];
const SECRET_PREFIXES: &[&str] = &[
    "ghp_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "sk-",
    "Bearer ",
    "Basic ",
];

/// Whether an env var or flag name (`API_KEY`, `--api-key`) says it holds a secret.
/// Only the last word counts, so `TOKEN_FILE` and `MAX_TOKENS` are left alone.
fn is_secret_name(name: &str) -> bool {
    let name = account_name(name);
    let last = name.rsplit('_').next().unwrap_or_default();
    SECRET_WORDS.contains(&last) || SECRET_SUFFIXES.iter().any(|s| name.ends_with(s))
}

const BOOLEANS: &[&str] = &["true", "false", "yes", "no", "on", "off", "0", "1"];
/// Values that pick how to authenticate, not what to authenticate with.
const AUTH_MODES: &[&str] = &[
    "none", "null", "oauth", "basic", "bearer", "apikey", "disabled", "enabled", "required",
];
const TOGGLE_PREFIXES: &[&str] = &["DISABLE_", "ENABLE_", "USE_", "REQUIRE_", "SKIP_", "NO_"];

/// Whether `value` configures behaviour under a secret-sounding `name`. Only
/// toggles and `*_AUTH` qualify: `PASSWORD=none` is still a password.
fn is_setting(name: &str, value: &str) -> bool {
    let name = account_name(name);
    let is_one_of = |words: &[&str]| words.iter().any(|w| w.eq_ignore_ascii_case(value));
    let is_toggle = TOGGLE_PREFIXES.iter().any(|p| name.starts_with(p));
    let is_auth = name.rsplit('_').next() == Some("AUTH");
    (is_toggle || is_auth) && is_one_of(BOOLEANS) || is_auth && is_one_of(AUTH_MODES)
}

/// Whether `name` marks `value` as a secret.
fn is_named_secret(name: &str, value: &str) -> bool {
    is_secret_name(name) && !is_setting(name, value)
}

/// The pieces of a stored secret that a server may log without the rest.
pub fn secret_parts(secret: &str) -> Vec<&str> {
    let token = ["Bearer ", "Basic "]
        .iter()
        .filter_map(|scheme| secret.split_once(scheme))
        .map(|(_, token)| token);
    let assigned = secret
        .split_once('=')
        .filter(|(name, _)| is_env_name(&name.trim_start_matches('-').replace('-', "_")))
        .map(|(_, value)| value);
    token.chain(assigned).collect()
}

fn is_secret_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    SECRET_PREFIXES.iter().any(|p| value.starts_with(p))
        || value.contains("Bearer ")
        || (lower.contains("authorization:") && lower.contains("basic "))
        || lower.contains("password=")
        || has_url_password(value)
}

/// `scheme://user:password@host`.
fn has_url_password(value: &str) -> bool {
    value.split_once("://").is_some_and(|(_, rest)| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        authority
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| userinfo.contains(':'))
    })
}

/// `--no-auth` and friends take no value.
fn is_switch(flag: &str) -> bool {
    let name = account_name(flag);
    ["NO_", "DISABLE_", "SKIP_"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `--api-key` -> `API_KEY`.
fn account_name(name: &str) -> String {
    name.trim_start_matches('-')
        .replace(['-', '/'], "_")
        .to_ascii_uppercase()
}

/// Secrets pulled out of one server's launch spec, keyed by the account that
/// now stands in for them.
struct Migration<'a> {
    server: &'a ServerName,
    /// Accounts the input already points at; writing one would change its value.
    referenced: Vec<SecretRef>,
    secrets: Vec<(SecretRef, String)>,
}

impl Migration<'_> {
    /// Record `value` and return the reference to write in its place.
    fn take(&mut self, name: &str, value: &str) -> String {
        let mut var = name.replace('/', "_");
        let mut suffix = 1;
        loop {
            let reference = SecretRef {
                server: self.server.clone(),
                var: var.clone(),
            };
            let held = self.secrets.iter().find(|(r, _)| *r == reference);
            match held {
                held if self.referenced.contains(&reference)
                    || held.is_some_and(|(_, held)| held != value) =>
                {
                    suffix += 1;
                    var = format!("{}_{suffix}", name.replace('/', "_"));
                }
                held => {
                    let replacement = format!("{REFERENCE_PREFIX}{reference}");
                    if held.is_none() {
                        self.secrets.push((reference, value.to_string()));
                    }
                    return replacement;
                }
            }
        }
    }
}

/// Replace likely plaintext secrets in `env` and `args` with `keychain:`
/// references, returning the rewritten spec and the values to store.
///
/// Only whole values are resolved, so `--flag=value` and `NAME=value` are stored
/// whole. The server then receives its arguments exactly as they were written.
pub fn migrate_secrets(
    server: &ServerName,
    spec: &ServerLaunchSpec,
) -> (ServerLaunchSpec, Vec<(SecretRef, String)>) {
    let mut migration = Migration {
        server,
        referenced: spec
            .args
            .iter()
            .chain(spec.env.values())
            .filter_map(|value| SecretRef::parse(value).ok().flatten())
            .collect(),
        secrets: Vec::new(),
    };
    let mut out = spec.clone();

    let is_plaintext = |value: &str| !value.is_empty() && !value.starts_with(REFERENCE_PREFIX);

    for (key, value) in &mut out.env {
        if is_plaintext(value) && (is_named_secret(key, value) || is_secret_value(value)) {
            *value = migration.take(key, value);
        }
    }

    out.args = Vec::with_capacity(spec.args.len());
    let mut secret_flag: Option<&str> = None;
    for (index, arg) in spec.args.iter().enumerate() {
        let flag_for_this = secret_flag.take();
        if arg.starts_with('-') {
            match arg.split_once('=') {
                Some((flag, value))
                    if is_plaintext(value)
                        && (is_named_secret(flag, value) || is_secret_value(value)) =>
                {
                    out.args.push(migration.take(&account_name(flag), arg));
                    continue;
                }
                None if is_secret_name(arg) && !is_switch(arg) => secret_flag = Some(arg),
                _ => {}
            }
        }
        // `-e NAME=value`: the whole argument is stored, so the server sees it unchanged.
        if let Some((name, value)) = arg.split_once('=')
            && !name.starts_with('-')
            && is_plaintext(value)
            && is_env_name(name)
            && (is_named_secret(name, value) || is_secret_value(value))
        {
            out.args.push(migration.take(name, arg));
            continue;
        }
        // A single dash can start a password, but `-v` and `--x` are flags.
        let is_flag = arg.starts_with("--") || (arg.starts_with('-') && arg.len() == 2);
        let value_of_flag = flag_for_this.filter(|flag| !is_flag && is_named_secret(flag, arg));
        let flag_with_value = arg
            .split_once('=')
            .is_some_and(|(flag, _)| flag.starts_with('-') && !flag.contains([' ', ':']));
        if is_plaintext(arg)
            && (value_of_flag.is_some() || (!flag_with_value && is_secret_value(arg)))
        {
            let name = value_of_flag.map_or_else(|| format!("ARG_{}", index + 1), account_name);
            out.args.push(migration.take(&name, arg));
        } else {
            out.args.push(arg.clone());
        }
    }

    (out, migration.secrets)
}

/// Process-local store, for tests and for holding secrets during `kalari add`.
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

    fn migrate(args: &[&str], env: &[(&str, &str)]) -> (ServerLaunchSpec, Vec<(String, String)>) {
        let server = ServerName::parse("demo").unwrap();
        let (spec, secrets) = migrate_secrets(&server, &spec(args, env));
        let secrets = secrets
            .into_iter()
            .map(|(reference, value)| (reference.account(), value))
            .collect();
        (spec, secrets)
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(a, v)| ((*a).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn migrates_env_vars_named_or_shaped_like_secrets() {
        let (out, secrets) = migrate(
            &[],
            &[
                ("API_KEY", "abc123"),
                ("DB_PASSWORD", "hunter2"),
                ("GH", "ghp_0123456789"),
                ("MODE", "fast"),
                ("MAX_TOKENS", "4000"),
                ("TOKEN_FILE", "/tmp/t"),
                ("EMPTY_TOKEN", ""),
                ("OLD_KEY", "keychain:demo/OLD_KEY"),
            ],
        );

        assert_eq!(out.env["API_KEY"], "keychain:demo/API_KEY");
        assert_eq!(out.env["DB_PASSWORD"], "keychain:demo/DB_PASSWORD");
        assert_eq!(out.env["GH"], "keychain:demo/GH");
        assert_eq!(out.env["MODE"], "fast");
        assert_eq!(out.env["MAX_TOKENS"], "4000");
        assert_eq!(out.env["TOKEN_FILE"], "/tmp/t");
        assert_eq!(out.env["EMPTY_TOKEN"], "");
        assert_eq!(out.env["OLD_KEY"], "keychain:demo/OLD_KEY");
        assert_eq!(
            secrets,
            pairs(&[
                ("demo/API_KEY", "abc123"),
                ("demo/DB_PASSWORD", "hunter2"),
                ("demo/GH", "ghp_0123456789"),
            ])
        );
    }

    #[test]
    fn migrates_cli_argument_secrets_as_whole_values() {
        let (out, secrets) = migrate(
            &[
                "--token=secret123",
                "--api-key",
                "k-456",
                "sk-live-789",
                "Authorization: Bearer abc.def",
                "--port=8080",
                "--token",
                "--verbose",
            ],
            &[],
        );

        assert_eq!(
            out.args,
            [
                "keychain:demo/TOKEN",
                "--api-key",
                "keychain:demo/API_KEY",
                "keychain:demo/ARG_4",
                "keychain:demo/ARG_5",
                "--port=8080",
                "--token",
                "--verbose",
            ]
        );
        assert_eq!(
            secrets,
            pairs(&[
                ("demo/TOKEN", "--token=secret123"),
                ("demo/API_KEY", "k-456"),
                ("demo/ARG_4", "sk-live-789"),
                ("demo/ARG_5", "Authorization: Bearer abc.def"),
            ])
        );
    }

    #[test]
    fn migrates_credential_shapes_the_name_alone_would_miss() {
        for value in [
            "postgres://app:hunter2@db.internal/app",
            "Server=db;User Id=app;Password=hunter2;",
            "Basic dXNlcjpwYXNz",
            "xoxb-123-456",
            "glpat-abc123",
        ] {
            let (out, secrets) = migrate(&[value], &[("TARGET", value)]);
            assert!(out.env["TARGET"].starts_with("keychain:"), "{value}");
            assert!(out.args[0].starts_with("keychain:"), "{value}");
            assert!(secrets.iter().all(|(_, v)| v == value));
        }
        for name in ["AUTHORIZATION", "SESSION_COOKIE", "GCP_CREDENTIALS"] {
            let (out, _) = migrate(&[], &[(name, "v-1234")]);
            assert!(out.env[name].starts_with("keychain:"), "{name}");
        }
        for value in ["https://example.test/a@b", "https://user@host/x", "plain"] {
            assert!(migrate(&[value], &[]).1.is_empty(), "{value}");
        }
    }

    #[test]
    fn stores_flag_equals_value_whole_and_keeps_dash_prefixed_passwords() {
        let (out, secrets) = migrate(&["--auth=ghp_abc123", "--password", "-s3cret"], &[]);

        assert_eq!(
            out.args,
            ["keychain:demo/AUTH", "--password", "keychain:demo/PASSWORD"]
        );
        assert_eq!(
            secrets,
            pairs(&[
                ("demo/AUTH", "--auth=ghp_abc123"),
                ("demo/PASSWORD", "-s3cret")
            ])
        );
    }

    #[test]
    fn migrates_name_value_arguments_as_one_value() {
        let (out, secrets) = migrate(
            &[
                "-e",
                "GITHUB_TOKEN=abc123",
                "-e",
                "TARGET=ghp_abc",
                "-e",
                "MODE=fast",
            ],
            &[],
        );

        assert_eq!(
            out.args,
            [
                "-e",
                "keychain:demo/GITHUB_TOKEN",
                "-e",
                "keychain:demo/TARGET",
                "-e",
                "MODE=fast"
            ]
        );
        assert_eq!(
            secrets,
            pairs(&[
                ("demo/GITHUB_TOKEN", "GITHUB_TOKEN=abc123"),
                ("demo/TARGET", "TARGET=ghp_abc"),
            ])
        );
    }

    #[test]
    fn leaves_toggles_and_mode_names_alone() {
        let (_, secrets) = migrate(
            &[
                "--auth",
                "none",
                "--no-auth",
                "-x9y8",
                "--token",
                "-v",
                "USE_AUTH=false",
                "--auth=oauth",
            ],
            &[
                ("DISABLE_AUTH", "true"),
                ("MCP_AUTH", "OAuth"),
                ("AUTH", "0"),
            ],
        );

        assert_eq!(secrets, []);
    }

    #[test]
    fn migrates_basic_authorization_headers() {
        for args in [
            &["--header", "Authorization: Basic dXNlcjpwYXNz"][..],
            &["--header=authorization:basic dXNlcjpwYXNz"],
        ] {
            let (_, secrets) = migrate(args, &[]);
            assert_eq!(secrets.len(), 1, "{args:?}");
        }
    }

    #[test]
    fn names_the_parts_a_server_may_log_on_their_own() {
        assert_eq!(secret_parts("Bearer abc123"), ["abc123"]);
        assert_eq!(secret_parts("Authorization: Basic dXNl"), ["dXNl"]);
        assert_eq!(secret_parts("Password=hunter2"), ["hunter2"]);
        assert_eq!(secret_parts("--api-key=k-456"), ["k-456"]);
        assert!(secret_parts("plain-value").is_empty());
    }

    #[test]
    fn never_reuses_an_account_the_input_already_references() {
        let (out, secrets) = migrate(&["--token=other"], &[("OLD", "keychain:demo/TOKEN")]);

        assert_eq!(out.env["OLD"], "keychain:demo/TOKEN");
        assert_eq!(secrets, pairs(&[("demo/TOKEN_2", "--token=other")]));
    }

    #[test]
    fn a_real_secret_is_migrated_even_if_it_spells_a_mode_name() {
        let (_, secrets) = migrate(
            &["-HAuthorization: Bearer abc=="],
            &[
                ("PASSWORD", "none"),
                ("API_KEY", "oauth"),
                ("REQUIRE_TOKEN", "false"),
                ("AUTH", "disabled"),
            ],
        );

        let stored: Vec<&str> = secrets.iter().map(|(_, v)| v.as_str()).collect();
        assert_eq!(stored, ["oauth", "none", "-HAuthorization: Bearer abc=="]);
    }

    #[test]
    fn different_values_under_one_name_get_separate_accounts() {
        let (out, secrets) = migrate(&["--api-key=from-args"], &[("API_KEY", "from-env")]);

        assert_eq!(out.env["API_KEY"], "keychain:demo/API_KEY");
        assert_eq!(out.args, ["keychain:demo/API_KEY_2"]);
        assert_eq!(secrets.len(), 2);
    }

    #[test]
    fn delete_removes_a_stored_secret() {
        let store = store_with("keychain:demo/K", "v");
        let reference = SecretRef::parse("keychain:demo/K").unwrap().unwrap();
        store.delete(&reference).unwrap();
        assert_eq!(store.get(&reference).unwrap(), None);
    }
}
