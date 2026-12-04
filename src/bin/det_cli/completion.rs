use clap::CommandFactory;

/// Bash completion wrapper that adds dynamic tool/parameter completion from cache.
///
/// Secret parameters use their source flags. A `--...-file` flag's argument
/// falls back to file name completion.
///
/// Used by both `generate_completion` (stdout) and `install_bash_completion` (file).
fn bash_wrapper_script(cache_path: &std::path::Path) -> String {
    use super::{mnemonic, password, private_key};

    let mut secret_arms = String::new();
    for (param, stdin, file) in [
        (
            password::PASSWORD_PARAM,
            password::STDIN_FLAG,
            password::FILE_FLAG,
        ),
        (
            mnemonic::MNEMONIC_PARAM,
            mnemonic::STDIN_FLAG,
            mnemonic::FILE_FLAG,
        ),
    ] {
        secret_arms.push_str(&format!(
            "            {param}) flags+=\" {stdin} {file}\" ;;\n"
        ));
    }
    for role in private_key::KeyRole::ALL {
        secret_arms.push_str(&format!(
            "            {}) flags+=\" {} {}\"; if [[ \"$declared\" == true ]]; then ((key_count += 1)); fi ;;\n",
            role.param(),
            role.stdin_flag(),
            role.file_flag(),
        ));
    }
    format!(
        r#"
# Wrap clap's completion with dynamic tool/parameter completion from cache
_det_cli_wrapper() {{
    if [[ "$COMP_CWORD" -ge 2 && "${{COMP_WORDS[COMP_CWORD-1]}}" == --*-file ]]; then
        COMPREPLY=()
        return 0
    fi
    _det__cli "$@"
    local cache="{cache}"
    [ -f "$cache" ] || return
    if [ "$COMP_CWORD" -eq 1 ]; then
        COMPREPLY+=( $(compgen -W "$(jq -r '.tools[].name' "$cache" 2>/dev/null | tr '_' '-')" -- "${{COMP_WORDS[COMP_CWORD]}}") )
    elif [ "$COMP_CWORD" -ge 2 ]; then
        local tool_name="${{COMP_WORDS[1]}}"
        local mcp_name=$(echo "$tool_name" | tr '-' '_')
        local cur="${{COMP_WORDS[COMP_CWORD]}}"
        if [[ "$cur" == *=* ]]; then
            return
        fi
        local name declared params="" flags="" key_count=0 before=${{#COMPREPLY[@]}}
        while IFS=$'\t' read -r name declared; do
            case "$name" in
{secret_arms}                *) params+=" ${{name//_/-}}" ;;
            esac
        done < <(jq -r --arg t "$mcp_name" '
            first(.tools[] | select(.name == $t)) | .inputSchema.properties // {{}} | to_entries[]
            | [.key, (.value == true or (.value | type == "object"))] | @tsv
        ' "$cache" 2>/dev/null)
        if (( key_count == {key_roles} )); then
            flags+=" {keys_stdin}"
        fi
        COMPREPLY+=( $(compgen -S '=' -W "$params" -- "$cur") )
        [ "${{#COMPREPLY[@]}}" -gt "$before" ] && compopt -o nospace
        COMPREPLY+=( $(compgen -W "$flags" -- "$cur") )
    fi
}}
complete -F _det_cli_wrapper -o nosort -o bashdefault -o default det-cli
"#,
        cache = cache_path.display(),
        key_roles = private_key::KeyRole::ALL.len(),
        keys_stdin = private_key::KEYS_STDIN_FLAG,
    )
}

/// Generate shell completion script and print to stdout.
pub(super) fn generate_completion(shell: clap_complete::Shell) {
    let mut cmd = super::Cli::command();
    clap_complete::generate(shell, &mut cmd, "det-cli", &mut std::io::stdout());

    if shell == clap_complete::Shell::Bash {
        let cache = super::cache::cache_path();
        print!("{}", bash_wrapper_script(&cache));
    }
}

/// Install bash completion to the user-level completions directory.
/// Writes to `~/.local/share/bash-completion/completions/det-cli` so it is
/// auto-loaded by bash-completion 2.x on the next shell -- no .bashrc editing needed.
pub(super) fn install_bash_completion() {
    let Some(base) = directories::BaseDirs::new() else {
        return;
    };
    let comp_dir = base.data_local_dir().join("bash-completion/completions");
    if std::fs::create_dir_all(&comp_dir).is_err() {
        return;
    }

    let mut buf = Vec::new();
    let mut cmd = super::Cli::command();
    clap_complete::generate(clap_complete::Shell::Bash, &mut cmd, "det-cli", &mut buf);

    let cache = super::cache::cache_path();
    buf.extend_from_slice(bash_wrapper_script(&cache).as_bytes());

    let dest = comp_dir.join("det-cli");
    let _ = std::fs::write(&dest, buf);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Runs the wrapper in bash against `cache` for the command line `words`,
    /// the last one being completed; `None` when bash or jq is missing.
    fn complete(cache: &std::path::Path, words: &[&str]) -> Option<Vec<String>> {
        let available = |tool: &str| {
            std::process::Command::new(tool)
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success())
        };
        if !available("bash") || !available("jq") {
            eprintln!("skipped: bash completion needs bash and jq");
            return None;
        }
        let quoted: Vec<String> = words.iter().map(|word| format!("'{word}'")).collect();
        let mut generated = Vec::new();
        clap_complete::generate(
            clap_complete::Shell::Bash,
            &mut super::super::Cli::command(),
            "det-cli",
            &mut generated,
        );
        let script = format!(
            r#"compopt() {{ :; }}
{}
{}
COMP_WORDS=({})
COMP_CWORD={}
_det_cli_wrapper "${{COMP_WORDS[0]}}" "${{COMP_WORDS[COMP_CWORD]}}" "${{COMP_WORDS[COMP_CWORD-1]}}"
printf '%s
' "${{COMPREPLY[@]}}"
"#,
            String::from_utf8(generated).expect("generated Bash completion"),
            bash_wrapper_script(cache),
            quoted.join(" "),
            words.len() - 1
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .output()
            .expect("run bash");
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        Some(
            String::from_utf8(output.stdout)
                .expect("UTF-8 completions")
                .lines()
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect(),
        )
    }

    /// A tool cache as `det-cli tools` writes it, from the compiled tools.
    fn synthetic_cache(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let cache = super::super::cache::ToolCache {
            version: super::super::PKG_VERSION.to_owned(),
            tools: dash_evo_tool::mcp::server::DashMcpService::tool_router().list_all(),
        };
        let path = dir.path().join("tools.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&cache).expect("cache JSON"),
        )
        .expect("write cache");
        path
    }

    #[test]
    fn completion_keeps_builtin_options_when_the_cache_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let Some(offered) = complete(&dir.path().join("missing.json"), &["det-cli", "--sta"])
        else {
            return;
        };
        assert_eq!(offered, ["--standalone"]);
    }

    #[test]
    fn completion_only_offers_bundled_stdin_for_all_key_roles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path().join("tools.json");
        for properties in [
            serde_json::json!({"owner_private_key": true}),
            serde_json::json!({
                "owner_private_key": true, "voting_private_key": {}, "payout_private_key": false
            }),
        ] {
            let tools = serde_json::json!({"tools": [{
                "name": "partial_keys",
                "inputSchema": {"properties": properties}
            }]});
            std::fs::write(&cache, tools.to_string()).expect("write cache");
            let Some(offered) = complete(&cache, &["det-cli", "partial-keys", ""]) else {
                return;
            };
            assert!(
                offered
                    .iter()
                    .any(|flag| flag == "--owner-private-key-stdin"),
                "{offered:?}"
            );
            assert!(
                !offered.iter().any(|flag| flag == "--private-keys-stdin"),
                "{offered:?}"
            );
        }
    }

    #[test]
    fn completion_offers_secret_source_flags_instead_of_refused_parameters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = synthetic_cache(&dir);
        let Some(offered) = complete(&cache, &["det-cli", "masternode-identity-load", ""]) else {
            return;
        };
        for expected in [
            "pro-tx-hash=",
            "node-type=",
            "alias=",
            "network=",
            "--owner-private-key-stdin",
            "--owner-private-key-file",
            "--voting-private-key-stdin",
            "--voting-private-key-file",
            "--payout-private-key-stdin",
            "--payout-private-key-file",
            "--private-keys-stdin",
        ] {
            assert!(
                offered.iter().any(|o| o == expected),
                "{expected}: {offered:?}"
            );
        }
        assert!(
            !offered.iter().any(|o| o.contains("private-key=")),
            "{offered:?}"
        );

        let offered = complete(&cache, &["det-cli", "masternode-identity-load", "--ow"])
            .expect("bash and jq");
        assert_eq!(
            offered,
            ["--owner-private-key-stdin", "--owner-private-key-file"]
        );

        let offered =
            complete(&cache, &["det-cli", "app-storage-update", ""]).expect("bash and jq");
        assert!(
            offered.iter().any(|o| o == "--password-stdin"),
            "{offered:?}"
        );
        assert!(!offered.iter().any(|o| o == "password="), "{offered:?}");

        let offered =
            complete(&cache, &["det-cli", "core-wallet-import", ""]).expect("bash and jq");
        for expected in ["--mnemonic-stdin", "--mnemonic-file"] {
            assert!(offered.iter().any(|o| o == expected), "{offered:?}");
        }
        assert!(!offered.iter().any(|o| o == "mnemonic="), "{offered:?}");

        // A file flag's argument is a path: the shell completes file names.
        let offered = complete(
            &cache,
            &[
                "det-cli",
                "masternode-identity-load",
                "--owner-private-key-file",
                "",
            ],
        )
        .expect("bash and jq");
        assert!(offered.is_empty(), "{offered:?}");

        let offered =
            complete(&cache, &["det-cli", "core-wallet-import", "--mn"]).expect("bash and jq");
        assert_eq!(offered, ["--mnemonic-stdin", "--mnemonic-file"]);
    }
}
