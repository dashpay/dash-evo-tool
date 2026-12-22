# Scenario: Startup storage gate and SPV sync cancellation

**Verifies:** that the first GUI launch of a prepared profile blocks the UI behind exactly one storage-preparation
gate which always releases, that chain sync only starts after that gate has released,
and that cancelling the SPV sync overlay is a deliberate two-step choice in which no
single keypress or reflexive click ever disconnects the wallet.

**Tier justification:** the behavior under test is the boot sequence itself — the
ordering between wallet-backend wiring, the legacy `data.db` drain and chain sync, and
the real wall-clock window during which the UI is blocked. `kittest` drives an
in-process harness with no display and no network, so it can assert the overlay's
widget state but cannot observe whether the real app releases the block, how long a
real user waits, or whether sync genuinely starts only afterwards. The migration and
first-run branches also depend on on-disk state a real launch creates.

## Prerequisites

- Network: testnet for the sync-cancellation part; the storage-gate part is
  network-independent and is also checked on the app's own first-run default.
- Environment variables (names only — see the project's `.env` /
  `tests/backend-e2e/README.md` for where real values come from):
  - `E2E_WALLET_MNEMONIC` — the wallet restored for the "gate with real wallet state"
    pass. Not needed for the first-run pass.
- A legacy `data.db` is needed only for the migration variant (step 5). If none is
  available, record that variant as NOT COVERED rather than fabricating one.
- Keep every ancestor of the data directory owner-only (see "Known gotchas"): the
  wallet storage logs a warning for a folder other accounts could replace.

## Setup

```bash
S=scripts/gui-testing/session.sh
NAME=startup-gate-$(head -c6 /dev/urandom | od -An -tx1 | tr -d ' \n')   # unique per run
$S check && $S start --name "$NAME"
DATADIR=$($S prepare-profile --session "$NAME")   # a fresh 0700 directory with .env

TARGET_DIR=$(cargo metadata --format-version 1 --no-deps | \
  python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
BIN="$TARGET_DIR/debug/dash-evo-tool"
DET_CLI="$TARGET_DIR/debug/det-cli"  # cargo build --bin det-cli --features cli
test -x "$BIN" && test -x "$DET_CLI"
det() { env -u MCP_API_KEY DASH_EVO_DATA_DIR="$DATADIR" RUST_LOG=off "$DET_CLI" --standalone "$@"; }

det network-info                                   # record the fresh default network (step 6)
det network-switch network=testnet                 # never start the GUI on Mainnet

date -Ins   # record the launch instant; the gate's duration is measured against it
WID=$($S launch --session "$NAME" --bin "$BIN" --det-cli "$DET_CLI")
```

**Coverage limit.** `det-cli network-switch` can start the wallet backend on the profile,
and that start runs storage preparation (the legacy `data.db` drain included) before the
GUI starts; when the saved network is already Testnet, `network-switch` returns early and
`network-info` starts no backend, so the drain can still run at the GUI start. Where the
preparation ran therefore depends on the saved network: record where it was observed
(launch log lines, banner). A pristine cold boot (the app's first start on a directory
nothing has touched) is **NOT COVERED** by this procedure: record it as NOT COVERED
rather than claiming it.

The `$S` and `$NAME` of Setup drive the window and the teardown: close the app with
`$S stop-gui --session "$NAME"`, check the logs with `$S scan-logs --session "$NAME"` and
end the session with `$S stop --session "$NAME"` (see the README's [How to run a
scenario](../README.md#how-to-run-a-scenario)). In a script, arm `trap '$S stop --session
"$NAME"' EXIT` only after `start` succeeded and disarm it after the explicit `stop`.

## Procedure

### 1. First launch on a prepared profile — the gate raises and releases

1. Launch on the new profile prepared in Setup (not a pristine boot; see the coverage
   limit). Start a wall-clock timer at launch.
2. Watch the window from the moment it maps. Note whether a blocking progress overlay
   is shown, what it says, and whether anything behind it is clickable while it is up.
3. Wait until the overlay lowers on its own. Record how long that took. Do not click
   anything until it has lowered.
4. Confirm the app is now interactive: the left navigation responds and a screen other
   than the one first shown can be opened.
5. Read the launch log and record, in order, the storage-preparation lines and the
   first line showing chain sync starting. The point of this step is the **ordering**,
   not the exact wording.

### 2. Which network a fresh install starts on

6. Record the network a fresh data directory selects for itself from the `det network-info`
   output taken in Setup before the switch (the GUI is never started on Mainnet), then read
   the network selector and confirm Testnet. Do not assume; read it. Say in the report that
   this profile was prepared by `det-cli` first (see the coverage limit).

### 3. Launch with real wallet state

7. Fully close the app with `$S stop-gui --session "$NAME"` and confirm the process has
   exited.
8. Relaunch against the **same** data directory (`WID=$($S launch --session "$NAME" --bin
   "$BIN" --det-cli "$DET_CLI")`), restore the wallet from `E2E_WALLET_MNEMONIC` through
   the app's own import flow, then close again with `$S stop-gui --session "$NAME"`.
9. Relaunch a third time with `launch` against that now-populated data directory and
   repeat steps 1–5. Record whether the gate takes noticeably longer than on the freshly
   prepared profile of step 1 and whether it still releases without intervention. (A
   pristine cold boot stays NOT COVERED; see the coverage limit.)

### 4. The SPV sync overlay's Cancel is two-step

Perform on the launch from step 9, while chain sync is still running.

10. Locate the sync overlay's own action row. Record every button label on it, and record
    whether the rest of the app responds while the block is up (try a left-navigation entry).
    Expect exactly one control, a Cancel that only asks — the block is meant to hold the app
    until the sync episode ends.
11. Press **Enter**, then **Escape** (separately, one at a time, re-observing between
    them). Record what each key does. Neither may disconnect the wallet on its own.
12. Activate the row's **Cancel** control. Record what appears. Record which control
    holds keyboard focus at that moment.
13. With the confirmation on screen, press **Enter**. Record the result.
14. Bring the confirmation back if step 13 dismissed it, then choose the option that
    keeps syncing. Confirm sync is still running afterwards — check the connection/
    sync indicator, not only the overlay.
15. Bring the confirmation back once more and choose the option that stops syncing.
    Record what the app then shows and whether the log agrees that sync stopped.
16. Follow whatever route the confirmation named for starting again, and confirm sync
    can in fact be restarted from there.

### 5. Migration variant (only if a legacy `data.db` is available)

17. Seed a new profile with a legacy `data.db` before the first `det-cli` call in Setup,
    then launch. Whether the drain runs during the CLI preparation or at the GUI start
    depends on the saved network (see the coverage limit): record which one it was.
    `det()` sets `RUST_LOG=off`, so run the first `network-switch` with `RUST_LOG=info`
    and `2>"$DATADIR/det-cli-migration.log"`; `scan-logs` covers that file.
18. Record the outcome: the data migrated once, where the migration was reported (CLI
    preparation or the GUI start), whether any banner is raised about it, and whether the
    gate still releases without intervention.
19. Relaunch once more against the same directory and confirm the migration work is not
    repeated and no banner reappears.

## Safety constraints specific to this scenario

- This scenario broadcasts nothing and moves no funds. If any step appears to offer a
  transaction, that is a deviation — stop and record it rather than proceeding.
- Never launch against a data directory outside the scenario's own session profile, and
  never against a display that could be a real person's desktop (see Setup).
- Step 15 disconnects the wallet deliberately. Do it last within its build's pass, so
  nothing after it inherits a disconnected wallet unnoticed.
- Do not type the mnemonic on a command line or leave it visible in a captured
  screenshot. Capture before typing, or after the field is cleared.

## Expected outcome / pass criteria

Per the A/B build comparison contract in the [README](../README.md#ab-build-comparison-contract),
run the identical procedure against both binaries. A finding is **blocking** when the
development build is worse than the baseline build from the user's perspective in this
happy flow, or when any step loses data. It is **not blocking** when it reproduces
identically on both builds (pre-existing — record it, do not report it as a
regression) or when it is timing noise with no user-visible effect. Reproduce anything
about to be called blocking at least twice.

Step by step, "it worked" means:

- **1–4**: the block is raised at most once, the UI behind it cannot be operated while
  it is up, and it lowers **on its own** with no user action. The app is fully
  interactive afterwards. A gate that never lowers, needs a click to lower, or lowers
  into a half-initialized app (screens present but erroring) is a failure. Record the
  duration on both builds; a large regression in how long the user is blocked is a
  user-visible regression even when the gate eventually releases.
- **5**: storage preparation completes **before** the first chain-sync line. Sync
  starting while preparation is still running is a failure of the property under test.
- **6**: whichever network is reported, it is recorded, not assumed. This step exists
  because a wrong assumption here has previously caused a healthy fixture to be
  misdiagnosed as dead — see "Known gotchas".
- **10**: while the block is up, the action row offers **exactly one** control, and it is a
  Cancel that only asks. There is deliberately **no** affordance for dismissing the block while
  leaving the sync running: blocking until the episode reaches Synced or Error is the intended
  design, and an extra "continue in the background" style control appearing here would be the
  deviation to report, not its absence. The rest of the app is expected to be inert meanwhile —
  a left-nav entry that responds while the block is up is a failure.
- **11**: neither Enter nor Escape stops the sync by itself. Either may open the
  confirmation or do nothing; neither may disconnect. A single keypress that
  disconnects the wallet is a failure.
- **12**: the Cancel control **asks** rather than acting. The question names both the
  consequence and the way back, and keyboard focus rests on the option that keeps
  syncing.
- **13**: Enter on the confirmation resolves to **keep syncing**. Enter resolving to
  stop is a failure — that is the exact defect the two-step design exists to prevent.
- **14**: after keeping, sync is demonstrably still running — and the block is expected to be
  back up. "Keep syncing" returns the user to the block; it does not release the app.
- **15–16**: stopping is honoured, the app says so, and the route the question named
  really does restart sync. A confirmation that names a route which does not work is a
  failure of the message, not only of the flow.
- **17–19** (if run): the migration is reported where it ran (when that is the GUI start,
  the gate reports it), the gate still releases on its own, and
  the second launch neither repeats the work nor re-raises the banner. Repeating
  migration work on every launch is a failure.

Any Rust panic (`location=…`) in `det.log` / `det-stderr.log` for either build fails
the scenario regardless of what the screen showed.

## Known gotchas

- **The wallet storage only warns about an unsafe ancestor folder.** An ancestor of the
  data directory that is group- or other-writable without the sticky bit, or owned by
  an account other than you or root, is reported in `det.log` as a warning naming the
  folder; startup continues. A root-owned sticky directory such as `/tmp` (mode `1777`)
  is not reported.
- **A fresh data directory does not start on testnet.** Read the network selector
  before concluding a fixture is dead; a zero balance or a "masternode not found" on a
  fresh install is far more often the wrong network than a broken fixture.
- **The window opens at 800×600 and clips controls**, including parts of the overlay's
  action row. Resize immediately after launch and before any interaction, otherwise a
  button can be judged absent when it is merely below the fold.
- **Confirmation dialogs can self-dismiss on a very fast synthetic click** (the shared
  `clicked_outside_window()` helper in `src/ui/helpers.rs`). If the Cancel confirmation
  flashes shut the instant it opens, separate the opening action and the next click by
  a frame and retry before recording it as a defect — and note which way a dismissal
  resolved, since a dismissal that stops the sync would defeat the two-step design.
- **The overlay is lowered and re-raised when its action row changes** between the
  progress row and the confirmation row. A screenshot taken during that swap can catch
  a frame with no overlay at all; take a second one before concluding the block was
  released.
- **The block holds the whole app until the sync episode ends, and that is intended.** An armed
  episode (boot auto-start, the Networks screen's Connect button, post-onboarding auto-start)
  blocks until the connection state reaches Synced or Error; the only user-facing exit is the
  confirmed Cancel. A full first sync can therefore hold the app for several minutes. Switching
  networks from the Networks screen disarms the episode, so a sync started that way does **not**
  block. Do not file the blocking itself as a defect — record the duration, and file only a block
  that never releases, releases into a broken app, or can be escaped by a single keypress.
- **Check the log, not only the screen.** A crash or a failed migration does not always
  surface in the UI. Read `det.log` and `det-stderr.log` in the scenario's own data
  directory for both builds.

<sub>🤖 Co-authored by [Claudius the Magnificent](https://github.com/lklimek/claudius) AI Agent</sub>
