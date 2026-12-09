use std::borrow::Cow;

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
            let desc = description_for_help(desc, cfg!(unix));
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
                for (name, label, pdesc) in param_entries(obj, cfg!(unix)) {
                    let req = if name.is_some_and(|name| required.contains(&name)) {
                        " (required)"
                    } else {
                        ""
                    };
                    println!("  {:<28} {}{}", label, pdesc, req);
                }
                for note in secret_input_notes(obj, cfg!(unix)) {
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
fn secret_input_notes(
    properties: &serde_json::Map<String, serde_json::Value>,
    supports_files: bool,
) -> Vec<String> {
    use super::{mnemonic, password, private_key};

    let source_hint = |stdin: &str, file: &str| {
        if supports_files {
            format!("{stdin} or {file} <path>")
        } else {
            stdin.to_owned()
        }
    };
    let mut notes = Vec::new();
    if properties.contains_key(mnemonic::MNEMONIC_PARAM) {
        let sources = source_hint(mnemonic::STDIN_FLAG, mnemonic::FILE_FLAG);
        notes.push(format!(
            "Supply the recovery phrase with {sources}. A phrase given as mnemonic=... is visible \
             to other users and saved in shell history."
        ));
    }
    if properties.contains_key(password::PASSWORD_PARAM) {
        let sources = source_hint(password::STDIN_FLAG, password::FILE_FLAG);
        notes.push(format!(
            "Supply the password with {sources}. A password given as password=... is refused."
        ));
    }
    let roles: Vec<_> = private_key::KeyRole::ALL
        .into_iter()
        .filter(|role| properties.contains_key(role.param()))
        .collect();
    for role in &roles {
        let sources = source_hint(role.stdin_flag(), role.file_flag());
        notes.push(format!("Supply the {role} private key with {sources}."));
    }
    if !roles.is_empty() {
        notes.push(
            "A private key given on the command line is refused. Only one input option can read standard input."
                .to_owned(),
        );
    }
    if supports_files && roles.len() > 1 {
        notes.push("Read additional keys from files.".to_owned());
    }
    if has_all_key_roles(properties) {
        notes.push(format!(
            "Pipe several keys with {}, one line each as owner=<key>, voting=<key> or payout=<key>.",
            private_key::KEYS_STDIN_FLAG
        ));
    }
    notes
}

fn has_all_key_roles(properties: &serde_json::Map<String, serde_json::Value>) -> bool {
    super::private_key::KeyRole::ALL
        .into_iter()
        .all(|role| schema_allows_parameter(properties.get(role.param())))
}

/// The preferred source flags for a secret parameter.
fn source_flags(param: &str) -> Option<(&'static str, &'static str)> {
    if param == super::password::PASSWORD_PARAM {
        return Some((super::password::STDIN_FLAG, super::password::FILE_FLAG));
    }
    if param == super::mnemonic::MNEMONIC_PARAM {
        return Some((super::mnemonic::STDIN_FLAG, super::mnemonic::FILE_FLAG));
    }
    super::private_key::KeyRole::ALL
        .into_iter()
        .find(|role| role.param() == param)
        .map(|role| (role.stdin_flag(), role.file_flag()))
}

fn description_for_help(description: &str, supports_files: bool) -> Cow<'_, str> {
    use super::{mnemonic, password, private_key};

    let mut description = Cow::Borrowed(description);
    if supports_files {
        return description;
    }

    // Cached tool metadata can include CLI file alternatives.
    let flags = [password::FILE_FLAG, mnemonic::FILE_FLAG]
        .into_iter()
        .chain(private_key::KeyRole::ALL.map(private_key::KeyRole::file_flag));
    for flag in flags {
        let alternative = format!(" or {flag}");
        if description.contains(&alternative) {
            description = Cow::Owned(
                description
                    .replace(&format!("{alternative} <path>"), "")
                    .replace(&alternative, ""),
            );
        }
    }
    description
}

/// How help lists the parameters in `properties`: the schema name (`None`
/// for a det-cli flag), the spelling to type, and the description.
fn param_entries(
    properties: &serde_json::Map<String, serde_json::Value>,
    supports_files: bool,
) -> Vec<(Option<&str>, String, Cow<'_, str>)> {
    let mut entries: Vec<_> = properties
        .iter()
        .map(|(name, schema)| {
            let label = match source_flags(name) {
                Some((stdin, file)) if supports_files => format!("{stdin} | {file} <path>"),
                Some((stdin, _)) => stdin.to_owned(),
                None => name.replace('_', "-"),
            };
            let desc = schema
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");
            (
                Some(name.as_str()),
                label,
                description_for_help(desc, supports_files),
            )
        })
        .collect();
    if has_all_key_roles(properties) {
        entries.push((
            None,
            super::private_key::KEYS_STDIN_FLAG.to_owned(),
            Cow::Borrowed("Private keys from standard input, one <role>=<key> line each."),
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

/// Look up a parameter in the in-process router or the local help cache.
/// The cache is shared across HTTP endpoints, so its entries are hints.
pub(super) fn tool_takes_param(mcp_name: &str, param: &str, in_process: bool) -> Option<bool> {
    if in_process {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        return Some(
            router
                .get(mcp_name)
                .is_some_and(|tool| property(tool, param).is_some()),
        );
    }
    let cache = load_cache().filter(|c| c.version == PKG_VERSION)?;
    let tool = cache.tools.iter().find(|t| *t.name == *mcp_name)?;
    Some(declares(tool, param))
}

fn property<'a>(tool: &'a Tool, param: &str) -> Option<&'a serde_json::Value> {
    tool.input_schema.get("properties")?.get(param)
}

pub(super) fn declares(tool: &Tool, param: &str) -> bool {
    schema_allows_parameter(property(tool, param))
}

fn schema_allows_parameter(schema: Option<&serde_json::Value>) -> bool {
    // JSON schemas are objects or booleans. A false schema forbids every value.
    matches!(
        schema,
        Some(serde_json::Value::Object(_) | serde_json::Value::Bool(true))
    )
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
                let desc =
                    description_for_help(tool.description.as_deref().unwrap_or(""), cfg!(unix));
                let cli_name = tool.name.replace('_', "-");
                println!("  {:<30} {}", cli_name, desc);

                if let Some(props) = tool.input_schema.get("properties")
                    && let Some(obj) = props.as_object()
                {
                    for (_, label, pdesc) in param_entries(obj, cfg!(unix)) {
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
#[error("Invalid command parameter. Use key=value or run the command with --help for its options.")]
pub(super) struct ParameterSyntaxError;

pub(super) fn parse_params(
    params: &[String],
) -> Result<serde_json::Map<String, serde_json::Value>, ParameterSyntaxError> {
    let mut map = serde_json::Map::new();
    for param in params {
        let Some((key, value)) = param
            .split_once('=')
            .filter(|(key, _)| !key.starts_with('-'))
        else {
            return Err(ParameterSyntaxError);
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
    fn notes_for(mcp_name: &str, supports_files: bool) -> Vec<String> {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        let tool = router.get(mcp_name).expect("registered tool");
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(|props| props.as_object())
            .expect("schema properties");
        secret_input_notes(properties, supports_files)
    }

    #[test]
    fn help_names_the_input_flags_of_every_secret_a_tool_takes() {
        let notes = notes_for("masternode_identity_load", true).join("\n");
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

        let notes = notes_for("core_wallet_import", true).join("\n");
        assert!(notes.contains("--mnemonic-stdin") && notes.contains("--mnemonic-file"));
        assert!(!notes.contains("private key"), "{notes}");

        assert!(notes_for("core_wallets_list", true).is_empty());
    }

    fn labels_for(mcp_name: &str, supports_files: bool) -> Vec<String> {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        let tool = router.get(mcp_name).expect("registered tool");
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(|props| props.as_object())
            .expect("schema properties");
        let mut labels: Vec<_> = param_entries(properties, supports_files)
            .into_iter()
            .map(|(_, label, _)| label)
            .collect();
        labels.sort();
        labels
    }

    #[test]
    fn help_without_file_support_recommends_only_pipes() {
        for (command, stdin) in [
            ("masternode_identity_load", "--owner-private-key-stdin"),
            ("core_wallet_import", "--mnemonic-stdin"),
            ("app_storage_update", "--password-stdin"),
        ] {
            let labels = labels_for(command, false);
            let notes = notes_for(command, false).join("\n");
            assert!(labels.iter().any(|label| label == stdin), "{labels:?}");
            assert!(notes.contains(stdin), "{notes}");
            assert!(
                !labels.iter().any(|label| label.contains("-file")),
                "{labels:?}"
            );
            assert!(
                !notes.contains("-file") && !notes.contains("from files"),
                "{notes}"
            );
        }
        let notes = notes_for("masternode_identity_load", false).join("\n");
        assert!(notes.contains("--private-keys-stdin"), "{notes}");
    }

    #[test]
    fn help_without_file_support_omits_file_alternatives_in_cached_descriptions() {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        let tool = router.get("app_storage_update").expect("registered tool");
        let tool_description = tool.description.as_deref().expect("tool description");
        let param_description = property(tool, "password")
            .and_then(|schema| schema.get("description"))
            .and_then(|description| description.as_str())
            .expect("password description");
        for description in [tool_description, param_description] {
            assert!(description_for_help(description, true).contains("--password-file"));
            let portable = description_for_help(description, false);
            assert!(portable.contains("--password-stdin"), "{portable}");
            assert!(!portable.contains("--password-file"), "{portable}");
        }
    }

    #[test]
    fn help_only_offers_bundled_stdin_for_all_key_roles() {
        for properties in [
            serde_json::json!({"owner_private_key": true}),
            serde_json::json!({
                "owner_private_key": true, "voting_private_key": {}, "payout_private_key": false
            }),
        ] {
            let properties = properties.as_object().unwrap();
            let labels = param_entries(properties, true);
            assert!(
                labels
                    .iter()
                    .any(|(_, label, _)| label.contains("--owner-private-key-stdin"))
            );
            assert!(
                !labels
                    .iter()
                    .any(|(_, label, _)| label == "--private-keys-stdin"),
                "{labels:?}"
            );
            let notes = secret_input_notes(properties, true).join("\n");
            assert!(notes.contains("--owner-private-key-stdin"), "{notes}");
            assert!(!notes.contains("--private-keys-stdin"), "{notes}");
        }
    }

    #[test]
    fn help_lists_secret_sources_as_flags() {
        assert_eq!(
            labels_for("masternode_identity_load", true),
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
            labels_for("app_storage_update", true)
                .contains(&"--password-stdin | --password-file <path>".to_owned())
        );
        assert_eq!(
            labels_for("core_wallet_import", true),
            [
                "--mnemonic-stdin | --mnemonic-file <path>",
                "alias",
                "network"
            ]
        );
    }
}
