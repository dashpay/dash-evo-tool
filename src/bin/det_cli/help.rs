use rmcp::model::Tool;

use super::PKG_VERSION;
use super::cache::load_cache;

/// Print help for a single tool, using cached tool metadata.
///
/// Returns `true` if the tool was found, `false` if unknown.
pub(super) fn print_tool_help(mcp_name: &str) -> bool {
    let cli_name = mcp_name.replace('_', "-");

    let tools = load_cache()
        .filter(|c| c.version == PKG_VERSION)
        .map(|c| c.tools)
        .unwrap_or_default();
    let tool = tools.iter().find(|t| *t.name == *mcp_name);

    match tool {
        Some(tool) => {
            let desc = tool
                .description
                .as_deref()
                .unwrap_or("No description available");
            println!("{cli_name} -- {desc}");
            println!();
            println!("Usage: det-cli {cli_name} [key=value ...]");

            if let Some(props) = tool.input_schema.get("properties")
                && let Some(obj) = props.as_object()
                && !obj.is_empty()
            {
                let required: Vec<&str> = tool
                    .input_schema
                    .get("required")
                    .and_then(|r| r.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();

                println!();
                println!("Parameters:");
                for (name, label, pdesc) in param_entries(obj) {
                    let req = if name.is_some_and(|name| required.contains(&name)) {
                        " (required)"
                    } else {
                        ""
                    };
                    println!("  {:<28} {}{}", label, pdesc, req);
                }
                for note in secret_input_notes(obj) {
                    println!();
                    println!("{note}");
                }
            } else {
                println!();
                println!("This command takes no parameters.");
            }
            true
        }
        None => {
            eprintln!("{}", unknown_tool_message(&cli_name));
            false
        }
    }
}

/// How to supply each secret parameter a tool declares in `properties`.
fn secret_input_notes(properties: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let mut notes = Vec::new();
    if properties.contains_key(super::mnemonic::MNEMONIC_PARAM) {
        notes.push(
            "Supply the recovery phrase with --mnemonic-stdin or --mnemonic-file <path>. A phrase \
             given as mnemonic=... is visible to other users and saved in shell history."
                .to_owned(),
        );
    }
    if properties.contains_key(super::password::PASSWORD_PARAM) {
        notes.push(
            "Supply the password with --password-stdin or --password-file <path>. A password \
             given as password=... is refused."
                .to_owned(),
        );
    }
    let roles: Vec<_> = super::private_key::KeyRole::ALL
        .into_iter()
        .filter(|role| properties.contains_key(role.param()))
        .collect();
    for role in &roles {
        notes.push(format!(
            "Supply the {role} private key with {} or {} <path>.",
            role.stdin_flag(),
            role.file_flag()
        ));
    }
    if !roles.is_empty() {
        notes.push(format!(
            "A private key given on the command line is refused. Only one secret can be read \
             from standard input; read the others from files, or pipe several keys with {}, \
             one line each as owner=<key>, voting=<key> or payout=<key>.",
            super::private_key::KEYS_STDIN_FLAG
        ));
    }
    notes
}

/// The `--...-stdin` and `--...-file` flags of a secret parameter det-cli
/// refuses as `param=...`.
pub(super) fn source_flags(param: &str) -> Option<(&'static str, &'static str)> {
    if param == super::password::PASSWORD_PARAM {
        return Some((super::password::STDIN_FLAG, super::password::FILE_FLAG));
    }
    super::private_key::KeyRole::ALL
        .into_iter()
        .find(|role| role.param() == param)
        .map(|role| (role.stdin_flag(), role.file_flag()))
}

/// How help lists the parameters in `properties`: the schema name (`None`
/// for a det-cli flag), the spelling to type, and the description. A secret
/// refused on the command line is listed as its source flags.
fn param_entries(
    properties: &serde_json::Map<String, serde_json::Value>,
) -> Vec<(Option<&str>, String, &str)> {
    let mut entries: Vec<_> = properties
        .iter()
        .map(|(name, schema)| {
            let label = match source_flags(name) {
                Some((stdin, file)) => format!("{stdin} | {file} <path>"),
                None => name.replace('_', "-"),
            };
            let desc = schema
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");
            (Some(name.as_str()), label, desc)
        })
        .collect();
    if super::private_key::KeyRole::ALL
        .into_iter()
        .any(|role| properties.contains_key(role.param()))
    {
        entries.push((
            None,
            super::private_key::KEYS_STDIN_FLAG.to_owned(),
            "Private keys from standard input, one <role>=<key> line each.",
        ));
    }
    entries
}

/// The message for a tool name the server does not list.
pub(super) fn unknown_tool_message(cli_name: &str) -> String {
    format!("Unknown tool '{cli_name}'. Run 'det-cli tools' to refresh the command list.")
}

/// Whether the in-process server, the compiled tool router, lists `mcp_name`.
pub(super) fn in_process_tool_exists(mcp_name: &str) -> bool {
    dash_evo_tool::mcp::server::DashMcpService::tool_router().has_route(mcp_name)
}

/// Whether the tool `mcp_name` declares the parameter `param`.
///
/// In-process the compiled tool router is the server, so it answers for
/// certain: a tool it does not list takes nothing. Over HTTP only the
/// version-matched cache can answer, and `None` when it cannot: the caller
/// must not guess.
pub(super) fn tool_takes_param(mcp_name: &str, param: &str, in_process: bool) -> Option<bool> {
    if in_process {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        return Some(
            router
                .get(mcp_name)
                .is_some_and(|tool| declares(tool, param)),
        );
    }
    let cache = load_cache().filter(|c| c.version == PKG_VERSION)?;
    let tool = cache.tools.iter().find(|t| *t.name == *mcp_name)?;
    Some(declares(tool, param))
}

fn declares(tool: &Tool, param: &str) -> bool {
    tool.input_schema
        .get("properties")
        .and_then(|props| props.as_object())
        .is_some_and(|props| props.contains_key(param))
}

/// Print help output with integrated tool list.
/// When `tools` is `Some`, uses the provided list (live from server).
/// When `None`, falls back to the disk cache.
pub(super) fn print_help(tools: Option<&[Tool]>) {
    println!("det-cli -- Command-line interface for Dash Evo Tool (v{PKG_VERSION})");
    println!();
    println!("Usage: det-cli [command] [key=value ...]");

    // Tools section -- the main content.
    let cached;
    let tool_list: Option<&[Tool]> = match tools {
        Some(t) => Some(t),
        None => match load_cache() {
            Some(cache) if cache.version == PKG_VERSION => {
                cached = cache.tools;
                Some(&cached)
            }
            _ => None,
        },
    };

    println!();
    println!("Commands:");
    match tool_list {
        Some(tools) => {
            for tool in tools {
                let desc = tool.description.as_deref().unwrap_or("");
                let cli_name = tool.name.replace('_', "-");
                println!("  {:<30} {}", cli_name, desc);

                if let Some(props) = tool.input_schema.get("properties")
                    && let Some(obj) = props.as_object()
                {
                    for (_, label, pdesc) in param_entries(obj) {
                        println!("    {:<28} {}", label, pdesc);
                    }
                }
            }
        }
        None => {
            println!("  (run 'det-cli' once to discover available commands)");
        }
    }

    let help_line = |name: &str, desc: &str| println!("  {name:<30} {desc}");

    println!();
    println!("Management:");
    help_line("tools", "Refresh and display available commands");
    help_line("serve", "Run as MCP stdio server for AI agents");
    #[cfg(feature = "headless")]
    help_line("headless", "Run as headless HTTP MCP server daemon");
    help_line(
        "completion <shell>",
        "Generate shell completion (bash, zsh)",
    );
    println!();
    println!("Options:");
    help_line(
        "-s, --standalone",
        "Force standalone mode even when MCP_API_KEY is set",
    );
    help_line(
        "-a, --addr <url>",
        "Dash Evo Tool GUI address [env: MCP_LISTEN]",
    );
    help_line(
        "-b, --bearer <key>",
        "Bearer token for HTTP auth [env: MCP_API_KEY]",
    );
    help_line("-h, --help", "Print help");
    help_line("-V, --version", "Print version");
    println!();
    println!("By default, det-cli runs standalone using the last network from the GUI.");
    println!("Set MCP_API_KEY to connect to a running Dash Evo Tool instance.");
    println!("See docs/CLI.md for details.");
}

pub(super) fn print_result(result: &rmcp::model::CallToolResult) {
    use rmcp::model::ContentBlock;

    for content in &result.content {
        match content {
            ContentBlock::Text(text) => {
                println!("{}", text.text);
            }
            other => {
                println!("{:?}", other);
            }
        }
    }
    if result.is_error == Some(true) {
        std::process::exit(1);
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Invalid parameter at position {position}. Use key=value or run the command with --help for its options."
)]
pub(super) struct ParameterSyntaxError {
    position: usize,
}

pub(super) fn parse_params(
    params: &[String],
) -> Result<serde_json::Map<String, serde_json::Value>, ParameterSyntaxError> {
    let mut map = serde_json::Map::new();
    for (index, param) in params.iter().enumerate() {
        let Some((key, value)) = param
            .split_once('=')
            .filter(|(key, _)| !key.starts_with('-'))
        else {
            return Err(ParameterSyntaxError {
                position: index + 1,
            });
        };
        let json_value = serde_json::from_str(value)
            .unwrap_or_else(|_| serde_json::Value::String(value.to_string()));
        map.insert(key.replace('-', "_"), json_value);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The notes come from the tool's schema, as served live or read from
    /// the offline cache.
    fn notes_for(mcp_name: &str) -> Vec<String> {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        let tool = router.get(mcp_name).expect("registered tool");
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(|props| props.as_object())
            .expect("schema properties");
        secret_input_notes(properties)
    }

    #[test]
    fn help_names_the_input_flags_of_every_secret_a_tool_takes() {
        let notes = notes_for("masternode_identity_load").join("\n");
        for flag in [
            "--owner-private-key-stdin",
            "--owner-private-key-file",
            "--voting-private-key-stdin",
            "--voting-private-key-file",
            "--payout-private-key-stdin",
            "--payout-private-key-file",
        ] {
            assert!(notes.contains(flag), "{flag} missing from: {notes}");
        }
        assert!(!notes.contains("--password"), "{notes}");

        let notes = notes_for("core_wallet_import").join("\n");
        assert!(notes.contains("--mnemonic-stdin") && notes.contains("--mnemonic-file"));
        assert!(!notes.contains("private key"), "{notes}");

        assert!(notes_for("core_wallets_list").is_empty());
    }

    fn labels_for(mcp_name: &str) -> Vec<String> {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        let tool = router.get(mcp_name).expect("registered tool");
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(|props| props.as_object())
            .expect("schema properties");
        let mut labels: Vec<_> = param_entries(properties)
            .into_iter()
            .map(|(_, label, _)| label)
            .collect();
        labels.sort();
        labels
    }

    /// Help lists a secret refused on the command line by the flags that
    /// supply it, never as `name=...`; other parameters are listed as before.
    #[test]
    fn help_lists_refused_secrets_as_their_source_flags() {
        assert_eq!(
            labels_for("masternode_identity_load"),
            [
                "--owner-private-key-stdin | --owner-private-key-file <path>",
                "--payout-private-key-stdin | --payout-private-key-file <path>",
                "--private-keys-stdin",
                "--voting-private-key-stdin | --voting-private-key-file <path>",
                "alias",
                "network",
                "node-type",
                "pro-tx-hash",
            ]
        );
        assert!(
            labels_for("app_storage_update")
                .contains(&"--password-stdin | --password-file <path>".to_owned())
        );
        assert_eq!(
            labels_for("core_wallet_import"),
            ["alias", "mnemonic", "network"]
        );
    }
}
