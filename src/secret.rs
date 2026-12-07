//! Credential references.
//!
//! A provider credential is always a reference: `env:NAME`, `keychain:service`
//! or `gh:cli`. A literal secret in `lanemux.toml` is a hard error because
//! configuration files end up in dotfiles repositories and backups.

use std::fmt;
use std::path::{Path, PathBuf};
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

/// Directories a credential helper may live in even when the process PATH is
/// the minimal one launchd hands a LaunchAgent. The Homebrew prefix comes
/// first because that is where `gh` is installed on Apple Silicon.
pub const KNOWN_BIN_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
}

fn known_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = KNOWN_BIN_DIRS.iter().map(PathBuf::from).collect::<Vec<_>>();
    if let Some(home) = home_dir() {
        dirs.push(home.join(".local/bin"));
    }
    dirs
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Find a helper without trusting a bare PATH lookup.
///
/// A LaunchAgent inherits `/usr/bin:/bin:/usr/sbin:/sbin`, so `gh` in the
/// Homebrew prefix is invisible unless it is searched explicitly. PATH is
/// still honoured first (a user override wins), then the known locations.
fn locate_tool_in(
    tool: &str,
    path_var: Option<&str>,
    known_dirs: &[PathBuf],
) -> Result<PathBuf, SecretError> {
    let mut searched = Vec::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = path_var {
        for dir in path_var.split(':').filter(|dir| !dir.is_empty()) {
            candidates.push(PathBuf::from(dir).join(tool));
            searched.push(dir.to_owned());
        }
    }
    for dir in known_dirs {
        let candidate = dir.join(tool);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
            searched.push(dir.display().to_string());
        }
    }
    for candidate in &candidates {
        if is_executable(candidate) {
            return Ok(candidate.clone());
        }
    }
    let path_note = match path_var {
        Some(value) if !value.is_empty() => format!("PATH={value}"),
        _ => "PATH (empty or unset)".to_owned(),
    };
    let known = known_dirs
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(SecretError::ToolNotFound {
        tool: tool.to_owned(),
        searched: format!("{path_note}; then {known}"),
    })
}

fn locate_tool(tool: &str) -> Result<PathBuf, SecretError> {
    let path_var = std::env::var("PATH").ok();
    locate_tool_in(tool, path_var.as_deref(), &known_bin_dirs())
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
    let security = locate_tool("security")?;
    let output = Command::new(security)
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
    let secret_tool = locate_tool("secret-tool")?;
    let output = Command::new(secret_tool)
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
    let gh = locate_tool("gh")?;
    let output = Command::new(gh)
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

    #[error("could not find `{tool}`; looked in {searched}")]
    ToolNotFound { tool: String, searched: String },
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

    #[cfg(unix)]
    fn fake_tool(dir: &Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).expect("tool dir");
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("tool");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("tool mode");
    }

    /// Empty PATH, tool only in a known location: the resolver must find it.
    #[cfg(unix)]
    #[test]
    fn a_tool_in_a_known_location_is_found_with_an_empty_path() {
        let dir =
            std::env::temp_dir().join(format!("lanemux-secret-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        fake_tool(&dir, "gh");
        let found = locate_tool_in("gh", Some(""), std::slice::from_ref(&dir)).expect("located");
        assert_eq!(found, dir.join("gh"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A miss must name every place it looked, so the launchd ENOENT is
    /// explainable from the error alone.
    #[cfg(unix)]
    #[test]
    fn a_missing_tool_names_where_it_looked() {
        let dir =
            std::env::temp_dir().join(format!("lanemux-secret-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let error = locate_tool_in("gh", Some(""), std::slice::from_ref(&dir)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("could not find `gh`"), "{message}");
        assert!(message.contains("PATH (empty or unset)"), "{message}");
        assert!(message.contains(&dir.display().to_string()), "{message}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
