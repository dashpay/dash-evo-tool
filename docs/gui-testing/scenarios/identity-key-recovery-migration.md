# Scenario: Identity key recovery, migration, and key-placement consistency

**Verifies:** A private key is found, signed with, restored, and removed
consistently regardless of which internal convention filed it; a legacy
(pre-1.0) install's stranded keys can be recovered without re-entering
secrets; the Key Info / "Manage keys" screen is reachable from the standard
identity view and from a masternode's own detail page, and the two never
disagree about a key's role or held-state. (Risk area: #941, #945, #946,
#948 — key-placement-resolution rework, issue #889.)

**Tier justification:** Needs a real, previously-migrated v0.9.3-shaped
identity/masternode fixture, real password-prompt cancel timing, and
cross-screen navigation (masternode detail page ↔ Key Info ↔ identities keys
list) that a no-display harness can't drive end-to-end.

**Run against BOTH builds with this identical procedure** — the baseline and
development binaries selected for the current campaign (record their exact
SHAs in that campaign's own artifacts, not here) — do not skip or alter
steps between runs. Record what actually happens on each build; do not
presuppose which behaviors are "the fix."

Before any step that spends funds, consumes a deposit, or registers a
name, each build needs its own independently-funded equivalent fixture (or
a restored snapshot of the same starting state) — see [A/B build comparison
contract](../README.md#ab-build-comparison-contract).

## Prerequisites

- Network: testnet
- Environment variables (names only):
  - `E2E_WALLET_MNEMONIC` — funded testnet wallet
  - `E2E_MN_PROTX_HASH` — (optional) a testnet masternode ProTxHash this
    wallet controls, for the masternode-side half of this scenario
- A password-protected standalone identity (create one via the identity's
  key-protection settings if none exists) — needed for the password-cancel
  step
- Ideally, an identity/masternode with data left over from a pre-1.0
  install (or one seeded to resemble that state) — if unavailable, note the
  gap rather than fabricating one
- Verify exact widget names during execution — the labels below (e.g.
  "Manage keys", "Restore") describe intent, not a confirmed literal string

## Setup

```bash
S=scripts/gui-testing/session.sh
NAME=identity-key-recovery-mi-$(head -c6 /dev/urandom | od -An -tx1 | tr -d ' \n')   # unique per run
$S check && $S start --name "$NAME"
DATADIR=$($S prepare-profile --session "$NAME")

BIN=<path to the build under test — baseline or development worktree binary>
test -x "$BIN"

DET_CLI=<path to the det-cli built from the same commit as BIN>
test -x "$DET_CLI"
# A fresh profile defaults to Mainnet: select Testnet before the first launch.
env -u MCP_API_KEY DASH_EVO_DATA_DIR="$DATADIR" RUST_LOG=off "$DET_CLI" --standalone network-switch network=testnet
WID=$($S launch --session "$NAME" --bin "$BIN" --det-cli "$DET_CLI")
```

The setup selects Testnet before the first start (a fresh profile defaults to
Mainnet) and `launch` refuses to start otherwise; confirm the **Testnet**
indicator on screen. Drive the window through `$S run --session "$NAME" -- ...`,
close it with `$S stop-gui --session "$NAME"`, check the logs with `$S scan-logs
--session "$NAME"` and end the session with `$S stop --session "$NAME"` (see the
README's [How to run a scenario](../README.md#how-to-run-a-scenario)). In a
script, arm `trap '$S stop --session "$NAME"' EXIT` only after `start` succeeded
and disarm it after the explicit `stop`. For an A/B comparison give each build its
own session and profile.

## Procedure

1. **Keys screen reachability.** Open an identity in the default (least
   advanced) interface level. Look for a way to reach a screen listing the
   identity's keys (e.g. under Settings) without switching to a more
   advanced level and without starting a payment. Record whether it's
   reachable, and from where.
2. **Masternode key screen.** Open a masternode's detail page and look for
   an equivalent "manage keys" entry point. Record what it opens.
3. **Role-label consistency.** Pick a key visible on both the identity's own
   keys list and (if applicable) the masternode detail page. Record the
   role name shown in each place — are they the same wording?
4. **Held-but-unpublished key.** If a key is saved on this device but not
   on any on-chain key list for the identity, look for where the app
   surfaces it. Record whether it's visible/reachable anywhere, and what
   options are offered (view, remove).
5. **Restore stranded keys.** On an identity/masternode with legacy data
   holding keys not yet in the current store, look for a "restore" affordance
   on both the masternode detail page and the identity's own keys screen.
   Trigger it, restore one key, and record: does it now show as held? Does
   the offer narrow or disappear once nothing is left? Run it again and
   record whether it's a safe no-op.
6. **Password-protected restore, cancel path.** On the password-protected
   identity, start a restore and cancel/dismiss the password prompt.
   Record the state of the Restore control afterward — does it look ready
   to try again, or does it look stuck/already-started?
7. **Password prompt necessity.** For a key held in the clear in one place
   and password-protected in another (if your fixture has this shape),
   use/sign with it and record whether a password prompt appears.
8. **Same-numbered-key collision.** If reachable in your fixture (a
   masternode's own record and its linked voting identity sharing a key
   number), enter/paste a private key for one of the two same-numbered keys.
   Record what happens to *both* keys afterward — check each one's own page,
   not just the confirmation banner.
9. **Key removal.** Remove a saved private key. Record: does the key's page
   immediately reflect the removal, or does it require leaving and
   returning? Can the removed key still be revealed/signed with afterward?
10. **Live update while a key's page is open.** With a key's page open,
    trigger a restore or edit for the same identity from elsewhere (a
    second window on the same data dir, or via Back/forward navigation),
    then return to the open key's page and make an edit. Record whether the
    other change survives.

## Safety constraints specific to this scenario

- Use a real WIF/private key only for a throwaway testnet
  identity/masternode fixture — never a mainnet key, never a value pasted
  into a scenario file, report, or commit.
- Step 8 can destroy a key's private half if something goes wrong — rehearse
  first with a fixture that has a recovery path (mnemonic-derived), not a
  hand-imported unique WIF with no backup.

## Expected outcome / pass criteria

Record the observed behavior for each build (baseline, then HEAD) at every
step above, then apply this rule:

- **BLOCKING** only if HEAD behaves *worse than baseline* in the happy path
  described above (e.g. a key that was findable/usable on baseline is no
  longer findable/usable on HEAD; a restore that worked cleanly on baseline
  now corrupts or loses a key on HEAD), or if any step reveals a **data-loss**
  outcome (a key's private half becoming permanently unrecoverable) on
  either build.
- **NOT blocking**: a timing-dependent race *with no data-loss consequence*
  that only sometimes reproduces; a UI glitch with no functional consequence;
  or an issue that reproduces identically on both builds (pre-existing — note
  it, don't block on it). A race that strands or destroys a key's private half
  stays blocking under the rule above, however rarely it reproduces.
- If a step's affordance exists on only one of the two selected builds (e.g.
  the Keys screen or the restore offer is absent on one side), that is a
  feature-presence difference, not a step failure on the build that lacks it
  — record which build has it and compare the behavior only where both do.

## Known gotchas

- Verifying a restored voting key against its actual on-chain address is an
  explicitly deferred follow-up (issue #942) on both builds where the
  feature exists at all — a voting key on an unlinked separate voting
  identity correctly being listed as "cannot be restored automatically" is
  expected, not a defect.
- A voting key stored directly on the identity's own record (rather than a
  separate voting identity) can, when saved/removed by hand, affect a
  same-numbered voting key on a linked voting identity. Never treat that as
  expected upfront on either build: if it leaves a key's private half
  unrecoverable it is the data-loss outcome step 8 exists to catch, and stays
  **BLOCKING** regardless of which build shows it. Compare the observed
  behavior across the two selected build SHAs, and record any confirmed
  exception — with the evidence for it — in that campaign's own artifacts. In
  every case, re-open the keys list after such a save/removal and check every
  key still reads as expected.

<sub>🤖 Co-authored by [Claudius the Magnificent](https://github.com/lklimek/claudius) AI Agent</sub>
