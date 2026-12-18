#!/usr/bin/env python3
"""Build DIR/gallery.html: a keyboard-navigable gallery of an evidence directory.

usage: evidence_gallery.py DIR [--title TITLE]

DIR must hold only screenshots you have inspected (regular `NN-name.png` files,
NN = two or more digits, optional letter) and a sanitized `index.md`: nothing
is shared that is not checked first. Symlinks and directories are ignored.

Captions come from the Markdown tables of index.md (outside fenced code blocks;
a header such as `# | Step | Screens` is a table, not a heading; outer pipes optional, cells
split on unescaped pipes, empty cells kept, `\\|` is a literal pipe, only paired `*`/`**`/backtick
markers are removed). A table ties its rows to
screenshots only if its header row has a column named `#`, `Screen(s)`,
`Screenshot(s)` or `Shot(s)` (any case). In such a column, a cell made only of
references ("26", "30, 31", "59-62", "00-01b"; hyphen, en or em dash) names
screenshots; every other cell stays in the caption, numbers included. Tables
without such a column are ignored. A reference "26" matches 26 and 26b, "01b"
only 01b, and a range matches the ordered (number, letter) pairs between its
ends ("00-01b" covers 00, 01 and 01b, not 01c). Screenshots that no row names
get a neutral caption and are listed on stderr.

gallery.html references the files by relative name: keep it beside the PNGs and
index.md (the only link it adds). An existing symlink or non-file at that path
is refused. Arrow keys, Home/End and the thumbnail strip
navigate; `gallery.html#NN-name.png` opens one screenshot. No external
resources, no timestamps: the same input gives the same bytes.
"""

import argparse
import html
import json
import re
import sys
from pathlib import Path

DASH = "[\u2013\u2014-]"
ITEM = rf"\d{{2,}}[a-z]?(?:\s*{DASH}\s*\d{{2,}}[a-z]?)?"
REFS = re.compile(rf"{ITEM}(?:\s*,\s*{ITEM})*")
ONE = re.compile(rf"(\d{{2,}})([a-z]?)(?:\s*{DASH}\s*(\d{{2,}})([a-z]?))?")
STEM = re.compile(r"(\d+)([a-z]?)(?=[-_.])")
SEPARATOR = re.compile(r"[\s|:-]+")
PIPE = re.compile(r"(?<!\\)\|")
HEADING = re.compile(r"#{1,6}\s")
FENCE = re.compile(r" {0,3}(`{3,}|~{3,})")
HEADERS = {"#", "screen", "screens", "screenshot", "screenshots", "shot", "shots"}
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
<a href="index.md">index.md</a><span class="mut">keys: &larr; &rarr; Home End</span></header>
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
const keys={ArrowLeft:()=>show(i-1),ArrowRight:()=>show(i+1),Home:()=>show(0),End:()=>show(items.length-1)};
addEventListener("keydown",e=>{if(e.altKey||e.ctrlKey||e.metaKey||!keys[e.key])return;e.preventDefault();keys[e.key]()});
const hashName=()=>{try{return decodeURIComponent(location.hash.slice(1))}catch(e){return""}};
const start=()=>show(Math.max(0,items.findIndex(x=>x.src===hashName())));
addEventListener("hashchange",start);start();
</script></body></html>
"""


def die(message):
    print(f"evidence_gallery.py: {message}", file=sys.stderr)
    sys.exit(2)


CODE = re.compile(r"`([^`]+)`")
EMPHASIS = [re.compile(p) for p in (r"\*\*(?=\S)(.+?)(?<=\S)\*\*", r"\*(?=\S)(.+?)(?<=\S)\*")]


def clean(cell):
    """Drop paired code/emphasis markers; code contents are kept verbatim."""
    spans = []

    def mask(match):  # code spans are set aside, so emphasis around them is still removed
        spans.append(match.group(1))
        return f"\0{len(spans) - 1}\0"

    cell = CODE.sub(mask, cell)
    for pattern in EMPHASIS:
        cell = pattern.sub(r"\1", cell)
    return re.sub(r"\0(\d+)\0", lambda m: spans[int(m.group(1))], cell).strip()


def cells(line):
    """Split a table row on unescaped pipes; empty cells stay, `\\|` is a literal pipe."""
    line = line.strip()
    line = line[1:] if line.startswith("|") else line
    line = line[:-1] if line.endswith("|") and not line.endswith("\\|") else line
    return [clean(c.replace("\\|", "|")) for c in re.split(r"(?<!\\)\|", line)]


def matches(refs, number, letter):
    """True when the reference list REFS names the screenshot (NUMBER, LETTER)."""
    key = (int(number), letter)
    for first, first_letter, last, last_letter in ONE.findall(refs):
        if last:
            low, high = (int(first), first_letter), (int(last), last_letter or "\uffff")
        elif first_letter:
            low = high = (int(first), first_letter)
        else:
            low, high = (int(first), ""), (int(first), "\uffff")
        if low <= key <= high:
            return True
    return False


def parse_rows(text):
    """Return (section, references, caption) for each row of a table with a screenshot column."""
    rows, section, columns = [], "", set()
    lines = text.splitlines()
    is_row = lambda l: bool(PIPE.search(l))
    is_sep = lambda l: is_row(l) and "-" in l and SEPARATOR.fullmatch(l) is not None
    fence = ""
    for n, line in enumerate(lines):
        marker = FENCE.match(line)
        if fence:  # inside a fenced code block: nothing here is a table
            if marker and marker.group(1)[0] == fence[0] and len(marker.group(1)) >= len(fence) and line.strip() == marker.group(1):
                fence = ""
            continue
        if marker:
            fence, columns = marker.group(1), set()
            continue
        following = lines[n + 1] if n + 1 < len(lines) else ""
        header = is_row(line) and is_sep(following)  # `# | Step | Screens` is a table, not a heading
        if HEADING.match(line) and not header:
            section, columns = line.lstrip("#").strip(), set()
            continue
        if not is_row(line):
            columns = set()
            continue
        if is_sep(line):
            continue
        if header:
            columns = {i for i, c in enumerate(cells(line)) if c.lower() in HEADERS}
            continue
        row = cells(line)
        named = [i for i in sorted(columns) if i < len(row) and REFS.fullmatch(row[i])]
        if named:
            caption = " \u2014 ".join(c for i, c in enumerate(row) if c and i not in named)
            rows.append((section, ", ".join(row[i] for i in named), caption))
    return rows


def sort_key(name):
    """Numbered screenshots by number, then letter, then name; the rest by name after them."""
    m = STEM.match(name)
    return (0, int(m.group(1)), m.group(2), name) if m else (1, 0, "", name)


def regular(path):
    return path.is_file() and not path.is_symlink()


def main():
    ap = argparse.ArgumentParser(description="Build gallery.html for an evidence directory.")
    ap.add_argument("directory")
    ap.add_argument("--title", default="Screenshot gallery")
    args = ap.parse_args()
    d = Path(args.directory)
    if not regular(d / "index.md"):
        die(f"{d}/index.md not found")
    pngs = sorted((p.name for p in d.glob("*.png") if regular(p)), key=sort_key)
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
                    caps.append(f"[{section}] {text}".rstrip() if section else text)
        items.append({"src": name, "cap": caps})
    data = (
        json.dumps(items, ensure_ascii=False)
        .replace("<", "\\u003c")
        .replace(">", "\\u003e")
        .replace("&", "\\u0026")
        .replace("\u2028", "\\u2028")
        .replace("\u2029", "\\u2029")
    )
    fill = {
        "__TITLE__": html.escape(args.title),
        "__NEUTRAL__": json.dumps(NEUTRAL),
        "__ITEMS__": data,
    }
    page = re.sub("|".join(fill), lambda m: fill[m.group()], PAGE)
    out = d / "gallery.html"
    if out.is_symlink() or (out.exists() and not out.is_file()):
        die(f"{out} is a symlink or not a regular file; remove it first")
    out.write_text(page, encoding="utf-8")
    unnamed = [x["src"] for x in items if not x["cap"]]
    if unnamed:
        print("note: no index.md row names: " + ", ".join(unnamed), file=sys.stderr)
    print(f"{d}/gallery.html: {len(items)} screenshots, {len(items) - len(unnamed)} captioned")


if __name__ == "__main__":
    main()
