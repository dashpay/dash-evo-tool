# Scenario: Dates in local time and light-mode readability

**Verifies:** how dates and times are presented across screens (zone, format)
and whether all text is readable in light and dark theme. (Risk area: #1052,
#1053.)

**Tier justification:** Needs real rendering in both themes and a non-UTC host
time zone; pixel colours cannot be judged in the in-process harness.

**Run against BOTH builds with this identical procedure** — the baseline and
development binaries selected for the current campaign (record their exact
SHAs in that campaign's own artifacts, not here). Describe what you observe
on each build without assuming which one is "correct", and note where a
control or screen exists on only one build (a feature-presence difference,
not a step failure).

All steps are read-only.

## Prerequisites

- Network: testnet, with data that has dates: wallet transactions, an
  identity with token claims or withdrawals, a proof-verification result in the
  GroveSTARK tool, and (optional) a contested name or request
- App time zone set to a non-UTC zone: the session ignores the caller's `TZ`, so
  pass it to `launch` (`--env TZ=Pacific/Auckland`, as in Setup); record it
- Verify exact labels during execution

## Setup

```bash
S=scripts/gui-testing/session.sh
NAME=dates-and-light-mode-$(head -c6 /dev/urandom | od -An -tx1 | tr -d ' \n')   # unique per run
$S check && $S start --name "$NAME"
DATADIR=$($S prepare-profile --session "$NAME")

BIN=<path to the build under test — baseline or development worktree binary>
test -x "$BIN"

DET_CLI=<path to the det-cli built from the same commit as BIN>
test -x "$DET_CLI"
# A fresh profile defaults to Mainnet: select Testnet before the first launch.
env -u MCP_API_KEY DASH_EVO_DATA_DIR="$DATADIR" RUST_LOG=off "$DET_CLI" --standalone network-switch network=testnet
WID=$($S launch --session "$NAME" --bin "$BIN" --det-cli "$DET_CLI" --env TZ=Pacific/Auckland)
```

The setup selects Testnet before the first start (a fresh profile defaults to
Mainnet) and `launch` refuses to start otherwise; confirm the **Testnet**
indicator on screen. Drive the window through `$S run --session "$NAME" -- ...`
and close it with `$S stop-gui --session "$NAME"` (README, "How to run a
scenario"); end the session with `$S stop --session "$NAME"`. For an A/B
comparison give each build its own session and profile.

Resize the window (see the README's "Known UI/environment quirks") before
judging layout. Run `$S scan-logs --session "$NAME"` after each run.

## Procedure

1. **Dates.** Open each screen that shows dates: wallet transactions, token
   claims, withdrawals, the GroveSTARK proof result, username/request views,
   contest deadlines. For each record the exact date text, the zone
   indication and the order of fields.
2. **Typed time.** In the vote confirmation's specific-time option (see the
   votes-hub scenario) record the zone wording and offset shown next to the
   time field.
3. **Light theme.** Switch to light theme in Settings. Visit the Identities
   Usernames list, a username payment review, the Masternodes vote view and a
   node detail. Record any heading, name column, summary or button label that is
   not visible, and spinners that are invisible.
4. **Dark theme.** Repeat step 3 in dark theme.
5. **Control glyphs.** In light theme, hover/press checkboxes, radio buttons
   and focused controls; record whether tick or dot marks are visible.

## Safety constraints specific to this scenario

- Read-only.

## Expected outcome / pass criteria

Record screenshots from each build for steps 1, 3 and 5 side by side.

- Invisible or low-contrast text, or a control mark that became invisible,
  on one build only, is a difference to classify under the contract; so is a
  date shown in a different zone on the two builds for the same instant.

Apply the [A/B build comparison contract](../README.md#ab-build-comparison-contract):
its blocker rule decides what blocks, and its equivalent-fixture rule applies
to every step marked **MUTATES** below.

## Known gotchas

- Mixed UTC and local dates on the older build are expected to be recorded as
  observations, not judged in advance.
- Daylight-saving transitions make a time ambiguous or nonexistent; avoid
  those dates when comparing.

<sub>🤖 Co-authored by [Claudius the Magnificent](https://github.com/lklimek/claudius) AI Agent</sub>
