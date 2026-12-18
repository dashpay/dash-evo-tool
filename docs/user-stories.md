# User Stories

This document catalogs user stories for Dash Evo Tool, organized by feature area and mapped to the three user personas: **Alex** (Everyday User), **Priya** (Power User), and **Jordan** (Platform Developer). Each story follows a progressive disclosure model where simpler needs come first. Stories marked `[Implemented]` reflect features present in the current codebase; stories marked `[Gap]` represent identified needs not yet addressed.

See [docs/personas/](personas/) for full persona descriptions.

## Table of Contents

- [Wallet Management (WAL)](#wallet-management-wal)
- [Send and Receive (SND)](#send-and-receive-snd)
- [Asset Locks (ALK)](#asset-locks-alk)
- [Identity Operations (IDN)](#identity-operations-idn)
- [DPNS (DPN)](#dpns-dpn)
- [DashPay (DPY)](#dashpay-dpy)
- [Identities Hub (IDH)](#identities-hub-idh)
- [Token Operations (TOK)](#token-operations-tok)
- [Contracts and Documents (DOC)](#contracts-and-documents-doc)
- [Developer and Power Tools (DEV)](#developer-and-power-tools-dev)
- [Network and Settings (NET)](#network-and-settings-net)
- [Programmatic Access (MCP)](#programmatic-access-mcp)
- [User Experience (UX)](#user-experience-ux)
- [Masternodes (MN)](#masternodes-mn)

---

## Wallet Management (WAL)

### WAL-001: Create a new wallet [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to create a new wallet with a generated mnemonic so that I can start holding and transacting Dash.

- Mnemonic is generated using mouse entropy for randomness.
- User can select mnemonic language and wallet name.
- A blank wallet name — including one made only of spaces or invisible characters — gets the first unused default name ("Wallet 1", "Wallet 2", …).
- A wallet name is limited to 64 characters, counted after surrounding spaces and invisible or text-direction control characters are removed; the name field shows that count while typing.
- A wallet name must differ from every other wallet's name; the app refuses a name another wallet already uses and asks the user to choose a different one.
- Optional password protection is offered.
- An optional wallet password must be at least 8 UTF-8 bytes after trimming surrounding whitespace.
- The app refuses a wallet password that is too long for secure storage before saving the wallet and asks the user to choose a shorter one.
- Recovery phrase is displayed for backup.

### WAL-002: Import wallet via mnemonic [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to import an existing wallet by entering its seed phrase so that I can access funds from another wallet.

- Accepts standard BIP39 mnemonic phrases.
- User can assign a name and optional password.
- The wallet name follows the same rules as creating a wallet: a blank name gets the first unused default name, the 64-character limit applies after surrounding spaces and invisible or text-direction control characters are removed, and a name another wallet already uses is refused.
- An optional wallet password must be at least 8 UTF-8 bytes after trimming surrounding whitespace.
- The app refuses a wallet password that is too long for secure storage before saving the wallet and asks the user to choose a shorter one.
- Wallet syncs balances after import.

### WAL-003: Import single private key [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to import a single private key so that I can manage funds from a standalone address.

- Creates a single-key wallet from WIF-format key.
- Key names follow the wallet-name rules within the imported keys: a blank name gets the first unused "Key 1", "Key 2", …, the 64-character limit applies after cleaning, and a name another imported key already uses is refused.
- An optional per-key passphrase must be at least 8 characters. The app refuses one that is too long for secure storage before importing the key and asks the user to choose a shorter passphrase.
- Wallet appears in the wallet selector.

### WAL-004: Switch between wallets [Implemented]
**Persona:** Priya, Jordan

As a user managing multiple wallets, I want to switch between them quickly so that I can manage different funds without restarting.

- Wallet selector dropdown shows all loaded wallets.
- Switching is instant with no app restart.
- The top-nav wallet pill is interactive on the Wallets tab and stays consistent with the in-tab picker.

### WAL-005: Rename a wallet [Implemented]
**Persona:** Priya

As a power user, I want to rename wallets so that I can identify them by purpose (e.g., "Masternode Collateral").

- Name change persists across sessions.
- Renaming an HD wallet or an imported key follows the same naming rules as creating it: surrounding spaces and invisible or text-direction control characters are removed, the 64-character limit applies, and a name another wallet of the same kind already uses is refused. Renaming a wallet to its current name is allowed.
- Clearing the name and saving resets the wallet or key to the first unused default name ("Wallet N" or "Key N").
- Wallets that already shared a name before names had to be unique keep their names until renamed. Tools that pick a wallet by name refuse a name shared by several wallets and ask for the wallet's identifier instead.

### WAL-006: Lock and unlock wallet [Implemented]
**Persona:** Alex, Priya

As a user, I want my wallet protected by a passphrase so that others cannot access my funds if I leave the app open.

- The passphrase is requested just-in-time, when an operation actually needs the secret (sending funds, registering an identity, signing).
- The prompt offers a "Keep this wallet unlocked until I close the app" option so a busy session is asked only once.
- That option defaults to off: unless the user actively ticks it, every secret access re-prompts, and the seed is not cached.
- The seed is never held in memory between operations: it is decrypted on demand and wiped as soon as the operation finishes. An explicit unlock without the keep-unlocked option retains it only until that wallet is ready to use, then wipes it.
- During a storage update, each previously password-protected wallet asks for its password so its secret can be re-sealed in the on-device vault under the same password. The user may skip a wallet they cannot unlock without blocking the rest of the app; the wallet stays locked and protected, and its update finishes the next time the user unlocks it. The prompt makes clear that skipping does not lose any coins.
- If an optional storage update cannot re-seal a legacy seed because its existing password is too long for the new storage, the wallet still unlocks from its preserved legacy data and the update is retried later.

### WAL-007: Remove a wallet [Implemented]
**Persona:** Priya, Jordan

As a user, I want to remove a wallet I no longer need so that it does not clutter my wallet list.

- Confirmation prompt before removal.
- Current wallet data is deleted from local storage. If an older recovery database exists, it remains untouched.
- Upgrade backups are not deleted with the wallet, since they also hold other wallets' data; they expire through backup retention (WAL-034).

### WAL-008: View wallet balances [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to see my wallet balance so that I know how much Dash I hold.

- Displays Core balance and Platform balance.
- Alex sees a simplified view; Priya sees per-account breakdown.
- Received funds remain visible after restarting the app, including funds deposited before the wallet was last opened (the wallet re-registers with the network watcher on launch).

### WAL-009: View fiat equivalent of balances [Gap]
**Persona:** Alex

As an everyday user, I want to see my balance in my local currency so that I can understand the value of my holdings without mental conversion.

- Fiat amount displayed alongside DASH balance.
- Supports common fiat currencies (USD, EUR, etc.).
- Exchange rate updates periodically.

### WAL-010: Generate receive address [Implemented]
**Persona:** Alex, Priya

As a user, I want to generate a new receive address so that I can share it with someone paying me.

- Address displayed with QR code.
- Alex sees a single address by default.
- A generated address is always within the SPV-watched pool, so deposits to it are seen.

### WAL-011: View address table [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to see all addresses with derivation paths, UTXO counts, and balances so that I can audit my wallet structure.

- Shows BIP44 external/internal addresses and Platform Payment addresses.
- Displays derivation path, balance, and UTXO count per address.

### WAL-012: View and export private keys [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to view and export private keys in WIF format so that I can use them in other tools or back them up individually.

- Key export requires wallet to be unlocked.
- Keys displayed in WIF format.

### WAL-013: View SPV sync status [Implemented]
**Persona:** Alex, Priya

As a user, I want to see the sync status of my wallet so that I know when my balance is up to date.

- Connection status indicator shows current sync stage.
- Color-coded status (red/orange/green/magenta).

### WAL-014: Label addresses [Gap]
**Persona:** Priya

As a power user, I want to annotate individual addresses with labels so that I can remember their purpose (e.g., "Masternode collateral", "Cold storage").

- Labels persist across sessions.
- Labels are visible in the address table.
- Labels are searchable.

### WAL-015: Create throwaway wallet without mnemonic backup [Gap]
**Persona:** Jordan

As a developer, I want to create a temporary wallet quickly without being required to back up the mnemonic so that I can start testing within seconds.

- Skip or defer mnemonic backup step.
- Wallet is clearly marked as "unbackup" or "temporary."

### WAL-016: View transaction history [Implemented]
**Persona:** Alex, Priya

As a user, I want to review my past transactions so that I can track payments sent and received.

- Lists transactions with amounts, dates, and direction.
- Priya sees TxID, block height, and confirmation count.

### WAL-017: Fund Platform address from wallet [Implemented]
**Persona:** Priya, Jordan

As a user, I want to fund a Platform payment address directly from my wallet UTXOs so that I can use Platform features without manually creating asset locks.

- Creates asset lock automatically from wallet funds.
- Supports fee deduction from output or wallet.
- An amount too small for the network to accept is refused before any funds leave the wallet, in both fee modes.

### WAL-018: Fund Platform address from asset lock [Implemented]
**Persona:** Priya, Jordan

As a user, I want to fund a Platform address from an existing asset lock so that I can reuse previously locked funds.

- Converts InstantLock to ChainLock proof automatically.
- Supports multiple destination addresses.
- An asset lock too small to cover the network fee is marked "Too small" and cannot be used; it says why, and the list says what to do instead when nothing on it is large enough.

### WAL-019: Transfer credits between Platform addresses [Implemented]
**Persona:** Priya, Jordan

As a user, I want to transfer credits between my Platform payment addresses so that I can redistribute Platform funds across addresses.

- Fee deduction strategy selection.
- Used in internal wallet operations.

### WAL-020: Withdraw from Platform address to Core [Implemented]
**Persona:** Priya, Jordan

As a user, I want to withdraw credits from a Platform address back to a Core address so that I can convert Platform credits to spendable Dash.

- Destination Core address input.
- Fee strategy configuration.

### WAL-021: Navigate wallet accounts via tabs [Implemented]
**Persona:** Alex, Priya

As a user, I want to see clear tabs for Dash Core, Platform, and Shielded so that I can switch between account views without searching through a dropdown.

- Tab bar replaces account category dropdown.
- Each tab shows its balance in the label.
- Empty accounts display "(empty)" indicator.
- Switching tabs is instant with no data reload.

### WAL-022: View system accounts in the Detailed view [Implemented]
**Persona:** Priya, Jordan

As a power user, I want a System tab that reveals all internal account categories (Identity Registration, CoinJoin, Provider keys, etc.) so that I can inspect low-level wallet structure without cluttering the default view.

- System tab appears only at the Power role (Detailed view) or above.
- Each system account category is shown as a collapsible section.
- Section headers display address count and balance.

### WAL-023: Collapsible transaction history [Implemented]
**Persona:** Alex, Priya

As a user, I want the transaction history to be collapsible so that I can focus on addresses or balances without scrolling past a long list of transactions.

- Transaction history section has a collapsible header.
- Collapsed by default to reduce visual clutter.
- Expand/collapse state persists within the session.

### WAL-024: Collapsible balance breakdown [Implemented]
**Persona:** Priya

As a power user, I want the balance breakdown and address table to be collapsible so that I can focus on the information I need at the moment.

- Address table section has a collapsible header.
- Asset locks section has a collapsible header.
- Sections are expanded by default for quick access.

### WAL-025: Restore a password-protected imported key after an update [Implemented]
**Persona:** Priya, Jordan

As a power user who imported a private key under an old per-key password, I want to restore that key after the storage update so that I do not lose access to the address.

- A banner on the wallets screen counts the imported keys still waiting to be restored and offers to restore them.
- A per-key dialog takes the old password, decrypts the preserved key, and re-saves it in the on-device secret vault (optionally under a new passphrase the user chooses).
- A wrong password fails with a calm, generic message and leaves the key restorable — the old data is never corrupted.
- After restore the key appears in the wallet list at the same address; a note explains that balance and sending for single-key wallets arrive in a future update.

### WAL-026: Unlock a passphrase-protected vault at startup [Implemented]
**Persona:** Alex, Priya, Jordan

As a user whose saved keys were sealed with a passphrase by an earlier version, I want the app to ask me for that passphrase at startup so that it opens normally instead of failing to launch.

- When the app cannot open its saved-keys vault because it was sealed with a passphrase, it shows a masked unlock prompt at startup instead of closing.
- Entering the correct passphrase opens the existing vault in place and the app continues to its normal screen; nothing is deleted, recreated, or re-encrypted.
- A wrong passphrase re-asks with a calm message and no hint; the vault is never altered, so a later correct passphrase still works.
- Entering a passphrase that is too long for this version keeps the startup prompt open and explains that the user can retry with a shorter passphrase or reopen the previous version to change it.
- Choosing to quit closes the app cleanly and leaves the vault untouched, so the user can try again next time.
- The headless command-line and automation paths never show a dialog; they report a calm, actionable message instead.

### WAL-027: Balance health check after syncing [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want the app to tell me when a wallet's totals don't add up after syncing so that I know about a display glitch and that my funds are still safe.

- When a sync finishes, the app checks every loaded wallet's overall Core and Platform balance against the amounts its account tabs add up to.
- If they disagree by more than a rounding amount, a single calm warning banner appears explaining that funds are safe, it's a known display issue, and a refresh or reopen usually resolves it.
- The banner is not repeated on every later sync while the same difference persists, and it clears on its own once the totals agree again.
- The check runs for all loaded wallets, not just the one currently on screen.

### WAL-028: Switch the active wallet from the top-nav pill on the Wallets tab [Implemented]
**Persona:** Priya, Jordan

As a multi-wallet user, I can switch the active wallet from the top-nav pill while on the Wallets tab, and arriving at the Wallets tab always shows the wallet I last selected on any surface, so the pill and the in-tab picker never disagree.

- The top-nav wallet pill is interactive on the Wallets tab (not a dead, informational pill), and picking a wallet from it switches the active wallet in place with no forced navigation.
- Arriving at the Wallets tab re-syncs to the wallet last chosen on any surface, replacing a stale cached selection, without clobbering a still-valid one.
- A single-key selection made in the tab survives navigation; a later explicit HD pick from the pill supersedes it — the two selection surfaces never show different wallets.
- With a single wallet the pill has nothing to switch to and stays effectively non-interactive.

### WAL-029: View and copy my shielded receive address [Implemented]
**Persona:** Jordan

As a developer, I want to view and copy my own shielded receive address so that I can give it to another party to receive a private transfer.

- The Shielded tab shows the wallet's shielded address (Orchard account 0) once the wallet's shielded keys are bound at unlock; until then it says the address appears after unlock.
- The address is copied to the clipboard by clicking either the address itself or the Copy button; the full address is copied even though the display is truncated.
- The address is published to the UI through a frame-safe snapshot written on the backend side after `ensure_shielded_bound`, sourced from the upstream key slot the shielded coordinator scans with — never re-derived in DET.
- Generating additional diversified addresses remains a gap: upstream `platform-wallet` exposes no per-diversifier-index accessor (only `shielded_default_address` / `shielded_default_addresses`), so a "+" control cannot be wired without either duplicating Orchard key derivation outside the coordinator seam or stranding funds in a ZIP-32 account the single-account spend path cannot spend from.

### WAL-030: Inspect shielded note details [Gap]
**Persona:** Jordan

As a developer, I want to see the individual notes in my shielded pool — their value, block height, and spent/unspent status — so that I can verify and diagnose my shielded balance.

- The Shielded tab lists each note with value, block height, and spent/unspent state, plus a synced-index and note-count summary.
- Currently a gap: the Shielded Notes section renders only a placeholder ("Note history is managed by the upstream platform-wallet coordinator and will be surfaced here in a future update") — no per-note table, status, or count is shown.

### WAL-031: Single-key wallet balance and UTXOs update automatically [Gap]
**Persona:** Priya, Jordan

As a user with an imported single-key wallet, I want its balance and UTXO list to update on their own as funds arrive and are spent, so that I can see my funds without hunting for a refresh control.

- The imported address is monitored automatically, the same way recovery-phrase wallet addresses are. No manual refresh action is offered.
- Currently blocked upstream: monitoring requires registering the imported address as a watch-only wallet, but `platform-wallet` exposes no seedless wallet-registration entry point (`register_wallet` is private; the public constructors all require a recovery-phrase seed). Unblocked by a public `register_watch_only_wallet`. Key data and receive still work.

### WAL-032: Finish a storage update without risking old wallet data [Implemented]
**Persona:** Alex, Priya, Jordan

As a user opening an older wallet installation, I want the app to update its storage safely so that I can keep using every wallet without risking my recovery copy.

- The desktop app asks for each password-protected wallet separately and never carries a typed password into another wallet's prompt.
- The user can skip a wallet; skipped wallets stay locked, and the rest of the storage update can finish.
- The previous database is read-only throughout the update, including unlock and skip paths.
- Standalone command-line and MCP use never wait for a window that is not present. Without a password they ask the user to open the desktop app once, then try again.
- An operator without the desktop app can supply the wallet password non-interactively (`app_storage_update`; det-cli `--password-stdin` or `--password-file`, never as a command-line argument or environment variable). The update then finishes for every wallet sharing that password, or fails at once without skipping any wallet.

### WAL-033: Wallets, addresses and identities survive an app upgrade [Gap]
**Persona:** Alex, Priya, Jordan

As a user updating from any earlier version I still have installed, I want every wallet, address and identity to be exactly as I left it after the update, so that I never have to re-import a recovery phrase or reload an identity to get my funds back.

- Updating from any released version keeps each wallet with its name, its derived addresses and its password protection: a wallet that needed a password still needs the same one, and a wallet that never had one never acquires one.
- Identities loaded before the update are still present afterwards, keeping their alias, their keys, their wallet link and their registered DPNS name, without a manual reload or refresh.
- The update completes on its own. A migration that cannot finish safely is a defect in the migration, not a situation the user is asked to repair by hand.
- Starting the updated app a second time changes nothing further, and a user whose data was already current keeps an untouched database rather than a needlessly rewritten one.
- Exception: wallet data from the `v1.0.0-weekly.20260901` and `v1.0.0-weekly.20260908` test builds must first be opened with `v1.0.0-weekly.20261117`, on every network whose data needs it, until each finishes syncing. The app says so at startup, before changing any data, and names that release with its download address and each network to open.
- Currently a gap: each migration mechanism is unit-tested on synthetic data, but no automated check upgrades a data directory a *released* build actually wrote and confirms the result. The design for closing it is `docs/ai-design/2026-09-10-migration-matrix/design.md`; related implemented behaviour is covered by WAL-032, IDN-016 and IDN-020.

### WAL-034: Control how long upgrade backups are kept [Implemented]
**Persona:** Alex, Priya, Jordan

As a user whose wallet data was copied before a storage upgrade, I want old upgrade backups to be deleted after a while so that copies of my wallet data do not stay on this device forever.

- Upgrade backups older than 90 days are deleted automatically by default, covering app, wallet, upstream pre-migration and legacy `data.db` backups.
- Settings → Upgrade Backups lets the user change the period (1 to 3650 days) or keep backups forever. Turning automatic deletion on lets the user choose the period before applying it, and any stricter setting asks for confirmation first, because it deletes backups immediately. A period outside the range is shown with an error and never saved.
- The setting is one policy for every backup in the data directory, whichever network is open; a saved change applies to every network's backups as soon as the wallet data has opened.
- The newest complete backup of each database is always kept, whatever its age, so the last recovery copy is never deleted automatically. A backup dated in the future because the system clock ran ahead is not treated as the newest until that date arrives. An empty or cut-off copy never counts as that backup; if no complete copy exists, the newest copy is kept anyway. A copy that cannot be read is never deleted automatically.
- With "keep forever", no published backup is deleted automatically. Opening the data removes only unfinished copies left by a crash and exact duplicates of a newer backup.
- Removing a wallet or an identity does not delete upgrade backups. Clearing a network's data deletes that network's wallet backups; backups of the shared app data stay under the retention setting.

### WAL-035: Restore missing wallets, imported keys and identity keys from the previous version [Implemented]
**Persona:** Alex, Priya, Jordan

As a user who updated from an earlier version and finds a wallet, imported key or identity key missing, I want one button that brings back what the previous version still has saved, so that I can sign again without re-importing everything by hand.

- Settings → Database Maintenance offers "Restore from Previous Version". It is disabled while it runs and can be used again at any time.
- Only wallets, imported keys and identity keys that are missing on this device for the active network are restored. Nothing already present is overwritten, deleted identities are not brought back, and the previous version's database is never changed.
- Mainnet data that v0.9.x saved under the older network name `dash` is found too. The storage update itself carries it across for users updating now; a user whose earlier update missed it uses this restore, because nothing is brought back automatically after an update has finished.
- Password-protected imported keys are not restored here yet: the summary counts them as not restored and points to the Wallets screen, which restores each one with its old password.
- The button's description warns that wallets and keys removed in this version may reappear if the previous version still has them.
- With several password-protected identities the user is asked once per identity; declining one skips only that identity and is counted in the summary as skipped, not as a failure.
- Password-protected wallets come back still protected and are unlocked the usual way. Restored wallets appear without restarting the app.
- A summary reports how many wallets, imported keys and identity keys were restored and how many saved records were damaged or could not be restored, and it says when no earlier data exists or nothing needed restoring.
- When signing fails because a wallet's secret is missing, the message names both ways to recover: import the wallet again from its recovery phrase on the same network, or use this restore.

---

## Send and Receive (SND)

### SND-001: Send Dash to an address [Implemented]
**Persona:** Alex, Priya

As a user, I want to send Dash to a recipient address so that I can make payments.

- Enter destination address and amount.
- Confirmation dialog before broadcast.

### SND-002: Send Dash from single-key wallet [Gap]
**Persona:** Priya, Jordan

As a user with an imported private key, I want to send Dash from that single-key wallet so that I can move funds to another address.

- Temporarily unavailable in this version: the Send control for a single-key wallet is disabled and the app states the limitation and the workaround in place ("You can still receive funds at this address. To send these funds, import them into a recovery-phrase wallet."). A send that reaches the backend is refused with a typed error carrying the same message.
- Currently blocked upstream, on the same gap as WAL-031: signing and raw-transaction broadcast are both already available, but coin selection needs the imported address's UTXOs, which cannot be discovered until the address can be registered as a watch-only wallet. Single-key wallet data is retained on disk and loads correctly; only the spend action is gated.

### SND-003: Receive Dash with QR code [Implemented]
**Persona:** Alex, Priya

As a user, I want to see a QR code for my receive address so that the sender can scan it instead of copying a long string.

- QR code displayed alongside the text address.
- Copy-to-clipboard button available.

### SND-004: Send to a DPNS username [Gap]
**Persona:** Alex

As an everyday user, I want to send Dash to someone by entering their DPNS username instead of a raw address so that I do not have to deal with long cryptographic strings.

- Username is resolved to a Dash address before sending.
- Confirmation shows both the username and resolved address.
- Error displayed if username is not found.

### SND-005: See fee estimate before confirming send [Implemented]
**Persona:** Alex, Priya

As a user, I want to see the estimated transaction fee and total amount to be deducted before confirming a send so that I know exactly what I am paying.

- Fee estimate shown inline above the Send button on the Send Dash screen (simple and advanced modes), before the send is dispatched; single-key wallets also show it in the confirmation dialog.
- Total deduction (amount + fee) displayed clearly.
- Single-key wallets: `estimate_fee()` with transaction size details (inputs, bytes).
- HD wallets: fee displayed before confirmation with Platform address handling.

### SND-006: Send to multiple recipients [Implemented]
**Persona:** Priya, Jordan

As a user with a single-key wallet, I want to send Dash to multiple recipients in one transaction so that I can distribute funds efficiently.

- Add/remove recipients in a list.
- Per-recipient address and amount.
- Single transaction broadcast.

### SND-007: Shield DASH from Core wallet [Implemented]
**Persona:** Jordan

As a developer, I want to shield DASH directly from my Core wallet so that I can fund my shielded pool without intermediate steps.

- Pay from Core and choose My wallets › Shielded, or open Shield from the Shielded tab. The funds go to the same wallet's private balance; someone else's private address can be paid only from a private balance (see SND-016). Your own address is also refused until the app knows it, and only the default private address counts as your own.
- System creates an asset lock, waits for proof, and shields the credits.
- The amount entered is the amount shielded: the fee the network takes is paid on top, shown before sending, and reserved by Max. When the wallet cannot cover that fee, the form says so instead of offering an amount.
- Progress banner shows multi-step operation status.
- On a network confirmed to run a Platform protocol older than 15, shielding is refused before any funds are locked, with a message to wait for the upgrade or choose another network.
- Available when Expert view or Developer view is selected (DET requires Platform protocol 15 or newer).

### SND-008: Top up identity from Send screen [Implemented]
**Persona:** Priya, Jordan

As a user, I want to top up an identity directly from the Send screen so that I do not have to navigate to the Identity screen to add credits.

- Select Core Wallet or Platform Addresses as source.
- Enter an identity ID (Base58) as destination.
- System uses appropriate backend task (asset lock for Core, direct for Platform).
- From a Core wallet, the amount field states the smallest amount that covers the network fee, Max never goes below it, and the form says so when no amount the wallet can send covers the fee.

### SND-009: Shield credits from Platform address [Implemented]
**Persona:** Jordan

As a developer, I want to shield credits from a Platform address into the shielded pool so that I can make private transactions.

- Select Platform Addresses as source and enter a shielded address as destination. Platform funds can only shield into your own private balance; sending to someone else's private address is refused with a message to choose Shielded Balance as the source (see SND-016). Your own address is also refused until the app knows it, and only your default private address counts as your own.
- System auto-selects the highest-balance Platform address.
- Available when Expert view or Developer view is selected (DET requires Platform protocol 15 or newer).

### SND-010: Withdraw from shielded pool to Core address [Implemented]
**Persona:** Jordan

As a developer, I want to withdraw from the shielded pool directly to a Core address so that I can convert shielded credits back to spendable DASH.

- Select Shielded Balance as source and enter a Core address as destination.
- Available when Expert view or Developer view is selected (DET requires Platform protocol 15 or newer).

### SND-011: Transfer identity credits to another identity [Implemented]
**Persona:** Priya, Jordan

As a user, I want to transfer credits from one of my identities to another identity using the Send screen.

- Select Identity as source from dropdown of loaded identities.
- Enter another identity ID as destination.
- Both identity balances update after the transfer.

### SND-012: Withdraw identity credits to Core address [Implemented]
**Persona:** Priya, Jordan

As a user, I want to withdraw identity credits to a Core address from the Send screen.

- Select Identity as source and enter a Core address as destination.
- Withdrawal is queued on Platform and settles after confirmation.

### SND-013: Transfer identity credits to Platform address [Implemented]
**Persona:** Priya, Jordan

As a user, I want to transfer identity credits to a Platform address from the Send screen.

- Select Identity as source and enter a Platform address (bech32m) as destination.
- Credits arrive at the Platform address.

### SND-014: Send maximum from a Core wallet [Implemented]
**Persona:** Alex, Priya

As a user, I want a "Max" button on a Core-to-Core send that fills in the largest amount I can actually send so that I can empty a wallet in one go without the transaction failing on fees.

- "Max" sets the amount to the largest payment the wallet's send build accepts now: it pools the transparent accounts a send draws on (BIP-44, BIP-32 and DashPay receiving funds, never CoinJoin), leaves out inputs another send is still using, and accounts for the network fee and the most inputs one transaction may carry. Nothing is offered until that amount has been checked.
- The fee reserved is shown next to the amount.
- When the balance is too low to cover the fee, "Max" produces no amount and a calm message explains why — never an error path.
- The send itself is checked by the same build, not by the displayed balance, so an amount Max offered is never refused because that display lags behind.

### SND-015: Unshield credits to a Platform address [Implemented]
**Persona:** Jordan

As a developer, I want to move credits out of the shielded pool to one of my Platform addresses so that I can use them for ordinary Platform operations.

- Select Shielded Balance as source and enter a Platform address as destination.
- Reachable from the Shielded tab's "Unshield" button, which opens the unified Send screen preset for this flow.
- The shielded balance decreases and the Platform address balance increases after the operation completes.
- Available when Expert view or Developer view is selected (DET requires Platform protocol 15 or newer).

### SND-016: Send privately within the shielded pool [Implemented]
**Persona:** Jordan

As a developer, I want to transfer credits privately from my shielded pool to another shielded address so that the transfer amount and parties are not exposed on Platform.

- Select Shielded Balance as source and enter a shielded address as destination.
- Reachable from the Shielded tab's "Send (Private)" button, which opens the unified Send screen preset for this flow.
- Spending is paused until the shielded balance is verified, and the button is disabled with a clear reason while verification is in progress.
- Available when Expert view or Developer view is selected (DET requires Platform protocol 15 or newer).

### SND-017: "Max" is verified against what the wallet can actually build [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want "Max" (and the amount check behind it) to reflect what my Core wallet can genuinely send when shielding DASH, funding a Platform address through the Simple builder-driven form, sending directly to an identity, or funding an identity from my wallet balance, so that the amount I'm offered — or type in myself — is not rejected for exceeding what the wallet can build.

- "Max" and amount validation both ask the wallet directly for its actual sendable ceiling, reserving the relevant operation's fee, instead of estimating from the on-screen balance — both derive from the same builder quote, including for an amount typed in by hand rather than produced by the Max button. When the wallet's spendable inputs change after a quote, Max steps back to "Checking the available amount…" and validation waits for a fresh quote rather than accepting a stale ceiling.
- While the check is running, the amount field shows "Checking the available amount…"; if it fails, "The available amount could not be checked." appears with a "Retry available amount check" button.
- Funding from a received deposit is capped by what actually arrived at that specific deposit address, never by unrelated funds elsewhere in the wallet — see SND-014 (Core-to-Core Max), which uses the send build's own quote and is not covered by this story.
- The Advanced manual-input Platform-address flow validates against the Core inputs selected by the user and is not covered by this builder-ceiling story.

### SND-018: A payment with an unverified outcome resolves itself [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want a payment whose confirmation could not be verified to tell me its real outcome on its own, so that I do not have to work out by hand whether my money moved.

- Covers sending DASH from a Core wallet, including sending to a DashPay contact. Identity registration, identity top-up, Platform-address funding, and the shielded flows keep the plain wait-and-check message — the transaction that funds them is sent inside the wallet stack, which reports no identifier to watch.
- Once the network takes the payment — an InstantSend lock, or a block containing it — the message is replaced with a confirmation naming that payment, so a user with several waiting can tell which one landed. The watch survives leaving the Send screen, and the confirmation stays on screen until dismissed rather than timing out, so a user who stepped away still finds the answer waiting.
- After eleven minutes without a confirmation, the message changes once to point at the wallet's transaction history and to warn that sending again could pay the same person twice. The watch continues, so a later confirmation still replaces it.
- Several payments can be waiting at once. One of them being answered — confirmed, or reaching the eleven-minute mark — leaves every other waiting payment's message exactly as it was, including the plain wait-and-check message shown for the flows that report no identifier to watch.
- The app never reports such a payment as failed: the network has no rejection signal, so an invalid payment and a slow one look the same.
- Watches do not survive restarting the app or switching networks — the transaction history shows the payment's real status directly in both cases. A payment sent before a network switch is not watched on the network switched to, even when its unverified outcome only arrives afterwards.
- While a payment is still unaccounted for, its message outlives other notifications crowding it out: only five show at once, and one pushed off the screen to make room comes back on its own. A message the user closes stays closed — what was lost is restored, what was dismissed is not.

### SND-019: Let the app choose which balance pays [Implemented]
**Persona:** Alex, Priya

As a user, I want the Send screen to pick which of my balances pays for a payment, and tell me what it picked, so that I can pay someone without knowing the difference between Core and Platform.

- The form has two sections, From and To. From is a wallet plus "Pay from": Auto, Core, Platform, Identity (when the wallet has identities), Shielded (when shielded sending is available) and Advanced (Expert view). Auto is the default.
- Auto pays from the same kind of balance as the recipient (Core address → Core, Platform address → Platform, private address → private balance), then falls back to Platform, then Core. It never spends identity credits, never unshields private funds for a non-private recipient, and never splits one payment across two balances.
- A line under Pay from says what Auto chose and how much that balance holds, and why when it fell back. The line updates as the recipient, amount or balances change. The confirmation repeats the chosen balance.
- When no single balance covers the amount and fee, the form says so and offers the largest amount one payment can send.
- Changing Pay from never clears the recipient. A choice that cannot reach the recipient is disabled or explained inline, never refused after pressing Send.
- Design: `docs/ai-design/2026-10-23-send-screen-redesign/`.

### SND-020: Move funds between my own wallets and balances [Implemented]
**Persona:** Alex, Priya

As a user, I want to send to one of my own wallets, balances or identities by picking it, so that I never have to copy my own address.

- To offers "Someone else" (address, username or identity ID) and "My wallets" (a wallet plus "Receive into": Auto, Core, Platform, Identity, Shielded).
- Receive into Core, Platform or Shielded uses an unused receiving address of the chosen wallet, shown on screen. Identity tops up the chosen identity.
- Auto under Receive into uses the same kind of balance as the sender. Within the same wallet it uses the other kind (Core ↔ Platform), and from an identity it always uses a Platform address. A line says where the funds will go.
- Auto can be on only one side. Choosing it on one side fixes the other side to what its Auto had chosen, and says so.
- The balance being paid from cannot also be chosen as the destination.

### SND-021: One Summary of what a send costs [Implemented]
**Persona:** Alex, Priya

As a user, I want a single summary of the route, fee and total before I press Send, so that I do not have to piece it together from several hints.

- One Summary card shows: which balance pays and to whom, the amount, the estimated fee, the total taken from the named balance, and what the recipient gets when the fee comes out of the amount.
- Route-specific notes (withdrawals take a while; moving to Platform first) appear at most once, in the Summary.
- The Send button always says "Send". A disabled Send has a line saying the next step needed.
- "Max" means "everything available" and stays that way until the amount is edited. With Auto, Max uses the balance that can send the most.
- A locked wallet does not hide the form; Send asks for the password, then shows the confirmation.

### SND-022: Choose exactly which addresses pay, or pay several recipients [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to pick the addresses a payment spends from, or pay several recipients at once, from the same Send form, so that I do not have to switch to a separate advanced screen.

- In Expert or Developer view, Pay from offers Advanced: a checklist of Core or Platform addresses with balances. Each ticked address can take its own amount; with none entered, the payment is spread over the ticked addresses.
- Ticked Platform addresses cannot pay into a private balance. The form says why and points to Auto or Platform, which can.
- When Platform is involved, a collapsed "Fee options" row in the Summary offers the same four fee strategies as today (deduct from first/last input, reduce first/last output), with the same default.
- "+ Add another recipient" under the recipient field turns it into address-and-amount rows. All recipients in one payment are the same kind.
- Replaces the separate "Advanced Options" form; everything it could do stays available.

---

## Asset Locks (ALK)

### ALK-001: Create an asset lock [Implemented]
**Persona:** Priya, Jordan

As a user, I want to create an asset lock so that I can fund an identity or top up Platform credits.

- Select amount and create asset lock.
- Dynamic fee calculation based on input count.

### ALK-002: View asset lock details [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to view the details of an existing asset lock so that I can verify its status and amounts.

- Shows transaction ID, amount, and status.

### ALK-003: Recover unused asset locks [Implemented]
**Persona:** Priya

As a power user, I want to recover funds from unused or stuck asset locks so that my Dash is not permanently locked.

- Search for unspent asset locks.
- Recovery flow returns funds to wallet.

### ALK-004: Quick-fund workflow [Gap]
**Persona:** Jordan

As a developer, I want a one-click "fund this identity with X credits" button so that I do not have to manually create an asset lock, wait for confirmation, and then fund the identity in separate steps.

- Single action handles UTXO selection, asset lock creation, proof wait, and identity funding.
- Progress indicator shows each stage.

---

## Identity Operations (IDN)

### IDN-001: Register a new identity [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to register a new identity on Dash Platform so that I can use Platform features like DPNS and DashPay.

- Fund-first wizard: choose a funding method — from your wallet (recommended, pre-selected by default when available), recover an unfinished funding, or use a Platform address — then create the identity.
- An amount too small to cover the network fee for the chosen number of keys is refused before any funds leave the wallet: the form states the smallest amount it accepts, and neither Max, the amount filled in after a deposit, nor the deposit request goes below it.
- An unfinished funding too small to cover that fee stays on the list but cannot be selected; it says why and what to do instead, and the list says so when nothing on it is large enough.
- Multi-stage confirmation flow.

### IDN-002: Load existing identity by ID [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to load an existing identity by its ID and owner private key so that I can manage an identity created elsewhere.

- Enter identity ID and private key.
- A node confirmed by the synced active-network masternode list cannot be imported as a personal identity. Power users can open Masternodes with its ID and detected type prefilled; other users receive instructions to enable Expert view in Settings. Unavailable or uncertain membership does not prevent personal imports.
- Identity details are fetched and displayed.
- Reachable from the Identities page at any time, including when identities are already loaded: the top-bar "Add" menu and the "Add a new identity" card both offer "Load an existing identity".

### IDN-003: Load evonode/masternode identity [Superseded by MN-001]
**Persona:** Priya

As a masternode operator, I want to load my evonode identity via protx hash so that I can manage it through the GUI.

- Loading now happens on the dedicated [Masternodes tab](#masternodes-mn) (see MN-001); the generic "Load Existing Identity" screen's Identity Type selector offers User only, so this story's original path — loading a Masternode/Evonode from that generic screen — no longer exists.

### IDN-004: Top up identity credits [Implemented]
**Persona:** Priya, Jordan

As a user, I want to add credits to my identity so that I can continue performing Platform operations.

- Top up from wallet or Platform addresses.
- Amount selection with credit cost display.
- An amount too small to cover the network fee is refused before any funds leave the wallet: the form states the smallest amount it accepts, and neither Max nor the amount filled in after a deposit goes below it.
- An unfinished funding too small to cover the network fee stays on the list but cannot be selected; it says why and what to do instead, and the list says so when nothing on it is large enough.
- Any loaded wallet can pay, including for an identity another wallet owns; only the paying wallet's funds move and its own identity records are left untouched.
- A saved funding transaction pays only the identity it was prepared for, and a saved one that cannot is refused before the password prompt. For an identity of another wallet, funding saved by an interrupted top-up (it records that identity) can be resumed; one that records no identity (recovered from the chain, or saved by an older version) cannot be used, and paying for another wallet's identity then uses the wallet balance. Funding saved for another identity, wallet slot or purpose is not offered.
- A saved funding transaction that can be refused from the wallet's own records is refused before the password prompt; the prompt itself comes from the signing session after the Add Funds form's initial unlock, so the unlock can come first. What a failed top-up says depends on what it left behind: when its funding transaction is retained (it can still be resumed), the message says the funds are saved and not to pay again; when the outcome is unknown, it allows another attempt only after the user has checked the balance; an ordinary rejection that released the funding says so and the top-up can be started again.
- While a retained funding transaction that records the identity exists in any loaded wallet, the app refuses a new top-up of that identity from a wallet balance, for an identity of the paying wallet itself as well as another wallet's, from any screen or tool and after a restart, and refuses a second top-up of the same identity while one is in progress. The funding transaction used up, or recovered as used, does not count. The Add Funds form then switches to the wallet that holds the saved funding, offers only saved funding (no wallet balance, Platform address or new deposit) until that wallet's own list shows nothing left to finish, and chooses the funding the failure named once it is ready to use. When the paying wallet is the identity's own and its first attempt fails, only the form guard applies to the failure itself, for as long as the form stays open.
- While the funds are on their way, a progress dialog blocks the app and the funding form is replaced by a short notice, so the top-up cannot be changed or sent twice and no balance warning appears for funds already in transit. A top-up that runs long can continue in the background; a banner follows it, also across a network switch, and confirms with the identity's name and ID when the funds arrive.
- A top-up stays in progress until its own result arrives, even when the screen that sent it is closed or the network is switched: every Add Funds screen for that identity shows the notice until then. Only the Add Funds screen that sent the top-up shows its result; another screen in view keeps its own state.

### IDN-005: Withdraw credits to Core address [Implemented]
**Persona:** Priya, Jordan

As a user, I want to withdraw Platform credits back to a Core Dash address so that I can convert credits to spendable Dash.

- Enter destination address and withdrawal amount.
- Withdrawal appears in the queue.

### IDN-006: Transfer credits between identities [Implemented]
**Persona:** Priya, Jordan

As a user, I want to transfer credits from one identity to another so that I can redistribute Platform funds.

- Select source and destination identities.
- Enter transfer amount.

### IDN-018: Start an identity payment without choosing a contact first [Gap]
**Persona:** Alex

As an everyday user, I want to start a payment from my identity before choosing a recipient so that I can send Dash without first opening a contact.

- The Identity Home screen offers the recipient-less Send payment sheet specified in design-spec §B.2 and §B.7.
- The payment sheet lets the user choose a contact, username, or supported address.
- The existing transfer screen does not satisfy this story because it only moves funds to another identity or a Platform address.

### IDN-019: Receive Dash directly into an identity [Gap]
**Persona:** Alex

As an everyday user, I want to open a Receive view for my identity so that another person can scan a QR code or use an address to pay me.

- Design-spec §B.2 and tooltip catalog §D #72–76 specify an identity Receive view that shares a username and a one-time Dash address or QR code.
- An identity cannot receive Dash directly and has no receiving address, so this flow is not buildable as specified.
- Funding must start from a wallet: Dash arrives in the wallet first, then the user adds those funds to the identity.

### IDN-007: Add key to identity [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to add a new key to my identity so that I can authorize additional operations or devices.

- Select key type and purpose.
- “Create from wallet” is selected by default when the identity was loaded from a wallet on this device; choose a wallet key slot instead of entering a private key.
- The slot matching the new key's number is selected automatically, so other wallet apps can restore the key; the lowest unused slot is used only when that one is taken. Used slots, including disabled keys and HASH160 equivalents, cannot be selected and say why.
- Keys created from the wallet (secp256k1 and HASH160) retain their wallet path for signing and recovery-phrase restore. Slots stay within the recovery search range.
- Identities without a wallet path on this device open on manual entry, with an explanation. Turn off “Create from wallet” to enter or randomly generate a private key; other key types use this manual option.
- For a password-protected identity, the screen states that a key created from the wallet is protected by the wallet, not by the identity's password.
- Key is added via state transition. The key is checked against the wallet's recovery phrase, and stale or reused slots are rejected, before submission; after a rejection the identity is updated from the network and another free slot is selected.

### IDN-008: View identity keys and details [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to view all keys associated with my identity so that I can audit access and verify key configuration.

- The list is reachable from the identity's own Settings tab, under the Advanced section, without changing the interface mode and without starting a payment.
- Every key on the identity gets a row, and every row opens that key's own page — whether or not this device holds the key's private half. A key the device is missing is exactly the one a user comes here about, so it is never hidden or unopenable.
- Each row names the key by its role in words that suit the identity — a user identity's keys in plain language, a masternode's in its registration terms — and says whether the key is saved on this device, in words rather than by colour alone. A key the network has retired says so in its name.
- The on-chain specifics — key id, Platform purpose, security level, key type, read-only — are Expert-view detail, on both the list and the key's own page. The Everyday view gets the role and the held state, which is what it can act on.
- A key's own page shows its public key, hash and address, and offers to view the private half, sign a message with it, or add and remove it.
- A key saved on this device that is on none of the identity's key lists — a saved key whose publication never happened — is listed in its own section below the published keys, so its saved private half can still be opened and removed. The section appears only when such a key exists.
- The offer to restore keys an upgrade left behind also appears here; its criteria are IDN-020's.

### IDN-013: Password-protect an identity's signing keys [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to add a password to an identity's signing keys so that they cannot be used to sign on this device without that password.

- Applies only to identities with vault-stored keys (standalone-imported identities). HD-wallet-backed identity keys are derived on demand from that wallet's own seed and are already covered by the wallet's own password; the "Key Protection" section is hidden entirely for such identities since there is no separate vault key to protect.
- Identity keys default to keyless: they sign automatically and headless/MCP signing keeps working — this is unchanged for any identity the user does not opt in.
- From the Key Info screen, a collapsible "Key Protection" section (closed by default) shows whether this identity's keys are protected and offers "Add password protection…" or "Remove password protection…".
- Opting in shows a danger warning (a forgotten password makes the keys unrecoverable for standalone-imported identities; automatic tools can no longer sign this identity), then asks for a new password, a confirmation, and an optional plain-text hint.
- Once protected, every signing operation for that identity asks for the password just-in-time, with an optional "keep unlocked until I close the app". A wrong password re-asks with no oracle.
- Headless / MCP signing of a protected identity fails with a calm, actionable message telling the user to unlock it in the app or remove the protection — no environment-variable or flag password fallback exists.
- Opting out asks for the current password and reverts the keys to keyless; signing is prompt-free again, including headless.
- The password must be at least 8 characters. The app refuses one that is too long for secure storage before sealing the keys and asks the user to choose a shorter identity password.
- A password accepted by the current secure storage continues to open protected keys at the storage limit. If an older version sealed keys with a longer password, this version gives recovery guidance instead of presenting a generic storage failure.
- One password protects all of the identity's keys; it is separate from any wallet password (per-secret isolation). The encryption reuses the shipped Tier-2 seam (Argon2id + XChaCha20-Poly1305) — no new crypto, no plaintext written to disk.

### IDN-009: Refresh identity state [Implemented]
**Persona:** Priya, Jordan

As a user, I want to refresh my identity data from the network so that I see the latest credit balance and key state.

- Manual refresh button.
- Updated data reflected immediately.

### IDN-010: Search identity by DPNS name [Implemented]
**Persona:** Alex, Priya

As a user, I want to find an identity by searching for its DPNS username so that I do not need to know the raw identity ID.

- Enter username and retrieve associated identity.

### IDN-011: Bulk identity creation [Gap]
**Persona:** Jordan

As a developer, I want to create multiple identities in one operation so that I can set up test scenarios without repeating the same workflow N times.

- Specify count of identities to create.
- Each is funded and registered automatically.
- Progress shown per identity.

### IDN-012: Register identity from Platform addresses [Implemented]
**Persona:** Priya, Jordan

As a user, I want to register a new identity using Platform address credits so that I can fund identities without creating a separate asset lock.

- Alternative funding method in identity registration wizard.
- Uses existing Platform address balance.

### IDN-017: Top up identity from Platform addresses [Implemented]
**Persona:** Priya, Jordan

As a user, I want to top up identity credits from a Platform address so that I can fund identities from my Platform balance.

- Available as funding method in top-up screen.
- Uses Platform address credits directly.

### IDN-014: Fund identity by receiving a deposit to a shown QR/address [Implemented]
**Persona:** Priya, Jordan

As an everyday user, I can fund a new identity or a top-up by receiving a Dash deposit to an address the tool shows me as a QR code, so I can pay from any wallet or exchange without first moving funds into this tool.

- Choosing "Receive a new deposit" shows a scannable deposit address (QR + copyable text) and the minimum amount to send.
- Once enough arrives the amount field pre-fills (capped at the received balance, fee reserved) and I confirm to create/top-up.
- I can switch funding methods at any time from the waiting and received sub-steps — the flow is never a dead end.
- A build/broadcast failure leaves my deposit safe in the wallet, reusable via the existing wallet-balance and recover-unfinished-funding methods.

**Note:** The deposit lands in the wallet balance and then funds through the existing `FundWithWallet` → `AssetLockFunding::FromWalletBalance` path — no external funding-outpoint API is required. This restores the removed scan-to-fund capability using the address the tool derives from the SPV-watched receive pool.

### IDN-015: Automatic identity discovery after sync [Implemented]
**Persona:** Alex, Priya

As a user, I want my wallet's identities to be found and loaded automatically once the app finishes connecting, so that I do not have to open the "Load Identity → By Wallet" screen and search manually.

- After the network is ready, every unlocked wallet is searched automatically once per session.
- A wallet import waits for its own network to finish connecting and keeps the chosen identity search depth, even if another network becomes ready first.
- The search uses a rolling five-index lookahead, going deeper each time an identity is found, so identities at non-contiguous indices are discovered.
- Already-loaded identities are refreshed with new keys and DPNS names.
- Locked, password-protected wallets are skipped without prompting; they are searched after the user unlocks them.
- While a wallet with no listed identity is locked, the Identities hub says so in a short hint and offers to unlock it; the hint disappears once no such wallet is locked.

### IDN-016: Identities and their keys preserved across an app upgrade [Implemented]
**Persona:** Alex, Priya

As a user, I want the identities I loaded before an upgrade — and the keys they hold, such as a masternode's owner and voting keys — to still be there after updating, so that I can keep signing and voting without re-importing anything.

- Identities stored before the upgrade are imported from the previous version's storage on the first launch afterward, keeping each identity's keys, alias, and wallet link. Progress is shown as its own step.
- An identity that cannot be read is reported in a banner naming the recovery action (load it again), rather than dropped silently. The previous version's data is never deleted, so a later build can still import it.
- A single unreadable identity costs only itself: the readable identities in the same batch still import, and the wallet migration that restores access to funds is not blocked by it.
- The report of unreadable identities returns on every launch until it is explicitly acknowledged, so a user who stepped away cannot lose the only notice that some of their keys were not carried over.
- When identities and records of earlier balance top-ups are both unreadable on the same launch, one banner names both remedies, and acknowledging it retires both reports — neither report can bury the other. Scheduled votes are not part of this import; DPN-009 covers them.
- An identity the user deletes after the upgrade stays deleted. The import runs once, so a later launch never restores a removed identity, its alias, or its keys.

### IDN-020: Restore keys an upgrade left behind, without re-entering them [Implemented]
**Persona:** Alex, Priya

As a user whose identity was already in the app before the upgrade — a masternode loaded from its ProTxHash, or an identity holding only some of its keys — I want to bring across the keys that stayed behind in the previous version's data, so that I do not have to re-enter private keys I no longer have on hand.

- The offer appears on the identity's own page — the node detail page, the identity's keys list, and the Key Info screen — only when the previous version's data actually holds keys this identity does not, and it disappears once there is nothing left to restore.
- The keys list is reachable without changing the interface mode and without starting a payment: an identity's keys are listed under Settings, and every key opens its own page whether or not this device holds that key. Keys that are missing are exactly the ones a user comes here about, so a key the device does not hold is never hidden or unopenable.
- The offer sits above the key list, so a user whose keys are missing finds it without opening a key first.
- Each key is named by its role and says whether it is saved on this device, in words rather than by colour alone. The role words match the identity: a user identity's keys are named in plain language, not in masternode registration terms, and the restore offer above the list uses the same words as the list itself.
- Leaving a key returns to the keys list with both the keys and the restore offer up to date, so a restore made from a key's page is never offered a second time.
- The restore offer lists each key by its role, and that list is exactly what gets restored. Nothing is restored without pressing Restore, and nothing happens automatically at launch or during the upgrade.
- Keys already saved for the identity are never replaced or removed — only missing ones are added. An identity the user deleted is never brought back.
- On a password-protected identity the identity password is asked for first; cancelling, or getting it wrong, leaves everything exactly as it was.
- An owner or payout key that is genuinely missing comes back this way. A voting key held on a separate voting identity does not, unless the identity's own record already links to that voting identity: otherwise nothing but the previous version's data says the node still uses that key, so it is listed as one that cannot be brought back and entering it by hand stays the remedy. Checking such a key against the chain, which would let it be restored safely, is tracked as issue #942.
- A key saved in a format this version cannot read, one that no longer matches a key the identity uses, or one that comes from a wallet that is not on this device (import that wallet again, then restore again) is listed with its own explanation rather than dropped silently — and never restored, so a key that could not sign can never make the app report a role as held.
- The previous version's data is never modified, so restoring can be repeated safely; repeating it reports that there was nothing left to restore and changes nothing.
- Restoring keeps the app usable while it waits for the identity password: other identities can still be removed, and anything else saved for this identity while the password prompt is open survives the restore.

### IDN-021: Unload an identity from this device [Implemented]
**Persona:** Alex, Priya

As a user, I want to remove an identity from this device from the identity's own Settings tab, so that I can clear out an identity I no longer use without hunting for a separate screen.

- The identity's Settings tab has an "Unload this identity from this device" action in its Danger zone, and it is usable rather than announced as a coming feature.
- The confirmation names the identity it is about to unload and states plainly that this permanently deletes that identity's private keys stored on this device, and that using it here again needs the user's own backup — the identity record itself stays on Dash Platform, but "stays on Platform" is not "keys survive".
- While the confirmation is open the controls behind it, including the identity switcher, cannot be used, so the answer is always given for the identity the confirmation names.
- Confirming removes the identity, its saved keys, its top-up history, its scheduled DPNS votes, its DashPay contact overlays, and its token-list preferences from this device.
- Interrupted removal retains a durable cleanup record until its keys and owner-scoped local data are cleared; startup retries do not require loading the identity again and never clear another identity's data.
- The removal applies to the identity that was on screen when the action was chosen, even if the selected identity changes while the confirmation is open.
- Choosing "Keep", or dismissing the confirmation, changes nothing.
- While a storage update is running the removal is refused with an explanation and can be retried once it finishes.
- Once the identity is gone, where the app lands depends on what is left: with no identities remaining it shows first-run onboarding, with exactly one it opens that identity, and with two or more it shows the identity picker so the user chooses which one to continue with rather than being dropped onto an arbitrary one.
- The outcome is reported: a plain success, a success noting a voter identity tied to it stayed behind, or — when the identity is delisted but a later step of the removal did not finish — a success noting its private keys may still be on this device, that the app will keep trying to clear them automatically, and that until then the device should be treated as still holding them. The report claims no more than that: not that keys are definitely present (the unfinished step may have had no keys to clear), and not that any particular launch clears them (the automatic attempt can return without doing anything, or can fail again). It names no launch at all, because this message does not survive a restart and the launch it named might make no attempt. Keys that were deleted are reported as deleted, whatever internal bookkeeping failed afterwards.
- A removal that cannot be completed at all leaves the identity's private keys intact, so a retry still has everything it needs; no identity is ever left listed without its keys, and no identity is ever reported as still removable once it is already gone from every list.
- The unload sticks. The wallet that derives the identity stays loaded, and the app re-derives and looks up that wallet's identities on its own — at start-up, after a wallet is unlocked, and when a wallet is imported — but none of those automatic passes put back an identity the user unloaded, whether the pass starts before, during, or after the removal. The same holds for the developer-only devnet "clear all identities" sweep.
- Adding a key to an identity that is unloaded while the key is being registered on the network does not leave that key's private half on this device. The key exists on Dash Platform and the app says so plainly, naming what to do — load the identity again, then add the key again — rather than reporting a save that did not happen.
- Loading the identity again ends the exclusion, so later automatic passes keep its public record up to date. Loading does not restore private keys deleted by the unload: using the identity for signed actions again requires the user's own backup, either an unlocked wallet that can derive a matching key or a key the user imports. Loading does not bring back DPNS votes reviewed before the unload either, including votes that were still being checked when the identity was unloaded: they end as cancelled and are sent only if the user reviews them again.

---

### IDN-022: Add a key with a spending limit or an expiry [Implemented]
**Persona:** Priya, Jordan

As a user handing a key to an app or a helper, I want to budget the credits that key can charge to my identity and set when it stops working, so that a leaked or forgotten key can do limited damage.

- The budget covers credits charged to the identity, not the value of tokens the key can act on. The final processing fee can exceed the remaining budget.
- The Add Key screen offers "Spending Limit" and "Expires After (days)" for authentication keys below the master level.
- Authentication keys below MASTER can be limited to one contract or document type, together with a spending limit and expiry.
- Spending limits and expiry are available before the network version is verified, like other features supported by the app's minimum Platform version.
- A zero limit, zero days, or an expiry too far in the future is refused before anything is sent.
- The Key Info screen shows the limit with how much is left of it, and the expiry date; an expired or used-up key is marked.
- If the remaining budget cannot be read, the budget row asks the user to refresh; the passive read does not raise a global error banner.

### IDN-023: Raise a key's spending limit or extend its expiry [Implemented]
**Persona:** Priya, Jordan

As a user whose limited key is running out, I want to add to its spending limit or extend its expiry so that I can keep using it without adding a new key.

- The Key Info screen of a limited key offers "Raise Limits" with an amount to add and a number of days to extend by.
- An expiry is extended from its current date, or from today when the key has already expired.
- An expired key cannot be topped up on its own; the screen also asks to extend its expiry.
- Before anything is sent, a confirmation shows the resulting total spending limit and expiry and the key that signs the change; exactly that is sent.
- If the preflight read detects changed limits or an unusable reviewed signer, nothing is sent and the screen asks for a new review. The app never substitutes another amount or signer; a reviewed signer that remains eligible is kept.
- Another device can change the key after preflight. The network then decides whether to accept the reviewed raise and can charge a fee even if it refuses it.
- The change is signed by the identity's master key, or a critical key that has no limits and is not limited to a contract; without either on this device, the screen says which key to import.
- After the change, the screen shows the key as the network stores it and its new remaining limit.

### IDN-024: Signing avoids keys that cannot sign [Implemented]
**Persona:** Alex, Priya

As a user, I want the app to sign with a key that can actually sign the action, so that my actions are not refused because of an expired, used-up or out-of-scope key.

- On supported Platform networks (protocol 15 and newer), automatic key choice skips disabled and expired keys, keys limited to other contracts or document types, and keys bound to a contract group.
- Only keys this device holds the private key of are chosen; among those, one without limits is preferred over a limited one.
- Creating or updating a contract (including registering a token contract) requires a key without a spending limit or future expiry in both automatic and manual selection (DET requires protocol 15, where the network refuses limited keys for contracts). The runtime still accepts such a key on a network verified at protocol 14, which DET no longer supports. When the identity has no such key, the form says to add one instead of waiting. Open forms follow newly verified network rules; the backend confirms them again before signing and sending.
- Signing eligibility never hides imported identities, keys, contracts, documents, token prices or configuration. Disabled voting keys remain importable for history and key management but cannot cast votes.
- For other actions where the user picks the key, limited and expired keys stay selectable, the key list marks them, and the key chooser shows a warning explaining the limit. Keys bound to another contract or document type are not offered.

### IDN-025: Check wallet identity search readiness before unlocking [Implemented]
**Persona:** Alex, Priya

As a user, I want to know whether my wallet's identities can be searched before entering its password, so that I do not unlock it only to be told to wait.

- In Load Existing Identity → From my wallet, a disconnected or still-syncing network shows guidance to connect and wait before offering wallet unlock or search.
- When the network becomes ready, the guidance disappears and the locked wallet can be unlocked without reopening the form.
- Both the default search and the advanced specific-index search still check readiness when submitted.

## DPNS (DPN)

### DPN-001: Register a username [Implemented]
**Persona:** Alex, Priya

As a user, I want to register a username for one of my identities so that others can send me Dash using a name instead of an address.

- Started from the identity (Profile ▸ Usernames ▸ Get another username, Home checklist, or header). No identity picker; the signing key is chosen automatically, and Power users can change it under Advanced.
- When the identity cannot register from this device, the disabled button says why and what helps: add a key when the identity has no suitable key; restore keys in place when an earlier version of the app saved the key; use Restore from Previous Version in Settings when the app was updated but nothing is offered in place; otherwise enter the key under the identity's keys. When the key comes from a wallet that is not on this device, the button is disabled and says to import that wallet again; a wallet that is on this device but locked does not disable it.
- Availability is checked live before paying: available · needs a community vote · others already asked (joinable until a shown time) · vote already full · taken · locked for good · request window closed · already requested by this identity · can't check. Only "available", "needs a community vote" and "others already asked" allow continuing. Contested and locked names are never reported as available. A vote holding the most requests the network accepts is reported as full, and registering into it is refused before anything is paid.
- Names that need a vote show a consent step: other people can ask during the join window (7 days on Mainnet, 45 minutes on Testnet), the vote lasts 14 days (90 minutes on Testnet) even without a rival, the community vote fee is never returned, and a lock vote means no one gets the name. The fee shown is the fund to join that vote now, read from the network: 0.1 DASH, doubling once the vote holds 250 requests and again for every 50 more.
- The confirm step shows the registration fee, the community vote fee, the total, and the identity balance it is paid from. Where the DPNS contract picks the first request for a name, the balance must also hold the network's small name-admission reserve (0.001 DASH) on top of the fees; a balance without it is turned away before anything is paid. A low balance offers Top up and returns with the name kept. Availability and the community vote fee are re-checked on Pay; a fee that changed since it was approved is refused as changed terms.
- Changing the name, identity, network or fees invalidates the payment review and vote consent. The backend rejects an unapproved community vote fee before spending funds.
- The registration fee shown is the balance the network needs for both registration steps, which is above what it then charges. An identity that holds less than the total cannot pay and is refused before anything is sent, so the first step is never paid for a registration the second step would turn down.
- While registration runs, a full-window blocking progress overlay prevents a duplicate submission.
- Completion distinguishes a username registered for immediate use from a request submitted for a community vote.
- If the app cannot confirm whether a paid request went through, it says so, asks me not to pay again until I have checked the Usernames list, and does not put the Pay step back with the same review.

### DPN-002: View my usernames [Implemented]
**Persona:** Alex, Priya

As a user, I want to see each identity's usernames and their state so that I know which names I have and which are still being decided.

- Profile ▸ Usernames lists the main name, other active names, every pending request (also when the identity already owns a name), and outcomes from the last 30 days (went to someone else, locked for good, no one got it).
- Saved requests refresh before the wider contest search. After the estimated deadline, Home, the identity badge, and the status page show “Awaiting result” until the network confirms an outcome; elapsed time alone never awards or rejects a name.
- Refreshing preserves concurrent requests, main-name choices, and seen outcomes. A failed storage read keeps the last complete snapshot available for later updates.
- Won usernames keep retrying failed fetches and local writes after a restart until the identity records the owned name.
- A won username that the identity recorded and that later leaves the identity (for example after a transfer) is no longer listed as one of its usernames.
- Row actions: Copy username, Show QR code, Show as main. Usernames can't be deleted, so no delete action is offered.
- The identity switcher and "See all identities" show each identity's usernames. There is no separate cross-identity usernames table.

### DPN-003: See name contests my nodes can vote on [Implemented]
**Persona:** Priya

As a masternode operator, I want to see the name contests that need a decision from my nodes so that I can vote before they end.

- Masternodes ▸ Votes (first segment) lists contests under To decide, sorted by time left. Contests where only some of my nodes voted stay in To decide. Contests none of my nodes can vote on are grouped separately, with the reason.
- Each card shows a weighted tally (evonodes count as 4), the deadline with network-correct durations, and how my nodes currently voted.
- Contest refresh remains available if saved voting progress cannot be recovered.
- Tools no longer has a DPNS entry.

### DPN-004: View past name contests [Implemented]
**Persona:** Priya

As a power user, I want to review past contests so that I can see outcomes and how my nodes voted.

- Votes ▸ History lists finished contests with the outcome in words (went to a named requester with a copyable identifier, or locked for good), and a final “details” column with a link that opens the contest in Platform Explorer for the active Mainnet or Testnet network.

### DPN-005: Vote on contested names [Implemented]
**Persona:** Priya

As a masternode operator, I want to make one decision per contest and have all my chosen nodes cast it so that voting with many nodes takes seconds.

- One choice per card (Vote for a requester, Lock name, Abstain) applies to every node in the remembered node set. The choices are listed one per row as a pick-one list. Cast opens one confirm step for all decisions.
- Cast and Clear stay under the list of contests at all times. While they cannot be used they are greyed out, and hovering one says why: no decision is picked yet, no loaded node can vote, the nodes I vote with include none that can vote, votes are still being submitted, or the nodes already hold the picked choices.
- Each node votes in its own transaction (Platform has no batching). The confirm shows decisions × nodes = transactions, warns once when votes change earlier choices, and lists skipped nodes with reasons (already voted this way, no changes left, vote state unavailable, not in the masternode list).
- A node may vote five times per contest: the initial vote plus four changes. Changes left are shown per node, counted on this device, or marked unknown when the node voted outside Dash Evo Tool. Nodes with none left are skipped.
- Choosing the current choice submits nothing. The node's proved current choice is shown before casting.
- An uncertain vote stays locked after the estimated deadline until authoritative network evidence resolves it; the local clock cannot establish that the vote failed.
- Unavailable voting information leaves the affected nodes out and offers Refresh voting. Other nodes can still vote.
- If a first vote becomes a change during preflight, the confirm reopens with the change warning.

### DPN-006: Schedule votes [Implemented]
**Persona:** Priya

As a masternode operator, I want to schedule votes so that they are cast before the deadline without my watching.

- Timing: Now, When voting is about to end (default 6 hours before the end on Mainnet, 10 minutes on Testnet), or At a specific time. A specific time is entered in your local time zone, and the label shows how far that zone is from UTC. It starts an hour after the confirm step opens, or halfway to the earliest deadline under review when that is sooner, and a time you typed stays until the confirm step closes. The absolute time is shown in your local time zone next to the relative label.
- Votes ▸ Scheduled groups rows by decision with an expandable node list. Edit changes the choice or time before execution starts. Remove is permanent. Times at or after the deadline are rejected.
- Scheduled and immediate votes share the same target locks and result states. An ambiguous result is never rebroadcast automatically.
- Missed votes (more than 120 seconds past due) explain why and offer Cast now, Edit, and Remove.
- Completed scheduled and mixed batches retain the latest 256 operations per network, without discarding unresolved votes or bringing removed schedules back.

### DPN-007: Vote with many nodes and contests at once [Implemented]
**Persona:** Priya

As a masternode operator, I want to choose which nodes vote and decide many contests quickly so that I do not repeat work per node or per contest.

- A node-set selector (All my nodes, Evonodes only, Masternodes only, Custom) shows node count and total weight, is saved per network, and lists nodes that can't vote with the reason.
- Keyboard: J/K move between cards, 1–9 vote for a requester, L lock, A abstain, 0 clear, Enter opens the cast confirmation. Shortcuts act only in the contest list.
- A name is picked by giving it a decision; there is no separate selection. The decided names are what Cast submits and what Clear clears.
- Adjust nodes in the confirm step shows every node × contest target (current → new choice, timing, changes left) and allows per-node timing or Don't use this node.
- A vote for a requester shows their name and a shortened identity ID, or the ID alone when the name is unavailable, so similar names remain distinguishable.
- Switching networks clears drafts and open dialogs.
- A successful mixed batch reports cast and scheduled counts.
- A node loaded after decisions were staged is left out of them in the confirm step until the operator includes it under Adjust nodes; decisions staged after the earlier ones were cast or cleared use it.
- Decisions staged or changed while a batch is submitting remain in the tray when that batch finishes. Another batch can be submitted after the pending submission returns.

### DPN-008: Recognise an identity by its profile name [Implemented]
**Persona:** Alex, Priya

As a user, I want my identity's Display name to identify it throughout the app so that I recognise it consistently.

- Change Display name in the identity profile.
- Lists and navigation use Display name, then the main username (DPN-018), then a shortened identity ID.
- Profile → Usernames lists registered names without assigning local identity aliases.

### DPN-009: Notice schedules that need a fresh decision after an upgrade [Implemented]
**Persona:** Priya

As a masternode operator, I want to be told when an upgrade cannot carry over my scheduled votes so that I can cast or schedule them again.

- Startup checks for unexecuted schedules in the previous SQLite storage on the selected network.
- A dismissible notice says the old schedules were not carried over and directs me to Masternodes → Votes to schedule the ones I still want. It does not list them.
- The notice returns on each launch until one contest duration after it first appeared (14 days on Mainnet, 90 minutes on Testnet), when no contest an old schedule could refer to can still be open.
- Old schedules are neither imported, listed, nor executed automatically; their source records remain untouched.
- Executed schedules and votes already represented in the voting journal do not raise the notice.
- New schedules use only the voting journal, including editing, cancellation, execution and recovery.

### DPN-010: See a pending username request [Implemented]
**Persona:** Alex

As a user who has requested a username that is not yet awarded, I want to see that the request is pending so that I am not told to pick a username I have already chosen.

- When the identity has no active name, the header subtitle shows `@name` with the request's status: `Open for other requests` while others can still join, `Waiting for vote` after that, `Awaiting result` once the estimated end has passed. The Home card and Profile row show every pending request.
- The onboarding checklist counts a submitted request as completing "Pick a username" while stating that Dash masternodes are voting.
- The status refreshes on its own: on hub arrival when older than 5 minutes, and every 15 minutes (2 minutes on Testnet) while a request is pending. It doesn't depend on visiting a voting screen.

### DPN-011: Recover an ambiguous vote result [Implemented]
**Persona:** Priya

As a masternode operator, I want DET to keep checking a submitted vote whose result was temporarily unavailable so that I do not spend a vote change by submitting the same vote again.

- The exact network, node, and contest remain locked while the result is unconfirmed.
- Navigation and restart preserve the operation and its target-level progress.
- If saved voting progress cannot be read, show a persistent incomplete-history notice with a retry action, preserve cached progress, and keep unknown vote locks protected.
- DET reconciles against proved current vote state without rebroadcasting. The progress drawer and Needs-attention row offer Check again, never Submit again.
- A confirmed match updates the current vote and releases the target lock.

### DPN-012: Follow my username request to a result [Implemented]
**Persona:** Alex

As a user waiting for a community vote, I want to see how my request is doing and what happens next so that I know whether I'm likely to get the name.

- The Request status page shows a timeline (requested, open for other requests until, voting until, result), a weighted tally (me, other requests, lock, abstain) with Leading/Tied, and the last update time.
- Plain rules: if I'm leading at the end the name becomes mine; ties go to the most recent request; more lock votes than any request means no one can ever register the name; the fee is never returned.
- Outcomes (won, went to someone else, locked, ended without a winner) are announced once with a banner and stay in Profile for 30 days.
- Power users with a loaded node that can vote get a link to Masternodes ▸ Votes for that name.

### DPN-013: Know from anywhere that a vote is needed [Implemented]
**Persona:** Priya

As a masternode operator, I want the app to tell me when my nodes have contests to decide so that I never miss a deadline.

- A top-bar chip `{count} names need your vote` appears on every screen for Power users with at least one voting node. It turns amber with the soonest deadline within 24 hours (30 minutes on Testnet). A separate chip shows votes still being checked.
- The Masternodes nav item shows a badge, and Masternodes opens on Votes when something needs a decision.
- A background refresh keeps the signal current: every 30 minutes on Mainnet and every 3 minutes on Testnet while voting nodes are loaded.

### DPN-014: See my voting weight and remaining changes [Implemented]
**Persona:** Priya

As a masternode operator, I want to see how much my votes matter and how many changes each node has left so that I use my votes well.

- Cards state my node-set weight and, when it can change the leader, say so.
- Node detail lists the node's votes with changes left and its masternode-list status. A node removed from the masternode list is excluded, with the explanation that its votes don't count.

### DPN-015: Keep working while votes are cast [Implemented]
**Persona:** Priya

As a masternode operator, I want votes to go out in the background with per-node progress so that a large batch doesn't block the app.

- A progress drawer shows totals (done, sending, being checked) and per node × name rows with their status and the one valid action. It persists across screens and can be collapsed.
- Only the contests and nodes being sent are locked. Everything else stays usable.
- Votes not sent before their contest ends are reported as not cast because voting ended.

### DPN-016: Avoid a community vote when I just need a name [Implemented]
**Persona:** Alex, Jordan

As a user, I want suggestions that need no vote so that I can get a working username right away.

- When a name needs a vote, has open requests, or is taken, three suggestions that need no vote are offered (for example by adding a digit from 2 to 9).
- The username rules are available in a collapsed section and are consistent: 3–63 characters; letters, numbers and hyphens; no hyphen at the start or end; capital letters treated as lowercase; and which names need a vote.

### DPN-017: Usernames stay with the identity [Implemented]
**Persona:** Alex, Priya

As a user, I want my usernames managed on my identity, apart from masternode voting, so that I never need a governance tool to see my own name.

- No voting controls appear in the Identities hub, and no "My usernames" list appears in voting.
- Old shortcuts to the former "My usernames" screen open the Identities hub.
- The former "Aliases" block and its disabled Make primary, Remove and Add an alias controls are removed. Adding another name uses "Get another username".

### DPN-018: Choose which username is shown [Implemented]
**Persona:** Alex, Priya

As a user with several usernames on one identity, I want to choose the one shown by default so that people and lists see the name I prefer.

- Show as main (Profile ▸ Usernames row menu) is stored on this device only. Platform has no main-name concept.
- Where the identity has no Display name, the header, identity pills and switcher use the chosen name.
- Replaces the former "Set Alias" action, which wrote a username into the device-only identity name.

---

## DashPay (DPY)

### DPY-001: View and edit DashPay profile [Implemented]
**Persona:** Alex, Priya

As a user, I want to create and edit my DashPay profile (name, bio, avatar) so that contacts can identify me.

- Set display name, bio, and profile image.
- Profile writes require a wallet-linked identity with an active HIGH or CRITICAL
  ECDSA_SECP256K1 or ECDSA_HASH160 authentication key.
  Clearing existing fields awaits upstream support.
- Changes are published as a state transition.

### DPY-002: Search DashPay profiles [Implemented]
**Persona:** Alex, Priya

As a user, I want to search for other DashPay users so that I can find and add contacts.

- Search by username or display name.
- View profile details before sending a contact request.

### DPY-003: Send contact request [Implemented]
**Persona:** Alex, Priya

As a user, I want to send a contact request to another DashPay user so that we can transact more easily.

- Enter username or identity ID.
- Request is sent via state transition.

### DPY-004: Accept or reject contact requests [Implemented]
**Persona:** Alex, Priya

As a user, I want to accept or reject incoming contact requests so that I control who is in my contact list.

- Incoming requests listed with sender profile info.

### DPY-005: View contact list and details [Implemented]
**Persona:** Alex, Priya

As a user, I want to see my contacts and their profiles so that I can manage my social payment network.

- Lists all accepted contacts.
- View individual contact details and profile.
- In the Identity Hub Contacts tab, selecting a contact shows its picture, name, username, and
  bio beside the list, or under it on a narrow window.

### DPY-006: Send payment to contact [Implemented]
**Persona:** Alex, Priya

As a user, I want to send Dash to a DashPay contact so that I can pay them without entering an address manually.

- Select contact and enter amount.
- Payment sent through the DashPay protocol.

### DPY-007: View payment history [Implemented]
**Persona:** Alex, Priya

As a user, I want to view past payments sent and received through DashPay so that I can track my social transactions.

- Lists payments with amounts, dates, and contact names.

### DPY-008: Generate DashPay QR code [Implemented]
**Persona:** Alex

As an everyday user, I want to generate a DashPay QR code so that someone nearby can scan it to add me as a contact or send a payment.

- The QR code is a DashPay contact code in the standard DashPay format (DIP-15), so other DashPay wallets can scan it. It shows the identity's username and works for one hour.
- Scanning another wallet's contact QR code sends that contact a request it can accept automatically. An expired or unreadable code is refused before anything is sent.

### DPY-009: Edit contact info [Implemented]
**Persona:** Alex, Priya

As a user, I want to edit contact details (nickname, note, hidden status) so that I can organize and annotate my contact list.

- Set custom nickname and personal notes per contact.
- Toggle contact visibility (hidden/visible).
- Hidden contacts stay listed in a collapsed "Show hidden contacts" section of the Identity Hub
  Contacts tab, and can be unhidden from there — including contacts hidden as a side effect of
  declining or cancelling a request. If another client saved details this app cannot read, the app
  warns that continuing will replace those details and asks for confirmation before unhiding.
- The Identity Hub contact details edit the private note, which is saved encrypted on Dash
  Platform; a conservative fee estimate is shown before saving, and the saved note loads with
  the contact from the network. Hub notes are not copied to the local memo: offline views and
  legacy DashPay screens can continue to show an older local note.
- Edits made through the legacy contact-details screen persist in its local memo.

### DPY-010: Remove a contact [Gap]
**Persona:** Alex, Priya

As a user, I want to remove a contact from my list so that I can manage who appears in my contacts.

- Backend function exists but returns "not yet implemented".
- Requires Platform-level support for contact removal.

### DPY-011: Auto-accept contact requests [Implemented]
**Persona:** Priya

As a power user, I want to generate an auto-accept proof so that incoming contact requests are accepted automatically without my manual intervention.

- HD derivation and proof signing for automatic acceptance.
- QR code generation for sharing auto-accept proof.

### DPY-012: Detect payments received from contacts [Implemented]
**Persona:** Alex, Priya

As a user, I want payments sent to me by a DashPay contact to be detected and recorded automatically so that they appear in my payment history without any manual action.

- Incoming on-chain transactions are matched against my contacts' receiving addresses.
- Matched payments are recorded and surfaced in payment history.
- Re-scanning the same transaction does not duplicate or double-count it.

### DPY-013: View contacts and avatars offline [Implemented]
**Persona:** Alex, Priya

As a user, I want my contact list, their profiles, and their avatars to show instantly without a network round-trip so that I can view my contacts even when offline or on a slow connection.

- Contacts and private notes are read from already-synced local state.
- Contact profiles and avatar images are cached locally and served on subsequent views.
- An explicit "Refresh" action re-fetches the latest profiles and avatars from the network.

### DPY-014: Cancel a sent contact request [Implemented]
**Persona:** Alex, Priya

As a user, I want to cancel a contact request I sent so that it stops sitting in my list when I no longer expect an answer.

- A DashPay contact request is immutable on Platform and cannot be deleted, so cancelling cannot un-send it. The UI states this plainly rather than implying a withdrawal.
- Cancelling re-checks the request against the network first: it must still exist, must have been sent by the acting identity, and must not have already been answered.
- Cancelling publishes a hidden contact-info document and records the withdrawal locally, so the request leaves the sent list and stays gone across restarts.
- A request the other person already accepted is reported as an established contact instead of being cancelled.

---

## Token Operations (TOK)

### TOK-001: View token balances [Implemented]
**Persona:** Alex, Priya

As a user, I want to see all tokens I hold and their balances so that I can manage my token portfolio.

- "My Tokens" screen lists all held tokens with balances.
- Token detail rows sort by displayed identity name, identity ID, or numeric balance in either direction; unchecked balances remain last.

### TOK-002: Search and discover tokens [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to search for tokens by keyword so that I can find and add tokens to my wallet.

- Keyword search across token names and metadata.
- Add token from search results.

### TOK-003: Add token by contract or token ID [Implemented]
**Persona:** Priya, Jordan

As a power user, I want to add a token by entering its contract ID or token ID directly so that I can track a specific token I know about.

- Enter ID manually and add to token list.

### TOK-004: Send tokens [Implemented]
**Persona:** Alex, Priya

As a user, I want to send tokens to another identity so that someone else can hold tokens I own.

- Select token, enter recipient and amount.
- Confirmation before broadcast.

### TOK-005: Create token contract [Implemented]
**Persona:** Jordan

As a developer, I want to create a new token contract with full configuration so that I can issue a custom token on Dash Platform.

- Draft without an identity in seven sequential sections, with contextual help and the tutorial link.
- Configure names and languages, exact token amounts and precision, all action performers and administrators, all recurring functions, absolute scheduled allocations, groups, history, search, and document types.
- Compare all changes before applying a supply example or protocol template, cancel without changes, and undo an applied proposal, including unfinished date/time input.
- Reject duplicate members, unreachable group power, duplicate recipient/time allocations, external document references, and duplicate JSON names without silently replacing input.
- Prepare an immutable review bound to the current network, owner, signing key and exact contract ID, then acknowledge the irreversible choices separately before paying.
- Inspect, copy or save the complete reviewed contract; show the protocol registration charge separately from additional processing and storage charges.
- Sign the reviewed payload unchanged. A changed creation sequence or expired allocation returns to review before any broadcast.
- Retain a public recovery record before sending. An unconfirmed or conflicting result blocks another paid attempt across navigation and restart; Check status only reads the network. A proven unsent request can be prepared and explicitly confirmed again.
- Show final token and contract IDs from the accepted contract. A local cache or receipt-save failure does not turn confirmed creation into a failed payment.

### TOK-006: Mint tokens [Implemented]
**Persona:** Jordan

As a token issuer, I want to mint additional tokens so that I can increase the circulating supply according to my token's rules.

- Requires authorized identity.
- Specify amount to mint.
- A recipient can be chosen only when the token allows it; otherwise the screen and the confirmation name the token's destination identity.

### TOK-007: Burn tokens [Implemented]
**Persona:** Jordan

As a token holder or issuer, I want to burn tokens so that I can reduce supply or destroy unwanted tokens.

- Specify amount to burn.
- Confirmation before execution.

### TOK-008: Freeze and unfreeze token recipients [Implemented]
**Persona:** Jordan

As a token issuer, I want to freeze or unfreeze a recipient so that I can enforce compliance rules on my token.

- Freeze blocks the recipient from receiving tokens.
- Unfreeze restores normal operation.

### TOK-009: Pause and resume token transfers [Implemented]
**Persona:** Jordan

As a token issuer, I want to pause all transfers of my token so that I can halt trading during an emergency or upgrade.

- Pause stops all transfers globally.
- Resume re-enables transfers.

### TOK-010: Destroy frozen funds [Implemented]
**Persona:** Jordan

As a token issuer, I want to destroy tokens held by a frozen recipient so that I can enforce penalties or recover funds.

- Only works on frozen recipients.
- Confirmation before destruction.

### TOK-011: Claim distributed tokens [Implemented]
**Persona:** Alex, Priya

As a user, I want to claim tokens distributed to me so that they appear in my balance.

- View available claims.
- Claim action transfers tokens to identity.
- Identities that belong to no wallet in this app, such as evonode identities, can claim too.

### TOK-012: Set token pricing and purchase tokens [Implemented]
**Persona:** Jordan

As a token issuer, I want to set a price for my token so that others can purchase it directly.

- Set price per token.
- Buyers can purchase at the set price.

### TOK-013: Update token configuration [Implemented]
**Persona:** Jordan

As a token issuer, I want to update my token's configuration so that I can adjust rules after deployment.

- Modify configurable parameters.
- Changes applied via state transition.

### TOK-014: Group actions for multi-party governance [Implemented]
**Persona:** Jordan

As a token issuer, I want to use group actions (query, sign, approve) so that token governance decisions require multi-party consensus.

- View pending group actions.
- Sign or approve actions as a group member.

### TOK-015: View available token claims [Implemented]
**Persona:** Alex, Priya

As a user, I want to browse available token claims before claiming so that I can review what is available and decide which to claim.

- Detailed view of claim documents with metadata.
- Accessible before performing claim action.

### TOK-016: Estimate perpetual token rewards [Implemented]
**Persona:** Jordan

As a token issuer, I want to estimate perpetual distribution rewards so that I can understand the expected payout schedule.

- Detailed estimation with explanation.
- Supports multiple distribution function types (fixed, linear, polynomial, exponential, logarithmic).

### TOK-017: Pay for document operations with tokens [Implemented]
**Persona:** Jordan

As a developer, I want to pay for document operations (create, replace, delete, transfer) using tokens instead of credits so that I can use alternative payment methods.

- Optional `TokenPaymentInfo` parameter on all document actions.
- Token-based payment as alternative to credit-based payment.

### TOK-018: Stop tracking a token balance [Implemented]
**Persona:** Alex, Priya

As a user, I want to stop tracking a token balance for one of my identities so that the "My Tokens" screen stays focused on the tokens I care about.

- "Stop Tracking Balance" removes the chosen identity-token pair from the list.
- The balance is un-watched so the background sync stops fetching it and the row does not reappear.
- The dismissal is remembered: "Refresh My Tokens" leaves the row gone, and only that identity-token pair is affected — other identities keep tracking the same token.
- The row comes back when the user asks for it again: re-importing the token by ID or from search, even while it is still in this device's token list, restores it for every identity that dismissed it, and checking that one balance restores just that pair.

---

### TOK-019: Create a token each identity can claim once [Implemented]
**Persona:** Jordan

As a token creator, I want every identity to be able to claim a fixed amount of my token exactly once, so that I can run a fair airdrop without a list of recipients.

- The token creator offers a once-per-identity distribution with the amount each identity can claim.
- The prepared registration charge includes the network's extra fee for this distribution.
- The Claim screen and My Tokens show the distribution.
- After a successful claim, the Claim screen notes that the identity may have already claimed and when; the note never blocks claiming and can be dismissed.
- A second claim refused by the network is explained.

### TOK-020: Create a token holders cannot transfer [Implemented]
**Persona:** Jordan

As a token creator, I want to create a token that holders cannot send to other identities, so that it can work as a membership badge or a non-transferable credit.

- Supply & permissions offers "Allow ordinary transfers between holders", on by default.
- The confirmation always states that holders cannot send the token when transfers are turned off.
- For a token that cannot be transferred, My Tokens disables Send and says why; a balance still being checked is never called zero.
- A transfer refused by the network is explained.

### TOK-021: Token transactions go through the identity's wallet when it has one [Implemented]
**Persona:** Alex, Jordan, Priya

As a user, I want token transactions to use the wallet that holds my identity, and to be told up front when that wallet is not ready, so that I do not fill in a form the network step will refuse.

- Token transactions (transfer, mint, burn, freeze, unfreeze, destroy frozen funds, pause, resume, claim, set price, purchase, settings update) of an identity that a wallet in this app holds are sent through that wallet.
- An identity that no wallet in this app holds (masternode, evonode and key-only identities) sends them signed with its own keys; it needs no wallet.
- When the identity's wallet is known but not loaded yet, My Tokens marks the identity "View only" with its transaction buttons disabled, and token action screens show the reason (unlock the wallet or wait for it to load) instead of the form.
- Token action and direct purchase confirmations identify the signing key and its wallet when applicable, even with Advanced Options off; after a signer change closes a confirmation, the next prompt identifies the replacement.

### TOK-022: See and use my identity's tokens in the Identity Hub [Implemented]
**Persona:** Alex, Priya

As an identity owner, I want to see the tokens this identity holds — with balances and information about rewards I can claim — inside the Identities hub, so that I don't have to find them in a token-first table that also shows issuer actions.

- The hub has a Tokens tab (`Home · Contacts · Tokens · Profile`) listing this identity's tracked tokens with the balance in the token's decimals, a short ID, "Issued by you" and "Can't be sent" badges, and one plain-words status line per row: "Checking balance…" before a successful check or while refreshing, "No balance found." when a successful check leaves the balance absent (never shown as zero), "Rewards may be waiting for you in Tokens › My Tokens.", "You can claim {amount} once in Tokens › My Tokens." / "Claimed on {date}." for once-per-identity distributions, and "Add a key to this identity to send or claim tokens." for a view-only identity.
- The Tokens tab has no count badge.
- The hub offers no Send, Claim or administrative action; the status lines say where to claim. Dedicated hub sending and claiming flows are follow-up work; Tokens › My Tokens keeps these operations.
- Balances refresh on arrival (older than two minutes) and on demand; a refresh already running elsewhere is never an error. A failed refresh is explained inline with "Try again" while known balances stay on screen with "Showing balances from {time}."
- A fetched zero renders as a normal row; "Hide tokens with zero balance" (always visible, remembered per device) never hides a row still being checked.
- Empty states distinguish no tokens on this device from every token dismissed for this identity ("Track tokens again", one request). Adding a token (by name or ID) sits in the header; checking a balance now, copying the ID and stop tracking (with confirmation) are in the row menu; the Receive dialog explains how a received token appears. Every network read waits for the masternode list, and for a disconnect to finish, and says so.
- Token names from the chain are shown without control, direction-override or invisible characters; a name with nothing visible left shows the short token ID.
- After a failed refresh every unchecked balance says "Couldn't check this balance." with Try again; a check refused because a refresh is already running is retried when it ends.
- Design: `docs/ai-design/2026-10-28-identity-tokens/`.

## Contracts and Documents (DOC)

### DOC-001: Register a new data contract [Implemented]
**Persona:** Jordan

As a developer, I want to register a data contract on Dash Platform so that my dApp can store structured data.

- Define contract schema and register.
- Contract ID returned upon success.

### DOC-002: Update an existing data contract [Implemented]
**Persona:** Jordan

As a developer, I want to update a deployed contract so that I can evolve my dApp's data schema.

- Submit updated contract definition.
- Version incremented on Platform.

### DOC-003: Import and manage contracts [Implemented]
**Persona:** Priya, Jordan

As a user, I want to add contracts by ID so that I can browse documents from any deployed contract.

- Enter contract ID to import.
- Remove cached contracts when no longer needed.

### DOC-004: Query and browse documents [Implemented]
**Persona:** Priya, Jordan

As a user, I want to query documents from a data contract so that I can inspect the data stored on Platform.

- Select contract and document type.
- View query results as document list.

### DOC-005: Create a document [Implemented]
**Persona:** Jordan

As a developer, I want to create a document in a data contract so that I can test data submission from my dApp's perspective.

- Enter document properties according to contract schema.
- Document submitted via state transition.

### DOC-006: Replace or update a document [Implemented]
**Persona:** Jordan

As a developer, I want to update an existing document so that I can test document mutation workflows.

- Select document and modify fields.
- Updated document replaces the previous version.

### DOC-007: Delete a document [Implemented]
**Persona:** Jordan

As a developer, I want to delete a document so that I can test deletion logic and clean up test data.

- Select document and confirm deletion.
- Document is removed from Platform state.

### DOC-008: Transfer document ownership [Implemented]
**Persona:** Jordan

As a developer, I want to transfer a document to another identity so that I can test ownership transfer flows.

- Select document and destination identity.
- Ownership updated on Platform.

### DOC-009: Purchase a document and set document pricing [Implemented]
**Persona:** Jordan

As a developer, I want to set a price on a document and allow others to purchase it so that I can test marketplace mechanics.

- Set price on a document.
- Another identity can purchase at the set price.

---

### DOC-010: Agree to a contract's fee for a document action [Implemented]
**Persona:** Alex, Priya

As a user acting on a document whose contract charges a fee, I want to see that fee and agree to it before anything is sent, so that I am never charged more than I accepted.

- The estimated-fee panel shows the contract fee next to the network fee, split between the contract owner and its moderators. The owner portion is waived when the selected payer owns the contract; the agreement still carries the full declaration. Sponsorship makes the final charge conditional on the actual payer.
- Sending asks for confirmation naming the fee and, for a fee that follows network fees, the most that can be charged ("up to N DASH") and the tolerated increase.
- If network fees rise past that tolerance, the network refuses the action. Before another confirmation, the app requires a successful proved fee read. An unchanged multiplier is reported as unchanged; a failed read remains retryable without resubmitting the action.
- A local agreement mismatch is refused before signing. A network mismatch is reported after submission: the contract fee is not collected, but rejection processed in a block can still incur gas. The user is asked to verify the selected contract and fee; a mismatch does not prove that the immutable fee declaration changed.

---

### DOC-011: Skip an optional token cost [Implemented]
**Persona:** Alex, Priya

As a user, when a document action's token cost is optional, I want to choose not to pay it, so that I can pay the network fee in credits instead.

- A "Pay the token cost" option appears only when the token cost is optional.
- Without it, the action carries no token payment and its network fee is paid from the identity's credits.

---

### DOC-012: View and claim a contract's fee pots [Implemented]
**Persona:** Jordan

As a contract owner or moderator, I want to see what my contract's document fees have collected and claim it, so that the fees reach my identity.

- The Contracts screen offers "Fee Pots" on networks that support contract fees.
- Both pots of a contract are shown with their balance and last payout (epoch, time, claimant).
- Only an identity that receives a pot can claim it; the owner pot goes to the owner, the moderators pot to the whole moderation team.
- A pot can be claimed once per epoch. The app shows the last payout's epoch but does not block a claim on it; a second claim in the same epoch is refused by the network, and the message says to try again once the next epoch starts.
- After a claim, the pot and the claimant's new balance are shown.

---

### DOC-013: Delete an entry of an indexOnly document type [Implemented]
**Persona:** Jordan

As a developer working with a contract whose document type keeps only index entries (`indexOnly`, protocol version 14), I want to see that its entries are read-only and delete one by the values it was created with, so that I can clean up test data without paying for actions the network will refuse.

- Query results for such a type say that its entries are rebuilt from the network's indexes, read-only, and carry computed IDs.
- Replace, transfer, purchase and set price are not offered for such a type.
- Selecting a fetched entry prefills its values as editable JSON. Before sending, the form explains invalid JSON, unknown fields, missing required values and missing or invalid `$createdAt` when required by the index.
- The confirmation explains that the network deletes the entry matching the supplied values and still charges the fee when no entry matches.
- Deletion is available for a type that permits it once the app verifies a network version it supports with deletion by values (introduced in protocol 14). The form asks the user to wait for verification, update the app for a newer network, or wait for a network upgrade when an older version lacks deletion.
- The user's entries can be fetched, and so deleted, only when the type has an index that starts with the owner (`$ownerId`). Otherwise the form says so; without a selected identity it asks the user to select one.

---

## Developer and Power Tools (DEV)

### DEV-001: Decode state transitions [Implemented]
**Persona:** Jordan

As a developer, I want to paste and decode raw state transitions so that I can debug what my dApp is submitting to Platform.

- Transition visualizer parses and displays state transition contents.

### DEV-002: View proof request log [Gap]
**Persona:** Jordan

As a developer, I want to review the history of proof requests made by the app so that I can debug query behavior and performance.

- Not available in this version: the proof log screen was removed. Proof requests are no longer recorded or listed in the app.

### DEV-003: Inspect ZK proofs [Implemented]
**Persona:** Jordan

As a developer, I want to visualize and verify ZK proofs so that I can confirm Platform responses are valid.

- Proof visualizer displays proof structure.
- GroveSTARK proof generation and verification available.

### DEV-004: View document and contract JSON [Implemented]
**Persona:** Jordan

As a developer, I want to see raw JSON representations of documents and contracts so that I can verify data structure and content.

- Document visualizer shows full JSON.
- Contract visualizer shows contract schema JSON.

### DEV-005: View Platform info [Implemented]
**Persona:** Priya, Jordan

As a user, I want to see Platform status (epoch info, total credits, validators, version voting) so that I can understand the current state of the network.

- Displays epoch info, validator list, withdrawal queue, and version voting status.
- DET supports Platform protocol 15 or newer on every network. On connection or reconnection, a verified older version shows a persistent warning to wait for the network upgrade or choose another network in Settings. A failed version check is logged without blocking operations; incompatible operations use normal server-error handling.
- When the network runs a newer version than this build knows, the current-epoch report advises updating the app.
- The recent withdrawal history, when it lists a failed withdrawal, notes that its amount is not returned to the identity, because it was too small to ever be paid out. Expired withdrawals are refunded and carry no note.

### DEV-006: View masternode list diff [Removed]
**Persona:** Priya

As a masternode operator, I want to view changes to the masternode list so that I can monitor network composition.

- Shows additions, removals, and changes between blocks.

### DEV-007: Check any address balance [Implemented]
**Persona:** Priya, Jordan

As a user, I want to check the balance of any Dash address so that I can verify payments or audit external addresses.

- Enter any address and see its balance.

### DEV-008: Mine blocks on Regtest [Implemented]
**Persona:** Jordan

As a developer, I want to mine blocks on a local Regtest network so that I can advance the chain during local testing.

- Available only in developer mode on Regtest/local network.
- Specify number of blocks to mine.

---

## Network and Settings (NET)

### NET-001: Switch networks [Implemented]
**Persona:** Priya, Jordan

As a user, I want to switch between Mainnet, Testnet, Devnet, and Local networks so that I can operate on the appropriate chain.

- Network chooser screen with all available networks.
- Per-network data isolation (wallets, identities, contracts).
- Switch without app restart.
- While the app opens a network for the first time this session, a progress window names it ("Switching to Testnet…") and blocks the app until the switch finishes. Nothing on the previous network, such as Connect, can be pressed meanwhile, so chain sync never starts on the network being left. A failed switch closes the window and shows why.

### NET-002: Auto-update from dashmate config [Implemented]
**Persona:** Jordan

As a developer running a local network, I want the app to auto-detect dashmate configuration so that I do not have to manually enter connection details.

- Detects and imports local dashmate config.

### NET-003: Configure Dash-Qt path [Implemented]
**Persona:** Priya

As a power user, I want to configure the path to Dash-Qt so that the app can use it as a Core backend.

- Path set in settings.
- App validates the path exists.

### NET-004: Select theme [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to choose between light, dark, or auto theme so that the app matches my visual preference.

- Light, dark, and system-auto options.
- Theme change applied immediately.

### NET-005: Unlock advanced features by interface mode [Implemented]
**Persona:** Priya, Jordan

As a user, I want a higher interface mode to reveal advanced features like address tables, refresh controls, and debug tools, so that complexity stays out of my way until I ask for it.

- Detailed view and Developer tools each add capabilities on top of the mode below them.
- Feature availability is monotonic: anything a lower mode can do, a higher mode can too.

### NET-006: Select interface mode [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want to choose between Default view, Detailed view, and Developer tools so that the interface matches my experience level.

- Same three choices and descriptions on the Network Settings "Interface mode" card and the Welcome screen onboarding row.
- Choice persists and applies immediately, and can be changed again at any time.

### NET-007: Granular refresh controls [Removed]
**Persona:** Priya

Withdrawn after the platform-wallet migration. Core wallet state is kept current
by the platform-wallet runtime and pushed through the EventBridge, so there was
never a real "Core Only" mode. The selector only switched between "Core +
Platform" and "Platform Only", and both ran the same Platform DAPI balance sync.
It added no functional value and has been removed; refresh now runs Core +
Platform unconditionally.

### NET-008: Select Core backend mode [Removed]
**Persona:** Priya, Jordan

Withdrawn in the platform-wallet migration. Chain sync is owned entirely by
the upstream platform-wallet engine, which is SPV-only — there is no RPC or
full-node wallet backend, so the SPV/RPC/Auto mode selector, the
"Use local Dash Core node" toggle, and the related settings have been
removed. Single-key wallet send is consequently degraded in this version
(receive still works); see the one-time post-migration notice.

### NET-009: Toggle ZMQ [Implemented]
**Persona:** Priya, Jordan

As a user, I want to enable or disable ZMQ notifications so that I can receive real-time block and transaction events when connected to a local node.

- ZMQ enable/disable toggle in settings.

### NET-010: Onboarding wizard [Implemented]
**Persona:** Alex

As a new user, I want a guided onboarding experience so that I can set up my first wallet and understand the app without reading documentation.

- Welcome screen with setup steps.
- Guides user through initial wallet creation.

### NET-011: Wipe Platform data [Implemented]
**Persona:** Jordan

As a developer, I want to wipe Platform data for Devnet or Testnet so that I can start fresh when the network has been reset.

- Available only for Devnet and Testnet.
- Clears cached Platform state.

### NET-012: Configure Devnet through the UI [Gap]
**Persona:** Jordan

As a developer, I want to enter Devnet connection parameters in the UI so that I do not have to manually edit the .env file.

- UI form for Devnet host, port, and other parameters.
- Settings saved and applied without restart.

### NET-013: Testnet faucet integration [Gap]
**Persona:** Jordan

As a developer, I want to request test Dash from a faucet directly within the app so that I do not have to leave the tool, copy addresses, and wait.

- In-app faucet request for the currently selected wallet.
- Balance updates after faucet delivery.

### NET-014: Bulk fund addresses [Gap]
**Persona:** Jordan

As a developer, I want to fund multiple addresses in one operation so that I can set up testing scenarios efficiently.

- Specify N addresses and amount per address.
- Single action distributes funds.

### NET-015: Use Dash Evo Tool without a local Dash Core node [Implemented]
**Persona:** Alex (Everyday User)

As an everyday user, I want to install and use Dash Evo Tool without having to run or configure a local Dash Core node.

- Fresh install connects to the Dash network via the built-in SPV light client with zero configuration.
- The user sees sync progress and status clearly; the default everyday-user UI avoids mentions of SPV, RPC, or nodes.
- Technical/protocol terminology may appear in Detailed view, Developer tools, or advanced settings, where Dash Core RPC remains available as an opt-in for users who do run a local node.

### NET-016: Refresh Platform (DAPI) node list [Implemented]
**Persona:** Priya, Jordan

As a user, I want to fetch a fresh list of Platform (DAPI) node addresses from Dash Core Group's directory so that I can recover connectivity when my configured nodes are stale or unreachable.

- "Refresh DAPI endpoints" action available on Mainnet and Testnet.
- Confirmation prompt before replacing an existing configured address set.
- New addresses are persisted to config and the SDK reinitialized without an app restart.
- A pre-1.0 migration triggers a silent, best-effort Mainnet or Testnet address
  refresh; failures retry on later launches until addresses are saved, while
  the manual action keeps its existing success message.

### NET-017: View live connection status (indicator and Platform endpoints) [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want a clear connection indicator and status rows so that I know at a glance whether the app is connected, syncing, or errored.

- Top-panel five-state indicator (synced, connecting, syncing, error, disconnected) with a hover tooltip.
- Settings screen shows Platform (DAPI) availability with jargon-free labels; raw sync errors are offered only on hover. (SPV sync detail is covered by WAL-013.)
- When wallet sync data could not be saved, the tooltip adds a line saying so and advising a restart of Dash Evo Tool. The indicator colour is not affected by this fault in any connection state.

### NET-018: Auto-start SPV sync on startup [Implemented]
**Persona:** Priya, Jordan

As an expert user, I want the app to automatically begin SPV sync when it opens so that my wallet is ready without pressing Connect each launch.

- Expert-mode toggle "Auto-start SPV on startup", persisted across launches.
- When enabled, sync begins automatically on app launch.
- After a manual Disconnect the app stays disconnected, including after switching networks, until the user presses Connect or restarts the app.
- Disconnect stops sync on every network, including one left syncing in the background by a network switch.
- A manual Disconnect, including stopping the startup sync screen, also cancels a connection that is still starting, on any network; the app does not connect afterwards.

### NET-019: Clear all local data for a network [Implemented]
**Persona:** Jordan, Priya

As a user, I want to delete the local data this version uses for the current network — wallets, tokens, contacts, and cached identity data — so that I can reset the app to a clean state.

- Danger-mode confirmation dialog before deletion; the deleted data cannot be recovered from within the app.
- If an older recovery database exists, it remains untouched and may still contain wallet recovery data. The confirmation dialog says so before the user confirms.
- Available for the currently selected network, including Mainnet.
- Distinct from NET-011 (Wipe Platform data), which clears only cached Platform state on Devnet/Testnet.

### NET-020: Clear cached SPV data to force a resync [Implemented]
**Persona:** Priya, Jordan

As an expert user, I want to clear the cached SPV headers and filter data for a network so that the next connection performs a full resync when local chain state is corrupt or stale.

- Expert-mode "Clear SPV Data" action with confirmation; disabled while SPV is active.
- The next connection triggers a full resync.

### NET-021: App settings preserved across an app upgrade [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, I want my saved settings — selected network, theme, onboarding state, and paths — to survive an app upgrade so that I do not silently relaunch into the wrong network or a reset configuration.

- Settings stored before the upgrade remain applied afterward.
- The first launch after the upgrade imports the saved network, start screen, theme, onboarding state, Dash-Qt path, and the remaining toggles before the network is selected, so a testnet user is never relaunched on Mainnet. Top-up history is imported; schedules from the previous storage are reported as described in DPN-009.

---

## Programmatic Access (MCP)

### MCP-001: Manage wallets via CLI [Implemented]
**Persona:** Jordan

As a developer, I want to manage wallets via CLI so that I can automate deployment and testing operations.

- List wallets, check balances, generate addresses, and send funds from the command line.
- CLI discovers tools dynamically via MCP protocol.
- Shell completion for tool names and parameters.

### MCP-002: MCP server access for AI agents [Implemented]
**Persona:** Jordan

As an AI agent, I want MCP server access so that I can assist users with wallet queries and operations.

- HTTP and stdio transports available.
- Bearer token authentication for HTTP mode.
- Network verification guard prevents cross-network mistakes.
- Tools expose wallet, identity, and platform operations.

### MCP-003: Load a masternode/evonode identity via CLI [Implemented]
**Persona:** Priya, Jordan

As a masternode operator, I want to load my masternode or evonode identity headlessly via det-cli — by ProTxHash plus owner/voting/payout private keys — so that I can manage it in scripts and automation without opening the GUI.

- Identity is fetched by ProTxHash over the network and persisted locally.
- Private keys are accepted as WIF or hex, never echoed back, and redacted in logs.
- det-cli reads each key from standard input or an owner-only file (`--<role>-private-key-stdin` / `--<role>-private-key-file`), several keys per call, or all keys from one labeled pipe (`--private-keys-stdin`); a key given as a command-line argument is refused.
- Output reports which keys loaded, the available withdrawal modes, and the registered payout address.
- The 'network' parameter is required and must match the active network.

### MCP-004: Withdraw masternode/evonode credits via CLI [Implemented]
**Persona:** Priya, Jordan

As a masternode operator, I want to withdraw my node's Platform credits to Core headlessly via det-cli, in both key modes, so that I can automate payouts.

- With the owner key, the destination is forced to the registered payout address; supplying a different address is rejected.
- With the payout/transfer key, I can withdraw to any Core address.
- The withdrawal is queued on Platform and settles after confirmation; the result reports the destination used and the estimated and actual fees.
- The 'network' parameter is required and must match the active network.

---

## User Experience (UX)

### UX-001: Blocking progress overlay for unsafe-to-interrupt operations [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, while a long operation that is unsafe to interrupt is running (broadcasting a state transition, signing, key import, a multi-step registration, a network migration), I want to see a clear please-wait block over the whole window so that I understand the app is busy and cannot accidentally fire a conflicting second action.

- A full-window dimming overlay with an indeterminate spinner and an optional "Step N of M" counter and description appears while the operation runs, and lowers automatically when it finishes (success or error).
- All interaction beneath the block is suppressed: pointer clicks hit a sink, and keyboard/text input is claimed at frame start so nothing reaches a focused field beneath. The block is never dismissable by Esc or Tab. Enter and Space do nothing either, unless the block is one of the exceptions named below: those designate a single escape, and Enter or Space activate only that.
- The block yields completely to a passphrase prompt: it remains active but paints no dimmer, pointer sink, card, or focus trap until the prompt resolves, so the user can type and use every prompt action.
- The prompt installs its own pointer sink in the block's place, so interaction beneath it stays blocked while the block is yielding. This holds for every passphrase prompt, dismissible or not: being able to cancel a prompt is not the same as being able to click past it.
- Honest escalation, never a fake exit: after 30 s a calm "This is taking longer than usual." line appears; after 120 s with no progress it escalates to "This is taking much longer than expected…" and logs a one-shot developer error. For these unsafe-to-interrupt operations there is no background/dismiss button — the safety guarantee is that every blocked operation is bounded and always lowers the block through the normal path. _(Exceptions: the startup/Connect SPV-sync block of UX-002 is unbounded, so it ships a Cancel affordance instead of relying on boundedness. The identity top-up block of IDN-004 can wait on the Dash network without a fixed limit, so after 30 s it offers "Continue in background" as its designated escape. The top-up keeps running, the funding form for that identity stays paused until it ends, and a banner tracks it to its result.)_

### UX-002: Blocking SPV-sync overlay with a confirmed Cancel [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, while the app connects to and syncs the Dash chain on startup or after I press Connect, I want a clear please-wait block so I know it is working — and because that sync can wait indefinitely for peers, I want a way to stop it rather than wait forever, without a single careless keypress disconnecting my wallet.

- While that startup/Connect sync is getting connected, a full-window block appears with a plain please-wait sentence ("Connecting to the Dash network." / "Syncing with the Dash network.") and a friendly progress indicator ("Step N of 5") — no blockchain jargon, raw heights, or percentages.
- The block offers a secondary "Cancel" button. Clicking it does not stop sync immediately — it swaps the action row to a confirmation: "Stop syncing? You can start again from the Network screen." with "Stop syncing" and "Keep syncing".
- The keyboard escape is bound to the non-destructive choice at each step — "Cancel" while syncing, "Keep syncing" (focused by default) while confirming — so the block stays keyboard-reachable without a single reflexive Enter or Space ever disconnecting the wallet.
- Confirming "Stop syncing" actually stops chain sync and lowers the block; the episode is not re-armed until the user restarts sync from the Network screen, or a fresh startup/Connect blocks again.
- The block is scoped to *user-initiated* sync (startup auto-start / Connect): it lowers on its own when the chain becomes usable (Synced) or fails (Error), and an **ambient** reconnect or per-block catch-up afterward does not block a working user.
- This is the overlay's first real adopter (PR #863). SPV sync is **unbounded**, so its C2 "never trap the user" guarantee rests on the two-step Cancel rather than on operation boundedness. The original single-tap "Continue in the background" button was replaced because it shared its keyboard binding with the block's universal dismiss key, making Enter a one-keypress wallet disconnect for a keyboard-only or assistive-technology user — see `docs/ai-design/2026-08-31-startup-linearization/`.

### UX-003: Global wallet/identity switcher across all tabs [Implemented]
**Persona:** Alex, Priya, Jordan

As any user, I want the same wallet/identity switcher on every page, so that I can see and change who I'm acting as without leaving the current page.

- Every root screen renders a page-aware three-segment switcher (e.g. `Masternodes › wallet › identity`) in the top panel; segment 1 reflects and links to the active tab.
- Selecting a wallet or identity updates the app-global selection in place, with no forced navigation; pages that already consume that selection stay in sync both ways.
- The third segment is page-scoped: the app-global User identity on everyday-user pages (Dashpay, Identities, Identity Hub), or the masternode/evonode in view on the Masternodes tab. Picking a masternode there never changes the identity shown on the everyday-user pages (see MN-005's Identity Hub filter).
- On a page that does not yet consume a given pill, that pill renders dimmed with no caret; a hover tooltip explains how to change the selection elsewhere.
- A page with no identity/object context (e.g. a Wallet page) shows only the wallet pill.
- On the Masternodes tab the wallet segment is a read-only indicator, not an interactive pill: a masternode/evonode is loaded from raw keys and controlled by no wallet on this device, so it shows a muted "Not in a wallet" with an explanatory tooltip rather than naming an arbitrary loaded wallet.

### UX-004: One-time post-migration disclosure notice [Gap]
**Persona:** Alex, Priya, Jordan

As an existing user upgrading into the platform-wallet version, I want a one-time in-app notice explaining what changed — notably that direct funding from a scanned external payment (QR) was removed — so that I understand why a workflow I relied on is gone.

- A one-time notice appears on first launch after the migration, disclosing the removed QR-direct-fund path (referenced by NET-008 and IDN-014).
- Note: not shipped — only a generic "Storage update complete — your wallet is ready." banner appears (`src/app/reconcilers.rs:472`); the promised disclosure notice was deferred and never landed.

### UX-005: Blocking storage-preparation gate on launch and network switch [Implemented]
**Persona:** Alex, Priya, Jordan

As a user, while the app opens my saved data on startup or after switching networks, I want a clear please-wait block covering everything from opening storage to restoring my wallets, so that I never see a half-ready app — and if my saved data can't be opened, I want to know why and what I can do about it, in plain language.

- A full-window block appears before any screen renders, on first launch and on switching to a network not yet prepared this session, and stays up through wiring, restoring wallets, and the previous version's data update as one sequence. It shows one plain-language sentence per step (e.g. "The app is opening your saved data.", "The app is restoring your identities and their keys.") — no "backend", "wiring", "SPV", or error codes.
- While the saved wallets are prepared one by one, the block also shows a "Step N of M" counter, where M counts every saved wallet.
- Unlike UX-002, this block has no Cancel or background option: the app is not usable until preparation finishes, so the only choices are wait, or close the app.
- A password-protected wallet carried over from an earlier version prompts for its password *above* the block — typeable, focused — with a "Skip this wallet" option that moves on to the next locked wallet without losing it; the prompt cycles until every locked wallet is unlocked or skipped.
- If preparation runs unusually long (30 s), the message changes to reassure the user and offers "Close the app" — nothing is written on this path, so relaunching retries cleanly from the unchanged saved data.
- If preparation fails, the block explains that saved data is unchanged and offers "Try again" or "Close the app".
- If the saved data is from a much newer or much older version than this one can open directly, the block explains that plainly (naming the version to install or use first) and offers only "Close the app" — retrying cannot fix a version mismatch.
- Once a network's storage is prepared, returning to it later in the same session does not re-show the block; chain sync starts automatically only after preparation finishes, never before or during it.
- Not covered: the headless CLI/MCP path has no such block — it fast-fails with "The storage update is still running. Please wait a moment and try again." instead, since it has no window to hold up. See `docs/ai-design/2026-08-31-startup-linearization/`.

### UX-006: Wallet pickers show each wallet's balance the same way [Implemented]
**Persona:** Alex, Priya, Jordan

As a user with more than one wallet, I want every wallet picker to show each wallet's balance in the same way, so that I can tell which wallet to use without leaving the screen.

- On the Wallets page and on the create-identity, add-funds and load-existing-identity screens every wallet reads as its type, its name and a balance, e.g. `HD: Main — 0.5000 DASH` (`SK:` for an imported key).
- The balance always shows four decimal places. Smaller fractions are cut off, never rounded up, so a picker cannot show more than the wallet holds; an amount below 0.0001 DASH reads `0.0000 DASH`.
- Each screen counts the balances that matter there: the Dash the wallet can use right now where the wallet pays, the Platform address balance when funding from a Platform address, everything the wallet holds (Core, Platform addresses, shielded funds and its identities' credits) where the wallet is only being identified, and on the Wallets page the same Core, Platform address and shielded total as the page's balance.
- Hovering a wallet breaks the shown balance down by kind.
- A wallet that cannot be used for the chosen funding method is greyed out, and hovering it says why and what to do instead.
- If the balances of the wallet's identities cannot be read, the load-existing-identity screen says so, leaves them out of the totals instead of showing them as zero, and stays usable.
- The top-bar wallet pill keeps its own format.

### UX-007: See why the app could not start [Implemented]
**Persona:** Alex, Priya, Jordan

As a user whose app fails to start, I want a window that explains what happened so that I can fix it myself or ask for help with the right information.

- When startup fails after the app window can open, the app shows a window instead of closing silently; the app itself does not open behind it.
- An unexpected internal error while the app is being set up shows the same window with the general message. This includes building and first refreshing the opening screens after saved data is ready; the incomplete app is discarded and its background work is shut down within a time limit. If the shutdown takes longer, the window opens anyway and some background work may still be running.
- When the app window itself cannot be opened, a system dialog says so with advice that fits the cause (updating the graphics drivers, or reconnecting to the desktop), names the log file when there is one, and links the issue page with a warning that it is public.
- The window says in plain language what happened and what to try. A known cause (for example, a data folder other accounts can change) gets its own message; any other cause gets a general one.
- It suggests reporting the problem on the project's issue page if the user cannot solve it, shows that address so it can be copied, and can open it in the browser.
- It shows the technical details, selectable and with a Copy details button, and where the log file is.
- It can ask an AI assistant for help: Ask AI previews a prepared question about the problem, and Copy question copies the same question for any assistant. The question includes the message and technical details with the home folder, user name and anything that looks like a key removed (also recovery phrases and keys written as hex or byte lists; base64 detection requires at least 44 characters with both uppercase and lowercase letters), and is sent only when the user chooses to. Send reveals an inline privacy warning; Confirm opens the assistant, while Cancel returns to the prompt without sending. The question tells the assistant never to ask for the recovery phrase, keys or passwords and never to suggest deleting the app data folder.
- Copy details copies the technical details with the home folder shown as `~`. Standalone user and home-folder names are removed only when at least three bytes long; shorter names are kept.
- Quit closes the app.

## Identities Hub (IDH)

### IDH-001: First-time identity setup [Implemented]
**Persona:** Alex

As Alex, I want to open the Identities section on a fresh device and be offered a single-step path to create my first identity, so I can start using Dash Platform without understanding what an identity is first.

- Onboarding empty state shows an abstract avatar silhouette on a soft Dash-blue glow, a heading, a plain-language explanation, and two primary CTAs: `Create my first identity` and `I already have an identity — load it`.
- Dev-mode footer adds `Create multiple test identities` / `Load identity by ID` tertiary links.

### IDH-002: Identity home at a glance [Implemented]
**Persona:** Alex

As Alex, when I have one identity, opening Identities shows me my balance, username, quick actions, and recent activity without jargon.

- A compact identity summary sits above Home, Contacts, and Profile. It shows the published avatar (initial fallback), balance, and up to three usernames with the main name first. `+` registers another name for this identity; `…` opens its complete username list.
- On every tab, the header shows the Base58 identity ID below the usernames, shortened in the middle. The accessible copy icon sits beside the ID, centered on the same line. It copies the full ID and renews the success confirmation on each copy in either theme.
- Home offers Send, Receive, and Top up. Send reuses the Wallets send form with this identity fixed as sender; Top up fixes it as recipient. Retry and Send another preserve that identity, and switching networks requires reopening the form.
- Move to wallet uses the same form, restricted to receiving addresses of loaded wallets. Arbitrary destinations remain available through Send.
- Receive shares the username or identity ID and its QR code; it does not create or send a payment.
- Setup and actual recent contact payments appear beside a contacts/request preview, stacking on narrow windows. Empty payment history and the unfinished Activity tab are hidden. Pending username requests and their outcomes remain visible.
- Selecting a contact in Home's preview opens Contacts with that person's profile and private note selected in Contact details. The selection stays visible while the list refreshes.
- Technical identity details and keys are available from Profile → Advanced or the summary's menu.

### IDH-003: Multi-identity switching [Implemented]
**Persona:** Priya

As Priya, with multiple wallets and identities, I can switch between them from the breadcrumb pill on any tab in under two clicks, and every screen I then open operates as the identity I picked.

- Reusable `BreadcrumbPill` and `IdentityPill` components shipped, including the label priority rule (DashPay Display name → DPNS handle → shortened Identity ID).
- Identity picker grid lands with `IdentityPickerCard` + `IdentityPickerAddCard`, so a multi-identity account sees a picker landing.
- The three-segment breadcrumb switcher (Identities link › wallet pill › identity pill, each with a dropdown) composes the full top-of-hub switcher.
- The selected identity is app-scoped and persisted per network: every operate-as screen (contracts, documents, DPNS registration, the token creator, and DashPay) defaults to it and writes a change back, so switching once changes who I operate as everywhere. Recipient and target pickers (sending, freezing, transferring to someone else) deliberately leave my active identity unchanged.

### IDH-004: Opt in to DashPay social profile [Implemented]
**Persona:** Alex

As Alex, setting up a social profile to unlock DashPay contacts is clearly optional and I can keep using payments and usernames without doing it.

- Contacts tab shows `SocialProfileGateCard` when the active identity has no DashPay profile; the primary CTA deep-links to Profile via `AppAction::SwitchIdentityHubTab(Settings)`.
- Profile tab hosts the social-profile block where Display name and avatar can be edited. Display name is used on identity cards, navigation, and identity selectors; without it, a username or shortened identity ID is shown. Local identity names are not offered in profile, create, or load screens. Masternode administrative names and contact nicknames remain available.
- Existing identity records remain readable, including records with a saved local name. The saved local name never affects a User identity label. Profile changes update names across the app; identities without a profile continue to use payments and usernames.
- Home tab's setup checklist offers an optional `Set a display name` step that opens Profile. `Hide this for now` hides the whole checklist — opting in is never forced.

### IDH-005: Bulk identity creation [Gap]
**Persona:** Priya, Jordan

As a power user, I have a single entry point to create many test identities without leaving the Identities section.

- Onboarding screen surfaces a footer, shown at the Power role or above, mentioning `Create multiple test identities` / `Load identity by ID` as plain text.
- Planned (follow-up): wire those footer items to the existing `AddNewIdentityScreen` bulk path and the Power-role identity-picker dropdown entries.

### IDH-006: Unified activity timeline [Gap]
**Persona:** All

As any persona, my payments, funding movements, and platform actions all live in one Activity tab with filters, not in separate screens.

- Activity tab shell ships with filter chips; a reusable row component for rendering timeline entries will be added once the aggregator lands.
- Full aggregation across DashPay payments, funding, and platform ops depends on a backend aggregator; gated behind the `identity-hub-activity-feed` Cargo feature until implemented.

### IDH-007: Manage contacts from the Identities hub [Implemented]
**Persona:** Alex, Priya

As a user, I want to handle my contacts entirely from the Identities hub — answer requests, find a contact, and pay them — without detouring through a separate DashPay screen.

- Received requests offer Accept and Decline; both act on the request and the row leaves the list.
- Sent requests offer Cancel, which withdraws the request (see DPY-014).
- Established contacts are listed with a search box that filters them by nickname, display name, username, or identity ID.
- Each contact row offers Pay, which opens the existing send-payment flow for that contact.
- Contacts the user has hidden do not appear in the main list; they stay available in the collapsed "Show hidden contacts" section (see DPY-009).
- Selecting a contact shows its details (picture, name, username, bio) and a private note beside the list, or under it on a narrow window (see DPY-005, DPY-009).

## Masternodes (MN)

### MN-001: Load a masternode by keys [Implemented]
**Persona:** Priya

As a masternode operator, I want to load my masternode by its ProTxHash and DIP3 keys on a dedicated Masternodes page, so that I don't have to dig through the generic identity-load advanced options.

- Load form collects a ProTxHash (required, hex or Base58), a Masternode/Evonode toggle, an optional local-only alias, and optional Voting/Owner/Payout private keys.
- The "Load masternode" button is disabled with an explanatory tooltip until a ProTxHash is entered; a malformed or already-loaded ProTxHash is rejected with a specific message.
- A non-blocking note explains that entered keys are stored unencrypted at rest unless an encryption password is set (see MN-006).
- On Testnet, when a local test-node fixture is present, a "Fill Random Masternode/Evonode" button autofills the form for developer testing.

### MN-002: See my masternodes at a glance [Implemented]
**Persona:** Priya

As a masternode operator, I want a card list of my loaded masternodes showing type, voter readiness, key status, and voting status, so that I can assess each node in seconds.

- Each card shows a shortened ProTxHash (or alias as heading), a Masternode/Evonode type badge, voting-key presence ("Voting key loaded" / "No voting key"), a compact Voting/Owner/Payout key-status indicator, a username-voting status line, and an identity status dot with a text label.
- An empty state explains what a masternode identity is for and offers a primary "Load a masternode" action when none are loaded.
- The Masternodes tab and its nav entry are visible only at the Detailed view interface mode or above; dropping below Detailed view while the tab is active falls back to the Identities screen.

### MN-003: Open a masternode and see its votes [Implemented]
**Persona:** Priya

As a masternode operator, I want to open a node, see its votes, and jump to voting with just that node when needed, so that I can fulfil and check my node's governance role.

- Clicking a card opens a detail view with the keys summary, node actions, the node's type and voting weight, its masternode-list status, and a "This node's votes" table (name, choice, changes left, deadline).
- Everything above the vote rows — the back row, the node header, its actions, the Keys and Danger zone sections, and the votes heading with `Vote with this node` — stays in place; only the vote rows scroll. The sections above take the height they need, up to about 60% of the page when the vote rows need the rest; beyond that they scroll on their own.
- `Vote with this node` opens Masternodes ▸ Votes with the node set limited to that node, shown on the node-set chip. No draft is carried.
- Voting uses the shared durable voting-operation path.
- When no loaded node has a voting key, Votes explains what is missing and offers `Add a voting key` (or `Load a masternode` when no node is loaded).

### MN-004: Remove a masternode [Implemented]
**Persona:** Priya

As a masternode operator, I want to remove a masternode from DET, so that I can stop tracking a node I no longer operate.

- The detail view's "Remove masternode" action sits in a "Danger zone" section, collapsed on every visit to the node, which when opened turns red and states that the action affects this device only and the masternode stays on the network. The action shows a confirmation dialog before proceeding.
- The confirmation explains that removal deletes local private keys and that loading the node again requires its ProTxHash and a private-key backup.
- Confirming forgets the masternode and its associated voter identity, and the card disappears from the list.
- Removal completes off the UI thread. Its outcome and any cleanup warnings remain visible after navigation, identify the affected network, and update the retained node view without affecting another network's nodes.

### MN-005: Keep the everyday surface clean [Implemented]
**Persona:** Alex, Priya

As an everyday user, I want my Identity Hub to show only my personal identities, so that I'm never offered node-operator actions that don't apply to me.

- Masternode/Evonode identities are filtered out of the Identity Hub picker; they still appear on the Masternodes tab.
- The legacy "Load Existing Identity" screen's Identity Type selector now offers User only — Masternode/Evonode loading lives solely on the Masternodes tab (MN-001), removing the earlier duplicate entry point.

### MN-006: Encrypt my node keys at load time [Implemented]
**Persona:** Priya

As a masternode operator, I want to set an optional password when I load my node, so that its private keys are encrypted at rest immediately instead of only after a separate step.

- Leaving the load form's "Encryption password" field blank loads the node's keys unprotected (Tier-1), same as before; a password can be added later from the Key Info screen or the node's detail view.
- Entering a password seals the entered voting/owner/payout keys encrypted-at-rest (Tier-2) at load time.
- The detail view's Keys section is collapsed by default to a one-line summary: the key-role letters, the current protection tier ("Not password protected" / "Password protected"), and a warning when the voting key is missing. Opened, it offers "Add password protection…" only while unprotected.

### MN-007: Withdraw a node's credits [Implemented]
**Persona:** Priya

As a masternode operator, I want to withdraw a node's Platform credits from its detail view, so that I can move its balance to Core without leaving the Masternodes page.

- The detail view's actions row opens the existing Withdraw screen scoped to the selected node (Masternode or Evonode).
- Withdrawing with the owner key forces the destination to the node's registered Core payout address; withdrawing with the transfer/payout key allows any address.
- The Top Up and Transfer actions were removed from this screen; those flows remain available for User identities on the Identities pages.

### MN-008: Manage a node's keys [Implemented]
**Persona:** Priya

As a masternode operator, I want to open the key screen for a node, so that I can view a private key/WIF, sign a message, or add/remove a key.

- The detail view's Keys section, once opened, lists a "Manage keys" button per key, each opening the existing Key Info screen scoped to the node.
- The add-key purpose selector excludes OWNER and VOTING (Core-registered roles that cannot be added via Platform); TRANSFER/AUTHENTICATION/ENCRYPTION/DECRYPTION remain available.

### MN-009: Claim an evonode's token rewards [Implemented]
**Persona:** Priya

As an evonode operator, I want to jump to token-reward claiming from the node's detail view, so that I can collect rewards my evonode earned.

- An Evonode's detail view shows "Claim token rewards ›", routing to the existing Claim Tokens screen for that identity.
- The claim is signed with the evonode identity's own keys; no wallet is needed.
- The action is hidden entirely on a plain Masternode's detail view.

### MN-010: Keep the Masternodes tab consistent across a network switch [Implemented]
**Persona:** Priya

As a masternode operator, I want the Masternodes tab to reset to a clean state when I switch the active network, so that I never act on a node, form, or error that belonged to the network I just left.

- Switching networks while the Masternodes tab is on the List view (including with a filled-but-unsubmitted Load form) returns to the empty List view for the newly active network — no leftover ProTxHash/alias/key input from the previous network's form.
- Error and status banners raised on the previous network (e.g. a failed load, a disconnect notice) are cleared by the switch rather than lingering over the new network's view.
- Verified by manual walkthrough switching Testnet → Mainnet → Testnet from a dirty Load form; each switch landed cleanly on the empty List with no stale data or banners.

### MN-011: Refresh masternode and voting state [Implemented]
**Persona:** Priya

As a masternode operator, I want a Refresh control on the Masternodes tab, so that I can pull the latest node identity and voting state without leaving the page.

- The Nodes list and a node's detail view each expose a Refresh action that re-reads the local cache immediately and dispatches one identity refresh per loaded node (or for the single open node on the detail view).
- The Nodes-list Refresh also queries contests and node vote state when at least one node is loaded. The detail-view Refresh updates only that node. Refresh is a no-op when no node is loaded. Votes has its own refresh action.
- A background refresh keeps contest and vote state current while voting nodes are loaded (see DPN-013).

### MN-012: Switch wallet/identity from the Masternodes header [Implemented]
**Persona:** Priya

As a masternode operator, I want the same page-scoped switcher on the Masternodes header as on other tabs, so that I can see and change the active wallet and the node in view without leaving the page.

- The Masternodes header renders the page-aware breadcrumb with an interactive wallet pill (the funding source for Top Up), which two-way binds with the page's wallet context.
- The third segment is a page-scoped node pill listing every loaded masternode/evonode, two-way bound with the page: opening a card names that node on the pill, and picking a node from the pill opens its detail view. It reads `(no masternode yet)` when none is loaded and `(choose a masternode)` while the grid is open.
- Picking a node there never changes the identity shown on the everyday-user pages (see MN-005's Identity Hub filter) — the node selection is page-scoped, never the app-global identity.
