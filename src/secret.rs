//! Credential references.
//!
//! A provider credential is always a reference: `env:NAME`, `keychain:service`
//! or `gh:cli`. A literal secret in `lanemux.toml` is a hard error because
//! configuration files end up in dotfiles repositories and backups.

use std::fmt;
use std::process::Command;

/// A resolved secret. It never renders itself in logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicit access for the places that must send the value upstream.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// A credential reference plus the value resolved at configuration load.
#[derive(Clone)]
pub struct SecretRef {
    reference: String,
    secret: Secret,
}

impl SecretRef {
    pub fn parse(reference: &str) -> Result<Self, SecretError> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(SecretError::Empty);
        }

        let Some((scheme, name)) = reference.split_once(':') else {
            return Err(SecretError::Literal);
        };

        let value = match scheme {
            "env" => resolve_env(name)?,
            "keychain" => resolve_keychain(name)?,
            "gh" if name == "cli" => resolve_gh_cli()?,
            "gh" => {
                return Err(SecretError::Unsupported {
                    reference: masked(reference),
                });
            }
            _ => return Err(SecretError::Literal),
        };

        if value.trim().is_empty() {
            return Err(SecretError::EmptyValue {
                reference: masked(reference),
            });
        }

        Ok(Self {
            reference: reference.to_owned(),
            secret: Secret::new(value.trim()),
        })
    }

    /// A reference whose value setup already resolved (for example
    /// `gh auth token`). The reference is kept for display; the secret is
    /// never written to config.
    pub fn from_resolved(reference: impl Into<String>, secret: Secret) -> Self {
        Self {
            reference: reference.into(),
            secret,
        }
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }

    pub fn expose(&self) -> &str {
        self.secret.expose()
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Print the reference (safe) but never the resolved value.
        f.debug_tuple("SecretRef").field(&self.reference).finish()
    }
}

fn masked(reference: &str) -> String {
    match reference.split_once(':') {
        Some((scheme, _)) => format!("{scheme}:<redacted>"),
        None => "<redacted>".to_owned(),
    }
}

fn resolve_env(name: &str) -> Result<String, SecretError> {
    if name.is_empty() {
        return Err(SecretError::MissingEnv {
            name: "<empty>".to_owned(),
        });
    }
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => Err(SecretError::MissingEnv {
            name: name.to_owned(),
        }),
        Err(std::env::VarError::NotUnicode(_)) => Err(SecretError::NonUnicodeEnv {
            name: name.to_owned(),
        }),
    }
}

#[cfg(target_os = "macos")]
fn resolve_keychain(service: &str) -> Result<String, SecretError> {
    if service.is_empty() {
        return Err(SecretError::Empty);
    }
    let output = Command::new("security")
        .args(["find-generic-password", "-s", service, "-w"])
        .output()
        .map_err(|source| SecretError::Keychain {
            service: service.to_owned(),
            detail: source.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(SecretError::KeychainNotFound {
            service: service.to_owned(),
            detail: if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            },
        });
    }

    String::from_utf8(output.stdout)
        .map(|value| value.trim().to_owned())
        .map_err(|source| SecretError::Keychain {
            service: service.to_owned(),
            detail: source.to_string(),
        })
}

#[cfg(not(target_os = "macos"))]
fn resolve_keychain(service: &str) -> Result<String, SecretError> {
    if service.is_empty() {
        return Err(SecretError::Empty);
    }
    // Linux: Secret Service via libsecret's `secret-tool`, matching the
    // `keychain:` reference written by setup.
    let output = Command::new("secret-tool")
        .args(["lookup", "service", service])
        .output()
        .map_err(|source| SecretError::Keychain {
            service: service.to_owned(),
            detail: source.to_string(),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(SecretError::KeychainNotFound {
            service: service.to_owned(),
            detail: if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            },
        });
    }
    String::from_utf8(output.stdout)
        .map(|value| value.trim().to_owned())
        .map_err(|source| SecretError::Keychain {
            service: service.to_owned(),
            detail: source.to_string(),
        })
}

fn resolve_gh_cli() -> Result<String, SecretError> {
    let output = Command::new("gh")
        .args(["auth", "token"])
        .output()
        .map_err(|source| SecretError::GhCli {
            detail: source.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(SecretError::GhCli {
            detail: if stderr.is_empty() {
                format!("`gh auth token` exited with {}", output.status)
            } else {
                stderr
            },
        });
    }

    let token = String::from_utf8(output.stdout)
        .map_err(|source| SecretError::GhCli {
            detail: source.to_string(),
        })?
        .trim()
        .to_owned();

    if token.is_empty() {
        return Err(SecretError::GhCli {
            detail: "`gh auth token` returned an empty token; run `gh auth login` first".to_owned(),
        });
    }

    Ok(token)
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("credential is missing")]
    Empty,

    #[error(
        "credential is a literal secret, which lanemux rejects because config files get committed. \
         Move it out of lanemux.toml and run `lanemux providers add` (or use `env:NAME`, \
         `keychain:service`, `gh:cli`)"
    )]
    Literal,

    #[error(
        "credential reference `{reference}` is not supported; use `env:NAME`, `keychain:service` \
         or `gh:cli`"
    )]
    Unsupported { reference: String },

    #[error("environment variable `{name}` is referenced but not set")]
    MissingEnv { name: String },

    #[error("environment variable `{name}` is not valid Unicode")]
    NonUnicodeEnv { name: String },

    #[error("credential reference `{reference}` resolved to an empty value")]
    EmptyValue { reference: String },

    #[error("could not run `security`: {detail}")]
    Keychain { service: String, detail: String },

    #[error("keychain entry `{service}` was not found: {detail}")]
    KeychainNotFound { service: String, detail: String },

    #[error("keychain: references need `secret-tool` on Linux; use `env:NAME` instead")]
    KeychainUnsupported,

    #[error("could not read a GitHub token with `gh auth token`: {detail}")]
    GhCli { detail: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_keys_are_rejected_with_the_fix() {
        let err = SecretRef::parse("sk-live-this-is-a-secret").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("literal secret"), "{message}");
        assert!(message.contains("lanemux providers add"), "{message}");
        // The value itself must never be echoed.
        assert!(!message.contains("sk-live"), "{message}");
    }

    #[test]
    fn unknown_schemes_are_literals() {
        let err = SecretRef::parse("vault:path/to/key").unwrap_err();
        assert!(matches!(err, SecretError::Literal));
    }

    #[test]
    fn empty_reference_is_rejected() {
        assert!(matches!(SecretRef::parse("  "), Err(SecretError::Empty)));
    }

    #[test]
    fn env_references_resolve_at_load() {
        // SAFETY: tests in this crate are single-threaded per test process for
        // this variable name; no other test reads it.
        unsafe { std::env::set_var("LANEMUX_TEST_SECRET", "hunter2") };
        let reference = SecretRef::parse("env:LANEMUX_TEST_SECRET").expect("env ref");
        assert_eq!(reference.expose(), "hunter2");
        assert!(!format!("{reference:?}").contains("hunter2"));
    }
}
