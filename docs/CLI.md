# det-cli

`det-cli` is the command-line interface for Dash Evo Tool. Run wallet and platform commands from the terminal — no GUI needed.

## Network compatibility

The CLI has the same minimum as the GUI: Dash Platform protocol 14. Its SDK
starts at version 14 and follows newer versions confirmed by verified responses.
Connection metadata refresh is best effort; a failed refresh is logged. Commands
are not refused locally because a network version is unconfirmed. The one local
refusal is `shielded-shield-from-core`: when the confirmed network version is
below 14, it is refused before any asset lock is broadcast. Otherwise the server
can reject incompatible operations through the usual command errors.
On an older network, wait for its upgrade or connect to a supported network.

## Build

```bash
cargo build --features cli
```

## Quick start

```bash
# List available commands
det-cli

# List wallets
det-cli core-wallets-list

# Generate a receive address
det-cli core-address-create wallet-id=savings
```

Run `det-cli --help` to see all available commands with descriptions.

## Configuration

`det-cli` reads the app's `.env` file automatically — the same file used by the GUI. No separate configuration needed.

Config precedence (highest to lowest):

1. CLI flags (`--addr`)
2. Shell environment variables (`MCP_API_KEY`, `MCP_LISTEN`)
3. App's `.env` file (loaded from the platform data directory)

## Connection modes

### Standalone (default)

When no `MCP_API_KEY` is set, `det-cli` runs its own backend in-process. No running GUI app or server required.
Saved wallets are hydrated from the shared data directory on demand, so one-shot commands can see wallets imported by earlier `det-cli` or GUI runs.

### Connected to Dash Evo Tool GUI

Set `MCP_API_KEY` (in `.env` or shell) to connect to a running Dash Evo Tool instance instead. This shares the app's live state — wallets, network, database.

HTTP connections bypass system and environment proxies, keeping loopback calls on this machine.

The GUI address defaults to `http://127.0.0.1:9527/mcp`. Override with `--addr`:

```bash
det-cli --addr http://127.0.0.1:9000/mcp core-wallets-list
```

Force standalone mode with `--standalone` even when an API key is present.

## Protected wallets and shielded operations

Every shielded operation that spends or binds the wallet's Orchard keys
(initialization, shield from Core, shield from Platform, transfer, unshield, and
withdraw) resolves the wallet seed just in time. A password-protected (Tier-2)
wallet therefore requires an interactive passphrase session.

Standalone `det-cli`, its stdio MCP server, and the headless HTTP server use a
null secret prompt because no authorized GUI session is available. These modes
return `SecretPromptUnavailable` when a protected wallet needs to authorize a
shielded operation. There is currently no environment-variable or
CLI-passphrase workaround, so unattended shielded operations from a protected
wallet are not supported. Use an unprotected wallet for that automation.
The storage update is the one exception; see the next section.

This limitation does not apply in the same way when `det-cli` connects to MCP
embedded in a running GUI. The embedded server can use the GUI's existing
interactive prompt and authorized secret session.

## Finishing the storage update of password-protected wallets

After an upgrade from an older version, an installation with password-protected
wallets stops every wallet command with *"Open the Dash Evo Tool desktop app
once to finish the storage update, then try again."* To finish the update
without the desktop app, supply the wallet password to `app-storage-update`:

```bash
# From a file only you can read (refused if the group or others have any access)
chmod 600 ~/det-wallet-password
det-cli app-storage-update --password-file ~/det-wallet-password

# From a pipe, e.g. a password manager (refused when stdin is a terminal)
pass show dash/det-wallets | det-cli app-storage-update --password-stdin
```

- The password is tried on every protected wallet, so they must all share it.
  If it does not open one of them, the command fails, no wallet is skipped, and
  you can run it again with the right password. Wallets with different
  passwords need the desktop app.
- The input must be exactly one line. One trailing line ending is removed;
  every other character, spaces included, is part of the password.
- `--password-file` refuses a file with any group or other permission (like SSH
  does for private keys), a directory, and — on platforms other than Linux and
  macOS — every file, because the permissions cannot be checked there. Use
  `--password-stdin` instead.
- A password given as `password=...` is refused: command-line arguments are
  visible to other users and saved in shell history. There is no environment
  variable for it either.
- The command is refused while the desktop app is running (`--addr` / HTTP
  mode against the GUI): the app asks for the password in its own window.
- In HTTP mode, a password is sent only to this computer (`127.0.0.1`, `::1`
  or `localhost`) or to an `https` address. Any other `--addr` or `MCP_LISTEN`
  is refused before the password is read, `0.0.0.0` included. Use
  `--addr http://127.0.0.1:<port>/mcp` instead.
- Before reading any secret for a command with a password flag, the CLI checks
  that the active server lists each secret parameter supplied with a stdin or
  file flag. In HTTP mode this requires a live connection, even when command
  help is cached.
  If that session expires, run the command again to verify the new session.
- Once the update has finished, other commands need no password.

## Importing a wallet without showing its recovery phrase

`core-wallet-import` takes the recovery phrase from a pipe with
`--mnemonic-stdin` or from a file with `--mnemonic-file <path>`, so it never
appears on a command line or a screen:

```bash
# From a password manager (refused when stdin is a terminal)
pass show dash/testnet-wallet | det-cli core-wallet-import --mnemonic-stdin network=testnet alias=e2e

# From a file only you can read (refused if the group or others have any access)
chmod 600 ~/testnet-wallet-phrase
det-cli core-wallet-import --mnemonic-file ~/testnet-wallet-phrase network=testnet alias=e2e
```

- The input must be exactly one line; one trailing line ending is removed.
- `--mnemonic-file` follows the rules of `--password-file`: it refuses a file
  with any group or other permission, a directory, and every file on platforms
  other than Linux and macOS. Use `--mnemonic-stdin` there.
- Give one source: `mnemonic=...`, `--mnemonic-stdin` or `--mnemonic-file`.
  Only one secret per call can read standard input, so `--mnemonic-stdin`
  cannot be combined with `--password-stdin`.
- `core-wallet-import` takes no password: it creates a wallet without password
  protection.
- A phrase given as `mnemonic=...` still works, but det-cli warns: command-line
  arguments are visible to other users and saved in shell history.
- In HTTP mode a phrase, read or inline, is sent only to this computer
  (`127.0.0.1`, `::1` or `localhost`) or to an `https` address, like a password.
- To provision a wallet into a GUI data directory for testing, point
  `DASH_EVO_DATA_DIR` at it and pass `--standalone` before the command
  (`det-cli --standalone core-wallet-import --mnemonic-stdin ...`): an
  `MCP_API_KEY` in that directory's `.env` would otherwise send the phrase to
  a running server. Use the `det-cli` from the same release zip as the GUI, or
  one built from the same commit: both open the same database. `.claude/skills/visual-diff/scripts/provision-wallet.sh` does this
  from an env file.

## Usage

Commands use hyphens (`core-wallets-list`, not `core_wallets_list`). Parameters are passed as `key=value` pairs:

```bash
det-cli <command> [key=value ...]
```

Values are parsed as JSON first, falling back to plain strings. Exit code is non-zero on error.

### `serve` — MCP stdio server

```bash
det-cli serve
```

Runs an MCP server over stdin/stdout for Claude Desktop, Claude Code, AI agents, or other MCP clients. See [MCP.md](MCP.md) for client configuration.

### `headless` — HTTP MCP server daemon

```bash
det-cli headless
```

Runs the HTTP MCP server without a GUI. Requires `MCP_API_KEY` to be set. Useful for server environments or automated pipelines. Requires the `headless` feature: `cargo build --features headless`.

### `tools` — refresh command list

```bash
det-cli tools
```

Fetches and displays all available commands. The list is cached automatically.

### `completion <shell>` — shell completion

```bash
det-cli completion bash
det-cli completion zsh
```

## Shell completion

Bash completion is **installed automatically** on first run to `~/.local/share/bash-completion/completions/det-cli`. It works on the next shell session — no manual setup needed. Requires `jq` for dynamic command name completion.

For zsh:

```bash
det-cli completion zsh > "${fpath[1]}/_det-cli"
```

## Examples

```bash
# List wallets (standalone, no server needed)
det-cli core-wallets-list

# Generate a receive address
det-cli core-address-create wallet-id=savings

# List locally saved identities with their DPNS names (no identity refresh)
det-cli identity-list

# Show active network and available networks
det-cli network-info

# Report schema versions, migration state and upgrade markers on disk
det-cli app-storage-status

# Finish the storage update of password-protected wallets without the desktop app
det-cli app-storage-update --password-file ~/det-wallet-password

# Check wallet balance
det-cli core-balances-get wallet-id=savings

# Fetch platform address balances (credits and nonces)
det-cli platform-addresses-list wallet-id=savings

# Query Platform withdrawals currently in queue
det-cli platform-withdrawals-get

# Query recently completed withdrawals
det-cli platform-withdrawals-get status=completed

# Paginate: first page of 10, then continue from the returned next_cursor
det-cli platform-withdrawals-get status=completed limit=10
det-cli platform-withdrawals-get status=completed limit=10 start_after=<document_id>

# Get full schema and description for a tool
det-cli tool-describe name=core_funds_send

# Send 0.01 DASH (1,000,000 duffs) to an address (network is required)
det-cli core-funds-send wallet-id=savings address=yXyz... amount-duffs=1000000 network=testnet

# Run as stdio MCP server for Claude Desktop or Claude Code
det-cli serve
```

## Masternode / evonode credit withdrawal (headless)

Withdraw a masternode/evonode identity's Platform credits without the GUI:
first load the identity by ProTxHash + keys, then withdraw in either key mode.
In transfer mode, `to-address` must be a Core address — Platform (bech32m
`dash1…`/`tdash1…`) addresses are rejected.

`masternode-identity-load` reads each private key (WIF or 64-character hex)
from a file or a pipe, never from the command line:

| Key | From a file | From a pipe |
|---|---|---|
| Owner | `--owner-private-key-file <path>` | `--owner-private-key-stdin` |
| Voting | `--voting-private-key-file <path>` | `--voting-private-key-stdin` |
| Payout | `--payout-private-key-file <path>` | `--payout-private-key-stdin` |

`--private-keys-stdin` reads several keys from one pipe instead, one
`<role>=<key>` line each (`owner`, `voting`, `payout`). Use it to load several
keys in one call on Windows, where key files are refused.

On the first load, supply at least the owner or payout key. You can omit the
other roles. Reloading an existing identity replaces its saved key set with
the keys you supply, whether from a file or a pipe. Include every key you want
to keep using. For example, reloading with only the owner key leaves the payout
key out of the identity’s loaded keys. To withdraw in transfer mode again, reload
with the payout key and any other keys you want to keep using.

- A key given on the command line is refused in any spelling
  (`owner-private-key=...`, `--owner_private_key=...`, the key as a separate
  argument after `--payout-private-key`, ...): command-line arguments are
  visible to other users and saved in shell history. A file whose name looks
  like such an argument is still read when its path has a prefix, as in
  `./owner-private-key=x`.
- One call can supply several keys. Only one secret per call can read standard
  input; read the other keys from files, or all of them with
  `--private-keys-stdin`, which does not combine with the per-key flags.
- Each per-key input must be exactly one line; one trailing line ending is
  removed. In `--private-keys-stdin` input, blank lines and spaces around the
  role and the key are ignored, and each role may appear once.
- Key files follow the rules of `--password-file`: a file with any group or
  other permission, a directory, and every file on platforms other than Linux
  and macOS are refused. Use a `-stdin` flag there.
- The CLI checks options and the destination before reading secrets. It reads
  files before standard input, so option, destination, and file errors leave
  the pipe unread.
- In HTTP mode keys are sent only to this computer (`127.0.0.1`, `::1` or
  `localhost`) or to an `https` address, like a password.

```bash
# 1. Load an evonode identity (testnet). Provide at least one of the owner or
#    payout key; voting key and alias are optional.
chmod 600 ~/mn/owner.key ~/mn/payout.key
det-cli masternode-identity-load \
  pro-tx-hash=<64-hex protx> \
  node-type=evonode \
  --owner-private-key-file ~/mn/owner.key \
  --payout-private-key-file ~/mn/payout.key \
  network=testnet
# -> { "identity_id": "...", "available_withdrawal_keys": ["owner","transfer"],
#      "payout_address": "y...", ... }

# Or pipe one key in from a password manager, the others from files:
pass show dash/mn-voting | det-cli masternode-identity-load \
  pro-tx-hash=<64-hex protx> node-type=evonode \
  --voting-private-key-stdin --owner-private-key-file ~/mn/owner.key \
  network=testnet

# Or pipe every key in at once (for example on Windows):
pass show dash/mn-keys | det-cli masternode-identity-load \
  pro-tx-hash=<64-hex protx> node-type=evonode --private-keys-stdin \
  network=testnet
# where dash/mn-keys holds lines such as: owner=<WIF>, payout=<WIF>

# 2a. Owner key — destination is forced to the registered payout address.
#     Supplying to-address is rejected.
det-cli masternode-credits-withdraw \
  identity-id=<base58> \
  key-mode=owner \
  amount-credits=100000 \
  network=testnet

# 2b. Payout/transfer key — withdraw to any Core address.
det-cli masternode-credits-withdraw \
  identity-id=<base58> \
  key-mode=transfer \
  to-address=y... \
  amount-credits=100000 \
  network=testnet
```

## Shielded self-verification loop (testnet)

The shielded read/control tools let an agent drive and verify a full shielded
lifecycle headlessly — no GUI. This loop intentionally imports an unprotected
wallet because standalone `det-cli` cannot prompt for a protected wallet's
passphrase. Onboard a pre-funded testnet seed, prepare the wallet, then move
funds and confirm each balance change with `shielded-sync`.

```bash
# 1. Import the funded testnet seed (returns its seed_hash; idempotent)
pass show dash/testnet-wallet | det-cli core-wallet-import --mnemonic-stdin network=testnet alias=shielded-test

# 2. Bind shielded keys + warm the proving key (~30s; idempotent)
det-cli shielded-init wallet-id=shielded-test

# 3. Shield some Core DASH into the pool (SPV-gated — can take minutes)
det-cli shielded-shield-from-core wallet-id=shielded-test amount-duffs=2000000 network=testnet

# 4. Sync and read the new shielded balance (expect it to increase)
det-cli shielded-sync wallet-id=shielded-test

# 5. Read the wallet's own shielded address, then transfer to it privately
det-cli shielded-address-get wallet-id=shielded-test
det-cli shielded-transfer wallet-id=shielded-test to-address=tdash1z... amount-credits=50000 network=testnet

# 6. Unshield part back to a Platform address, then withdraw part to Core
det-cli shielded-unshield wallet-id=shielded-test to-address=tdash1... amount-credits=300000 network=testnet
det-cli shielded-withdraw wallet-id=shielded-test to-address=yXyz... amount-credits=300000 network=testnet

# 7. Final sync to confirm the closing balance
det-cli shielded-sync wallet-id=shielded-test

# Fast read at any time (no sync, returns the last synced snapshot)
det-cli shielded-balance-get wallet-id=shielded-test
```

The `mnemonic` for the framework wallet is read from `E2E_WALLET_MNEMONIC`
(shell env or the project-root `.env`) in the backend-e2e harness; for the
standalone `det-cli` loop above, pipe it to `core-wallet-import --mnemonic-stdin`.
