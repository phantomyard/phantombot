#!/usr/bin/env python3
"""Checks the behaviour list. `check.py` fails on mistakes; `check.py --final`
also fails while any source is still open. `check.py --open` prints those."""
import pathlib
import re
import sys

here = pathlib.Path(__file__).parent
sources, reasons, errors = {}, {}, []
for line in (here / "sources.tsv").read_text().splitlines()[1:]:
    sid, title, reason = line.split("\t")
    if sid in sources:
        errors.append(f"sources.tsv: {sid} is listed twice")
    sources[sid] = title
    if reason:
        reasons[sid] = reason

entries, cited = {}, set()
for path in sorted(here.glob("*.md")):
    if path.name == "README.md":
        continue
    for block in re.split(r"^### ", path.read_text(), flags=re.M)[1:]:
        head = block.splitlines()[0]
        match = re.match(r"([A-Z]+-\d{3}) \S", head)
        if not match:
            errors.append(f"{path.name}: bad heading: {head}")
            continue
        eid = match[1]
        if eid in entries:
            errors.append(f"{eid} is used twice")
        entries[eid] = path.name
        for field in ("Bug", "Test", "Sources"):
            if not re.search(rf"^- {field}: \S", block, re.M):
                errors.append(f"{eid}: no {field} line")
        for line in re.findall(r"^- Sources: (.+)$", block, re.M):
            for sid in re.split(r",\s*", line):
                if sid not in sources:
                    errors.append(f"{eid}: unknown source {sid}")
                cited.add(sid)

both = cited & reasons.keys()
errors += [f"{sid} has an entry and a reason for having none" for sid in sorted(both)]
left = [sid for sid in sources if sid not in cited and sid not in reasons]
print(f"{len(entries)} entries; {len(sources)} sources: {len(cited)} covered, "
      f"{len(reasons)} not needed, {len(left)} open")
if "--open" in sys.argv:
    print("\n".join(f"{sid}\t{sources[sid]}" for sid in left))
print("\n".join(errors), file=sys.stderr, end="\n" if errors else "")
sys.exit(bool(errors) or ("--final" in sys.argv and bool(left)))
