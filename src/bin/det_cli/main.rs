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

/// What a `--...-stdin` or `--...-file` flag reads.
#[derive(Clone, Copy)]
enum SecretParam {
    Password,
    Mnemonic,
    Key(private_key::KeyRole),
    /// The private keys `--private-keys-stdin` reads, as many as it holds.
    Keys,
}

/// Validate the arguments and resolve secret sources. An HTTP call carrying
/// a password needs the active server's tool schema before any secret is read.
///
/// Flag and destination checks run before reading secrets. Files are read
/// before standard input, so these checks and file errors leave the pipe unread.
///
/// Returns `None` when the invocation only asked for the tool's help, which is
/// printed here.
async fn prepare_tool_call(
    args: &[String],
    endpoint: &mut connect::Endpoint<'_>,
    stdin: &mut dyn secret_source::SecretStdin,
) -> Result<Option<CallToolRequestParams>, String> {
    use password::describe;

    let http_addr = endpoint.http_addr;

    let tool_name = args.first().ok_or("tool name required".to_string())?;
    let mcp_name = tool_name.replace('-', "_");

    let masternode_load = mcp_name == "masternode_identity_load";
    let file_flags = [password::FILE_FLAG, mnemonic::FILE_FLAG]
        .into_iter()
        .chain(private_key::KeyRole::ALL.map(private_key::KeyRole::file_flag));
    if secret_source::wants_help(&args[1..], file_flags.clone()) {
        if !help::print_tool_help(&mcp_name) {
            Err(format!("Unknown tool '{tool_name}'"))?;
        }
        return Ok(None);
    }

    // First, so no flag takes a key argument as its file path.
    private_key::reject_inline_keys(&mcp_name, &args[1..]).map_err(|e| describe(&e))?;
    secret_source::check_file_operands(&args[1..], file_flags).map_err(|e| describe(&e))?;
    let mut params = args[1..].to_vec();
    let password_source = password::take_password_source(&mut params).map_err(|e| describe(&e))?;
    let mnemonic_source = mnemonic::take_mnemonic_source(&mut params).map_err(|e| describe(&e))?;
    let key_sources = private_key::take_key_sources(&mut params).map_err(|e| describe(&e))?;
    let keys_stdin = private_key::take_keys_stdin(&mut params).map_err(|e| describe(&e))?;
    if keys_stdin && !key_sources.is_empty() {
        return Err(describe(
            &private_key::PrivateKeyArgError::KeysStdinConflict,
        ));
    }
    let mut arguments = help::parse_params(&params).map_err(|e| e.to_string())?;
    password::reject_inline_password(&arguments).map_err(|e| describe(&e))?;
    if masternode_load {
        let router = dash_evo_tool::mcp::server::DashMcpService::tool_router();
        let valid = router
            .get(&mcp_name)
            .is_some_and(|tool| arguments.keys().all(|arg| help::declares(tool, arg)));
        if !valid || password_source.is_some() || mnemonic_source.is_some() {
            return Err(help::ParameterSyntaxError.to_string());
        }
    }
    secret_source::ensure_one_stdin_reader(
        password_source
            .iter()
            .chain(&mnemonic_source)
            .chain(key_sources.iter().map(|(_, source)| source))
            .chain(keys_stdin.then_some(&secret_source::SecretSource::Stdin)),
    )
    .map_err(|e| describe(&e))?;
    let reads_keys = keys_stdin || !key_sources.is_empty();
    let reads_secret = password_source.is_some() || mnemonic_source.is_some() || reads_keys;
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
        if reads_keys || masternode_load {
            private_key::ensure_safe_destination(addr).map_err(|e| describe(&e))?;
        }
        if password_source.is_some() {
            password::ensure_safe_destination(addr).map_err(|e| describe(&e))?;
        }
    }
    if mnemonic_source.is_some() {
        mnemonic::reject_inline_and_flag(&arguments).map_err(|e| describe(&e))?;
    } else if let Some(warning) = mnemonic::inline_mnemonic_warning(&arguments) {
        eprintln!("{warning}");
    }

    let password_tool = if password_source.is_some() {
        let tool = endpoint
            .password_tool(&mcp_name)
            .await?
            .ok_or_else(|| help::unknown_tool_message(tool_name))?;
        if !help::declares(&tool, password::PASSWORD_PARAM) {
            return Err(describe(&password::PasswordArgError::ToolTakesNoPassword {
                tool: tool_name.clone(),
            }));
        }
        Some(tool)
    } else {
        None
    };
    let takes = |param: &str| match &password_tool {
        Some(tool) => Some(help::declares(tool, param)),
        None => help::tool_takes_param(&mcp_name, param, http_addr.is_none()),
    };
    if mnemonic_source.is_some() && takes(mnemonic::MNEMONIC_PARAM) == Some(false) {
        return Err(describe(&mnemonic::MnemonicArgError::ToolTakesNoMnemonic {
            tool: tool_name.clone(),
        }));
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
    // The pipe may hold any role, so the tool must take them all.
    if keys_stdin
        && private_key::KeyRole::ALL
            .into_iter()
            .any(|role| takes(role.param()) == Some(false))
    {
        let error = private_key::PrivateKeyArgError::ToolTakesNoKeys {
            tool: tool_name.clone(),
        };
        return Err(describe(&error));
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
    if keys_stdin {
        requested.push((SecretParam::Keys, &secret_source::SecretSource::Stdin));
    }
    requested.sort_by_key(|(_, source)| **source == secret_source::SecretSource::Stdin);
    let mut secrets = Vec::with_capacity(requested.len());
    for (param, source) in requested {
        match param {
            SecretParam::Password => secrets.push((
                password::PASSWORD_PARAM,
                password::read_password(source, stdin).map_err(|e| describe(&e))?,
            )),
            SecretParam::Mnemonic => secrets.push((
                mnemonic::MNEMONIC_PARAM,
                mnemonic::read_mnemonic(source, stdin).map_err(|e| describe(&e))?,
            )),
            SecretParam::Key(role) => secrets.push((
                role.param(),
                private_key::read_key(role, source, stdin).map_err(|e| describe(&e))?,
            )),
            SecretParam::Keys => secrets.extend(
                private_key::read_keys(stdin)
                    .map_err(|e| describe(&e))?
                    .into_iter()
                    .map(|(role, key)| (role.param(), key)),
            ),
        }
    }
    for (param, secret) in &secrets {
        secret_source::insert_secret(&mut arguments, param, secret);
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

    let mut endpoint = connect::Endpoint::new(http_addr.as_deref(), bearer);
    let action = match command.unwrap_or(Commands::Tools) {
        Commands::Tools => Action::ListTools,
        Commands::Tool(args) => {
            match prepare_tool_call(&args, &mut endpoint, &mut secret_source::ProcessStdin).await? {
                Some(request) => Action::CallTool(Box::new(request)),
                None => return Ok(()),
            }
        }
        Commands::Serve | Commands::Completion { .. } => unreachable!(),
        #[cfg(feature = "headless")]
        Commands::Headless => unreachable!(),
    };

    let client = endpoint.into_client().await.map_err(|e| e.to_string())?;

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

    fn prepare_tool_call(
        args: &[String],
        http_addr: Option<&str>,
        stdin: &mut dyn SecretStdin,
    ) -> Result<Option<CallToolRequestParams>, String> {
        futures::executor::block_on(super::prepare_tool_call(
            args,
            &mut connect::Endpoint::new(http_addr, None),
            stdin,
        ))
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

    #[test]
    fn a_missing_secret_file_path_is_checked_before_removing_other_flags() {
        for (file_flag, following_flag) in [
            ("--payout-private-key-file", "--owner-private-key-stdin"),
            ("--owner-private-key-file", "--payout-private-key-stdin"),
            ("--mnemonic-file", "--password-stdin"),
        ] {
            let error = call(
                &[
                    "masternode-identity-load",
                    file_flag,
                    following_flag,
                    "/nonexistent/det-cli-test-file",
                ],
                None,
            )
            .expect_err("missing immediate file path");
            assert!(
                error.contains(file_flag) && error.contains("path"),
                "{error}"
            );
        }
    }

    #[test]
    fn invalid_secret_option_operands_are_refused_without_echoing_them() {
        for arguments in [
            &["--owner-private-key-stdin=argument-canary"][..],
            &["--private-keys-stdin", "argument-canary"][..],
        ] {
            let args = key_call(&args_of(arguments));
            let error =
                prepare_tool_call(&args, Some("http://192.168.1.5:9527/mcp"), &mut UnreadStdin)
                    .expect_err("invalid option operand");
            assert!(!error.contains("argument-canary"));
        }
    }

    #[test]
    fn bundled_key_labels_are_refused_as_masternode_arguments() {
        for label in ["owner", "voting", "payout"] {
            let args = key_call(&[format!("{label}=argument-canary")]);
            let error =
                prepare_tool_call(&args, Some("http://192.168.1.5:9527/mcp"), &mut UnreadStdin)
                    .expect_err("key label in argv");
            assert!(error.contains("command line") && !error.contains("argument-canary"));
        }
    }

    #[test]
    fn a_key_source_without_its_prefix_cannot_be_ignored_by_the_tool() {
        for (argument, flag) in [
            (
                "payout-private-key-file=argument-canary",
                "--payout-private-key-file",
            ),
            (
                "voting_private_key_stdin=argument-canary",
                "--voting-private-key-stdin",
            ),
            ("private-keys-stdin=argument-canary", "--private-keys-stdin"),
        ] {
            let args = key_call(&args_of(&["--owner-private-key-stdin", argument]));
            let error = prepare_tool_call(&args, None, &mut UnreadStdin)
                .expect_err("missing source flag prefix");
            assert!(error.contains(flag), "{error}");
            assert!(!error.contains("argument-canary"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_secret_file_errors_do_not_echo_the_operand() {
        let directory = tempfile::tempdir().expect("test directory");
        let missing = directory.path().join("argument-canary");
        let missing = missing.to_str().expect("UTF-8 test path");
        for (command, flag) in [
            ("masternode-identity-load", "--owner-private-key-file"),
            ("core-wallet-import", "--mnemonic-file"),
        ] {
            let error = call(&[command, flag, missing], None).expect_err("missing secret file");
            assert!(!error.contains("argument-canary"));
        }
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

    #[test]
    fn masternode_load_rejects_unknown_arguments_without_echoing_them() {
        for invalid in [
            "ownerPrivateKey=fake-rejected-value",
            " payout =fake-rejected-value",
            "extra=fake-rejected-value",
            "fake-rejected-value",
            "--password-stdin",
            "--mnemonic-file=fake-rejected-value",
        ] {
            let error = call(
                &["masternode-identity-load", invalid, "network=testnet"],
                Some("https://example.invalid/mcp"),
            )
            .expect_err("invalid masternode load argument");
            assert!(error.contains("parameter"), "{error}");
            assert!(!error.contains("fake-rejected-value"), "{error}");
        }
    }

    #[test]
    fn secret_file_operands_named_like_help_do_not_short_circuit() {
        for (command, flag) in [
            ("masternode-identity-load", "--owner-private-key-file"),
            ("core-wallet-import", "--mnemonic-file"),
            ("app-storage-update", "--password-file"),
        ] {
            for path in ["-h", "--help"] {
                let error = call(&[command, flag, path], Some("http://example.invalid/mcp"))
                    .expect_err("unsafe destination before reading the specified file");
                assert!(error.contains("unencrypted"), "{error}");
            }
        }
    }

    #[test]
    fn masternode_load_requires_safe_transport_even_without_key_sources() {
        for tool in ["masternode-identity-load", "masternode_identity_load"] {
            let error = call(
                &[
                    tool,
                    "pro-tx-hash=abc",
                    "node_type=evonode",
                    "network=testnet",
                ],
                Some("http://example.invalid/mcp"),
            )
            .expect_err("unsafe destination before a request is built");
            assert!(error.contains("unencrypted"), "{error}");
            assert!(!error.contains("example.invalid"), "{error}");
        }
    }

    /// `masternode-identity-load` with `extra` between its other arguments.
    fn key_call(extra: &[String]) -> Vec<String> {
        let mut list = args_of(&["masternode-identity-load", "pro-tx-hash=abc"]);
        list.extend_from_slice(extra);
        list.push("network=testnet".to_owned());
        list
    }

    /// Any spelling of a key argument is refused before a flag takes it as a
    /// path, before parameters are parsed and before any file or pipe is
    /// read, and the refusal never repeats the key.
    #[test]
    fn an_inline_private_key_in_any_spelling_is_refused_before_anything_is_read() {
        use private_key::KeyRole::{Owner, Payout, Voting};
        let cases = [
            (
                args_of(&[&format!("--owner-private-key={OWNER_KEY}")]),
                Owner,
            ),
            (
                args_of(&[&format!("--owner_private_key={OWNER_KEY}")]),
                Owner,
            ),
            (
                args_of(&[&format!("-voting-private-key={VOTING_KEY}")]),
                Voting,
            ),
            (
                args_of(&[&format!("PAYOUT-PRIVATE-KEY={PAYOUT_KEY}")]),
                Payout,
            ),
            // The key as a separate argument, with and without dashes.
            (args_of(&["--payout-private-key", PAYOUT_KEY]), Payout),
            (args_of(&["owner-private-key", OWNER_KEY]), Owner),
            (args_of(&["voting_private_key", VOTING_KEY]), Voting),
            // A source flag would take the key argument as its file path.
            (
                args_of(&[
                    "--owner-private-key-file",
                    &format!("voting-private-key={VOTING_KEY}"),
                ]),
                Voting,
            ),
            (
                args_of(&[&format!(
                    "--payout-private-key-file=owner_private_key={OWNER_KEY}"
                )]),
                Owner,
            ),
            (
                args_of(&[
                    "--password-file",
                    &format!("payout-private-key={PAYOUT_KEY}"),
                ]),
                Payout,
            ),
            (
                args_of(&[
                    "--mnemonic-file",
                    &format!("--voting-private-key={VOTING_KEY}"),
                ]),
                Voting,
            ),
        ];
        for (extra, role) in cases {
            let list = key_call(&extra);
            for http_addr in [None, Some("http://192.168.1.5:9527/mcp")] {
                let error = prepare_tool_call(&list, http_addr, &mut UnreadStdin)
                    .expect_err("inline private key");
                assert_eq!(
                    error,
                    private_key::PrivateKeyArgError::InlineKey { role }.to_string(),
                    "{list:?} {http_addr:?}"
                );
                assert!(
                    !error.contains("canary"),
                    "the key is never echoed: {error}"
                );
            }
        }
    }

    /// Prefixing a path, as with `./`, reaches a file whose name merely looks
    /// like a key argument.
    #[cfg(unix)]
    #[test]
    fn a_key_file_named_like_a_key_argument_is_read_by_its_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = secret_file(&dir, "owner-private-key=x", OWNER_KEY, 0o600);
        for extra in [
            vec!["--owner-private-key-file".to_owned(), path.clone()],
            vec![format!("--owner-private-key-file={path}")],
        ] {
            let request = call(
                &key_call(&extra)
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                None,
            )
            .expect("a key file")
            .expect("a tool call");
            let arguments = request.arguments.expect("arguments");
            assert_eq!(
                arguments
                    .get("owner_private_key")
                    .and_then(serde_json::Value::as_str),
                Some(OWNER_KEY),
                "{extra:?}"
            );
        }
    }

    /// One labeled pipe carries every key, so a platform without key files
    /// can still load all of them in one call.
    #[test]
    fn every_private_key_from_one_labeled_pipe_reaches_the_tool_call() {
        let request = call_piped(
            &key_call(&args_of(&["--private-keys-stdin"]))
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            &format!("owner={OWNER_KEY}\r\nvoting={VOTING_KEY}\n\npayout={PAYOUT_KEY}\n"),
        )
        .expect("labeled keys")
        .expect("a tool call");
        let arguments = request.arguments.expect("arguments");
        let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
        assert_eq!(text("owner_private_key"), Some(OWNER_KEY));
        assert_eq!(text("voting_private_key"), Some(VOTING_KEY));
        assert_eq!(text("payout_private_key"), Some(PAYOUT_KEY));
        assert_eq!(text("pro_tx_hash"), Some("abc"));
        assert_eq!(text("network"), Some("testnet"));
        assert_eq!(arguments.len(), 5);

        // An optional key may be left out, as with the per-key flags.
        let request = call_piped(
            &["masternode-identity-load", "--private-keys-stdin"],
            &format!("payout = {PAYOUT_KEY} "),
        )
        .expect("one labeled key")
        .expect("a tool call");
        let arguments = request.arguments.expect("arguments");
        assert_eq!(
            arguments
                .get("payout_private_key")
                .and_then(serde_json::Value::as_str),
            Some(PAYOUT_KEY),
            "spaces around the label and the key are dropped"
        );
        assert_eq!(arguments.len(), 1);
    }

    /// `--private-keys-stdin` follows the per-key flags' rules, all checked
    /// before standard input is read.
    #[test]
    fn the_labeled_keys_pipe_is_refused_before_reading_when_misused() {
        let conflict = private_key::PrivateKeyArgError::KeysStdinConflict.to_string();
        for (list, expected) in [
            (
                &["--private-keys-stdin", "--password-stdin"][..],
                secret_source::StdinSharedError.to_string(),
            ),
            (
                &["--private-keys-stdin", "--mnemonic-stdin"][..],
                secret_source::StdinSharedError.to_string(),
            ),
            (
                &["--private-keys-stdin", "--private-keys-stdin"][..],
                conflict.clone(),
            ),
            (
                &["--private-keys-stdin", "--owner-private-key-stdin"][..],
                conflict.clone(),
            ),
            (
                &[
                    "--voting-private-key-file",
                    "/nonexistent/det-cli-test-key",
                    "--private-keys-stdin",
                ][..],
                conflict,
            ),
        ] {
            let error = call(
                &key_call(&args_of(list))
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                None,
            )
            .expect_err("refused");
            assert_eq!(error, expected, "{list:?}");
        }

        assert_eq!(
            call(&["core-wallets-list", "--private-keys-stdin"], None).expect_err("no keys"),
            private_key::PrivateKeyArgError::ToolTakesNoKeys {
                tool: "core-wallets-list".to_owned()
            }
            .to_string()
        );
        assert_eq!(
            call(&["masternode-identity-lod", "--private-keys-stdin"], None)
                .expect_err("misspelled tool"),
            help::unknown_tool_message("masternode-identity-lod")
        );
        let remote = "http://192.168.1.5:9527/mcp";
        assert_eq!(
            call(
                &["masternode-identity-load", "--private-keys-stdin"],
                Some(remote)
            )
            .expect_err("unencrypted remote"),
            private_key::PrivateKeyArgError::InsecureDestination.to_string()
        );
    }

    /// Over https the labeled keys reach the call under their parameters.
    #[test]
    fn labeled_keys_go_over_https() {
        let mut pipe = Pipe(Some(format!("voting={VOTING_KEY}\nowner={OWNER_KEY}\n")));
        let request = prepare_tool_call(
            &args_of(&["masternode-identity-load", "--private-keys-stdin"]),
            Some("https://det.example.com/mcp"),
            &mut pipe,
        )
        .expect("keys over https")
        .expect("a tool call");
        let arguments = request.arguments.expect("arguments");
        let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
        assert_eq!(text("owner_private_key"), Some(OWNER_KEY));
        assert_eq!(text("voting_private_key"), Some(VOTING_KEY));
        assert_eq!(arguments.len(), 2);
    }

    /// A refused labeled input names a line or a role, never its content.
    #[test]
    fn bad_labeled_keys_are_refused_without_echoing_them() {
        for (input, expected) in [
            (
                format!("owner={OWNER_KEY}\nowner={OWNER_KEY}\n"),
                private_key::PrivateKeyReadError::DuplicateKey {
                    role: private_key::KeyRole::Owner,
                },
            ),
            (
                format!("{VOTING_KEY}\n"),
                private_key::PrivateKeyReadError::UnlabeledLine { line: 1 },
            ),
            (
                format!("owner={OWNER_KEY}\npayout-canary={PAYOUT_KEY}\n"),
                private_key::PrivateKeyReadError::UnknownRole { line: 2 },
            ),
            ("\n".to_owned(), private_key::PrivateKeyReadError::NoKeys),
        ] {
            let error = call_piped(
                &["masternode-identity-load", "--private-keys-stdin"],
                &input,
            )
            .expect_err("refused");
            assert_eq!(error, expected.to_string(), "{input:?}");
            assert!(!error.contains("canary"), "{error}");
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
            private_key::PrivateKeyArgError::InsecureDestination.to_string()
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
