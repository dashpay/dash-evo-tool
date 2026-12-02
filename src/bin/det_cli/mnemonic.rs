//! Non-interactive recovery phrase input: `--mnemonic-stdin` and
//! `--mnemonic-file`.
//!
//! A recovery phrase given as `mnemonic=...` is visible to every local user
//! through `ps` and is saved in shell history. These flags read it from a pipe
//! or from an owner-only file instead and deliver it as the tool's `mnemonic`
//! parameter; the tool itself (`src/mcp/tools/`) never learns where it came
//! from.

use std::path::{Path, PathBuf};

use platform_wallet_storage::secrets::SecretString;
use serde_json::{Map, Value};

use super::password;
use super::secret_source::{
    self, FileError, SecretSource, SecretStdin, SourceFlagError, StdinError,
};

/// Tool parameter the recovery phrase is delivered as.
pub(super) const MNEMONIC_PARAM: &str = "mnemonic";

const STDIN_FLAG: &str = "--mnemonic-stdin";
const FILE_FLAG: &str = "--mnemonic-file";

/// Longest accepted input: far above any BIP-39 phrase, low enough to bound
/// the read.
const MAX_PHRASE_LEN: usize = 1024;

/// Bytes read before giving up: the longest accepted phrase, a CRLF line
/// ending, and one more byte so an over-long input is refused rather than
/// silently truncated.
const READ_LIMIT: usize = MAX_PHRASE_LEN + 3;

/// Shown when the phrase is passed inline; the command still runs.
pub(super) const INLINE_MNEMONIC_WARNING: &str = "Warning: a recovery phrase given as mnemonic=... is visible to other users of this computer and is saved in shell history. Pass it with --mnemonic-stdin or --mnemonic-file instead.";

/// A recovery phrase flag used wrongly on the command line.
#[derive(Debug, thiserror::Error)]
pub(super) enum MnemonicArgError {
    #[error("Choose one recovery phrase source: --mnemonic-stdin or --mnemonic-file, given once.")]
    ConflictingSources,
    #[error("--mnemonic-file needs the path of the file that holds the recovery phrase.")]
    MissingFilePath,
    #[error(
        "Choose one recovery phrase source: mnemonic=..., --mnemonic-stdin or --mnemonic-file."
    )]
    InlineAndFlag,
    #[error(
        "The command {tool} does not take a recovery phrase, so --mnemonic-stdin and --mnemonic-file do not apply to it."
    )]
    ToolTakesNoMnemonic { tool: String },
    #[error(
        "The recovery phrase would travel unencrypted to {addr}. Send it only to this computer (127.0.0.1, ::1 or localhost) or to an https address."
    )]
    InsecureDestination { addr: String },
}

/// The recovery phrase could not be read, or was refused. No variant carries
/// any part of the phrase.
#[derive(Debug, thiserror::Error)]
pub(super) enum MnemonicReadError {
    #[error(
        "--mnemonic-stdin reads the recovery phrase from a pipe or a redirected file. On a terminal the phrase would be shown as you type it, so pipe it in or use --mnemonic-file."
    )]
    StdinIsTerminal,
    #[error("Could not read the recovery phrase from standard input")]
    ReadStdin {
        #[source]
        source: std::io::Error,
    },
    #[error("Could not read the recovery phrase file {}", .path.display())]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("The recovery phrase file {} is a directory, not a file.", .path.display())]
    NotAFile { path: PathBuf },
    #[cfg(unix)]
    #[error(
        "The recovery phrase file {} can be read or changed by other users (permissions {mode:04o}). Restrict it to your user, for example with: chmod 600 {}",
        .path.display(),
        .path.display()
    )]
    InsecurePermissions { path: PathBuf, mode: u32 },
    #[cfg(not(unix))]
    #[error(
        "--mnemonic-file is not available on this platform, because the file's permissions cannot be checked. Use --mnemonic-stdin instead."
    )]
    FileUnsupportedOnPlatform,
    #[error("The recovery phrase is empty.")]
    Empty,
    #[error("The recovery phrase must be a single line.")]
    MultipleLines,
    #[error("The recovery phrase is longer than {max} bytes.")]
    TooLong { max: usize },
    #[error("The recovery phrase is not valid UTF-8 text.")]
    NotUtf8,
}

/// Removes the recovery phrase flags from `params` — a tool's arguments after
/// its name — and returns the source they name, if any.
///
/// # Errors
///
/// [`MnemonicArgError::ConflictingSources`] when more than one flag is given,
/// [`MnemonicArgError::MissingFilePath`] when `--mnemonic-file` has no path.
pub(super) fn take_mnemonic_source(
    params: &mut Vec<String>,
) -> Result<Option<SecretSource>, MnemonicArgError> {
    secret_source::take_source(params, STDIN_FLAG, FILE_FLAG).map_err(|error| match error {
        SourceFlagError::Repeated => MnemonicArgError::ConflictingSources,
        SourceFlagError::MissingPath => MnemonicArgError::MissingFilePath,
    })
}

/// Checks a `--mnemonic-stdin` / `--mnemonic-file` call before the phrase is
/// read, so a mistyped command never consumes it.
///
/// `takes_mnemonic` is whether the tool declares the parameter, `None` when
/// unknown over HTTP: the server is then the authority.
///
/// # Errors
///
/// [`MnemonicArgError`] when the phrase is also inline or the tool takes no
/// phrase.
pub(super) fn check_request(
    tool: &str,
    arguments: &Map<String, Value>,
    takes_mnemonic: Option<bool>,
) -> Result<(), MnemonicArgError> {
    if arguments.contains_key(MNEMONIC_PARAM) {
        return Err(MnemonicArgError::InlineAndFlag);
    }
    if takes_mnemonic == Some(false) {
        return Err(MnemonicArgError::ToolTakesNoMnemonic {
            tool: tool.to_owned(),
        });
    }
    Ok(())
}

/// Refuses to send a recovery phrase, inline or read, over plain HTTP
/// anywhere but this computer.
///
/// # Errors
///
/// [`MnemonicArgError::InsecureDestination`] unless `addr` is `https` or a
/// plain-`http` address of this computer.
pub(super) fn ensure_safe_destination(addr: &str) -> Result<(), MnemonicArgError> {
    if password::is_private_destination(addr) {
        Ok(())
    } else {
        Err(MnemonicArgError::InsecureDestination {
            addr: addr.to_owned(),
        })
    }
}

/// The warning for a phrase passed inline as `mnemonic=...`, if it was.
pub(super) fn inline_mnemonic_warning(arguments: &Map<String, Value>) -> Option<&'static str> {
    arguments
        .contains_key(MNEMONIC_PARAM)
        .then_some(INLINE_MNEMONIC_WARNING)
}

/// Reads the recovery phrase from `source`: exactly one non-empty line.
///
/// # Errors
///
/// [`MnemonicReadError`] when the source cannot be read safely, or holds
/// anything else.
pub(super) fn read_mnemonic(
    source: &SecretSource,
    stdin: &mut dyn SecretStdin,
) -> Result<SecretString, MnemonicReadError> {
    let raw = match source {
        SecretSource::Stdin => stdin.read(READ_LIMIT).map_err(|error| match error {
            StdinError::Terminal => MnemonicReadError::StdinIsTerminal,
            StdinError::Read(source) => MnemonicReadError::ReadStdin { source },
        })?,
        SecretSource::File(path) => read_phrase_file(path)?,
    };
    parse_phrase(&raw)
}

fn read_phrase_file(path: &Path) -> Result<zeroize::Zeroizing<Vec<u8>>, MnemonicReadError> {
    secret_source::read_owner_only_file(path, READ_LIMIT).map_err(|error| match error {
        FileError::Read(source) => MnemonicReadError::ReadFile {
            path: path.to_path_buf(),
            source,
        },
        FileError::NotAFile => MnemonicReadError::NotAFile {
            path: path.to_path_buf(),
        },
        #[cfg(unix)]
        FileError::InsecurePermissions { mode } => MnemonicReadError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
        },
        #[cfg(not(unix))]
        FileError::UnsupportedOnPlatform => MnemonicReadError::FileUnsupportedOnPlatform,
    })
}

/// Accepts exactly one line and strips a single trailing `\n` or `\r\n`. The
/// tool normalizes the words.
fn parse_phrase(raw: &[u8]) -> Result<SecretString, MnemonicReadError> {
    let line = match raw.strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
        None => raw,
    };
    if line.len() > MAX_PHRASE_LEN {
        return Err(MnemonicReadError::TooLong {
            max: MAX_PHRASE_LEN,
        });
    }
    if line.iter().any(|byte| matches!(byte, b'\n' | b'\r')) {
        return Err(MnemonicReadError::MultipleLines);
    }
    let text = std::str::from_utf8(line).map_err(|_| MnemonicReadError::NotUtf8)?;
    if text.trim().is_empty() {
        return Err(MnemonicReadError::Empty);
    }
    Ok(SecretString::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Not a valid BIP-39 phrase: the CLI reads it, the tool validates it.
    const PHRASE: &str = "alpha bravo canary delta echo foxtrot";

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn inline(phrase: bool) -> Map<String, Value> {
        let mut arguments = Map::new();
        arguments.insert("network".to_owned(), Value::String("testnet".to_owned()));
        if phrase {
            arguments.insert(MNEMONIC_PARAM.to_owned(), Value::String(PHRASE.to_owned()));
        }
        arguments
    }

    /// Asserts that no rendering of `error` carries the phrase.
    fn assert_no_phrase(error: &dyn std::error::Error) {
        let rendered = format!("{} {error:?} {}", error, password::describe(error));
        assert!(
            !rendered.contains(PHRASE) && !rendered.contains("canary"),
            "an error must never carry the recovery phrase: {rendered}"
        );
    }

    #[test]
    fn the_phrase_flags_are_taken_out_of_the_tool_arguments() {
        let mut params = args(&["network=testnet", "--mnemonic-stdin", "alias=x"]);
        let source = take_mnemonic_source(&mut params).expect("valid flag");
        assert_eq!(source, Some(SecretSource::Stdin));
        assert_eq!(params, args(&["network=testnet", "alias=x"]));

        let mut params = args(&["--mnemonic-file=/run/phrase", "network=testnet"]);
        let source = take_mnemonic_source(&mut params).expect("valid flag");
        assert_eq!(source, Some(SecretSource::File("/run/phrase".into())));
        assert_eq!(params, args(&["network=testnet"]));

        let mut params = args(&["network=testnet"]);
        assert_eq!(take_mnemonic_source(&mut params).expect("no flag"), None);
        assert_eq!(params, args(&["network=testnet"]));
    }

    #[test]
    fn more_than_one_phrase_source_or_a_missing_path_is_refused() {
        for list in [
            &["--mnemonic-stdin", "--mnemonic-stdin"][..],
            &["--mnemonic-stdin", "--mnemonic-file", "/run/phrase"][..],
        ] {
            assert!(
                matches!(
                    take_mnemonic_source(&mut args(list)),
                    Err(MnemonicArgError::ConflictingSources)
                ),
                "{list:?}"
            );
        }
        for list in [&["--mnemonic-file"][..], &["--mnemonic-file="][..]] {
            assert!(
                matches!(
                    take_mnemonic_source(&mut args(list)),
                    Err(MnemonicArgError::MissingFilePath)
                ),
                "{list:?}"
            );
        }
    }

    #[test]
    fn a_phrase_request_is_checked_before_the_phrase_is_read() {
        let tool = "core-wallet-import";
        assert!(check_request(tool, &inline(false), Some(true)).is_ok());
        assert!(check_request(tool, &inline(false), None).is_ok());

        let error = check_request(tool, &inline(true), Some(true)).expect_err("inline and a flag");
        assert!(matches!(error, MnemonicArgError::InlineAndFlag));
        assert_no_phrase(&error);

        assert!(matches!(
            check_request("core-wallets-list", &inline(false), Some(false)),
            Err(MnemonicArgError::ToolTakesNoMnemonic { tool }) if tool == "core-wallets-list"
        ));
    }

    #[test]
    fn a_phrase_goes_over_http_only_to_this_computer_or_over_https() {
        for addr in ["http://127.0.0.1:9527/mcp", "https://det.example.com/mcp"] {
            assert!(ensure_safe_destination(addr).is_ok(), "{addr}");
        }
        for addr in ["http://192.168.1.5:9527/mcp", "not a url"] {
            assert!(matches!(
                ensure_safe_destination(addr),
                Err(MnemonicArgError::InsecureDestination { addr: reported }) if reported == addr
            ));
        }
    }

    #[test]
    fn only_an_inline_phrase_gets_the_warning() {
        assert_eq!(inline_mnemonic_warning(&inline(false)), None);
        assert_eq!(
            inline_mnemonic_warning(&inline(true)),
            Some(INLINE_MNEMONIC_WARNING)
        );
    }

    #[test]
    fn exactly_one_line_is_accepted_and_only_its_line_ending_is_stripped() {
        for raw in [
            PHRASE.to_owned(),
            format!("{PHRASE}\n"),
            format!("{PHRASE}\r\n"),
        ] {
            let phrase = parse_phrase(raw.as_bytes()).expect("one line");
            assert_eq!(phrase.expose_secret(), PHRASE, "from {raw:?}");
        }
    }

    #[test]
    fn anything_but_one_non_empty_line_is_refused() {
        for raw in [&b""[..], b"\n", b"\r\n", b"   \n"] {
            assert!(
                matches!(parse_phrase(raw), Err(MnemonicReadError::Empty)),
                "{raw:?}"
            );
        }
        for raw in [format!("{PHRASE}\nsecond"), format!("{PHRASE}\n\n")] {
            let error = parse_phrase(raw.as_bytes()).expect_err("more than one line");
            assert!(matches!(error, MnemonicReadError::MultipleLines));
            assert_no_phrase(&error);
        }
        assert!(matches!(
            parse_phrase(&[0xff, 0xfe]),
            Err(MnemonicReadError::NotUtf8)
        ));
    }

    #[test]
    fn an_over_long_phrase_is_refused_not_truncated() {
        let endless = std::io::Read::take(std::io::repeat(b'a'), 10 * READ_LIMIT as u64);
        let raw = password::read_bounded(endless, READ_LIMIT).expect("bounded read");
        assert_eq!(raw.len(), READ_LIMIT);
        assert!(matches!(
            parse_phrase(&raw),
            Err(MnemonicReadError::TooLong { .. })
        ));
    }

    #[test]
    fn the_phrase_is_never_in_debug_output() {
        let phrase = parse_phrase(PHRASE.as_bytes()).expect("one line");
        assert!(!format!("{phrase:?}").contains("canary"));
    }

    #[cfg(unix)]
    #[test]
    fn a_phrase_file_is_read_only_when_its_owner_alone_can_reach_it() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("phrase");
        std::fs::write(&path, format!("{PHRASE}\n")).expect("write phrase file");
        for (mode, readable) in [(0o600, true), (0o400, true), (0o640, false), (0o604, false)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .expect("set permissions");
            let result = read_phrase_file(&path).and_then(|raw| parse_phrase(&raw));
            match result {
                Ok(phrase) => {
                    assert!(readable, "mode {mode:o} must be refused");
                    assert_eq!(phrase.expose_secret(), PHRASE);
                }
                Err(error) => {
                    assert!(!readable, "mode {mode:o}: {error}");
                    assert!(
                        matches!(error, MnemonicReadError::InsecurePermissions { .. }),
                        "{error:?}"
                    );
                    assert_no_phrase(&error);
                }
            }
        }
        assert!(matches!(
            read_phrase_file(dir.path()),
            Err(MnemonicReadError::NotAFile { .. })
        ));
    }
}
