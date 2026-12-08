# Token tutorial source toolkit

Maintain the English token tutorial here when the application changes. The
deliverable is one video with six chapters.
This directory contains source, tests and explicit input mappings. Recordings,
validated narration, fonts, private profiles and rendered deliveries stay outside
Git. A fresh checkout can plan narration, generate branded slides and assemble
newly supplied footage; it cannot recreate live blockchain outcomes from source.

Chad G. P. Taylor uses **Cedar**; Ewa Dashwood uses **Nova**. These voices are
declared under `speakers` in `dialogue.json`; narration planning, reuse and media
validation all use those declarations. Narration uses the
remote `gpt-audio-1.5` service; there are no local model weights. The default mode
of each narration CLI is offline. `--execute` is an explicit paid operation.
Do not execute narration merely to check this toolkit.

## Sources and provenance

| File | Role |
|---|---|
| `scenario/dialogue.json` | Canonical 54 ordered scenes, six chapter ranges, current screen/control plans and speaker turns. Edit this source for future tutorials. |
| `scenario/dialogue.txt` | Readable English rendering, deterministically generated from the JSON. |
| `scenario/scenario.txt` | Current non-spoken scene plan; its actual SHA-256 is recorded by the canonical JSON. |
| `scenario/current-walkthrough.md` | Reusable scene/control/help checklist, pinned source anchors, worked formulas and pending live gates. |
| `scenario/accepted-media.json` | Archival mapping of 278 old takes and the historical visual edit. Incompatible with the refreshed source; do not reuse or update its hashes. |
| `scenario/accepted-combined.en.srt` | Accepted measured captions including the three-second silent opening; reference only, never timing for new audio. |
| `scripts/` | Offline-first narration, semantic GUI capture, media assembly and regression tests. |
| `assets/` | Small official logo, editable slide sources, font license and eight emission-example recipes. No font binaries. |
| `examples/project.json` | Executable configuration for a new private edit under ignored `local/`. |

The current source targets DET `77c2a6c92e0d136dcb1be616277bbe1d4a9ed94c`
and Platform `575d961fe0c54bd7e01a3cf3823494e58c6c4fdb`. Original source anchors
and partial GUI/help evidence retain DET `975993070d0061f506c0b6a2ec650df4ec18f555`.
The fixed-policy registration passed on that base; exact CloudPoint preparation
and registration passed on DET77c2a6c. Eleven export GUI checks passed on
[PR1178](https://github.com/dashpay/dash-evo-tool/pull/1178); four receipt-navigation
checks passed on [PR1179](https://github.com/dashpay/dash-evo-tool/pull/1179).
Recovery branches and the other stated live gates remain unverified. The fixed
QA receipt uses a separate name from illustrative CloudCredit; the advanced
receipt is CloudPoint. This source is not approved for recording, audio generation
or provider API calls. See [author notes](scenario/dialogue-author-notes.md) and the
[current walkthrough](scenario/current-walkthrough.md).

Historical dialogue SHA-256
`88e140a8c3c11a46811c081b94015eca896d51ff927180f19225e5302a712abc`
covered DET `32f8ede362bd0b4e02b641f022ad6d88b0087a48`. Its accepted media and
subtitles remain unchanged for archival provenance. Their source hashes must
reject use with the current dialogue; old approval and old footage do not verify
the refreshed application. No take reuse is authorized for this refresh.

## Dependencies and private workspace

Use the system `/usr/bin/python3`, not pip or a virtual environment. Python 3.11
or newer is required: the scripts use `hashlib.file_digest`, so Ubuntu 22.04's
Python 3.10 is too old (Debian 12 and Ubuntu 24.04 qualify). On Debian or Ubuntu
the operator can install the required packages with apt:

```sh
sudo apt install python3 python3-pytest python3-pil python3-matplotlib \
  ffmpeg xvfb openbox xdotool scrot x11-utils dbus-x11 at-spi2-core python3-pyatspi
```

Slide/chart rasterization also requires a local Chromium-compatible browser
(`google-chrome` by default; `--browser chromium` selects another executable).
Supply an external font file. For the original appearance use Montserrat variable
from the source named in `assets/ATTRIBUTION.txt`; its license is included. A
system font also works, with its actual license and publication credits updated
in the private media manifest. No network is used to render slides or charts.

Run the following from `tools/token-tutorial/`:

```sh
TOOL=$PWD
umask 077
python3 scripts/project.py prepare examples/project.json
python3 scripts/project.py transcript scenario/dialogue.json > local/dialogue.txt
```

This creates `local/media.json`, a frozen `local/scenario.json`, and empty capture,
slide and evidence directories. `prepare` refuses an existing edit. Relative
configuration paths resolve from the configuration file; media paths resolve
from the media manifest, regardless of the working directory. To use external
storage, create a private config with absolute `scenario`, `work`, and
`font_license` paths. Use a fresh work directory for each approved source revision;
keep old snapshots and journals. Set `TMPDIR` to a sufficiently large private
scratch directory before rendering; the system temporary directory is the default.

## Updating the scenario after an application change

1. Record the DET commit, actual binary SHA-256, Platform dependency revision,
   network and test date in a private production record. Inspect the live source,
   especially `src/ui/tokens/tokens_screen/creator/`,
   `src/model/token_creator/`, `src/ui/state/token_creator.rs`, and
   `src/backend_task/tokens/creator_registration.rs`. Locate renamed modules
   with `rg --files`. The seven-section workspace has no Simple/Advanced toggle.
2. Compare controls against every scene's `controls` and `screen` fields. Include
   hidden/advanced options, defaults, units, selectors, locks, validation and the
   exact final configuration. Check protocol behavior against the pinned Platform
   evaluator and validators, not just help text. The emission generator's links
   identify its original primary sources; review them for the new revision.
3. Update `dialogue.json` in place, preserving scene identifiers and the six
   chapter ranges unless deliberately revising the format. The ranges must cover
   every scene once, in order. Only scene `turns` are spoken. Synchronize `scenario.txt` and `current-walkthrough.md`
   with the scene controls, source anchors and evidence states. Recompute
   `source.scenario_sha256` from the actual `scenario.txt` bytes and update the
   word counts from the spoken turns. Regenerate the readable source:

   ```sh
   python3 scripts/project.py transcript scenario/dialogue.json > scenario/dialogue.txt
   ```

4. Have a different reviewer audit text against actual source/control coverage,
   mathematics, irreversible policies and intended demonstrations. Record the
   approved scenario SHA-256 and findings outside the repo. Observe changed GUI
   outcomes before presenting them as results. Approval of an old script is not
   approval of a changed hash.
5. Prepare a fresh edit using a private config pointing to the updated source.
   This refreshed source must not reuse the accepted historical takes. Any future
   narration or reuse decision requires its own explicit authorization.

## Reuse and narration planning

All **278 historical turns already have audio** for the old source only. None is
approved for this rewritten scenario. In particular, 46 manually made takes
from the historical first episode remain `planned` in the historical batch
journal. Replaying that journal would pay for duplicates. Preserve the explicit accepted mapping
for archival inspection only.

If the operator has the original production files, restore their `audio/`,
`assets/slides/`, `video/` and metadata directories under `local/archive/`, retaining
their relative layout. The archive mapping describes those historical inputs;
its source hash intentionally does not match the current dialogue.
No external host is required. To inspect historical provenance, preserve an old
JSON snapshot privately and point a private archive manifest at that snapshot,
retaining the original `scenario_sha256`. Rebase relative paths in the copied
manifest against its new directory so they still identify the restored files. Do not repoint the accepted archive to
the refreshed dialogue or bypass a hash mismatch.

```sh
python3 scripts/batch_narration.py local/scenario.json --output local/narration
```

`reuse` uses the selected manifest's segment/turn mapping, not filename guesses.
It checks the old scenario hash, speaker, voice, exact text and per-turn hash,
current instructions, provider finish reason/transcript, PCM/WAV bytes and stored
checksums. It copies verified `ready/` data into a private journal and reports
rejected IDs. Changed turns remain planned; existing ready/failed attempts are
never reset. Missing raw responses or instruction provenance prevent automatic
reuse. Review the original take and recover its provenance offline, or explicitly
approve replacement of that particular turn; a filename alone is insufficient.

The batch journal is atomically saved and locked with `flock`; at most five
requests run concurrently. Re-running planning validates saved takes and skips
ready jobs. A source/helper hash change requires a fresh journal. The general
reuse tool can preserve unchanged turns when separately
authorized for a future project; it is not approved for this rewrite. The source
snapshot and per-turn checks must remain intact. Never edit a journal to turn a
failed attempt back into planned.

Inspect `selection.pending_requests`, job IDs and hashes before paid work.
The manifest summarizes known token usage and an **informative historical pricing
formula**, not a preflight quote. Before spending, verify current model access,
prices and a budget in the provider dashboard; missing response usage is unknown
cost. The default zero baseline excludes earlier production sessions.

Only after independent script approval, human listening of reusable takes, and
explicit budget approval, set `OPENAI_API_KEY` in the process environment (never
in Git, a command transcript or JSON). The single-take CLI additionally accepts
an explicit `--key-file`; it parses assignments without executing the file. Its
`--execute` also requires `--approved-script-sha256` with the SHA-256 of the
approved script file, checked before credentials are loaded, and `--speaker
teacher|learner`. Persona instructions follow the speaker's role, never the voice.
Neither tool searches implicit credential locations.

```sh
# PAID: replace both placeholders from the reviewed offline plan.
python3 scripts/batch_narration.py local/scenario.json --output local/narration \
  --ids CHANGED_JOB_ID --execute --approved-script-sha256 APPROVED_SHA256
```

The exact source hash plus `--execute` are required. There are no automatic paid
retries. An uncertain network result remains failed; inspect its saved response
and account usage first. For a complete saved response, `openai_voice.py SOURCE
NEW_TAKE --recover-from FAILED_TAKE --voice JOB_VOICE` validates it offline. Replace `JOB_VOICE` with the voice
assigned to that narration job (including Nova for Nova turns). Recovery
never changes the old attempt; explicitly map the newly validated take into the
private media manifest after human listening. Do not run `import-audio` again
against the failed journal: it still marks that attempt failed. Run
`python3 scripts/media/media.py plan local/media-with-audio.json`, then
`python3 scripts/media/media.py build local/media-with-audio.json local/recovered-delivery`
with the manually corrected manifest and a fresh output directory.
Only when another charge is
approved use `--retry-failed EXACT_FAILED_ID --execute
--approved-script-sha256 APPROVED_SHA256`. A different directory is not permission
to repeat an uncertain request. Retain all journals and raw responses privately.

## Branded slides and numerical examples

```sh
FONT=/absolute/path/to/Montserrat-variable.ttf
python3 assets/slides/render-slides.py --font "$FONT" --output local/slides
python3 assets/emission-examples/generate.py --font "$FONT" --output local/emission-examples
```

Outputs must be empty. Add `--browser chromium` when appropriate. Browser
sandboxing stays enabled by default; `--no-sandbox` is available only when an
operator deliberately uses an isolated restricted desktop. Generated SVGs refer
to the external font; generated PNGs are self-contained. The opening includes the
AI mistake disclosure. It precedes narration with **three seconds of silence**.

Scenes 01/02/50 have small editable editorial SVGs. Update these when their script
or final policies change. The eight emission charts are explanatory calculations,
not a live Platform evaluator: re-audit recipe parameters and rounding against the
new Platform revision. Show charts alongside actual recorded controls and identify
editorial explanations visibly; never replace a failed operation with a claimed
success. Captures can include these charts via an operator-reviewed local edit,
or point a whole explanatory scene's visual at its generated native Full HD PNG.

## Record the actual application

Read [the GUI testing rules](../../docs/gui-testing/README.md) first. Build or
obtain the app from the pinned DET revision named above, not from the branch
that carries this toolkit: that branch need not contain the Creator workspace
the lesson describes. Cargo's `metadata --format-version 1 --no-deps` reports
its actual `target_directory`. Copy the reviewed binary's SHA-256 from the
private production record (step 1 above); never compute it from whichever
binary is currently at the path. Keep a new private profile outside public assets.
Import/unlock keys while recording is stopped. Never capture a recovery phrase,
private key, password, credential dialog, environment file or live user database.

Run a checked, isolated launcher in one terminal:

```sh
BINARY=/absolute/path/to/dash-evo-tool
PROFILE=/absolute/private/path/to/tutorial-profile
BINARY_SHA256=REVIEWED_SHA256_FROM_PRODUCTION_RECORD
python3 scripts/gui/launch.py --check --binary "$BINARY" \
  --binary-sha256 "$BINARY_SHA256" --profile "$PROFILE" \
  --config ../../.env.example --evidence "$TOOL/local/evidence"
dbus-run-session -- python3 scripts/gui/launch.py --binary "$BINARY" \
  --binary-sha256 "$BINARY_SHA256" --profile "$PROFILE" \
  --config ../../.env.example --evidence "$TOOL/local/evidence"
```

The launcher reserves a new local X display (default `:100`), verifies the binary,
refuses unrelated nonempty profiles and writes a private session manifest. The
display accepts only clients holding a fresh per-session cookie; its private
Xauthority path is recorded in the manifest and removed when the launcher exits.
DET is forced onto that X11 display even when started from a Wayland desktop.
The GUI helper acts only on the live process, window and accessibility
registration recorded in a complete manifest. Verify
fullscreen/capture bounds manually before filming. It terminates only processes
it spawned. Do not recompute the expected hash after an unreviewed binary change.

**Select Testnet before anything else.** A fresh profile starts on Mainnet, and
the copied `.env.example` configures endpoints without choosing the network.
With recording stopped, open Settings, switch to Testnet and confirm DET shows
Testnet before importing or loading an identity, funding it or recording. DET
restores the network saved in the profile, so repeat this check every time a
profile is resumed. Stop if DET shows any other network.

In another terminal, list observed semantic labels, then author a small scene
JSON using `scripts/gui/smoke.json` as the structural example. Its labels assume
an empty test profile and must be replaced with the observed current labels.

```sh
python3 scripts/gui/gui.py --session local/evidence/session.json list
python3 scripts/gui/gui.py scene scripts/gui/smoke.json
python3 scripts/gui/gui.py --session local/evidence/session.json \
  --evidence local/evidence scene local/scene-03.json \
  --execute --record local/captures/03.mkv
```

Scene dry-run reads JSON without touching a GUI. Supported steps are exact-label
`wait`, `wait_absent`, `click`, `screenshot` and bounded `hold`. Capture uses real
Full HD X11 frames. Missing/ambiguous accessibility state stops the action;
absence cannot succeed after losing the app. The helper intentionally does not
automate secret entry. Prepare fields manually with recording stopped as needed.

For manual preparation, keep the launcher running and open a viewer on the same
machine, under the same user. Install `x11vnc` and `tigervnc-viewer` with the
system package manager if needed. In a second terminal, from this toolkit directory:

```bash
# Prompt interactively for a new, dedicated VNC password; never reuse a wallet password.
mkdir -p local/viewer
chmod 700 local/viewer
x11vnc -storepasswd local/viewer/passwd
SESSION_DISPLAY=$(python3 -c 'import json; print(json.load(open("local/evidence/session.json"))["display"])')
SESSION_AUTH=$(python3 -c 'import json; print(json.load(open("local/evidence/session.json"))["xauthority"])')
x11vnc -display "$SESSION_DISPLAY" -auth "$SESSION_AUTH" \
  -localhost -rfbport 5905 -rfbauth local/viewer/passwd -forever
```

In a third terminal on that machine's ordinary desktop, run
`vncviewer 127.0.0.1::5905` and enter the dedicated VNC password. The launcher
writes both `display` and `xauthority` to `local/evidence/session.json`; these
authenticate the bridge to its private X display. Keep the viewer on loopback;
do not expose or forward its port or disable either authentication mechanism.
Enter any required fields manually with recording stopped, close credential
views, then resume the scene helper. Stop the viewer and x11vnc after preparation.


For a future separately authorized recording, use scenes 03–49 and 51–52 from
the current JSON's screen/control plan. The default scene 50 mapping in
`scripts/project.py` is an editorial slide, but its scenario calls for scrolling
and comparing the reviewed policy. To fulfill that plan, record scene 50 as well
and replace its manifest visual with that real video; the slide alone is not
proof of the comparison. Use real
completed-state evidence for scenes 08/09 and 51/52. **Never repeat token
registration or any irreversible action merely to re-record it.** Preserve the
original raw capture and registration journal; after an uncertain result verify
the public contract before another attempt. Record a current read-only result
view when available. Historical captures are
archival context only and must not stand in for an unobserved current result.
Read-only/private test
preparation is separate from any approved capped Testnet fund operation.

`local/media.json` is the capture/edit manifest: supply the real `path`, optional
`offset` and `hold_last_frame` for each visual. A too-short clip fails unless a
real last-frame hold is explicitly allowed. The renderer does not invent footage,
click timing or outcome states. For multi-shot explanations, compose real clips
with an external editor/ffmpeg into a reviewed scene file and set that path.
The historical edit includes manual zooms, cuts and captions; this toolkit does
not promise bit-identical recreation of those edits without their original
composed clips. The fresh capture manifest is an executable path to a new edit.

### Known limitation: sampled credential checks

`list`, `wait`, screenshots and scenes refuse detected password fields or
credential labels (recovery or seed phrase, mnemonic, private key, password,
passphrase). The helper samples accessibility state periodically without reading
field values. During recording, checks run at waits, holds and step boundaries,
and again after capture stops. An element that cannot be inspected counts as a
password field. A recorded scene also refuses to click controls that open
credential prompts (for example `Unlock Wallet`): stop recording, unlock or
import, then record the next scene.

**Sampling cannot guarantee that a clip contains no credential views.** A
credential or recovery dialog that appears and disappears between samples can
be recorded, and the clip can still pass the helper's checks. Checks also do not
protect the interval between inspection and capture.

**Keep credential views closed throughout recording and inspection. Watch every
clip in full or frame by frame before adding it to media inputs or publishing
it. Discard any clip that shows a credential view.**

A detected prompt stops capture and deletes the clip. The clip is written as
`NAME.incomplete.mkv` and appears at the requested path only after the whole scene
passes; an interrupted clip may keep the `.incomplete` name; media validation
rejects that filename marker. Loss of readable accessibility state deletes the
unverified clip.

## Assemble, verify and export

Once every selected turn is ready and listened to:

```sh
python3 scripts/media/media.py import-audio local/media.json \
  local/narration/manifest.json local/media-with-audio.json
python3 scripts/media/media.py plan local/media-with-audio.json
python3 scripts/media/media.py build local/media-with-audio.json local/delivery
```

Import and build require narration for every scene. The build creates one
`tutorial.mp4` with scenes 00–53 in order and one embedded chapter marker per
chapter range. It measures WAV frame counts, renders at 30 fps, concatenates PCM,
and encodes AAC once. Caption chunks preserve speaker labels and all words;
within-turn timing is proportional to word counts, not forced word alignment.
SRT, VTT, the transcript, timeline, credits, checksums and a small local HTML
player with chapter links are exported under `local/delivery/ready/`.
The input manifest and ffmpeg log remain private in the parent
`local/delivery/` directory; publish or serve only its reviewed `ready/` child.

Missing inputs or stale hashes stop validation before rendering. Repair the
specific manifest path or restore its source/metadata; do not suppress validation.
A failed render remains `pending/`; inspect its ffmpeg log and build into a fresh
output directory. Only `ready/` is a completed technical export. Keep private
manifests/journals and raw API responses out of a public download.

Run the offline regression suite and the synthetic render check (no API or GUI):

```sh
python3 -m pytest scripts -q
python3 scripts/media/integration_check.py
```

The integration check prints its temporary output/proof path; `TMPDIR` controls
placement. It renders the complete synthetic tutorial and verifies exact scene
coverage, streams, actual durations, chapter markers against the chapter ranges,
bounded speaker captions, embedded SRT parity and the silent lead. AAC may produce a
boundary pre-echo up to 32/32768 amplitude; the first 2.98 seconds must be exactly
zero. These synthetic checks do not validate real GUI behavior or human audio
quality. Complete the [required clip review](#known-limitation-sampled-credential-checks)
before using real footage. Watch and listen to the final video and verify no
secrets or misleading states appear before publication.

For local preview, serve only the reviewed `ready/` directory with
`python3 -m http.server --bind 127.0.0.1 8000 --directory local/delivery/ready`.
Check the optional player's chapters/caption selection in a browser. External
hosting/export is a separate publication decision; include the AI disclosure,
Testnet context, logo/font credits and license links with published media.
