#!/usr/bin/env python3
"""Regression tests for render.py, diff.py, gallery.py and evidence_gallery.py on synthetic images,
and for env-value.awk on throwaway env files.

usage: selftest.py
Needs no display, no application build and no captured data. Run it after
changing any script in this directory.
"""

import json
import base64
import re
from pathlib import Path
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

from PIL import Image, ImageDraw

HERE = os.path.dirname(os.path.abspath(__file__))
SIZE = (480, 240)
GREY = (128, 128, 128)
RECT = [40, 40, 120, 100]
PILL = [150, 40]
AMBER = (245, 124, 0)
VIOLET = (123, 63, 242)
INK = (30, 30, 40)
WHITE = (255, 255, 255)


def image(path, *patches):
    """Grey image with (box, colour) patches painted on it."""
    img = Image.new("RGB", SIZE, GREY)
    d = ImageDraw.Draw(img)
    for box, colour in patches:
        d.rectangle(box, fill=colour)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    img.save(path)


def run(script, *args):
    r = subprocess.run(
        [sys.executable, os.path.join(HERE, script), *args],
        capture_output=True,
        text=True,
    )
    return r.returncode, r.stdout + r.stderr


class Case(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = self.tmp.name
        self.addCleanup(self.tmp.cleanup)

    def path(self, *parts):
        return os.path.join(self.root, *parts)


class EvidenceContract(unittest.TestCase):
    def test_old_evidence_requires_exact_revision(self):
        text = Path(HERE, "../SKILL.md").read_text()
        self.assertIn("exact OLD revision", text)
        self.assertNotIn("report dated before it", text)

    def test_unchanged_defects_and_banners_are_evidence(self):
        text = Path(HERE, "../SKILL.md").read_text()
        self.assertIn("including unchanged defects", text)
        self.assertIn(
            "banners only when they document a change or confirmed defect", text
        )

    def test_weekly_export_preserves_badge(self):
        sys.path.insert(0, str(Path(HERE).parents[3] / "scripts/ci/release-qa"))
        from passive_html import sanitize_html

        result = sanitize_html(
            '<span class="badge" onclick="bad()">⚠ Known issue</span>'
        )
        self.assertIn('<span class="badge">⚠ Known issue</span>', result)
        self.assertNotIn("onclick", result)


class RenderSelfCheck(Case):
    def render(self, old_patch, new_patch, pill=PILL, old=True, inset=None):
        image(self.path("old", "s.png"), *old_patch)
        image(self.path("new", "s.png"), *new_patch)
        el = {"kind": "changed", "rect": RECT, "label": "Changed: x", "pill": pill}
        if inset:
            el["inset"] = inset
        with open(self.path("spec.json"), "w") as f:
            json.dump({"s": [el]}, f)
        old_args = ["--old-dir", self.path("old")] if old else []
        return run(
            "render.py",
            self.path("spec.json"),
            "--new-dir",
            self.path("new"),
            *old_args,
            "--out-dir",
            self.path("out"),
        )

    def test_identical_rect_fails(self):
        code, out = self.render([], [])
        self.assertEqual(code, 1, out)
        self.assertIn("rect identical in old and new", out)

    def test_colour_change_of_equal_brightness_passes_silently(self):
        # (255, 0, 0) and (0, 130, 0) have the same grey level.
        code, out = self.render([(RECT, (255, 0, 0))], [(RECT, (0, 130, 0))])
        self.assertEqual(code, 0, out)
        self.assertNotIn("WARNING", out)
        self.assertNotIn("FAIL", out)

    def test_low_contrast_change_warns_but_passes(self):
        code, out = self.render([], [(RECT, (140, 140, 140))])
        self.assertEqual(code, 0, out)
        self.assertIn("SELFCHECK WARNING", out)
        self.assertIn("rect barely differs", out)

    def test_small_changed_region_warns_but_passes(self):
        code, out = self.render([], [([50, 50, 52, 52], (255, 255, 255))])
        self.assertEqual(code, 0, out)
        self.assertIn("rect barely differs", out)

    def test_pill_outside_image_fails(self):
        code, out = self.render([], [(RECT, (255, 255, 255))], pill=[470, 40])
        self.assertEqual(code, 1, out)
        self.assertIn("pill outside image", out)

    def test_passing_run_writes_both_variants(self):
        code, out = self.render([], [(RECT, (255, 255, 255))])
        self.assertEqual(code, 0, out)
        self.assertTrue(os.path.exists(self.path("out", "s.png")))
        self.assertTrue(os.path.exists(self.path("out", "clean", "s.png")))

    def test_new_only_mode_skips_the_selfcheck(self):
        code, out = self.render([], [], old=False)
        self.assertEqual(code, 0, out)
        self.assertIn("NEW-only mode", out)
        self.assertTrue(os.path.exists(self.path("out", "s.png")))
        self.assertTrue(os.path.exists(self.path("out", "clean", "s.png")))

    def test_new_only_mode_refuses_an_inset(self):
        inset = {"old": "s", "crop": [0, 0, 20, 20], "xy": [300, 150]}
        code, out = self.render([], [], old=False, inset=inset)
        self.assertEqual(code, 1, out)
        self.assertIn("inset needs --old-dir", out)


class RenderDefect(Case):
    """A defect is outlined in amber, its pill carries a marker and a dark
    label, and render.py lists it in annotated/defects.json for gallery.py."""

    def render(self, *els, old=True, new_patch=()):
        return self.render_spec({"s": list(els)}, old=old, new_patch=new_patch)

    def render_spec(self, spec, old=True, new_patch=()):
        for name in spec:
            image(self.path("old", name + ".png"))
            image(self.path("new", name + ".png"), *new_patch)
        with open(self.path("spec.json"), "w") as f:
            json.dump(spec, f)
        old_args = ["--old-dir", self.path("old")] if old else []
        return run(
            "render.py",
            self.path("spec.json"),
            "--new-dir",
            self.path("new"),
            *old_args,
            "--out-dir",
            self.path("out"),
        )

    def defect(self, **extra):
        return dict(
            {"kind": "defect", "rect": RECT, "label": "Defect: x", "pill": PILL},
            **extra,
        )

    def amber_pixels(self, *parts):
        px = Image.open(self.path("out", *parts)).convert("RGB").getdata()
        return sum(1 for p in px if p == AMBER)

    def pill(self, fill):
        """The labelled pill at PILL (2x): its pixels, found by its fill."""
        img = Image.open(self.path("out", "s.png")).convert("RGB")
        x0, y0 = PILL[0] * 2, PILL[1] * 2
        row = y0 + 18  # below the rounded corners, above the text
        x1 = x0
        while x1 < img.width and img.getpixel((x1 + 20, row)) == fill:
            x1 += 1
        y1 = y0
        while y1 < img.height and img.getpixel((x0 + 20, y1)) == fill:
            y1 += 1
        return x1 + 20 - x0, list(img.crop((x0, y0, x1 + 20, y1)).getdata())

    def defects_json(self):
        with open(self.path("out", "defects.json")) as f:
            return json.load(f)

    def test_a_defect_needs_no_change_between_builds(self):
        code, out = self.render(self.defect())
        self.assertEqual(code, 0, out)
        self.assertNotIn("FAIL", out)

    def test_the_outline_is_amber_in_both_variants(self):
        code, out = self.render(self.defect())
        self.assertEqual(code, 0, out)
        # Middle of the outline's left edge: (RECT x0 - PAD) * scale + 2.
        for parts in (("s.png",), ("clean", "s.png")):
            img = Image.open(self.path("out", *parts)).convert("RGB")
            self.assertEqual(img.getpixel((72, 140)), AMBER, parts)

    def test_the_pill_adds_amber_only_to_the_labelled_variant(self):
        code, out = self.render(self.defect())
        self.assertEqual(code, 0, out)
        self.assertGreater(
            self.amber_pixels("s.png"), self.amber_pixels("clean", "s.png")
        )

    def test_the_pill_is_read_without_colour(self):
        sys.dont_write_bytecode = True  # no __pycache__ in the repository
        import render

        self.assertEqual(render.pill_text(self.defect()), ("\u26a0 Defect: x", None))
        self.assertEqual(
            render.pill_text(self.defect(pre_existing=True)),
            ("\u26a0 Defect: x", "Existed before this release"),
        )
        changed = {"kind": "changed", "label": "Changed: x"}
        self.assertEqual(render.pill_text(changed), ("Changed: x", None))

    def test_the_marker_widens_the_pill(self):
        label = {"rect": RECT, "label": "Defect: x", "pill": PILL}
        self.assertEqual(self.render(dict(label, kind="changed"), old=False)[0], 0)
        changed_width, _ = self.pill(VIOLET)
        self.assertEqual(self.render(dict(label, kind="defect"), old=False)[0], 0)
        defect_width, _ = self.pill(AMBER)
        self.assertGreater(defect_width, changed_width + 20)

    def test_the_pill_text_is_dark_not_white(self):
        for el in (self.defect(), self.defect(pre_existing=True)):
            code, out = self.render(el, old=False)
            self.assertEqual(code, 0, out)
            _, pixels = self.pill(AMBER)
            self.assertGreater(pixels.count(INK), 50, el)
            self.assertEqual(pixels.count(WHITE), 0, el)

    def test_pre_existing_must_be_a_boolean(self):
        code, out = self.render(self.defect(pre_existing="false"), old=False)
        self.assertEqual(code, 1, out)
        self.assertIn("pre_existing must be true or false", out)

    def test_an_unchanged_defect_not_marked_pre_existing_warns(self):
        code, out = self.render(self.defect())
        self.assertEqual(code, 0, out)
        self.assertIn("defect identical in old and new", out)
        code, out = self.render(self.defect(pre_existing=True))
        self.assertEqual(code, 0, out)
        self.assertNotIn("WARNING", out)

    def test_a_changed_defect_marked_pre_existing_warns(self):
        new = [(RECT, (255, 255, 255))]
        code, out = self.render(self.defect(pre_existing=True), new_patch=new)
        self.assertEqual(code, 0, out)
        self.assertIn("pre-existing defect differs between old and new", out)
        code, out = self.render(self.defect(), new_patch=new)
        self.assertEqual(code, 0, out)
        self.assertNotIn("WARNING", out)

    def test_a_partial_render_keeps_the_other_images_defects(self):
        entry = {"label": "Defect: x", "pre_existing": False}
        self.assertEqual(self.render_spec({"a": [self.defect()]})[0], 0)
        self.assertEqual(self.render_spec({"b": [self.defect()]})[0], 0)
        self.assertEqual(self.defects_json(), {"a": [entry], "b": [entry]})
        changed = {"kind": "changed", "rect": RECT, "label": "Changed: x", "pill": PILL}
        self.assertEqual(self.render_spec({"a": [changed]}, old=False)[0], 0)
        self.assertEqual(self.defects_json(), {"b": [entry]})

    def test_full_refresh_drops_deleted_images(self):
        self.assertEqual(self.render_spec({"a": [self.defect()]})[0], 0)
        Path(self.path("spec.json")).write_text("{}")
        code, out = run(
            "render.py",
            self.path("spec.json"),
            "--new-dir",
            self.path("new"),
            "--out-dir",
            self.path("out"),
            "--full-refresh",
        )
        self.assertEqual(code, 0, out)
        self.assertEqual(self.defects_json(), {})

    def test_failed_render_preserves_outputs(self):
        self.assertEqual(self.render(self.defect(), old=False)[0], 0)
        files = [
            Path(self.path("out", n)) for n in ("s.png", "clean/s.png", "defects.json")
        ]
        original = [p.read_bytes() for p in files]
        for spec in (
            {"s": [self.defect(pill=[470, 40])]},
            {"s": [self.defect(label="Defect: modified")], "missing": []},
        ):
            Path(self.path("spec.json")).write_text(json.dumps(spec))
            code, out = run(
                "render.py",
                self.path("spec.json"),
                "--new-dir",
                self.path("new"),
                "--out-dir",
                self.path("out"),
            )
            self.assertNotEqual(code, 0, out)
            self.assertEqual([p.read_bytes() for p in files], original)

    def test_clean_defect_has_noncolour_marker(self):
        self.assertEqual(self.render(self.defect(), old=False)[0], 0)
        img = Image.open(self.path("out", "clean", "s.png")).convert("RGB")
        pixels = list(img.crop((70, 70, 130, 130)).getdata())
        self.assertGreater(pixels.count(INK), 10)

    def test_legend_overlap_warns(self):
        code, out = self.render(
            self.defect(pre_existing=True, pill=[150, 175]), old=False
        )
        self.assertEqual(code, 0, out)
        self.assertIn("pill overlaps legend", out)

    def test_an_image_without_a_defect_shows_no_amber(self):
        changed = {"kind": "changed", "rect": RECT, "label": "Changed: x", "pill": PILL}
        code, out = self.render(changed, old=False)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.amber_pixels("s.png"), 0)

    def test_a_defect_label_must_say_defect(self):
        code, out = self.render(self.defect(label="Broken x"))
        self.assertEqual(code, 1, out)
        self.assertIn('defect label must start with "Defect: "', out)

    def test_only_a_defect_can_be_pre_existing(self):
        changed = {
            "kind": "changed",
            "rect": RECT,
            "label": "Changed: x",
            "pill": PILL,
            "pre_existing": True,
        }
        code, out = self.render(changed, old=False)
        self.assertEqual(code, 1, out)
        self.assertIn("pre_existing applies only to a defect", out)

    def test_a_pre_existing_defect_has_a_taller_pill(self):
        # Fits as one line (36 px at 1x) but not with the second line.
        low = [PILL[0], SIZE[1] - 40]
        code, out = self.render(self.defect(pill=low))
        self.assertEqual(code, 0, out)
        code, out = self.render(self.defect(pill=low, pre_existing=True))
        self.assertEqual(code, 1, out)
        self.assertIn("pill outside image", out)

    def test_defects_are_listed_for_the_gallery(self):
        code, out = self.render(
            self.defect(),
            self.defect(label="Defect: y", pre_existing=True, pill=[150, 140]),
        )
        self.assertEqual(code, 0, out)
        with open(self.path("out", "defects.json")) as f:
            self.assertEqual(
                json.load(f),
                {
                    "s": [
                        {"label": "Defect: x", "pre_existing": False},
                        {"label": "Defect: y", "pre_existing": True},
                    ]
                },
            )


class Diff(Case):
    def diff(self):
        code, out = run(
            "diff.py", "--new-dir", self.path("new"), "--old-dir", self.path("old")
        )
        self.assertEqual(code, 0, out)
        return out.splitlines()

    def test_reports_screens_of_one_build_only(self):
        image(self.path("old", "gone.png"))
        image(self.path("new", "added.png"))
        self.assertEqual(self.diff(), ["added.png NEW ONLY", "gone.png OLD ONLY"])

    def test_subtle_change_is_not_reported_as_identical(self):
        image(self.path("old", "s.png"), (RECT, (100, 100, 100)))
        image(self.path("new", "s.png"), (RECT, (112, 112, 112)))
        pixels = (RECT[2] - RECT[0] + 1) * (RECT[3] - RECT[1] + 1)
        self.assertEqual(
            self.diff(),
            [f"s.png changed={pixels} above_noise=0 bbox=(40, 40, 120, 100)"],
        )

    def test_box_follows_the_pixels_above_noise(self):
        image(self.path("old", "s.png"))
        image(
            self.path("new", "s.png"),
            (RECT, (130, 130, 130)),
            ([300, 150, 309, 159], (255, 255, 255)),
        )
        (line,) = self.diff()
        self.assertIn("above_noise=100 bbox=(300, 150, 309, 159)", line)

    def test_identical_captures(self):
        image(self.path("old", "s.png"))
        image(self.path("new", "s.png"))
        self.assertEqual(self.diff(), ["s.png identical"])


class Gallery(Case):
    def gallery(self, meta, files, defects=None):
        for f in files:
            image(self.path(*f))
        if defects is not None:
            with open(self.path("annotated", "defects.json"), "w") as f:
                json.dump(defects, f)
        with open(self.path("meta.json"), "w") as f:
            json.dump(meta, f)
        return run("gallery.py", "--root", self.root, "--meta", self.path("meta.json"))

    META = {"images": [{"name": "01-a", "title": "A"}], "coverage": []}
    BOTH = [("annotated", "01-a.png"), ("annotated", "clean", "01-a.png")]

    def index(self):
        with open(self.path("index.html")) as f:
            return f.read()

    def test_complete_gallery_is_written(self):
        code, out = self.gallery(self.META, self.BOTH, defects={})
        self.assertEqual(code, 0, out)
        self.assertTrue(os.path.exists(self.path("index.html")))
        text = Path(self.path("index.html")).read_text()
        self.assertIn(
            "<details><summary>Version without labels</summary>"
            '<img src="annotated/clean/01-a.png" alt="A"></details>',
            text,
        )
        self.assertNotIn("Known issues", self.index())

    def test_embedded_gallery_keeps_style_charset_and_both_images(self):
        name = "01-a&b"
        files = [("annotated", name + ".png"), ("annotated", "clean", name + ".png")]
        code, out = self.gallery(
            {"images": [{"name": name, "title": "A"}], "coverage": []},
            files,
            defects={},
        )
        self.assertEqual(code, 0, out)
        image(self.path(*files[1]), (RECT, (255, 0, 0)))
        code, out = run(
            "gallery.py",
            "--root",
            self.root,
            "--meta",
            self.path("meta.json"),
            "--embed",
        )
        self.assertEqual(code, 0, out)
        with open(self.path("index.html")) as page:
            text = page.read()
        self.assertIn("<meta charset=utf-8>", text)
        self.assertIn("img{max-width:100%", text)
        images = re.findall(r'<img src="data:image/png;base64,([^"]+)"', text)
        self.assertEqual(len(images), 2)
        for encoded, file in zip(images, files):
            self.assertEqual(
                base64.b64decode(encoded), Path(self.path(*file)).read_bytes()
            )
        self.assertRegex(
            text,
            r"<details><summary>Version without labels</summary>"
            r'<img src="data:image/png;base64,[^"]+" alt="A"></details>',
        )
        self.assertNotIn('href="data:', text)
        self.assertNotIn('src="annotated/', text)

    def test_missing_defect_list_stops_the_gallery(self):
        code, out = self.gallery(self.META, self.BOTH)
        self.assertNotEqual(code, 0, out)
        self.assertIn("defects.json is missing", out)
        self.assertFalse(os.path.exists(self.path("index.html")))

    def test_images_with_defects_are_marked_and_listed(self):
        defects = {
            "01-a": [
                {"label": "Defect: <late> balance", "pre_existing": False},
                {"label": "Defect: clipped title", "pre_existing": True},
            ]
        }
        code, out = self.gallery(self.META, self.BOTH, defects)
        self.assertEqual(code, 0, out)
        page = self.index()
        self.assertIn('class="badge"', page)
        self.assertIn("<h2>Known issues</h2>", page)
        self.assertIn("Defect: &lt;late&gt; balance", page)
        self.assertIn("Defect: clipped title (existed before this release)", page)

    def test_a_defect_on_an_unlisted_image_stops_the_gallery(self):
        defects = {"02-b": [{"label": "Defect: x", "pre_existing": False}]}
        code, out = self.gallery(self.META, self.BOTH, defects)
        self.assertNotEqual(code, 0, out)
        self.assertIn("defects.json lists an image not listed: 02-b", out)

    def test_missing_labelled_image_stops_the_gallery(self):
        code, out = self.gallery(self.META, self.BOTH[1:], defects={})
        self.assertNotEqual(code, 0, out)
        self.assertIn("image file is missing", out)
        self.assertFalse(os.path.exists(self.path("index.html")))

    def test_missing_clean_image_stops_the_gallery(self):
        code, out = self.gallery(self.META, self.BOTH[:1], defects={})
        self.assertNotEqual(code, 0, out)
        self.assertIn("image file is missing", out)
        self.assertFalse(os.path.exists(self.path("index.html")))

    def test_coverage_of_an_unlisted_image_stops_the_gallery(self):
        meta = dict(
            self.META, coverage=[{"commit": "abc", "subject": "s", "images": ["02-b"]}]
        )
        code, out = self.gallery(meta, self.BOTH, defects={})
        self.assertNotEqual(code, 0, out)
        self.assertIn("not listed", out)


HARNESS = r"""
const fs = require("fs");
const page = fs.readFileSync(process.argv[2], "utf8");
const json = page.match(/id="items">([\s\S]*?)<\/script>/)[1];
const js = page.match(/<script>([\s\S]*?)<\/script>/)[1];
const els = {};
const make = () => ({children: [], classList: {toggle() {}}, style: {}, _t: "",
  get textContent() { return this._t; }, set textContent(v) { this._t = v; this.children = []; },
  append(...a) { this.children.push(...a); this.firstChild = this.children[0]; },
  appendChild(c) { this.append(c); return c; }, scrollIntoView() {}});
const document = {createElement: make,
  getElementById: id => id === "items" ? {textContent: json} : (els[id] = els[id] || make())};
const location = {hash: process.argv[3] ? "#" + process.argv[3] : ""};
const history = {replaceState(a, b, h) { location.hash = h; }};
const handlers = {};
new Function("document", "location", "history", "addEventListener", js)(
  document, location, history, (type, fn) => { handlers[type] = fn; });
const state = () => ({name: els.name.textContent, img: els.img.src, hash: location.hash,
  caption: els.cap.children.map(c => c.textContent)});
const states = [state()];
for (const act of JSON.parse(process.argv[4] || "[]")) {
  let prevented = 0;
  if (act.key) (handlers.keydown || (() => {}))(Object.assign({preventDefault() { prevented++; }}, act));
  else if (act.hash !== undefined) { location.hash = act.hash && "#" + act.hash; (handlers.hashchange || (() => {}))({}); }
  else if (act.click === "prev") els.prev.onclick();
  else if (act.click === "next") els.next.onclick();
  else els.strip.children[act.thumb].onclick();
  states.push(Object.assign(state(), {prevented}));
}
console.log(JSON.stringify({states, strip: els.strip.children.map(d => d.firstChild.src)}));
"""


class EvidenceGallery(Case):
    INDEX = """# Run

## Setup
| # | Step | Result |
|---|---|---|
| 00–01b | First launch | OK |

## Flow
| Step | Expectation | Screens | Result |
|---|---|---|---|
| T1 | Footer | 26 | PASS |
| T2 | Problem leads to the field | 30, 31 | PASS |
| T3 | Small window | 59–62 | PASS |
| T4 | Fee 0.30 DASH | 40 | PASS |
"""
    NAMES = [
        "00-a.png", "01-b.png", "01b-c.png", "02-d.png", "26-e.png", "30-f.png",
        "31-g.png", "59-h.png", "60-i.png", "62-j.png", "63-k.png", "40-l.png",
    ]

    def build(self, index=INDEX, names=(), *args):
        os.makedirs(self.root, exist_ok=True)
        for name in names:
            image(self.path(name))
        if index is not None:
            Path(self.path("index.md")).write_text(index, encoding="utf-8")
        return run("evidence_gallery.py", self.root, *args)

    def page(self):
        return Path(self.path("gallery.html")).read_text(encoding="utf-8")

    def items(self):
        found = re.search(r'id="items">(.*?)</script>', self.page(), re.S)
        return {i["src"]: i["cap"] for i in json.loads(found.group(1))}

    def test_reference_forms_caption_the_screenshots_they_name(self):
        code, out = self.build(names=self.NAMES)
        self.assertEqual(code, 0, out)
        caps = self.items()
        for name in ("00-a.png", "01-b.png", "01b-c.png"):
            self.assertEqual(caps[name], ["[Setup] First launch — OK"], name)
        self.assertEqual(caps["26-e.png"], ["[Flow] T1 — Footer — PASS"])
        for name in ("30-f.png", "31-g.png"):
            self.assertEqual(caps[name], ["[Flow] T2 — Problem leads to the field — PASS"], name)
        for name in ("59-h.png", "60-i.png", "62-j.png"):
            self.assertEqual(caps[name], ["[Flow] T3 — Small window — PASS"], name)
        self.assertEqual(caps["40-l.png"], ["[Flow] T4 — Fee 0.30 DASH — PASS"])
        self.assertEqual((caps["02-d.png"], caps["63-k.png"]), ([], []))

    def test_numeric_step_ids_and_measurements_stay_caption_text(self):
        index = "## S\n| Step | Width | Screens |\n|---|---|---|\n| 12 | 100 | 26 |\n"
        self.build(index, ["12-a.png", "100-b.png", "26-c.png"])
        caps = self.items()
        self.assertEqual(caps["26-c.png"], ["[S] 12 — 100"])
        self.assertEqual((caps["12-a.png"], caps["100-b.png"]), ([], []))

    def test_only_a_screenshot_column_names_screenshots(self):
        index = (
            "## A\n| Step | Result |\n|---|---|\n| T | 26 |\n\n"
            "## B\n| Step | SHOTS |\n|---|---|\n| T | 27 |\n\n"
            "## C\n| Step | Screenshot |\n|---|---|\n| T | 28 |\n| broken row\n| T |\n"
        )
        self.build(index, ["26-a.png", "27-b.png", "28-c.png"])
        caps = self.items()
        self.assertEqual(caps["26-a.png"], [])
        self.assertEqual((caps["27-b.png"], caps["28-c.png"]), (["[B] T"], ["[C] T"]))

    def test_ranges_compare_numbers_and_letters_in_order(self):
        index = (
            "## R\n| Step | Screens |\n|---|---|\n"
            "| low | 00–01b |\n| high | 01b-03 |\n| one | 26 |\n| exact | 27b |\n"
        )
        names = ["00-a", "01-a", "01b-a", "01c-a", "02-a", "03-a", "03x-a", "04-a",
                 "26-a", "26b-a", "27-a", "27b-a", "27c-a"]
        self.build(index, [n + ".png" for n in names])
        caps = self.items()
        got = {n: "".join(c.split("] ")[1] for c in caps[n + ".png"]) for n in names}
        self.assertEqual(
            got,
            {"00-a": "low", "01-a": "low", "01b-a": "lowhigh", "01c-a": "high",
             "02-a": "high", "03-a": "high", "03x-a": "high", "04-a": "",
             "26-a": "one", "26b-a": "one", "27-a": "", "27b-a": "exact", "27c-a": ""},
        )

    def test_unreferenced_screenshots_are_reported_and_get_a_neutral_caption(self):
        code, out = self.build(names=self.NAMES)
        self.assertIn("no index.md row names: 02-d.png, 63-k.png", out)
        self.assertIn("No step in index.md references this screenshot.", self.page())

    def test_table_cells_keep_empty_cells_escaped_pipes_and_literal_stars(self):
        index = (
            "## S\n| Step | Screens | Result |\n|---|---|---|\n"
            "|| 26 | empty first cell |\n"
            "| A \\| B | 27 | escaped pipe |\n"
            "| Enter **2 * 3** and `x` | 28 | literal star |\n"
            "| 2 * 3 * 4 | 29 | lone stars |\n"
        )
        self.build(index, ["26-a.png", "27-b.png", "28-c.png", "29-d.png"])
        self.assertEqual(self.items(), {
            "26-a.png": ["[S] empty first cell"],
            "27-b.png": ["[S] A | B — escaped pipe"],
            "28-c.png": ["[S] Enter 2 * 3 and x — literal star"],
            "29-d.png": ["[S] 2 * 3 * 4 — lone stars"],
        })

    def test_code_spans_keep_their_contents(self):
        index = "## S\n| Step | Screens |\n|---|---|\n| Run `2*3*4` then *go* | 26 |\n"
        self.build(index, ["26-a.png"])
        self.assertEqual(self.items()["26-a.png"], ["[S] Run 2*3*4 then go"])

    def test_emphasis_around_a_code_span_is_removed(self):
        index = "## S\n| Step | Screens |\n|---|---|\n| A | **`26`** |\n| B | *`27`* |\n"
        self.build(index, ["26-a.png", "27-b.png"])
        self.assertEqual(self.items(), {"26-a.png": ["[S] A"], "27-b.png": ["[S] B"]})

    def test_screenshots_are_ordered_by_number_not_text(self):
        names = ["100-c", "98-a", "01b-e", "101-d", "99-b", "01-f", "notes", "02-g", "01a-h"]
        self.build(names=[n + ".png" for n in names])
        self.assertEqual(
            list(self.items()),
            [n + ".png" for n in ("01-f", "01a-h", "01b-e", "02-g", "98-a", "99-b", "100-c", "101-d", "notes")],
        )

    def test_tables_without_outer_pipes_are_read(self):
        index = (
            "## S\nStep | Screens | Result\n--- | --- | ---\nDone | 01 | ok\n"
            "A \\| B | 02 | pipe\n\n"
            "## T\n| Only |\n|---|\n| 03 |\n\n"
            "## U\nStep | Result\n--- | ---\nplain | 04\n\nprose | with a pipe 05\n"
        )
        self.build(index, ["01-a.png", "02-b.png", "03-c.png", "04-d.png", "05-e.png"])
        self.assertEqual(self.items(), {
            "01-a.png": ["[S] Done — ok"],
            "02-b.png": ["[S] A | B — pipe"],
            "03-c.png": [], "04-d.png": [], "05-e.png": [],
        })

    def test_a_hash_column_header_is_a_table_not_a_heading(self):
        index = (
            "## Setup\n# | Step | Result\n--- | --- | ---\n01 | Launch | ok\n\n"
            "## Flow\n| # | Step |\n|---|---|\n| 02 | Click |\n\n"
            "## Plain heading | with a pipe\n| Step | Screens |\n|---|---|\n| X | 03 |\n"
        )
        self.build(index, ["01-a.png", "02-b.png", "03-c.png"])
        self.assertEqual(self.items(), {
            "01-a.png": ["[Setup] Launch — ok"],
            "02-b.png": ["[Flow] Click"],
            "03-c.png": ["[Plain heading | with a pipe] X"],
        })

    def test_tables_inside_fenced_code_blocks_are_examples(self):
        index = (
            "## S\n```\n| Step | Screens | Result |\n|---|---|---|\n| T | 01 | PASS |\n```\n"
            "~~~md\n| Step | Screens |\n|---|---|\n| U | 01 |\n~~~\n"
            "````\n```\n| Step | Screens |\n|---|---|\n| V | 01 |\n````\n"
            "| Step | Screens | Result |\n|---|---|---|\n| T | 01 | FAIL |\n"
        )
        self.build(index, ["01-a.png"])
        self.assertEqual(self.items()["01-a.png"], ["[S] T — FAIL"])

    def test_hostile_text_is_never_markup(self):
        index = (
            "## <img src=x onerror=alert(1)>\n| Step | Screens |\n|---|---|\n"
            "| </script><script>alert(2)</script> | 01 |\n"
        )
        code, _ = self.build(index, ["01-a<b>.png"], "--title", '"><script>alert(3)</script>')
        self.assertEqual(code, 0)
        page = self.page()
        for raw in ("<script>alert", "<img src=x", '"><script', "</script><script"):
            self.assertNotIn(raw, page)
        self.assertIn("&lt;script&gt;alert(3)", page)
        self.assertIn("alert(2)", "".join(self.items()["01-a<b>.png"]))

    def test_only_index_md_is_linked_and_the_page_needs_no_network(self):
        Path(self.path("tooling.md")).write_text("x")
        Path(self.path("a b#c.md")).write_text("x")
        self.build(names=self.NAMES)
        page = self.page()
        self.assertEqual(re.findall(r'href="([^"]*)"', page), ["index.md"])
        for marker in ("ArrowLeft", "ArrowRight", "Home", "End", 'id="strip"', "location.hash"):
            self.assertIn(marker, page, marker)
        self.assertNotRegex(page, r"(?i)(https?:)?//[a-z0-9.-]+\.[a-z]{2,}")
        self.assertNotRegex(page, r"(?i)<(link|script)[^>]+\bsrc=")

    def test_missing_index_and_missing_screenshots_fail_clearly(self):
        code, out = self.build(None, self.NAMES)
        self.assertEqual(code, 2)
        self.assertIn("index.md not found", out)
        empty = self.path("empty")
        os.makedirs(os.path.join(empty, "00-empty.png"))
        Path(empty, "index.md").write_text(self.INDEX)
        code, out = run("evidence_gallery.py", empty)
        self.assertEqual(code, 2)
        self.assertIn("no *.png", out)
        self.assertFalse(os.path.exists(os.path.join(empty, "gallery.html")))

    def test_symlinks_and_directories_are_not_evidence(self):
        self.build(names=["01-a.png"])
        os.makedirs(self.path("02-dir.png"))
        os.symlink(self.path("01-a.png"), self.path("03-link.png"))
        self.assertEqual(run("evidence_gallery.py", self.root)[0], 0)
        self.assertEqual(list(self.items()), ["01-a.png"])
        other = self.path("linked")
        os.makedirs(other)
        image(os.path.join(other, "01-a.png"))
        os.symlink(self.path("index.md"), os.path.join(other, "index.md"))
        code, out = run("evidence_gallery.py", other)
        self.assertEqual(code, 2)
        self.assertIn("index.md not found", out)

    def test_an_existing_output_symlink_is_refused(self):
        self.build(names=["01-a.png"])
        os.unlink(self.path("gallery.html"))
        target = self.path("elsewhere.txt")
        Path(target).write_text("keep")
        os.symlink(target, self.path("gallery.html"))
        code, out = run("evidence_gallery.py", self.root)
        self.assertEqual(code, 2)
        self.assertIn("symlink", out)
        self.assertEqual(Path(target).read_text(), "keep")
        os.unlink(self.path("gallery.html"))
        os.makedirs(self.path("gallery.html"))
        self.assertEqual(run("evidence_gallery.py", self.root)[0], 2)

    def test_output_is_deterministic(self):
        self.build(names=self.NAMES)
        first = Path(self.path("gallery.html")).read_bytes()
        self.build(names=self.NAMES)
        self.assertEqual(first, Path(self.path("gallery.html")).read_bytes())

    def dom(self, hash="", actions=()):
        node = shutil.which("node")
        if node is None:
            self.skipTest("node is not installed")
        harness = self.path("harness.js")
        Path(harness).write_text(HARNESS)
        r = subprocess.run(
            [node, harness, self.path("gallery.html"), hash, json.dumps(list(actions))],
            capture_output=True, text=True,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        return json.loads(r.stdout)

    def test_navigation_handlers_in_the_generated_page(self):
        index = "## S\n| Step | Screens |\n|---|---|\n| A | 01 |\n"
        self.build(index, ["01-a.png", "02-a b#c.png", "03-c.png"])
        key = lambda k, **kw: dict(key=k, **kw)
        out = self.dom(actions=[
            key("ArrowLeft"), key("ArrowRight"), key("End"), key("ArrowRight"),
            key("Home"), key("x"), key("ArrowRight", ctrlKey=True),
            dict(click="next"), dict(click="next"), dict(click="prev"), dict(thumb=2), dict(thumb=0),
            dict(hash="02-a%20b%23c.png"), dict(hash="%E0%A4%A"), dict(hash="03-c.png"), dict(hash="gone.png"),
        ])
        got = [(s["name"], s["hash"]) for s in out["states"]]
        enc = ["01-a.png", "02-a%20b%23c.png", "03-c.png"]
        shown = lambda n: ("02-a b#c.png" if n == 1 else enc[n], "#" + enc[n])
        self.assertEqual(got, [shown(n) for n in (
            0,                          # start
            2, 0, 2, 0, 0, 0, 0,        # Left (wrap), Right (wrap), End, Right (wrap), Home, two ignored keys
            1, 2, 1, 2, 0,              # next, next, prev, thumbnails 2 and 0
            1, 0, 2, 0,                 # hashchange: deep link, bad escape, plain, unknown name
        )])
        self.assertEqual([s["prevented"] for s in out["states"][1:]], [1, 1, 1, 1, 1, 0, 0] + [0] * 9)
        self.assertEqual([s["img"] for s in out["states"]], [enc[n] for n in (
            0, 2, 0, 2, 0, 0, 0, 0, 1, 2, 1, 2, 0, 1, 0, 2, 0)])
        caps = [s["caption"] for s in out["states"]]
        self.assertEqual(caps[0], ["[S] A"])
        self.assertEqual(caps[1], ["No step in index.md references this screenshot."])
        self.assertEqual(out["strip"], enc)

    def test_a_deep_link_opens_that_screenshot_and_a_bad_hash_falls_back(self):
        self.build("## S\n| Step | Screens |\n|---|---|\n", ["01-a.png", "02-a b#c.png"])
        self.assertEqual(self.dom("02-a%20b%23c.png")["states"][0]["name"], "02-a b#c.png")
        for bad in ("%E0%A4%A", "missing.png", ""):
            self.assertEqual(self.dom(bad)["states"][0]["name"], "01-a.png", bad)


class EnvValue(unittest.TestCase):
    """env-value.awk reads one variable from an env file the way the secret
    helpers need it, and prints nothing for anything it cannot read safely.
    The values here are fake; no real credential is ever used."""

    NAME = "E2E_WALLET_MNEMONIC"

    def value(self, text):
        with tempfile.NamedTemporaryFile(
            "w", suffix=".env", newline="", delete=False
        ) as f:
            f.write(text)
        self.addCleanup(os.unlink, f.name)
        with open(f.name) as stdin:
            r = subprocess.run(
                [
                    "awk",
                    "-v",
                    f"name={self.NAME}",
                    "-f",
                    os.path.join(HERE, "env-value.awk"),
                ],
                stdin=stdin,
                capture_output=True,
                text=True,
            )
        return r.returncode, r.stdout

    def test_accepted_forms_yield_the_bare_value(self):
        for text in [
            f"{self.NAME}=alpha bravo\n",
            f"{self.NAME}=alpha bravo   \n",
            f"{self.NAME}=alpha bravo # note\n",
            f'{self.NAME}="alpha bravo"\n',
            f'{self.NAME}="alpha bravo"\r\n',
            f"{self.NAME}='alpha bravo'\r\n",
            f'export {self.NAME}="alpha bravo"\n',
            f'{self.NAME}="alpha bravo"   # note\n',
            f"OTHER=x\n{self.NAME}_NOT=y\n{self.NAME}=alpha bravo",
        ]:
            self.assertEqual(self.value(text), (0, "alpha bravo"), repr(text))

    def test_anything_else_fails_and_prints_nothing(self):
        for text in [
            "OTHER=x\n",
            f"{self.NAME}=\n",
            f'{self.NAME}=""\n',
            f'{self.NAME}="alpha bravo\n',
            f'{self.NAME}="alpha bravo" trailing\n',
            f"{self.NAME} = alpha bravo\n",
            f"{self.NAME}= alpha bravo\n",
            f'{self.NAME}= "alpha bravo"\n',
            f"{self.NAME}=\talpha bravo\n",
            f"{self.NAME}=alpha\\ bravo\n",
            f"{self.NAME}=alpha bravo\\\n",
            f'{self.NAME}=alpha "bravo\n',
            f"{self.NAME}=alpha bravo'\n",
        ]:
            code, out = self.value(text)
            self.assertNotEqual(code, 0, repr(text))
            self.assertEqual(out, "", repr(text))


class ProvisionWallet(unittest.TestCase):
    """provision-wallet.sh pipes the phrase to the det-cli it checked, read
    from the env file it was given. A fake det-cli records what it receives."""

    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.dir)
        self.received = os.path.join(self.dir, "received")
        fake = os.path.join(self.dir, "det-cli")
        with open(fake, "w") as f:
            f.write(
                '#!/bin/sh\ncase "$*" in *core-wallet-import*) cat >"$RECEIVED" ;; esac\n'
            )
        os.chmod(fake, 0o700)
        os.mkdir(os.path.join(self.dir, "data"))

    def provision(self, det_cli, env_file):
        with open(os.path.join(self.dir, env_file), "w") as f:
            f.write("E2E_WALLET_MNEMONIC=alpha bravo\n")
        r = subprocess.run(
            [
                os.path.join(HERE, "provision-wallet.sh"),
                det_cli,
                "data",
                "--env-file",
                env_file,
            ],
            cwd=self.dir,
            env={"PATH": "/usr/bin:/bin", "RECEIVED": self.received},
            capture_output=True,
            text=True,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        with open(self.received) as f:
            return f.read()

    def test_a_bare_det_cli_name_runs_the_checked_file(self):
        self.assertEqual(self.provision("det-cli", "test.env"), "alpha bravo")

    def test_an_option_shaped_env_file_is_read_as_a_file(self):
        self.assertEqual(self.provision("./det-cli", "--version"), "alpha bravo")


# Window 42 has the focus until the SWITCH_AT-th getactivewindow call, then
# window 99, which belongs to no process. `type` appends its input to typed.
FAKE_XDOTOOL = """#!/bin/sh
n=$(cat "$STATE/calls" 2>/dev/null || echo 0)
case "$1" in
  getactivewindow)
    n=$((n + 1)); echo "$n" >"$STATE/calls"
    wid=42; [ -n "$SWITCH_AT" ] && [ "$n" -ge "$SWITCH_AT" ] && wid=99
    if [ "$2" = getwindowpid ]; then [ "$wid" = 42 ] && echo "$FOCUS_PID"; else echo "$wid"; fi ;;
  getwindowpid) [ "$2" = 42 ] && echo "$FOCUS_PID" ;;
  type) cat >>"$STATE/typed" ;;
esac
"""


class TypeSecret(unittest.TestCase):
    """type-secret.sh types only into a window of a dash-evo-tool process, and
    stops when the focus leaves it. A fake xdotool stands in for the display."""

    VALUE = "alpha bravo"

    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.dir)
        bin_dir = os.path.join(self.dir, "bin")
        os.mkdir(bin_dir)
        self.write(os.path.join(bin_dir, "xdotool"), FAKE_XDOTOOL)
        # Its process name (comm) is the script's file name: dash-evo-tool.
        gui = os.path.join(self.dir, "dash-evo-tool")
        self.write(gui, "#!/bin/sh\nread -r _\n")
        self.gui = subprocess.Popen([gui], stdin=subprocess.PIPE)
        self.addCleanup(self.gui.wait)
        self.addCleanup(self.gui.stdin.close)
        self.path = f"{bin_dir}:/usr/bin:/bin"

    def write(self, path, text):
        with open(path, "w") as f:
            f.write(text)
        os.chmod(path, 0o700)

    def type_secret(
        self, focus_pid, *args, env_file="test.env", switch_at="", extra_env=None
    ):
        with open(os.path.join(self.dir, env_file), "w") as f:
            f.write(f"E2E_WALLET_MNEMONIC={self.VALUE}\n")
        r = subprocess.run(
            [
                os.path.join(HERE, "type-secret.sh"),
                "--env-file",
                env_file,
                "E2E_WALLET_MNEMONIC",
                *args,
            ],
            cwd=self.dir,
            env={
                "PATH": self.path,
                "DISPLAY": ":fake",
                "STATE": self.dir,
                "FOCUS_PID": focus_pid,
                "SWITCH_AT": str(switch_at),
                **(extra_env or {}),
            },
            capture_output=True,
            text=True,
        )
        self.output = r.stdout + r.stderr
        typed = os.path.join(self.dir, "typed")
        if not os.path.exists(typed):
            return r.returncode, ""
        with open(typed) as f:
            return r.returncode, f.read()

    def test_the_value_is_typed_into_the_gui_under_test(self):
        self.assertEqual(self.type_secret(str(self.gui.pid)), (0, self.VALUE))
        os.unlink(os.path.join(self.dir, "typed"))
        self.assertEqual(self.type_secret(str(self.gui.pid), "2"), (0, "bravo"))

    def test_a_window_of_another_program_gets_nothing(self):
        self.assertEqual(self.type_secret(str(os.getpid())), (1, ""))

    def test_a_window_without_a_process_gets_nothing(self):
        self.assertEqual(self.type_secret(""), (1, ""))

    def test_typing_stops_when_the_focus_moves(self):
        code, typed = self.type_secret(str(self.gui.pid), switch_at=4)
        self.assertEqual(code, 1)
        self.assertTrue(
            self.VALUE.startswith(typed) and len(typed) < len(self.VALUE), repr(typed)
        )

    def test_an_option_shaped_env_file_is_read_as_a_file(self):
        self.assertEqual(
            self.type_secret(str(self.gui.pid), env_file="--version"), (0, self.VALUE)
        )

    def test_an_inherited_trace_never_prints_the_value(self):
        bash_env = os.path.join(self.dir, "trace.sh")
        self.write(bash_env, "set -x\n")
        for extra_env in [{"SHELLOPTS": "xtrace"}, {"BASH_ENV": bash_env}]:
            code, typed = self.type_secret(str(self.gui.pid), extra_env=extra_env)
            os.unlink(os.path.join(self.dir, "typed"))
            self.assertEqual((code, typed), (0, self.VALUE), extra_env)
            self.assertNotIn("bravo", self.output, extra_env)
            traced = [line for line in self.output.splitlines() if line.startswith("+")]
            self.assertEqual(traced, [], extra_env)


if __name__ == "__main__":
    unittest.main()
