//! Non-interactive private key input: `--<role>-private-key-stdin` and
//! `--<role>-private-key-file` for the owner, voting and payout keys.
//!
//! A key given as `<role>-private-key=...` is visible to every local user
//! through `ps` and is saved in shell history, so det-cli refuses it. These
//! flags read each key from a pipe or from an owner-only file instead and
//! deliver it as the tool's `<role>_private_key` parameter; the tool itself
//! (`src/mcp/tools/`) never learns where it came from.

use std::path::{Path, PathBuf};

use platform_wallet_storage::secrets::SecretString;
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use super::password;
use super::secret_source::{
    self, FileError, SecretSource, SecretStdin, SourceFlagError, StdinError,
};

/// Longest accepted key: far above a WIF (52 characters) or a 64-character
/// hex key, low enough to bound the read.
const MAX_KEY_LEN: usize = 256;

/// Bytes read before giving up: the longest accepted key, a CRLF line ending,
/// and one more byte so an over-long input is refused rather than silently
/// truncated.
const READ_LIMIT: usize = MAX_KEY_LEN + 3;

/// Which of a masternode's private keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyRole {
    Owner,
    Voting,
    Payout,
}

impl std::fmt::Display for KeyRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KeyRole::Owner => "owner",
            KeyRole::Voting => "voting",
            KeyRole::Payout => "payout",
        })
    }
}

impl KeyRole {
    pub(super) const ALL: [KeyRole; 3] = [KeyRole::Owner, KeyRole::Voting, KeyRole::Payout];

    /// The tool parameter the key is delivered as.
    pub(super) fn param(self) -> &'static str {
        match self {
            KeyRole::Owner => "owner_private_key",
            KeyRole::Voting => "voting_private_key",
            KeyRole::Payout => "payout_private_key",
        }
    }

    pub(super) fn stdin_flag(self) -> &'static str {
        match self {
            KeyRole::Owner => "--owner-private-key-stdin",
            KeyRole::Voting => "--voting-private-key-stdin",
            KeyRole::Payout => "--payout-private-key-stdin",
        }
    }

    pub(super) fn file_flag(self) -> &'static str {
        match self {
            KeyRole::Owner => "--owner-private-key-file",
            KeyRole::Voting => "--voting-private-key-file",
            KeyRole::Payout => "--payout-private-key-file",
        }
    }
}

/// A private key flag or argument used wrongly on the command line.
#[derive(Debug, thiserror::Error)]
pub(super) enum PrivateKeyArgError {
    #[error(
        "Choose one source for the {role} private key: {} or {}, given once.",
        .role.stdin_flag(),
        .role.file_flag()
    )]
    ConflictingSources { role: KeyRole },
    #[error(
        "{} needs the path of the file that holds the {role} private key.",
        .role.file_flag()
    )]
    MissingFilePath { role: KeyRole },
    #[error(
        "A private key given on the command line is visible to other users of this computer and is saved in shell history. Pass the {role} private key with {} or {} instead.",
        .role.stdin_flag(),
        .role.file_flag()
    )]
    InlineKey { role: KeyRole },
    #[error(
        "The command {tool} does not take a {role} private key, so {} and {} do not apply to it.",
        .role.stdin_flag(),
        .role.file_flag()
    )]
    ToolTakesNoKey { tool: String, role: KeyRole },
    #[error(
        "A private key would travel unencrypted to {addr}. Send it only to this computer (127.0.0.1, ::1 or localhost) or to an https address."
    )]
    InsecureDestination { addr: String },
}

/// A private key could not be read, or was refused. No variant carries any
/// part of the key.
#[derive(Debug, thiserror::Error)]
pub(super) enum PrivateKeyReadError {
    #[error(
        "{} reads the {role} private key from a pipe or a redirected file. On a terminal the key would be shown as you type it, so pipe it in or use {}.",
        .role.stdin_flag(),
        .role.file_flag()
    )]
    StdinIsTerminal { role: KeyRole },
    #[error("Could not read the {role} private key from standard input")]
    ReadStdin {
        role: KeyRole,
        #[source]
        source: std::io::Error,
    },
    #[error("Could not read the {role} private key file {}", .path.display())]
    ReadFile {
        role: KeyRole,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("The {role} private key file {} is a directory, not a file.", .path.display())]
    NotAFile { role: KeyRole, path: PathBuf },
    #[cfg(unix)]
    #[error(
        "The {role} private key file {} can be read or changed by other users (permissions {mode:04o}). Restrict it to your user, for example with: chmod 600 {}",
        .path.display(),
        .path.display()
    )]
    InsecurePermissions {
        role: KeyRole,
        path: PathBuf,
        mode: u32,
    },
    #[cfg(not(unix))]
    #[error(
        "{} is not available on this platform, because the file's permissions cannot be checked. Use {} instead.",
        .role.file_flag(),
        .role.stdin_flag()
    )]
    FileUnsupportedOnPlatform { role: KeyRole },
    #[error("The {role} private key is empty.")]
    Empty { role: KeyRole },
    #[error("The {role} private key must be a single line.")]
    MultipleLines { role: KeyRole },
    #[error("The {role} private key is longer than {max} bytes.")]
    TooLong { role: KeyRole, max: usize },
    #[error("The {role} private key is not valid UTF-8 text.")]
    NotUtf8 { role: KeyRole },
}

/// Removes every private key flag from `params` — a tool's arguments after
/// its name — and returns the source named for each key, in role order.
///
/// # Errors
///
/// [`PrivateKeyArgError::ConflictingSources`] when a key is given more than
/// one source, [`PrivateKeyArgError::MissingFilePath`] when a file flag has no
/// path.
pub(super) fn take_key_sources(
    params: &mut Vec<String>,
) -> Result<Vec<(KeyRole, SecretSource)>, PrivateKeyArgError> {
    let mut sources = Vec::new();
    for role in KeyRole::ALL {
        let source = secret_source::take_source(params, role.stdin_flag(), role.file_flag())
            .map_err(|error| match error {
                SourceFlagError::Repeated => PrivateKeyArgError::ConflictingSources { role },
                SourceFlagError::MissingPath => PrivateKeyArgError::MissingFilePath { role },
            })?;
        if let Some(source) = source {
            sources.push((role, source));
        }
    }
    Ok(sources)
}

/// Refuses a private key passed as an ordinary argument, in either spelling
/// (`owner-private-key=...` or `owner_private_key=...`).
///
/// # Errors
///
/// [`PrivateKeyArgError::InlineKey`] naming the first role `arguments` holds.
pub(super) fn reject_inline_keys(arguments: &Map<String, Value>) -> Result<(), PrivateKeyArgError> {
    match KeyRole::ALL
        .into_iter()
        .find(|role| arguments.contains_key(role.param()))
    {
        Some(role) => Err(PrivateKeyArgError::InlineKey { role }),
        None => Ok(()),
    }
}

/// Refuses to send a private key over plain HTTP anywhere but this computer.
///
/// # Errors
///
/// [`PrivateKeyArgError::InsecureDestination`] unless `addr` is `https` or a
/// plain-`http` address of this computer.
pub(super) fn ensure_safe_destination(addr: &str) -> Result<(), PrivateKeyArgError> {
    if password::is_private_destination(addr) {
        Ok(())
    } else {
        Err(PrivateKeyArgError::InsecureDestination {
            addr: addr.to_owned(),
        })
    }
}

/// Reads the `role` private key from `source`: exactly one non-empty line.
/// The tool validates its format.
///
/// # Errors
///
/// [`PrivateKeyReadError`] when the source cannot be read safely, or holds
/// anything else.
pub(super) fn read_key(
    role: KeyRole,
    source: &SecretSource,
    stdin: &mut dyn SecretStdin,
) -> Result<SecretString, PrivateKeyReadError> {
    let raw = match source {
        SecretSource::Stdin => stdin.read(READ_LIMIT).map_err(|error| match error {
            StdinError::Terminal => PrivateKeyReadError::StdinIsTerminal { role },
            StdinError::Read(source) => PrivateKeyReadError::ReadStdin { role, source },
        })?,
        SecretSource::File(path) => read_key_file(role, path)?,
    };
    parse_key(role, &raw)
}

fn read_key_file(role: KeyRole, path: &Path) -> Result<Zeroizing<Vec<u8>>, PrivateKeyReadError> {
    secret_source::read_owner_only_file(path, READ_LIMIT).map_err(|error| match error {
        FileError::Read(source) => PrivateKeyReadError::ReadFile {
            role,
            path: path.to_path_buf(),
            source,
        },
        FileError::NotAFile => PrivateKeyReadError::NotAFile {
            role,
            path: path.to_path_buf(),
        },
        #[cfg(unix)]
        FileError::InsecurePermissions { mode } => PrivateKeyReadError::InsecurePermissions {
            role,
            path: path.to_path_buf(),
            mode,
        },
        #[cfg(not(unix))]
        FileError::UnsupportedOnPlatform => PrivateKeyReadError::FileUnsupportedOnPlatform { role },
    })
}

/// Accepts exactly one line and strips a single trailing `\n` or `\r\n`.
fn parse_key(role: KeyRole, raw: &[u8]) -> Result<SecretString, PrivateKeyReadError> {
    let line = match raw.strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
        None => raw,
    };
    if line.len() > MAX_KEY_LEN {
        return Err(PrivateKeyReadError::TooLong {
            role,
            max: MAX_KEY_LEN,
        });
    }
    if line.iter().any(|byte| matches!(byte, b'\n' | b'\r')) {
        return Err(PrivateKeyReadError::MultipleLines { role });
    }
    let text = std::str::from_utf8(line).map_err(|_| PrivateKeyReadError::NotUtf8 { role })?;
    // Whitespace alone would reach the tool as "no key given".
    if text.trim().is_empty() {
        return Err(PrivateKeyReadError::Empty { role });
    }
    Ok(SecretString::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Placeholder key text: not a real key, the tool validates the format.
    const KEY: &str = "payout-key-canary-3";

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// Asserts that no rendering of `error` carries the key.
    fn assert_no_key(error: &dyn std::error::Error) {
        let rendered = format!("{} {error:?} {}", error, password::describe(error));
        assert!(
            !rendered.contains(KEY) && !rendered.contains("canary"),
            "an error must never carry the key: {rendered}"
        );
    }

    #[test]
    fn every_role_maps_to_its_own_parameter_and_flags() {
        let mapped: Vec<_> = KeyRole::ALL
            .into_iter()
            .map(|role| {
                (
                    role.to_string(),
                    role.param(),
                    role.stdin_flag(),
                    role.file_flag(),
                )
            })
            .collect();
        assert_eq!(
            mapped,
            [
                (
                    "owner".to_owned(),
                    "owner_private_key",
                    "--owner-private-key-stdin",
                    "--owner-private-key-file"
                ),
                (
                    "voting".to_owned(),
                    "voting_private_key",
                    "--voting-private-key-stdin",
                    "--voting-private-key-file"
                ),
                (
                    "payout".to_owned(),
                    "payout_private_key",
                    "--payout-private-key-stdin",
                    "--payout-private-key-file"
                ),
            ]
        );
    }

    #[test]
    fn key_flags_are_taken_out_of_the_tool_arguments() {
        let mut params = args(&[
            "network=testnet",
            "--payout-private-key-file=/run/payout",
            "--owner-private-key-stdin",
            "--voting-private-key-file",
            "/run/voting",
            "alias=x",
        ]);
        let sources = take_key_sources(&mut params).expect("valid flags");
        assert_eq!(
            sources,
            [
                (KeyRole::Owner, SecretSource::Stdin),
                (KeyRole::Voting, SecretSource::File("/run/voting".into())),
                (KeyRole::Payout, SecretSource::File("/run/payout".into())),
            ]
        );
        assert_eq!(params, args(&["network=testnet", "alias=x"]));
    }

    #[test]
    fn a_key_with_two_sources_or_no_path_is_refused() {
        let error = take_key_sources(&mut args(&[
            "--voting-private-key-stdin",
            "--voting-private-key-file",
            "/run/voting",
        ]))
        .expect_err("two sources");
        assert!(matches!(
            error,
            PrivateKeyArgError::ConflictingSources {
                role: KeyRole::Voting
            }
        ));
        for list in [
            &["--owner-private-key-file"][..],
            &["--owner-private-key-file="][..],
            &["--owner-private-key-file", "--payout-private-key-stdin"][..],
        ] {
            assert!(
                matches!(
                    take_key_sources(&mut args(list)),
                    Err(PrivateKeyArgError::MissingFilePath {
                        role: KeyRole::Owner
                    })
                ),
                "{list:?}"
            );
        }
    }

    #[test]
    fn exactly_one_non_empty_line_is_accepted() {
        for raw in [KEY.to_owned(), format!("{KEY}\n"), format!("{KEY}\r\n")] {
            let key = parse_key(KeyRole::Payout, raw.as_bytes()).expect("one line");
            assert_eq!(key.expose_secret(), KEY, "from {raw:?}");
        }
        for raw in [&b""[..], b"\n", b" \t\r\n"] {
            assert!(
                matches!(
                    parse_key(KeyRole::Payout, raw),
                    Err(PrivateKeyReadError::Empty {
                        role: KeyRole::Payout
                    })
                ),
                "{raw:?}"
            );
        }
        let error =
            parse_key(KeyRole::Payout, format!("{KEY}\n{KEY}").as_bytes()).expect_err("two lines");
        assert!(matches!(error, PrivateKeyReadError::MultipleLines { .. }));
        assert_no_key(&error);
        assert!(matches!(
            parse_key(KeyRole::Payout, &[0xff, 0xfe]),
            Err(PrivateKeyReadError::NotUtf8 { .. })
        ));
        let endless = std::io::Read::take(std::io::repeat(b'a'), 10 * READ_LIMIT as u64);
        let raw = password::read_bounded(endless, READ_LIMIT).expect("bounded read");
        assert!(matches!(
            parse_key(KeyRole::Payout, &raw),
            Err(PrivateKeyReadError::TooLong { .. })
        ));
    }

    #[test]
    fn a_key_is_never_in_debug_output() {
        let key = parse_key(KeyRole::Owner, KEY.as_bytes()).expect("one line");
        assert!(!format!("{key:?}").contains("canary"));
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_is_read_only_when_its_owner_alone_can_reach_it() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("payout");
        std::fs::write(&path, format!("{KEY}\n")).expect("write key file");
        for (mode, readable) in [(0o600, true), (0o400, true), (0o644, false), (0o660, false)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .expect("set permissions");
            let source = SecretSource::File(path.clone());
            match read_key(KeyRole::Payout, &source, &mut NoStdin) {
                Ok(key) => {
                    assert!(readable, "mode {mode:o} must be refused");
                    assert_eq!(key.expose_secret(), KEY);
                }
                Err(error) => {
                    assert!(!readable, "mode {mode:o}: {error}");
                    assert!(
                        matches!(
                            error,
                            PrivateKeyReadError::InsecurePermissions { role: KeyRole::Payout, mode: reported, .. }
                                if reported == mode
                        ),
                        "{error:?}"
                    );
                    assert!(error.to_string().contains("chmod 600"), "{error}");
                    assert_no_key(&error);
                }
            }
        }
        let error = read_key(
            KeyRole::Owner,
            &SecretSource::File(dir.path().join("absent")),
            &mut NoStdin,
        )
        .expect_err("missing file");
        assert!(matches!(
            error,
            PrivateKeyReadError::ReadFile {
                role: KeyRole::Owner,
                ..
            }
        ));
    }

    /// A key file must never touch standard input.
    #[cfg(unix)]
    struct NoStdin;

    #[cfg(unix)]
    impl SecretStdin for NoStdin {
        fn read(&mut self, _limit: usize) -> Result<Zeroizing<Vec<u8>>, StdinError> {
            panic!("standard input must not be read for a key file")
        }
    }
}
