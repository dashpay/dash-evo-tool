# Scenario: Shielded feature availability right after platform sync

**Verifies:** The app detects the connected network's protocol version
successfully after SPV/platform sync completes, so shielded send/receive/
shield/unshield become available as soon as the network supports them,
without a spurious generic error banner as a side effect of that detection.
(Risk area: #936, #938.)

**Tier justification:** This is specifically about a real live-network
proof-verification call succeeding or failing against the actual connected
testnet — it cannot be simulated without a real SPV sync and a real
protocol-version-detection round trip.

**Run against BOTH builds with this identical procedure** — the baseline and
development binaries selected for the current campaign (record their exact
SHAs in that campaign's own artifacts, not here).

Before any step that spends funds, consumes a deposit, or registers a
name, each build needs its own independently-funded equivalent fixture (or
a restored snapshot of the same starting state) — see [A/B build comparison
contract](../README.md#ab-build-comparison-contract).

## Prerequisites

- Network: testnet
- Environment variables (names only):
  - `E2E_WALLET_MNEMONIC` — funded testnet wallet
- Verify exact banner/error wording during execution rather than assuming
  the text below is literal

## Setup

```bash
S=scripts/gui-testing/session.sh
NAME=platform-shielded-availa-$(head -c6 /dev/urandom | od -An -tx1 | tr -d ' \n')   # unique per run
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

1. **First launch.** Launch the app on the new profile from Setup. `det-cli
   network-switch` can already have started the wallet backend on it (storage
   preparation and a sync start; it returns early when Testnet is already saved), so
   "no prior sync state" may not hold: record whether it did. A cold sync from a pristine
   profile is **NOT COVERED** by this procedure. Wait for SPV sync to complete. Record whether any generic
   error banner (e.g. "An unexpected error occurred") appears purely as a
   side effect of sync completing.
2. **Shielded action availability.** Once sync completes, record whether
   Shield, Unshield, Send Privately (shielded), and shielded Receive are
   reachable/enabled.
3. **Send-fee estimate.** Open a Send flow and record whether a fee
   estimate is shown, and whether it appears to update or stays fixed at a
   default value.
4. **Network interruption during detection.** If you can simulate a brief
   network outage right at startup, record whether the app keeps retrying
   detection (shielded stays unavailable but the app doesn't misbehave) or
   assumes a version without confirmation.
5. **Restart after successful detection.** Restart the app once shielded
   features were confirmed available, and record whether they remain
   available immediately on the next launch.

## Safety constraints specific to this scenario

- None beyond the standing rules.

## Expected outcome / pass criteria

Record the observed behavior for each build at every step, then apply this
rule:

- **BLOCKING** only if HEAD is worse than baseline in the happy flow (e.g.
  shielded features activate correctly after sync on baseline but stay
  silently disabled on HEAD, or vice versa in a way that matters for this
  release; a spurious error banner appears on HEAD where baseline was
  clean), or a **data-loss** outcome (unlikely for this scenario, but note
  if found) on either build.
- **NOT blocking**: a difference in exactly which internal call detects the
  protocol version, as long as the user-visible outcome (shielded features
  available when the network supports them, generic error banner absent) is
  the same or better on HEAD; an issue reproducing identically on both
  builds.
- If shielded features never activate after sync on one of the two selected
  builds but do on the other, record that factually as an observed difference
  between the builds — do not assume either direction was intended, and apply
  the blocker rule to the user-visible outcome rather than to a presumed fix.

## Known gotchas

- The fee estimate may legitimately keep using a "last known rate" rather
  than a freshly fetched one on HEAD — this is a documented temporary
  limitation of the fix, not itself a defect, as long as it's not worse than
  baseline's own fee-estimate behavior.
- If testing via MCP/CLI tools rather than the GUI, the same underlying
  protocol-version-caching code path applies — a caching bug here previously
  affected `mcp::resolve`-backed tools too.

<sub>🤖 Co-authored by [Claudius the Magnificent](https://github.com/lklimek/claudius) AI Agent</sub>
