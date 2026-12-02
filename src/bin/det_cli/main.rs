//! det-cli -- Command-line client for Dash Evo Tool's MCP server.
//!
//! Connects to the MCP server, discovers tools dynamically, and calls them.
//! Mode is selected automatically: HTTP when MCP_API_KEY is set, in-process otherwise.

use clap::{Parser, Subcommand};
use dash_evo_tool::context::SDK_THREAD_STACK_SIZE;
use rmcp::RoleClient;
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;

mod cache;
mod completion;
mod connect;
#[cfg(feature = "headless")]
mod headless;
mod help;
mod mnemonic;
mod password;
mod private_key;
mod secret_source;

type McpClient = RunningService<RoleClient, ()>;

const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(
    name = "det-cli",
    version,
    about = "Command-line interface for Dash Evo Tool",
    disable_help_subcommand = true
)]
struct Cli {
    /// Force standalone mode (no server connection needed)
    #[arg(short, long)]
    standalone: bool,

    /// Dash Evo Tool GUI address [env: MCP_LISTEN]
    #[arg(short, long)]
    addr: Option<String>,

    /// Bearer token for HTTP auth [env: MCP_API_KEY]
    #[arg(short, long, env = "MCP_API_KEY")]
    bearer: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Clone)]
enum Commands {
    /// List available tools from the MCP server
    Tools,
    /// Run as MCP stdio server (for Claude Desktop, AI agents, etc.)
    Serve,
    #[cfg(feature = "headless")]
    /// Run as headless HTTP MCP server daemon
    Headless,
    /// Generate shell completion script
    Completion {
        /// Shell type
        shell: clap_complete::Shell,
    },
    /// Call an MCP tool (catch-all for dynamic tool names)
    #[command(external_subcommand)]
    Tool(Vec<String>),
}

/// Resolve the HTTP address from CLI flag, env var, or default.
fn resolve_addr(addr: Option<String>) -> String {
    if let Some(a) = addr {
        return a;
    }
    if let Ok(listen) = std::env::var("MCP_LISTEN")
        && !listen.is_empty()
    {
        return format!("http://{listen}/mcp");
    }
    "http://127.0.0.1:9527/mcp".to_string()
}

/// Load the app's .env file. Shell env vars take precedence (dotenvy won't override).
fn load_app_env() {
    if let Ok(data_dir) = dash_evo_tool::app_dir::app_user_data_dir_path() {
        let env_path = data_dir.join(".env");
        if env_path.exists() {
            let _ = dotenvy::from_path(&env_path);
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // First, so no panic reaches the default hook, which prints the full
    // panic message (and any value formatted into it) to the terminal.
    dash_evo_tool::logging::install_panic_hook();

    // Load .env before clap parses env vars (shell > .env > defaults).
    load_app_env();

    // Intercept --help to show custom help with tool list.
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && (args[1] == "--help" || args[1] == "-h") {
        help::print_help(None);
        return Ok(());
    }

    let cli = Cli::parse();

    if let Some(Commands::Completion { shell }) = &cli.command {
        completion::generate_completion(*shell);
        return Ok(());
    }

    if matches!(cli.command, Some(Commands::Serve)) {
        connect::run_stdio_server();
    }

    #[cfg(feature = "headless")]
    if matches!(cli.command, Some(Commands::Headless)) {
        return headless::run_headless();
    }

    // Logging is off by default -- set RUST_LOG to enable (e.g. RUST_LOG=debug).
    // The cap keeps rmcp's raw request logging (tool arguments, secrets
    // included) out of the output whatever RUST_LOG says.
    {
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::util::SubscriberInitExt as _;
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("off")),
            )
            .with_writer(std::io::stderr)
            .finish()
            .with(dash_evo_tool::logging::sensitive_target_cap())
            .try_init();
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(SDK_THREAD_STACK_SIZE)
        .enable_all()
        .build()?;

    let exit_code: i32 = match runtime.block_on(run(cli)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    };

    // Hard-exit: bypass Tokio runtime teardown to prevent coordinator OS threads
    // (identity-sync, platform-address-sync, shielded-sync) from panicking when
    // they poll `tokio::time::sleep` against a shutting-down timer wheel.
    // The tool result has already been printed by this point; any SQLite writes
    // issued before the tool returned are transaction-committed.
    // See `DashMcpService::shutdown_wallet_backend` for the full race analysis.
    use std::io::Write as _;
    let _ = std::io::stdout().lock().flush();
    let _ = std::io::stderr().lock().flush();
    // TODO(graceful-teardown): replace with normal return once WalletBackend::quiesce() joins coordinator threads.
    // Until then no SQLite connection is closed, so the WAL is never checkpointed on exit: a data
    // directory det-cli wrote last carries MB-sized -wal sidecars, which is what bloats migration
    // fixture archives (tests/migration-fixtures/README.md).
    std::process::exit(exit_code);
}

/// What a client-mode invocation does once connected.
enum Action {
    ListTools,
    CallTool(Box<CallToolRequestParams>),
}

/// A tool parameter det-cli reads from a `--...-stdin` or `--...-file` flag.
#[derive(Clone, Copy)]
enum SecretParam {
    Password,
    Mnemonic,
    Key(private_key::KeyRole),
}

impl SecretParam {
    fn name(self) -> &'static str {
        match self {
            SecretParam::Password => password::PASSWORD_PARAM,
            SecretParam::Mnemonic => mnemonic::MNEMONIC_PARAM,
            SecretParam::Key(role) => role.param(),
        }
    }
}

/// Resolves a tool call's name and arguments before any connection is made —
/// including reading every secret a `--...-stdin` or `--...-file` flag names —
/// so bad input or an unsafe secret file fails without booting the app.
///
/// `http_addr` is the server address in HTTP mode and `None` in-process; a
/// secret is only sent over HTTP to a destination that keeps it private.
///
/// Every check runs before the first secret is read, and files are read
/// before `stdin`, so a refused call leaves standard input unread.
///
/// Returns `None` when the invocation only asked for the tool's help, which is
/// printed here.
fn prepare_tool_call(
    args: &[String],
    http_addr: Option<&str>,
    stdin: &mut dyn secret_source::SecretStdin,
) -> Result<Option<CallToolRequestParams>, String> {
    use password::describe;

    let tool_name = args.first().ok_or("tool name required".to_string())?;
    let mcp_name = tool_name.replace('-', "_");

    if args[1..].iter().any(|a| a == "--help" || a == "-h") {
        if !help::print_tool_help(&mcp_name) {
            Err(format!("Unknown tool '{tool_name}'"))?;
        }
        return Ok(None);
    }

    let mut params = args[1..].to_vec();
    let password_source = password::take_password_source(&mut params).map_err(|e| describe(&e))?;
    let mnemonic_source = mnemonic::take_mnemonic_source(&mut params).map_err(|e| describe(&e))?;
    let key_sources = private_key::take_key_sources(&mut params).map_err(|e| describe(&e))?;
    let mut arguments = help::parse_params(&params).map_err(|e| e.to_string())?;
    password::reject_inline_password(&arguments).map_err(|e| describe(&e))?;
    private_key::reject_inline_keys(&arguments).map_err(|e| describe(&e))?;
    secret_source::ensure_one_stdin_reader(
        password_source
            .iter()
            .chain(&mnemonic_source)
            .chain(key_sources.iter().map(|(_, source)| source)),
    )
    .map_err(|e| describe(&e))?;
    let reads_secret =
        password_source.is_some() || mnemonic_source.is_some() || !key_sources.is_empty();
    // In-process the router is the server: a name it does not list is a typo,
    // reported as one before any secret is read.
    if http_addr.is_none() && reads_secret && !help::in_process_tool_exists(&mcp_name) {
        return Err(help::unknown_tool_message(tool_name));
    }
    // Before any tool lookup, so an unsafe destination is refused without
    // reading the tool cache.
    if let Some(addr) = http_addr {
        if mnemonic_source.is_some() || arguments.contains_key(mnemonic::MNEMONIC_PARAM) {
            mnemonic::ensure_safe_destination(addr).map_err(|e| describe(&e))?;
        }
        if !key_sources.is_empty() {
            private_key::ensure_safe_destination(addr).map_err(|e| describe(&e))?;
        }
    }
    // Over HTTP an uncached tool is let through: the server is the authority
    // on its parameters.
    let takes = |param: &str| help::tool_takes_param(&mcp_name, param, http_addr.is_none());
    if mnemonic_source.is_some() {
        mnemonic::check_request(tool_name, &arguments, takes(mnemonic::MNEMONIC_PARAM))
            .map_err(|e| describe(&e))?;
    } else if let Some(warning) = mnemonic::inline_mnemonic_warning(&arguments) {
        eprintln!("{warning}");
    }
    for (role, _) in &key_sources {
        if takes(role.param()) == Some(false) {
            let error = private_key::PrivateKeyArgError::ToolTakesNoKey {
                tool: tool_name.clone(),
                role: *role,
            };
            return Err(describe(&error));
        }
    }
    if password_source.is_some() {
        if takes(password::PASSWORD_PARAM) == Some(false) {
            let error = password::PasswordArgError::ToolTakesNoPassword {
                tool: tool_name.clone(),
            };
            return Err(describe(&error));
        }
        if let Some(addr) = http_addr {
            password::ensure_safe_destination(addr).map_err(|e| describe(&e))?;
        }
    }

    // Every secret is held in zeroizing memory until all are read, so a
    // failed read leaves no plain copy behind.
    let mut requested: Vec<(SecretParam, &secret_source::SecretSource)> = Vec::new();
    requested.extend(password_source.iter().map(|s| (SecretParam::Password, s)));
    requested.extend(mnemonic_source.iter().map(|s| (SecretParam::Mnemonic, s)));
    requested.extend(
        key_sources
            .iter()
            .map(|(role, s)| (SecretParam::Key(*role), s)),
    );
    requested.sort_by_key(|(_, source)| **source == secret_source::SecretSource::Stdin);
    let mut secrets = Vec::with_capacity(requested.len());
    for (param, source) in requested {
        let secret = match param {
            SecretParam::Password => {
                password::read_password(source, stdin).map_err(|e| describe(&e))
            }
            SecretParam::Mnemonic => {
                mnemonic::read_mnemonic(source, stdin).map_err(|e| describe(&e))
            }
            SecretParam::Key(role) => {
                private_key::read_key(role, source, stdin).map_err(|e| describe(&e))
            }
        }?;
        secrets.push((param, secret));
    }
    for (param, secret) in &secrets {
        secret_source::insert_secret(&mut arguments, param.name(), secret);
    }

    let mut request = CallToolRequestParams::new(mcp_name);
    if !arguments.is_empty() {
        request.arguments = Some(arguments);
    }
    Ok(Some(request))
}

async fn run(cli: Cli) -> Result<(), String> {
    let Cli {
        standalone,
        addr,
        bearer,
        command,
    } = cli;

    // An empty/whitespace bearer means "no key": the default .env ships
    // `MCP_API_KEY=` (empty), which dotenvy sets as an empty string, so clap's
    // env binding yields `Some("")`. Treat that exactly like an unset key —
    // matching the HTTP server, which also disables auth on an empty key.
    let bearer = bearer.as_deref().map(str::trim).filter(|b| !b.is_empty());

    // Mode selection: --standalone or no bearer -> stdio; bearer present -> HTTP.
    let use_stdio = standalone || bearer.is_none();
    let http_addr = (!use_stdio).then(|| resolve_addr(addr));

    let action = match command.unwrap_or(Commands::Tools) {
        Commands::Tools => Action::ListTools,
        Commands::Tool(args) => {
            match prepare_tool_call(
                &args,
                http_addr.as_deref(),
                &mut secret_source::ProcessStdin,
            )? {
                Some(request) => Action::CallTool(Box::new(request)),
                None => return Ok(()),
            }
        }
        Commands::Serve | Commands::Completion { .. } => unreachable!(),
        #[cfg(feature = "headless")]
        Commands::Headless => unreachable!(),
    };

    let client: McpClient = match http_addr.as_deref() {
        None => connect::connect_in_process()
            .await
            .map_err(|e| e.to_string())?,
        Some(addr) => connect::connect_http(addr, bearer)
            .await
            .map_err(|e| e.to_string())?,
    };

    match action {
        Action::ListTools => {
            let tools = client
                .peer()
                .list_all_tools()
                .await
                .map_err(connect::format_service_error)?;
            cache::save_cache(&client, &tools);
            help::print_help(Some(&tools));
        }
        Action::CallTool(request) => {
            let result = client
                .peer()
                .call_tool(*request)
                .await
                .map_err(connect::format_service_error)?;
            help::print_result(&result);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use secret_source::{SecretStdin, StdinError};
    use zeroize::Zeroizing;

    /// Standard input that fails the test if a secret reads it.
    struct UnreadStdin;

    impl SecretStdin for UnreadStdin {
        fn read(&mut self, _limit: usize) -> Result<Zeroizing<Vec<u8>>, StdinError> {
            panic!("standard input must not be read for this call")
        }
    }

    /// A pipe that may be read once.
    struct Pipe(Option<String>);

    impl SecretStdin for Pipe {
        fn read(&mut self, limit: usize) -> Result<Zeroizing<Vec<u8>>, StdinError> {
            let input = self.0.take().expect("standard input is read at most once");
            password::read_bounded(std::io::Cursor::new(input), limit).map_err(StdinError::Read)
        }
    }

    fn args_of(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn call(
        list: &[&str],
        http_addr: Option<&str>,
    ) -> Result<Option<CallToolRequestParams>, String> {
        prepare_tool_call(&args_of(list), http_addr, &mut UnreadStdin)
    }

    fn call_piped(list: &[&str], input: &str) -> Result<Option<CallToolRequestParams>, String> {
        let mut pipe = Pipe(Some(input.to_owned()));
        let result = prepare_tool_call(&args_of(list), None, &mut pipe);
        assert!(pipe.0.is_none(), "the pipe is read");
        result
    }

    /// Hermetic: in-process the compiled tool router answers, never the disk
    /// cache, so a cold or stale cache cannot let a secret through.
    #[test]
    fn a_secret_for_a_tool_that_does_not_take_it_is_refused_before_reading() {
        for secret_flag in ["--mnemonic-stdin", "--password-stdin"] {
            let typo = call(&["core-wallet-imprt", secret_flag, "network=testnet"], None);
            assert_eq!(
                typo.expect_err("misspelled tool"),
                "Unknown tool 'core-wallet-imprt'. Run 'det-cli tools' to refresh the command list.",
                "{secret_flag}"
            );
        }

        let no_phrase = call(
            &["core-wallets-list", "--mnemonic-stdin", "network=testnet"],
            None,
        );
        assert_eq!(
            no_phrase.expect_err("tool without a mnemonic parameter"),
            mnemonic::MnemonicArgError::ToolTakesNoMnemonic {
                tool: "core-wallets-list".to_owned()
            }
            .to_string()
        );

        let no_password = call(
            &[
                "core-wallet-import",
                "--mnemonic-stdin",
                "--password-file",
                "/nonexistent/det-cli-test-password",
                "network=testnet",
            ],
            None,
        );
        assert_eq!(
            no_password.expect_err("tool without a password parameter"),
            password::describe(&password::PasswordArgError::ToolTakesNoPassword {
                tool: "core-wallet-import".to_owned()
            })
        );
    }

    #[test]
    fn a_piped_mnemonic_reaches_the_tool_call_with_the_other_arguments() {
        // Not a valid BIP-39 phrase: the CLI passes it on, the tool validates it.
        let phrase = "alpha bravo canary delta echo foxtrot";
        let request = call_piped(
            &[
                "core-wallet-import",
                "--mnemonic-stdin",
                "network=testnet",
                "alias=e2e",
            ],
            &format!("{phrase}\n"),
        )
        .expect("piped phrase")
        .expect("a tool call");
        assert_eq!(request.name, "core_wallet_import");
        let arguments = request.arguments.expect("arguments");
        let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
        assert_eq!(text(mnemonic::MNEMONIC_PARAM), Some(phrase));
        assert_eq!(text("network"), Some("testnet"));
        assert_eq!(text("alias"), Some("e2e"));
        assert_eq!(arguments.len(), 3);
    }

    /// Refusals land before standard input is read, so none of these
    /// consumes it.
    #[test]
    fn a_mnemonic_from_stdin_is_refused_before_reading_when_misused() {
        let inline = call(
            &[
                "core-wallet-import",
                "--mnemonic-stdin",
                "mnemonic=x y",
                "network=testnet",
            ],
            None,
        );
        assert_eq!(
            inline.expect_err("inline and stdin"),
            mnemonic::MnemonicArgError::InlineAndFlag.to_string()
        );

        let both = call(
            &[
                "core-wallet-import",
                "--mnemonic-stdin",
                "--password-stdin",
                "network=testnet",
            ],
            None,
        );
        assert_eq!(
            both.expect_err("two stdin readers"),
            secret_source::StdinSharedError.to_string()
        );

        let twice = call(
            &[
                "core-wallet-import",
                "--mnemonic-stdin",
                "--mnemonic-stdin",
                "network=testnet",
            ],
            None,
        );
        assert_eq!(
            twice.expect_err("repeated flag"),
            mnemonic::MnemonicArgError::ConflictingSources.to_string()
        );

        let remote = call(
            &["core-wallet-import", "--mnemonic-stdin", "network=testnet"],
            Some("http://192.168.1.5:9527/mcp"),
        );
        assert_eq!(
            remote.expect_err("unencrypted remote"),
            mnemonic::MnemonicArgError::InsecureDestination {
                addr: "http://192.168.1.5:9527/mcp".to_owned()
            }
            .to_string()
        );
    }

    /// A phrase never travels unencrypted off this computer, inline or piped.
    #[test]
    fn an_inline_mnemonic_is_refused_over_unencrypted_remote_http() {
        let remote = "http://192.168.1.5:9527/mcp";
        let inline = call(
            &["core-wallet-import", "mnemonic=x y", "network=testnet"],
            Some(remote),
        );
        assert_eq!(
            inline.expect_err("inline phrase to a remote plain-http server"),
            mnemonic::MnemonicArgError::InsecureDestination {
                addr: remote.to_owned()
            }
            .to_string()
        );
        assert!(
            call(
                &["core-wallet-import", "mnemonic=x y", "network=testnet"],
                Some("http://127.0.0.1:9527/mcp"),
            )
            .is_ok()
        );
    }

    /// Writes `content` to `dir/name` with permissions `mode`; returns its path.
    #[cfg(unix)]
    fn secret_file(dir: &tempfile::TempDir, name: &str, content: &str, mode: u32) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.path().join(name);
        std::fs::write(&path, content).expect("write secret file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .expect("set permissions");
        path.to_str().expect("UTF-8 temp path").to_owned()
    }

    /// Placeholder key texts: not real keys, the tool validates the format.
    const OWNER_KEY: &str = "owner-key-canary-1";
    const VOTING_KEY: &str = "voting-key-canary-2";
    const PAYOUT_KEY: &str = "payout-key-canary-3";

    #[cfg(unix)]
    #[test]
    fn every_private_key_from_files_reaches_the_tool_call() {
        let dir = tempfile::tempdir().expect("tempdir");
        let owner = secret_file(&dir, "owner", &format!("{OWNER_KEY}\n"), 0o600);
        let voting = secret_file(&dir, "voting", &format!("{VOTING_KEY}\r\n"), 0o400);
        let payout = secret_file(&dir, "payout", PAYOUT_KEY, 0o600);
        let voting_flag = format!("--voting-private-key-file={voting}");
        let request = call(
            &[
                "masternode-identity-load",
                "pro-tx-hash=abc",
                "--owner-private-key-file",
                &owner,
                &voting_flag,
                "node-type=evonode",
                "--payout-private-key-file",
                &payout,
                "network=testnet",
            ],
            None,
        )
        .expect("keys from files")
        .expect("a tool call");
        assert_eq!(request.name, "masternode_identity_load");
        let arguments = request.arguments.expect("arguments");
        let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
        assert_eq!(text("owner_private_key"), Some(OWNER_KEY));
        assert_eq!(text("voting_private_key"), Some(VOTING_KEY));
        assert_eq!(text("payout_private_key"), Some(PAYOUT_KEY));
        assert_eq!(text("pro_tx_hash"), Some("abc"));
        assert_eq!(text("node_type"), Some("evonode"));
        assert_eq!(text("network"), Some("testnet"));
        assert_eq!(arguments.len(), 6);
    }

    /// Both spellings of every key parameter are refused, and the refusal
    /// never repeats the key.
    #[test]
    fn a_private_key_on_the_command_line_is_refused() {
        for (arg, flag) in [
            (
                format!("owner-private-key={OWNER_KEY}"),
                "--owner-private-key-stdin",
            ),
            (
                format!("owner_private_key={OWNER_KEY}"),
                "--owner-private-key-file",
            ),
            (
                format!("voting-private-key={VOTING_KEY}"),
                "--voting-private-key-stdin",
            ),
            (
                format!("payout_private_key={PAYOUT_KEY}"),
                "--payout-private-key-file",
            ),
        ] {
            let error = call(&["masternode-identity-load", &arg, "network=testnet"], None)
                .expect_err("inline private key");
            assert!(error.contains(flag), "{arg}: {error}");
            assert!(
                !error.contains("canary"),
                "the key is never echoed: {error}"
            );
            let role = private_key::KeyRole::ALL
                .into_iter()
                .find(|role| arg.replace('-', "_").starts_with(role.param()))
                .expect("a key argument");
            assert_eq!(
                error,
                private_key::PrivateKeyArgError::InlineKey { role }.to_string()
            );
        }
    }

    /// Standard input is one stream: a second reader is refused before the
    /// first one reads it.
    #[test]
    fn only_one_secret_reads_standard_input() {
        for pair in [
            ["--owner-private-key-stdin", "--payout-private-key-stdin"],
            ["--voting-private-key-stdin", "--password-stdin"],
            ["--payout-private-key-stdin", "--mnemonic-stdin"],
        ] {
            let error = call(
                &[
                    "masternode-identity-load",
                    pair[0],
                    pair[1],
                    "network=testnet",
                ],
                None,
            )
            .expect_err("two stdin readers");
            assert_eq!(
                error,
                secret_source::StdinSharedError.to_string(),
                "{pair:?}"
            );
        }
    }

    #[test]
    fn a_private_key_flag_is_checked_against_the_tool_and_destination() {
        let error = call(
            &[
                "core-wallets-list",
                "--owner-private-key-file",
                "/nonexistent/det-cli-test-key",
            ],
            None,
        )
        .expect_err("tool without an owner key");
        assert_eq!(
            error,
            private_key::PrivateKeyArgError::ToolTakesNoKey {
                tool: "core-wallets-list".to_owned(),
                role: private_key::KeyRole::Owner,
            }
            .to_string()
        );

        let typo = call(
            &["masternode-identity-lod", "--voting-private-key-stdin"],
            None,
        );
        assert_eq!(
            typo.expect_err("misspelled tool"),
            help::unknown_tool_message("masternode-identity-lod")
        );

        let error = call(
            &[
                "masternode-identity-load",
                "--payout-private-key-stdin",
                "network=testnet",
            ],
            Some("http://192.168.1.5:9527/mcp"),
        )
        .expect_err("unencrypted remote");
        assert_eq!(
            error,
            private_key::PrivateKeyArgError::InsecureDestination {
                addr: "http://192.168.1.5:9527/mcp".to_owned()
            }
            .to_string()
        );
    }

    /// One key piped in, the others read from files, in a single call.
    #[cfg(unix)]
    #[test]
    fn a_piped_key_and_key_files_reach_the_tool_call_together() {
        let dir = tempfile::tempdir().expect("tempdir");
        let payout = secret_file(&dir, "payout", PAYOUT_KEY, 0o600);
        let request = call_piped(
            &[
                "masternode-identity-load",
                "--owner-private-key-stdin",
                "--payout-private-key-file",
                &payout,
                "network=testnet",
            ],
            &format!("{OWNER_KEY}\n"),
        )
        .expect("a piped key and a key file")
        .expect("a tool call");
        let arguments = request.arguments.expect("arguments");
        let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
        assert_eq!(text("owner_private_key"), Some(OWNER_KEY));
        assert_eq!(text("payout_private_key"), Some(PAYOUT_KEY));
        assert_eq!(text("voting_private_key"), None);
        assert_eq!(arguments.len(), 3);
    }

    #[test]
    fn a_piped_password_still_reaches_the_tool_call() {
        let request = call_piped(
            &["app-storage-update", "--password-stdin"],
            "correct horse canary staple\n",
        )
        .expect("piped password")
        .expect("a tool call");
        let arguments = request.arguments.expect("arguments");
        assert_eq!(
            arguments
                .get(password::PASSWORD_PARAM)
                .and_then(serde_json::Value::as_str),
            Some("correct horse canary staple")
        );
        assert_eq!(arguments.len(), 1);
    }

    /// A refused piped key names its role and never carries the input.
    #[test]
    fn a_bad_piped_key_is_refused_without_echoing_it() {
        let error = call_piped(
            &["masternode-identity-load", "--voting-private-key-stdin"],
            &format!("{VOTING_KEY}\n{VOTING_KEY}\n"),
        )
        .expect_err("two lines");
        assert_eq!(
            error,
            private_key::PrivateKeyReadError::MultipleLines {
                role: private_key::KeyRole::Voting
            }
            .to_string()
        );
    }

    /// Files are read before standard input, so a refused file leaves the
    /// pipe unread.
    #[cfg(unix)]
    #[test]
    fn a_refused_key_file_leaves_standard_input_unread() {
        let dir = tempfile::tempdir().expect("tempdir");
        let payout = secret_file(&dir, "payout", PAYOUT_KEY, 0o644);
        let error = call(
            &[
                "masternode-identity-load",
                "--owner-private-key-stdin",
                "--payout-private-key-file",
                &payout,
                "network=testnet",
            ],
            None,
        )
        .expect_err("group-readable key file");
        assert!(error.contains("chmod 600"), "{error}");
        assert!(!error.contains("canary"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_recovery_phrase_file_reaches_the_tool_call() {
        let dir = tempfile::tempdir().expect("tempdir");
        let phrase = "alpha bravo canary delta echo foxtrot";
        let path = secret_file(&dir, "phrase", &format!("{phrase}\n"), 0o600);
        let request = call(
            &[
                "core-wallet-import",
                "--mnemonic-file",
                &path,
                "network=testnet",
            ],
            None,
        )
        .expect("phrase from a file")
        .expect("a tool call");
        let arguments = request.arguments.expect("arguments");
        assert_eq!(
            arguments
                .get(mnemonic::MNEMONIC_PARAM)
                .and_then(serde_json::Value::as_str),
            Some(phrase)
        );
        assert_eq!(arguments.len(), 2);

        let shared = secret_file(&dir, "shared", &format!("{phrase}\n"), 0o640);
        let error = call(&["core-wallet-import", "--mnemonic-file", &shared], None)
            .expect_err("group-readable phrase file");
        assert!(error.contains("chmod 600"), "{error}");
        assert!(!error.contains("canary"), "{error}");

        for (list, expected) in [
            (
                &[
                    "core-wallet-import",
                    "--mnemonic-file",
                    &path,
                    "mnemonic=x y",
                ][..],
                mnemonic::MnemonicArgError::InlineAndFlag.to_string(),
            ),
            (
                &[
                    "core-wallet-import",
                    "--mnemonic-file",
                    &path,
                    "--mnemonic-stdin",
                ][..],
                mnemonic::MnemonicArgError::ConflictingSources.to_string(),
            ),
            (
                &["core-wallets-list", "--mnemonic-file", &path][..],
                mnemonic::MnemonicArgError::ToolTakesNoMnemonic {
                    tool: "core-wallets-list".to_owned(),
                }
                .to_string(),
            ),
        ] {
            assert_eq!(call(list, None).expect_err("refused"), expected, "{list:?}");
        }
        let remote = "http://192.168.1.5:9527/mcp";
        assert_eq!(
            call(
                &["core-wallet-import", "--mnemonic-file", &path],
                Some(remote)
            )
            .expect_err("unencrypted remote"),
            mnemonic::MnemonicArgError::InsecureDestination {
                addr: remote.to_owned()
            }
            .to_string()
        );
    }

    /// An inline phrase still runs, with a warning, as before.
    #[test]
    fn an_inline_mnemonic_is_passed_to_the_tool() {
        let request = call(
            &["core-wallet-import", "mnemonic=x y", "network=testnet"],
            None,
        )
        .expect("inline phrase")
        .expect("a tool call");
        assert_eq!(
            request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get(mnemonic::MNEMONIC_PARAM))
                .and_then(serde_json::Value::as_str),
            Some("x y")
        );
    }
}
