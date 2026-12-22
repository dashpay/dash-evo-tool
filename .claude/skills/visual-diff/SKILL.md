---
name: visual-diff
description: "Use to produce a visual diff of dash-evo-tool: annotated screenshots (spotlight style, one image per screen of the NEW build, annotated from the diff) showing what changed in the UI between two builds, with a commit-coverage table, for a presentation or release review."
---

# Visual diff

## CI inputs and runtime wallet

Under `release-qa.yml`, read `release-review`'s CI section first; it overrides
local setup below. OLD is the supplied published baseline SHA for static evidence
only. NEW is the verified release zip, already launched by the controller.
`context/inputs.json` pins both SHAs; use the supplied output directory. No Cargo,
OLD launch, user-level `desktop-gui` skill or shared mnemonic fixture is needed.

The controller attempts wallet import with the same zip's `det-cli`; a wallet
may be absent if provisioning failed. Read `wallet-status.json`, never `.env`,
vaults or credentials. If funding or sync is unavailable, capture reachable layouts and record affected shots as not reached;
do not import another wallet, request funds, or broadcast. Keep the existing
NEW-only spotlight style and coverage table. Driver: `/usr/local/bin/qa-ui`
(`release-review/ci-prompt.md` documents its commands and AT-SPI tree). Write
`spec.json` and `meta.json`, then use `qa-ui gallery` to run the existing render
and gallery scripts. Verdict/publication rules are in release-review's CI contract.
Every line of `context/commits.txt` (non-merge candidates) needs a `meta.json`
coverage row; internal-only commits use `images: []` and `note: "no user-visible change"`.
In `report.json.not_reached`, classify NEW-only and other limits as objects with
`id`, `category` and `reason` per that contract. `meta.json.not_reached` uses
plain-text strings for gallery rendering.
The controller owns shutdown, refund and profile disposal;
do not delete its runtime directories. These overrides apply only in CI.

A commit range in, a gallery out: one annotated image per changed screen of the NEW build, a
clean variant of each, and an `index.html` that maps every commit to an image or says why none
exists. Scripts live in `scripts/` beside this file; all take paths as arguments. Do not
hard-code machine paths; the caller names the output folder, outside the repository.

## Modes
- **NEW-only (default).** Only the NEW build is driven. What changed comes from the diff
  (verified changelog, code review, `git diff OLD..NEW`), not from OLD captures. Each spotlight
  marks what the diff says is new or changed on that screen. `old/` stays empty; `render.py` runs
  without `--old-dir`. Say so in the `meta.json` intro.
- **OLD/NEW pair (optional).** Only when the OLD build still runs against the current network
  (an older build may fail to sync current testnet, e.g. masternode list/QRInfo stall; do not
  debug it, fall back to NEW-only). Adds OLD captures, `diff.py`, the pixel self-check and
  "removed" insets. Steps marked *(pair)* apply only here.

Related: `release-review` (QA campaign, uses this for presentation images), `desktop-gui` skill
(display, a11y tree, launch), `docs/gui-testing/README.md` (safety rules). Read both before driving the GUI.

## 1. Inputs
- OLD and NEW: release tags or commits (OLD defines the diff range; it is built only in pair mode). Release asset: `gh release download <tag> -p 'dash-evo-tool-linux-x86_64.zip'`, then `gh attestation verify <zip> -R dashpay/dash-evo-tool`. Local build: `cargo build`, then get the binary path from Cargo (`cargo metadata --format-version 1 --no-deps`, `target_directory`), never assume `./target`.
- Each build in its own directory; never run both at once (one display, unambiguous provenance).
- Before/after evidence in NEW-only mode: the verified changelog and the diff of every user-visible
  commit. Read the changed UI code to know what each screen should show.

## 2. History first
- `git log --no-merges --format='%h %s' OLD..NEW`; map every listed commit to its screen or an explicit no-user-visible-change note. That is the shot list and the coverage table.
- NEW-only has no `diff.py` discovery of UI changes the history does not name, so the changelog and coverage table drive the selection. To catch unannounced UI changes, also scan `git diff OLD..NEW -- src/ui` for user-visible edits that no commit subject mentions.
- *(pair)* Also walk every reachable screen in both builds and run `scripts/diff.py`: it finds changes the history does not name, including screens present in one build only. Clocks, sync progress, banners, scroll offsets, panel widths and the title-bar version are noise.

## 3. Capture (NEW; in pair mode the same state in both builds)
- Per build: own `DASH_EVO_DATA_DIR` (never the real config dirs), same network, view mode, data, window size. Normalise: `xdotool windowsize $WID 1260 780; xdotool windowmove $WID 10 0`. `scripts/cap.sh DIR NAME` (scrot) includes the title bar, so capture pixels = screen pixels; spec rects use these.
- Captures go in `new/` (`NN-screen.png`; group numbers by area, e.g. 10 tokens, 20 contacts). *(pair)* Same names in `old/`; screens that exist only in NEW go in `new/` only.
- Wait for SPV "Synced" first. A red banner ("network is still syncing") before that is timing and must not be on screen, unless the banner itself is the change or evidence of a confirmed defect.
- Persisted state (last screen/tab/scroll) survives restarts; re-check the screen after relaunch.

## 4. Data (a shot without data is useless on a slide; load it before the first capture round)
- Load a public identity view-only (identity ID or username, no key). Typing a PUBLIC id is fine; do not refuse it.
- Wallet-bound screens need a wallet. Prefer provisioning it before launch: `.claude/skills/visual-diff/scripts/provision-wallet.sh DET_CLI DATA_DIR [--env-file F] [--alias NAME]`, run from the repository root with exactly that relative path (not pre-allowed in `.claude/settings.json`: expect a permission prompt). It imports `E2E_WALLET_MNEMONIC` into DATA_DIR on testnet through `det-cli core-wallet-import --mnemonic-stdin` and never prints it. Use the `det-cli` shipped next to the GUI in the same release zip (for a local GUI build, `cargo build --bin det-cli --features cli` from the same commit): both open the same database, and neither binary embeds its commit, so nothing checks this for you. A zip whose `det-cli` predates `--mnemonic-stdin` cannot provision; use `type-secret.sh` in the GUI instead. *(pair)* Provision each build's data dir with its own det-cli.
- For fields that must be typed in the GUI, use the test credentials only through `.claude/skills/visual-diff/scripts/type-secret.sh [--env-file F] VAR [WORD_INDEX]`, run from the repository root with exactly that relative path (default env file: `.env` at the repo root). The project `.claude/settings.json` allows that command spelling, so the call needs no prompt; any other spelling (absolute path, `bash <script>`, a chained command) is not covered and must not be used to work around a denial. Allowed names: `E2E_WALLET_MNEMONIC` (word index for one-field-per-word forms), `E2E_MN_PROTX_HASH`, `E2E_MN_VOTING_KEY`, `E2E_MN_OWNER_KEY`, `E2E_IDENTITY_ID`. It types into the focused field and never prints; it refuses unless the focused window belongs to a `dash-evo-tool` process, and stops if that window loses the focus while it types. Edits to the scripts in `scripts/` always ask for approval (`ask` rule in `.claude/settings.json`), since an allowed command must not change silently.
- Never read, cat or grep the env file or the app's real config dirs.
- Secret protocol: locate the field and the confirm button first (coordinates before typing); click the field; run the helper; click confirm by known coordinates. While a secret field is filled take NO full capture and NO full a11y dump (only `a11y_dump.py ... --grep "<label>"`); verify with a crop of an area below the fields (`scrot -a x,y,w,h`) or pixel probes. Activate and focus the app window right before each helper call. Nothing secret in files, captions, reports or command lines; check every kept capture. Public identifiers (ProTxHash, identity ID, addresses, usernames) may appear.
- Nothing is broadcast: no send, top-up, vote, registration, profile change, contact request. Open forms and type values, stop before the final confirmation; clear staged vote choices before closing.
- *(pair)* Same imported data in both builds.
- At the end kill only your own PIDs and delete the data dirs (confirm with `ls`).

## 5. Annotate (approved "spotlight" style, defect kind included; do not change it)
`scripts/render.py SPEC.json --new-dir new --out-dir annotated` (*(pair)* add `--old-dir old`; see `scripts/example-spec.json`; rects in capture pixels, 1x). Per image a list of `{kind, rect, label, pill, pre_existing, inset}`:
- Unchanged area dimmed and desaturated; marked elements stay in full colour with a tight rounded outline.
- Colours: new = green (0,168,84), changed (moved, reworded, restyled) = violet (123,63,242), removed = red (229,57,53), defect = amber (245,124,0).
- Pill callout 2-5 words, "New: ...", "Changed: ...", "Removed: ...", "Defect: ..."; leader line to its outline; the pill must not cover content or the outline's label.
- defect: a confirmed bug seen on that screen, reproduced under `docs/gui-testing/README.md` rules — never a suspicion and never an intended change, and it does not replace the bug report. Solid amber outline with a warning marker retained in the clean variant; render.py adds a ⚠ marker and dark text to the pill, so it reads as a defect without colour, and the key gains a "⚠ Defect" entry only on images that have one. `"pre_existing"` (JSON `true`/`false`) states its origin only with evidence:
  - `true` when the OLD build shows the same defect: in pair mode or an A/B run, the same trigger on OLD; in NEW-only mode, a reproduction on the OLD release or a reproduction report tied to the exact OLD revision; an earlier timestamp alone is insufficient. The pill then says "Existed before this release", and the gallery marks it. A diff that does not touch the file is not evidence on its own (see release-review Phase 4).
  - Otherwise leave it out: the image makes no claim about origin. Whether the defect was introduced by the diff, or its origin is unknown, goes in the report beside the image, in release-review's terms (introduced / pre-existing/unknown), never in the pill.
  - *(pair)* render.py warns when a defect without the flag is pixel-identical in OLD and NEW, or a flagged one differs: check the flag.
- Change labels come from the diff. Defect labels describe the reproduced failure, including unchanged defects.
- *(pair)* removed = dashed outline where it was plus an inset cropped from the OLD capture, labelled "Before (previous build)". If NEW shows nothing there, an empty dashed box confuses: use the inset alone (small rect).
- wholly new screen: kind `screen`, no dimming, one outline around the screen, "New screen: ...".
- Key bottom-right, 2x output, labelled image in `out/`, clean variant (no pills, no insets; outlines, defects included, stay) in `out/clean/`, and `out/defects.json` for the gallery. A rerun on part of the spec replaces only its own images' entries in `defects.json`; remove an image's defects by rerunning it without them. If images were deleted from the shot list, pass `--full-refresh` with the complete remaining spec to replace the manifest; partial rerenders omit this flag.
- One image per screen of the NEW build, never a before/after pair.
- Every rect comes from THAT image's own capture. A rect reused from another screen once landed on an error banner.

## 6. Verify
- `render.py` exits 1 if a pill leaves the image, a defect label lacks "Defect: ", or `pre_existing` is not `true`/`false` or is `true` on another kind. *(pair)* It also exits 1 if a new/changed rect is identical in the OLD and NEW capture (wrong rect); a rect that barely differs gets a warning only. Fix and rerun. NEW-only has no pixel check: confirm change rects against the diff and defect rects against reproduction evidence by eye. Pill/legend intersections produce a warning; reposition the pill before publication.
- `gallery.py` stops if a listed image lacks its labelled or clean file, `annotated/defects.json` is missing, or it names an image `meta.json` does not list.
- After changing a script run `scripts/selftest.py` (synthetic images, no display needed).
- Then READ every labelled image: each outline encloses exactly what its label names; no pill clipped or covering content; the screen is the intended state (data present; banners only when they document a change or confirmed defect).

## 7. Gallery and report
- Write `meta.json` (see `scripts/example-meta.json`), run `scripts/gallery.py --root OUT --meta meta.json --title "Visual diff <date>"`; `spec.json`, `meta.json`, `new/`, `old/` (empty in NEW-only), `annotated/` under OUT. The coverage table lists every non-merge commit of the range: an image, or a note saying why none (backend only, timing behaviour, needs state that was not reachable). In NEW-only mode the intro names both builds and says images mark what the diff says changed; `meta.json.not_reached` is a list of plain-text strings stating that OLD screenshots were not taken (NEW-only mode) and describing other coverage gaps. The separate CI `report.json.not_reached` uses categorized objects.
- Images with a defect get a "⚠ Known issue" badge, and every defect is listed under "Known issues" (pre-existing ones marked), both from `annotated/defects.json`; nothing to add to `meta.json`.
- Report: what was not reached and why (e.g. no open contests on testnet; do not create one); presenter notes: real faces in profile pictures, error banners, data that differs between shots (balances change during a session: data, not UI).
- Plain evidence (screenshots plus an `index.md` with step tables, no commit range): `scripts/evidence_gallery.py DIR [--title T]` writes `DIR/gallery.html` with arrow/Home/End navigation, thumbnails, captions from the step rows that name each screenshot and a `#file` deep link. Keep it beside the PNGs and `index.md`.
- Captures, generated images and data dirs never go into the repository.
