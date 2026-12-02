//! Non-interactive private key input: `--<role>-private-key-stdin` and
//! `--<role>-private-key-file` for the owner, voting and payout keys, and
//! `--private-keys-stdin` for several keys from one labeled pipe.
//!
//! A key given as `<role>-private-key=...` is visible to every local user
//! through `ps` and is saved in shell history, so det-cli refuses it. These
//! flags read each key from a pipe or from an owner-only file instead and
//! deliver it as the tool's `<role>_private_key` parameter; the tool itself
//! (`src/mcp/tools/`) never learns where it came from.

use std::path::Path;

use platform_wallet_storage::secrets::SecretString;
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

/// Reads several keys from one pipe, one `<role>=<key>` line each.
pub(super) const KEYS_STDIN_FLAG: &str = "--private-keys-stdin";

/// Longest accepted `--private-keys-stdin` input: one line per role, each with
/// the longest label, the longest accepted key and a CRLF line ending.
const MAX_KEYS_INPUT: usize = KeyRole::ALL.len() * ("payout=".len() + MAX_KEY_LEN + 2);

/// Which of a masternode's private keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyRole {
    Owner,
    Voting,
    Payout,
}

impl std::fmt::Display for KeyRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl KeyRole {
    pub(super) const ALL: [KeyRole; 3] = [KeyRole::Owner, KeyRole::Voting, KeyRole::Payout];

    /// The role's name, also its label in `--private-keys-stdin` input.
    fn label(self) -> &'static str {
        match self {
            KeyRole::Owner => "owner",
            KeyRole::Voting => "voting",
            KeyRole::Payout => "payout",
        }
    }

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
    #[error("Use {flag} with its leading dashes to supply a private key.")]
    MissingFlagPrefix { flag: &'static str },
    #[error(
        "The command {tool} does not take a {role} private key, so {} and {} do not apply to it.",
        .role.stdin_flag(),
        .role.file_flag()
    )]
    ToolTakesNoKey { tool: String, role: KeyRole },
    #[error(
        "Give --private-keys-stdin once, and without the --<role>-private-key-stdin or --<role>-private-key-file flags."
    )]
    KeysStdinConflict,
    #[error(
        "The command {tool} does not take the owner, voting and payout private keys, so --private-keys-stdin does not apply to it."
    )]
    ToolTakesNoKeys { tool: String },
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
        "{} reads the {role} private key from a pipe or a redirected file. On a terminal the key would be shown as you type it, so pipe it in.",
        .role.stdin_flag()
    )]
    StdinIsTerminal { role: KeyRole },
    #[error("Could not read the {role} private key from standard input")]
    ReadStdin {
        role: KeyRole,
        #[source]
        source: std::io::Error,
    },
    #[error("Could not read the file supplied by {}", .role.file_flag())]
    ReadFile {
        role: KeyRole,
        #[source]
        source: std::io::Error,
    },
    #[error("Give {} a file path. The current path points to a directory.", .role.file_flag())]
    NotAFile { role: KeyRole },
    #[cfg(unix)]
    #[error(
        "The {role} private key file can be read or changed by other users (permissions {mode:04o}). Restrict it to your user with chmod 600."
    )]
    InsecurePermissions { role: KeyRole, mode: u32 },
    #[cfg(not(unix))]
    #[error(
        "{} is not available on this platform, because the file's permissions cannot be checked. Use {} for one key or --private-keys-stdin for several keys.",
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
    #[error(
        "--private-keys-stdin reads the private keys from a pipe or a redirected file. On a terminal the keys would be shown as you type them, so pipe them in."
    )]
    KeysStdinIsTerminal,
    #[error("Could not read the private keys from standard input")]
    ReadKeysStdin {
        #[source]
        source: std::io::Error,
    },
    #[error("The private keys input is longer than {max} bytes.")]
    KeysTooLong { max: usize },
    #[error(
        "The private keys input holds no key. Give one key per line as owner=<key>, voting=<key> or payout=<key>."
    )]
    NoKeys,
    #[error(
        "Line {line} of the private keys input is not in the form <role>=<key>. Start it with owner=, voting= or payout=."
    )]
    UnlabeledLine { line: usize },
    #[error(
        "Line {line} of the private keys input names an unknown key. Use owner, voting or payout."
    )]
    UnknownRole { line: usize },
    #[error("The {role} private key is given more than once.")]
    DuplicateKey { role: KeyRole },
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

/// Removes every `--private-keys-stdin` from `params` and returns whether it
/// was given.
///
/// # Errors
///
/// [`PrivateKeyArgError::KeysStdinConflict`] when it is given more than once.
pub(super) fn take_keys_stdin(params: &mut Vec<String>) -> Result<bool, PrivateKeyArgError> {
    let before = params.len();
    params.retain(|arg| arg != KEYS_STDIN_FLAG);
    match before - params.len() {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(PrivateKeyArgError::KeysStdinConflict),
    }
}

fn same_cli_name(left: &str, right: &str) -> bool {
    let normalize = |byte: u8| {
        if byte == b'-' {
            b'_'
        } else {
            byte.to_ascii_lowercase()
        }
    };
    left.bytes().map(normalize).eq(right.bytes().map(normalize))
}

/// Refuses a private key passed as a command-line argument, in any spelling:
/// `owner-private-key=...`, `--owner_private_key=...`, `-voting-private-key`
/// followed by the key, and so on. Runs on the raw arguments, before a
/// `--...-file` flag could take a key argument as its path; the value after
/// `=` of a dashed argument is checked too. A file whose name only looks like
/// a key argument stays reachable with a `./` prefix. Refuses source flags
/// missing their leading dashes so the tool never silently ignores a key.
///
/// # Errors
///
/// [`PrivateKeyArgError::InlineKey`] names the role of the first key found.
/// [`PrivateKeyArgError::MissingFlagPrefix`] names the intended source flag.
pub(super) fn reject_inline_keys(tool: &str, args: &[String]) -> Result<(), PrivateKeyArgError> {
    // Compares in place: an argument may be the key itself, so it is not copied.
    let names_key = |arg: &str| -> Option<KeyRole> {
        let pair = arg.split_once('=');
        let name = pair.map_or(arg, |(name, _)| name);
        let name = name.trim_start_matches('-');
        KeyRole::ALL.into_iter().find(|role| {
            same_cli_name(name, role.param())
                || (tool == "masternode_identity_load"
                    && pair.is_some()
                    && same_cli_name(name, role.label()))
        })
    };
    for arg in args {
        let value = arg
            .strip_prefix('-')
            .and_then(|flag| flag.split_once('='))
            .map(|(_, value)| value);
        if let Some(role) = names_key(arg).or_else(|| value.and_then(names_key)) {
            return Err(PrivateKeyArgError::InlineKey { role });
        }
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        if let Some(flag) = std::iter::once(KEYS_STDIN_FLAG)
            .chain(
                KeyRole::ALL
                    .into_iter()
                    .flat_map(|role| [role.stdin_flag(), role.file_flag()]),
            )
            .find(|flag| {
                flag.strip_prefix("--")
                    .is_some_and(|unprefixed| same_cli_name(name, unprefixed))
            })
        {
            return Err(PrivateKeyArgError::MissingFlagPrefix { flag });
        }
    }
    Ok(())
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
        FileError::Read(source) => PrivateKeyReadError::ReadFile { role, source },
        FileError::NotAFile => PrivateKeyReadError::NotAFile { role },
        #[cfg(unix)]
        FileError::InsecurePermissions { mode } => {
            PrivateKeyReadError::InsecurePermissions { role, mode }
        }
        #[cfg(not(unix))]
        FileError::UnsupportedOnPlatform => PrivateKeyReadError::FileUnsupportedOnPlatform { role },
    })
}

/// Reads every key `--private-keys-stdin` supplies: one `<role>=<key>` line
/// per key, each role at most once, blank lines ignored. The tool validates
/// each key's format.
///
/// # Errors
///
/// [`PrivateKeyReadError`] when standard input cannot be read safely or holds
/// anything else. No error carries any part of the input but a line number.
pub(super) fn read_keys(
    stdin: &mut dyn SecretStdin,
) -> Result<Vec<(KeyRole, SecretString)>, PrivateKeyReadError> {
    let raw = stdin
        .read(MAX_KEYS_INPUT + 1)
        .map_err(|error| match error {
            StdinError::Terminal => PrivateKeyReadError::KeysStdinIsTerminal,
            StdinError::Read(source) => PrivateKeyReadError::ReadKeysStdin { source },
        })?;
    parse_keys(&raw)
}

fn parse_keys(raw: &[u8]) -> Result<Vec<(KeyRole, SecretString)>, PrivateKeyReadError> {
    if raw.len() > MAX_KEYS_INPUT {
        return Err(PrivateKeyReadError::KeysTooLong {
            max: MAX_KEYS_INPUT,
        });
    }
    let mut keys: Vec<(KeyRole, SecretString)> = Vec::new();
    for (index, line) in raw.split(|byte| *byte == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.trim_ascii().is_empty() {
            continue;
        }
        let number = index + 1;
        let Some((label, value)) = line
            .iter()
            .position(|byte| *byte == b'=')
            .map(|at| (&line[..at], &line[at + 1..]))
        else {
            return Err(PrivateKeyReadError::UnlabeledLine { line: number });
        };
        let role = KeyRole::ALL
            .into_iter()
            .find(|role| label.trim_ascii() == role.label().as_bytes())
            .ok_or(PrivateKeyReadError::UnknownRole { line: number })?;
        if keys.iter().any(|(seen, _)| *seen == role) {
            return Err(PrivateKeyReadError::DuplicateKey { role });
        }
        keys.push((role, parse_key(role, value.trim_ascii())?));
    }
    if keys.is_empty() {
        return Err(PrivateKeyReadError::NoKeys);
    }
    Ok(keys)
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
    fn a_key_argument_is_recognized_in_any_spelling_but_a_prefixed_path_is_not() {
        for (arg, role) in [
            ("owner-private-key=x", KeyRole::Owner),
            ("--owner_private_key=x", KeyRole::Owner),
            ("-Voting-Private-Key", KeyRole::Voting),
            ("payout_private_key", KeyRole::Payout),
            ("--password-file=payout-private-key=x", KeyRole::Payout),
        ] {
            assert!(
                matches!(
                    reject_inline_keys("masternode_identity_load", &args(&["network=testnet", arg])),
                    Err(PrivateKeyArgError::InlineKey { role: found }) if found == role
                ),
                "{arg}"
            );
        }
        for arg in [
            "./owner-private-key=x",
            "--owner-private-key-file=./owner-private-key=x",
            "--owner-private-key-stdin",
            "--private-keys-stdin",
            "alias=owner-private-key=x",
            "owner-private-key-hint=x",
        ] {
            assert!(
                reject_inline_keys("masternode_identity_load", &args(&[arg])).is_ok(),
                "{arg}"
            );
        }
    }

    #[test]
    fn the_keys_flag_is_taken_once() {
        let mut params = args(&["network=testnet", KEYS_STDIN_FLAG, "alias=x"]);
        assert!(take_keys_stdin(&mut params).expect("one flag"));
        assert_eq!(params, args(&["network=testnet", "alias=x"]));
        assert!(!take_keys_stdin(&mut params).expect("no flag"));
        assert!(matches!(
            take_keys_stdin(&mut args(&[KEYS_STDIN_FLAG, KEYS_STDIN_FLAG])),
            Err(PrivateKeyArgError::KeysStdinConflict)
        ));
    }

    const OWNER: &str = "owner-key-canary-1";

    fn parsed(raw: &str) -> Vec<(KeyRole, String)> {
        parse_keys(raw.as_bytes())
            .expect("valid input")
            .into_iter()
            .map(|(role, key)| (role, key.expose_secret().to_owned()))
            .collect()
    }

    #[test]
    fn labeled_keys_are_read_one_per_line() {
        assert_eq!(
            parsed(&format!(
                "\n payout = {KEY}\r\nowner={OWNER}\n\n  \nvoting=v=w\n"
            )),
            [
                (KeyRole::Payout, KEY.to_owned()),
                (KeyRole::Owner, OWNER.to_owned()),
                (KeyRole::Voting, "v=w".to_owned()),
            ]
        );
        assert_eq!(
            parsed(&format!("owner={OWNER}")),
            [(KeyRole::Owner, OWNER.to_owned())]
        );
    }

    #[test]
    fn malformed_labeled_keys_are_refused_without_echoing_them() {
        use PrivateKeyReadError as E;
        for (raw, expected) in [
            (String::new(), E::NoKeys),
            ("\n \r\n".to_owned(), E::NoKeys),
            (
                format!("owner={OWNER}\n{KEY}\n"),
                E::UnlabeledLine { line: 2 },
            ),
            (format!("canary={KEY}\n"), E::UnknownRole { line: 1 }),
            (
                format!("owner_private_key={KEY}\n"),
                E::UnknownRole { line: 1 },
            ),
            (
                format!("payout={KEY}\npayout={KEY}\n"),
                E::DuplicateKey {
                    role: KeyRole::Payout,
                },
            ),
            (
                "voting= \n".to_owned(),
                E::Empty {
                    role: KeyRole::Voting,
                },
            ),
            (
                format!("owner={KEY}\rcanary\n"),
                E::MultipleLines {
                    role: KeyRole::Owner,
                },
            ),
            (
                format!("payout={}\n", "a".repeat(MAX_KEY_LEN + 1)),
                E::TooLong {
                    role: KeyRole::Payout,
                    max: MAX_KEY_LEN,
                },
            ),
        ] {
            let error = parse_keys(raw.as_bytes()).expect_err("refused");
            assert_eq!(error.to_string(), expected.to_string(), "{raw:?}");
            assert_no_key(&error);
        }
        assert!(matches!(
            parse_keys(&[b'o', b'w', b'n', b'e', b'r', b'=', 0xff]),
            Err(PrivateKeyReadError::NotUtf8 {
                role: KeyRole::Owner
            })
        ));
    }

    #[test]
    fn an_over_long_keys_input_is_refused_not_truncated() {
        let longest = KeyRole::ALL
            .map(|role| format!("{role}={}\r\n", "a".repeat(MAX_KEY_LEN)))
            .concat();
        assert!(longest.len() <= MAX_KEYS_INPUT);
        assert_eq!(parse_keys(longest.as_bytes()).expect("longest").len(), 3);

        let endless = std::io::Read::take(std::io::repeat(b'\n'), 10 * MAX_KEYS_INPUT as u64);
        let mut pipe = Endless(Some(endless));
        assert!(matches!(
            read_keys(&mut pipe),
            Err(PrivateKeyReadError::KeysTooLong {
                max: MAX_KEYS_INPUT
            })
        ));
    }

    /// A pipe longer than any accepted input.
    struct Endless<R>(Option<R>);

    impl<R: std::io::Read> SecretStdin for Endless<R> {
        fn read(&mut self, limit: usize) -> Result<Zeroizing<Vec<u8>>, StdinError> {
            let reader = self.0.take().expect("read once");
            password::read_bounded(reader, limit).map_err(StdinError::Read)
        }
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
