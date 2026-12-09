//! Where a secret comes from: a `--<name>-stdin` / `--<name>-file` flag pair,
//! the one standard input every such flag shares, and owner-only files.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use platform_wallet_storage::secrets::SecretString;
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use super::password;

/// Permission bits that let anyone but the owner read or change the file.
/// OpenSSH refuses a private key with any of them set.
#[cfg(unix)]
const GROUP_OR_OTHER_ACCESS: u32 = 0o077;

/// Where one secret comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SecretSource {
    Stdin,
    File(PathBuf),
}

/// A source flag pair used wrongly; each secret reports it in its own words.
#[derive(Debug)]
pub(super) enum SourceFlagError {
    /// More than one source flag of the pair, or one flag twice.
    Repeated,
    /// The file flag without a path.
    MissingPath,
}

#[derive(Debug, thiserror::Error)]
#[error("Give a file path immediately after {flag}.")]
pub(super) struct MissingFileOperand {
    flag: &'static str,
}

fn is_file_operand(value: &str) -> bool {
    !value.is_empty() && (!value.starts_with("--") || value == "--help")
}

/// Recognize help options outside a protected file flag's operand.
pub(super) fn wants_help(
    params: &[String],
    file_flags: impl Iterator<Item = &'static str> + Clone,
) -> bool {
    let mut params = params.iter().peekable();
    while let Some(param) = params.next() {
        if matches!(param.as_str(), "-h" | "--help") {
            return true;
        }
        if file_flags.clone().any(|flag| flag == param)
            && params
                .peek()
                .is_some_and(|operand| is_file_operand(operand))
        {
            params.next();
        }
    }
    false
}

/// Check the original adjacency before extracting other source flags.
pub(super) fn check_file_operands(
    params: &[String],
    file_flags: impl IntoIterator<Item = &'static str>,
) -> Result<(), MissingFileOperand> {
    for flag in file_flags {
        for (index, param) in params.iter().enumerate() {
            if param == flag
                && !params
                    .get(index + 1)
                    .is_some_and(|path| is_file_operand(path))
            {
                return Err(MissingFileOperand { flag });
            }
        }
    }
    Ok(())
}

/// More than one secret asked to read standard input.
#[derive(Debug, thiserror::Error)]
#[error(
    "Only one input can read standard input. Specify one stdin option. For several masternode keys, use --private-keys-stdin."
)]
pub(super) struct StdinSharedError;

/// Standard input could not be read for a secret.
#[derive(Debug)]
pub(super) enum StdinError {
    /// Standard input is a terminal, which would show the secret as typed.
    Terminal,
    Read(std::io::Error),
}

/// An owner-only secret file was refused or could not be read.
#[derive(Debug)]
pub(super) enum FileError {
    Read(std::io::Error),
    NotAFile,
    #[cfg(unix)]
    InsecurePermissions {
        mode: u32,
    },
    #[cfg(not(unix))]
    UnsupportedOnPlatform,
}

/// Standard input as secrets read it; tests substitute a pipe of their own.
pub(super) trait SecretStdin {
    /// Reads at most `limit` bytes into a zeroizing buffer.
    fn read(&mut self, limit: usize) -> Result<Zeroizing<Vec<u8>>, StdinError>;
}

/// This process's standard input, read past std's unwiped buffer.
pub(super) struct ProcessStdin;

impl SecretStdin for ProcessStdin {
    fn read(&mut self, limit: usize) -> Result<Zeroizing<Vec<u8>>, StdinError> {
        if std::io::stdin().is_terminal() {
            return Err(StdinError::Terminal);
        }
        password::raw_stdin()
            .and_then(|stdin| password::read_bounded(stdin, limit))
            .map_err(StdinError::Read)
    }
}

/// Removes `stdin_flag`, `file_flag <path>` and `file_flag=<path>` from
/// `params` and returns the source they name, if any.
///
/// # Errors
///
/// [`SourceFlagError`] when the pair is given more than once or the file flag
/// has no path.
pub(super) fn take_source(
    params: &mut Vec<String>,
    stdin_flag: &str,
    file_flag: &str,
) -> Result<Option<SecretSource>, SourceFlagError> {
    let mut source = None;
    let mut kept = Vec::with_capacity(params.len());
    let mut args = std::mem::take(params).into_iter();
    while let Some(arg) = args.next() {
        let named = if arg == stdin_flag {
            SecretSource::Stdin
        } else if arg == file_flag {
            match args.next() {
                Some(path) if is_file_operand(&path) => SecretSource::File(PathBuf::from(path)),
                _ => return Err(SourceFlagError::MissingPath),
            }
        } else if let Some(path) = arg
            .strip_prefix(file_flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            if path.is_empty() {
                return Err(SourceFlagError::MissingPath);
            }
            SecretSource::File(PathBuf::from(path))
        } else {
            kept.push(arg);
            continue;
        };
        if source.replace(named).is_some() {
            return Err(SourceFlagError::Repeated);
        }
    }
    *params = kept;
    Ok(source)
}

/// Refuses a call in which more than one secret reads standard input: it is
/// one stream, so the first reader would take what the next one expects.
///
/// # Errors
///
/// [`StdinSharedError`] when two or more of `sources` are standard input.
pub(super) fn ensure_one_stdin_reader<'a>(
    sources: impl IntoIterator<Item = &'a SecretSource>,
) -> Result<(), StdinSharedError> {
    let readers = sources
        .into_iter()
        .filter(|source| **source == SecretSource::Stdin)
        .count();
    match readers {
        0 | 1 => Ok(()),
        _ => Err(StdinSharedError),
    }
}

/// Reads at most `limit` bytes of a file only its owner can read or change.
///
/// The checks run on the opened descriptor rather than the path, so the file
/// cannot be swapped between the check and the read.
#[cfg(unix)]
pub(super) fn read_owner_only_file(
    path: &Path,
    limit: usize,
) -> Result<Zeroizing<Vec<u8>>, FileError> {
    use std::os::unix::fs::PermissionsExt as _;

    let file = std::fs::File::open(path).map_err(FileError::Read)?;
    let metadata = file.metadata().map_err(FileError::Read)?;
    if metadata.is_dir() {
        return Err(FileError::NotAFile);
    }
    let mode = metadata.permissions().mode();
    if mode & GROUP_OR_OTHER_ACCESS != 0 {
        return Err(FileError::InsecurePermissions {
            mode: mode & 0o7777,
        });
    }
    password::read_bounded(file, limit).map_err(FileError::Read)
}

#[cfg(not(unix))]
pub(super) fn read_owner_only_file(
    _path: &Path,
    _limit: usize,
) -> Result<Zeroizing<Vec<u8>>, FileError> {
    // TODO(windows): accept the file once its ACL is verified to grant access
    // to the current user only, as OpenSSH for Windows does for private keys.
    // Until then a file other users can read cannot be told apart, so refuse.
    Err(FileError::UnsupportedOnPlatform)
}

/// Adds a secret to a tool call's arguments as the parameter `param`.
///
/// The JSON value is an ordinary `String`: the MCP transport serializes it,
/// so that copy lives outside `SecretString`'s guarded memory — the residual
/// every secret tool parameter shares.
pub(super) fn insert_secret(
    arguments: &mut Map<String, Value>,
    param: &str,
    secret: &SecretString,
) {
    arguments.insert(
        param.to_owned(),
        Value::String(secret.expose_secret().to_owned()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn a_flag_pair_is_taken_out_of_the_tool_arguments() {
        let mut params = args(&["a=1", "--x-file", "/run/x", "b=2"]);
        let source = take_source(&mut params, "--x-stdin", "--x-file").expect("valid flags");
        assert_eq!(source, Some(SecretSource::File("/run/x".into())));
        assert_eq!(params, args(&["a=1", "b=2"]));

        let mut params = args(&["--x-stdin", "--y-stdin"]);
        let source = take_source(&mut params, "--x-stdin", "--x-file").expect("valid flags");
        assert_eq!(source, Some(SecretSource::Stdin));
        assert_eq!(params, args(&["--y-stdin"]), "another pair's flag stays");
    }

    #[test]
    fn only_one_stdin_reader_is_accepted() {
        let file = SecretSource::File("/run/x".into());
        assert!(ensure_one_stdin_reader([&file, &SecretSource::Stdin, &file]).is_ok());
        assert!(ensure_one_stdin_reader([]).is_ok());
        assert!(
            ensure_one_stdin_reader([&SecretSource::Stdin, &file, &SecretSource::Stdin]).is_err()
        );
    }
}
