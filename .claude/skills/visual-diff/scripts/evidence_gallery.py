#!/usr/bin/env python3
"""Build DIR/gallery.html: a keyboard-navigable gallery of an evidence directory.

usage: evidence_gallery.py DIR [--title TITLE]

DIR holds NN-name.png screenshots (NN = two or more digits, optional letter) and
an index.md whose tables list steps. A table cell that holds only screenshot
numbers ("26", "30, 31", "59-62", "00-01b") ties that row to those screenshots;
the row's other cells, under its `##` heading, become their caption. "26" also
matches 26b; "01b" matches only 01b; a range matches every number inside it.
Unreferenced screenshots get a neutral caption.

gallery.html references the files by relative name: keep it beside the PNGs and
index.md (every *.md in DIR is linked). Arrow keys, Home/End and the thumbnail
strip navigate; `gallery.html#NN-name.png` opens one screenshot. No external
resources, no timestamps: the same input gives the same bytes.
"""

import argparse
import html
import json
import re
import sys
from pathlib import Path

ITEM = r"\d{2,}[a-z]?(?:\s*[–—-]\s*\d{2,}[a-z]?)?"
REFS = re.compile(rf"{ITEM}(?:\s*,\s*{ITEM})*")
ONE = re.compile(r"(\d{2,})([a-z]?)(?:\s*[–—-]\s*(\d{2,})[a-z]?)?")
STEM = re.compile(r"(\d+)([a-z]?)(?=[-_.])")
SEPARATOR = re.compile(r"[\s|:-]+")
NEUTRAL = "No step in index.md references this screenshot."

PAGE = """<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>__TITLE__</title>
<style>
:root{--bg:#fff;--fg:#1b1b1b;--mut:#666;--acc:#0b63ce;--bd:#ddd}
@media (prefers-color-scheme:dark){:root{--bg:#141414;--fg:#e8e8e8;--mut:#9a9a9a;--acc:#5ea2ff;--bd:#333}}
body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.45 system-ui,sans-serif;display:flex;flex-direction:column;height:100vh}
header{display:flex;flex-wrap:wrap;gap:12px;align-items:center;padding:8px 16px;border-bottom:1px solid var(--bd)}
header b{font-size:15px}button{font:inherit;padding:4px 12px;cursor:pointer}.mut{color:var(--mut)}
#main{flex:1;display:flex;min-height:0}
#view{flex:1;display:flex;flex-direction:column;min-width:0;padding:8px 16px}
#img{flex:1;min-height:0;object-fit:contain;width:100%}
#cap{padding:6px 0;max-height:22vh;overflow:auto}#cap div{margin:2px 0}#cap .none{color:var(--mut)}
#strip{width:170px;overflow-y:auto;border-left:1px solid var(--bd);padding:6px}
#strip img{width:100%;display:block;border:3px solid transparent;margin-bottom:2px;cursor:pointer}
#strip img.on{border-color:var(--acc)}#strip span{font-size:11px;color:var(--mut)}
a{color:var(--acc)}
@media (max-width:700px){#main{flex-direction:column}#strip{width:auto;height:90px;display:flex;overflow-x:auto;border-left:0;border-top:1px solid var(--bd)}#strip div{width:110px;flex:none;margin-right:4px}}
</style></head><body>
<header><button id="prev" aria-label="Previous">&larr;</button><b id="name"></b><span id="pos"></span><button id="next" aria-label="Next">&rarr;</button>
__LINKS__<span class="mut">keys: &larr; &rarr; Home End</span></header>
<div id="main"><div id="view"><img id="img" alt=""><div id="cap"></div></div><div id="strip"></div></div>
<script type="application/json" id="items">__ITEMS__</script>
<script>
const items=JSON.parse(document.getElementById("items").textContent);let i=0;
const $=id=>document.getElementById(id),strip=$("strip"),url=s=>encodeURIComponent(s);
items.forEach((it,k)=>{const d=document.createElement("div"),im=document.createElement("img"),sp=document.createElement("span");
 im.loading="lazy";im.src=url(it.src);im.alt=it.src;sp.textContent=it.src;d.append(im,sp);d.onclick=()=>show(k);strip.appendChild(d)});
function show(k){i=(k+items.length)%items.length;const it=items[i];$("img").src=url(it.src);$("img").alt=it.src;
 $("name").textContent=it.src;$("pos").textContent=`${i+1} / ${items.length}`;
 const cap=$("cap");cap.textContent="";
 (it.cap.length?it.cap:[__NEUTRAL__]).forEach(c=>{const d=document.createElement("div");d.textContent=c;if(!it.cap.length)d.className="none";cap.appendChild(d)});
 [...strip.children].forEach((d,n)=>d.firstChild.classList.toggle("on",n===i));strip.children[i].scrollIntoView({block:"nearest",inline:"nearest"});
 history.replaceState(null,"","#"+url(it.src))}
$("prev").onclick=()=>show(i-1);$("next").onclick=()=>show(i+1);
addEventListener("keydown",e=>{if(e.altKey||e.ctrlKey||e.metaKey)return;
 if(e.key==="ArrowLeft")show(i-1);else if(e.key==="ArrowRight")show(i+1);else if(e.key==="Home")show(0);else if(e.key==="End")show(items.length-1)});
const start=()=>show(Math.max(0,items.findIndex(x=>x.src===decodeURIComponent(location.hash.slice(1)))));
addEventListener("hashchange",start);start();
</script></body></html>
"""


def die(message):
    print(f"evidence_gallery.py: {message}", file=sys.stderr)
    sys.exit(2)


def clean(cell):
    return re.sub(r"[`*]", "", cell).strip()


def matches(refs, number, letter):
    """True when the reference list REFS names the screenshot (NUMBER, LETTER)."""
    for first, first_letter, last in ONE.findall(refs):
        if last:
            if int(first) <= int(number) <= int(last):
                return True
        elif int(first) == int(number) and first_letter in ("", letter):
            return True
    return False


def parse_rows(text):
    """Yield (section, reference cell, caption text) for every table row with one."""
    section, header, rows = "", None, []
    lines = text.splitlines()
    for n, line in enumerate(lines):
        if line.startswith("#"):
            section = line.lstrip("#").strip()
        if not line.startswith("|") or SEPARATOR.fullmatch(line):
            continue
        nxt = lines[n + 1] if n + 1 < len(lines) else ""
        if nxt.startswith("|") and SEPARATOR.fullmatch(nxt):
            continue  # a header row
        cells = [clean(c) for c in line.strip().strip("|").split("|")]
        refs = [c for c in cells if REFS.fullmatch(c)]
        if not refs:
            continue
        # The first reference cell may be the row id itself ("30" / "T1"): keep it
        # in the caption only when it is not the cell that names the screenshots.
        rest = [c for c in cells if c and c not in refs]
        rows.append((section, ", ".join(refs), " — ".join(rest)))
    return rows


def main():
    ap = argparse.ArgumentParser(description="Build gallery.html for an evidence directory.")
    ap.add_argument("directory")
    ap.add_argument("--title", default="Screenshot gallery")
    args = ap.parse_args()
    d = Path(args.directory)
    if not (d / "index.md").is_file():
        die(f"{d}/index.md not found")
    pngs = sorted(p.name for p in d.glob("*.png"))
    if not pngs:
        die(f"no *.png in {d}")
    rows = parse_rows((d / "index.md").read_text(encoding="utf-8"))
    items = []
    for name in pngs:
        m = STEM.match(name)
        caps = []
        if m:
            for section, refs, text in rows:
                if matches(refs, *m.groups()):
                    caps.append(f"[{section}] {text}" if section else text)
        items.append({"src": name, "cap": caps})
    data = (
        json.dumps(items, ensure_ascii=False)
        .replace("<", "\\u003c")
        .replace(">", "\\u003e")
        .replace("&", "\\u0026")
        .replace(" ", "\\u2028")
        .replace(" ", "\\u2029")
    )
    links = "".join(
        f'<a href="{html.escape(p.name, quote=True)}">{html.escape(p.name)}</a>'
        for p in sorted(d.glob("*.md"))
    )
    fill = {
        "__TITLE__": html.escape(args.title),
        "__LINKS__": links,
        "__NEUTRAL__": json.dumps(NEUTRAL),
        "__ITEMS__": data,
    }
    page = re.sub("|".join(fill), lambda m: fill[m.group()], PAGE)
    (d / "gallery.html").write_text(page, encoding="utf-8")
    print(f"{d}/gallery.html: {len(items)} screenshots, {sum(1 for x in items if x['cap'])} captioned")


if __name__ == "__main__":
    main()
