# Scenario: <short descriptive name>

**Verifies:** one sentence — the specific behavior/assumption this scenario proves or disproves.

**Tier justification:** why this can't be a `kittest` test (e.g. needs live
network timing, needs a real broadcast, spans a flow `kittest` doesn't cover).

## Prerequisites

- Network: <testnet / mainnet — default testnet, justify if not>
- Environment variables (names only — see the project's `.env`/`tests/backend-e2e/README.md`
  for where real values come from):
  - `VAR_NAME` — what it is
- Any other precondition (e.g. "a registered masternode with a nonzero credit balance")

## Setup

```bash
S=scripts/gui-testing/session.sh
NAME=template-$(head -c6 /dev/urandom | od -An -tx1 | tr -d ' \n')   # unique per run
$S check && $S start --name "$NAME"
DATADIR=$($S prepare-profile --session "$NAME")

# ... any .env adjustments this scenario needs ...

TARGET_DIR=$(cargo metadata --format-version 1 --no-deps | \
  python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
BIN="$TARGET_DIR/debug/dash-evo-tool"
test -x "$BIN"

DET_CLI="$TARGET_DIR/debug/det-cli"  # cargo build --bin det-cli --features cli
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

Describe steps by what to look for (label/role), not pixel coordinates —
scenarios should survive minor layout changes.

1. ...
2. ...

## Safety constraints specific to this scenario

- (e.g. "cap withdrawal amount at 10% of available balance")
- (e.g. "use the owner-key path so the destination is consensus-forced, never a typed address")

## Expected outcome / pass criteria

What "it worked" looks like — exact banner text, a specific screen state, a
specific log line. Be precise enough that a future run can tell pass from
fail without guessing.

## Known gotchas

Anything non-obvious discovered while running this — timing quirks, an
unexpected intermediate screen, a naming mismatch between the plan and the
real UI. Keep this section updated; it's the most valuable part of the file
after the first real run.

<sub>🤖 Co-authored by [Claudius the Magnificent](https://github.com/lklimek/claudius) AI Agent</sub>
