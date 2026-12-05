#!/usr/bin/env python3
"""Writes suggestions.json from list.txt.

Each repository in the list is looked up on GitHub once, here, so the app can
show a category (name, description, size, stars) without asking GitHub for
anything. Someone who is not signed in gets 60 requests an hour.

Needs the GitHub CLI, signed in: `gh auth status`.

    python3 suggestions/update.py

Stops without writing when a repository is not found. Says so, and goes on,
when one has moved (the list should take its new name), is archived, or is
large for a phone.
"""

import json
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
# The app reads this number first and ignores a file it was not written for.
FORMAT = 1
LARGE_KB = 1024 * 1024


def read_list(path):
    """[(title, [owner/name, ...]), ...] in the order of the file."""
    categories = []
    for number, raw in enumerate(path.read_text().splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("[") and line.endswith("]"):
            categories.append((line[1:-1].strip(), []))
        elif re.fullmatch(r"[\w.-]+/[\w.-]+", line) and categories:
            categories[-1][1].append(line)
        else:
            sys.exit(f"{path.name}:{number}: neither [A Category] nor owner/name: {line}")
    return categories


def look_up(name):
    done = subprocess.run(["gh", "api", f"repos/{name}"], capture_output=True, text=True)
    if done.returncode != 0:
        return name, None, done.stderr.strip()
    return name, json.loads(done.stdout), None


def main():
    categories = read_list(HERE / "list.txt")
    names = sorted({name for _, listed in categories for name in listed})
    with ThreadPoolExecutor(max_workers=8) as pool:
        found = {name: (data, problem) for name, data, problem in pool.map(look_up, names)}

    missing = [f"  {name}: {problem}" for name, (data, problem) in found.items() if data is None]
    if missing:
        sys.exit("Not found on GitHub, nothing written:\n" + "\n".join(missing))

    for name, (data, _) in found.items():
        if data["full_name"].lower() != name.lower():
            print(f"moved:    {name} is now {data['full_name']}", file=sys.stderr)
        if data["archived"]:
            print(f"archived: {name}", file=sys.stderr)
        if data["size"] == 0:
            print(f"empty:    {name}", file=sys.stderr)
        if data["size"] > LARGE_KB:
            print(f"large:    {name} is {data['size'] / LARGE_KB:.1f} GB", file=sys.stderr)

    def entry(name):
        data = found[name][0]
        return {
            # GitHub's own id: what the app knows a repository by, so one
            # added from here is the same one a search finds.
            "id": data["id"],
            "name": data["full_name"],
            "summary": (data["description"] or "").strip(),
            "sizeKB": data["size"],
            "stars": data["stargazers_count"],
        }

    document = {
        "format": FORMAT,
        "updated": datetime.now(timezone.utc).strftime("%Y-%m-%d"),
        "categories": [
            {
                "id": re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-"),
                "title": title,
                "repositories": [entry(name) for name in listed],
            }
            for title, listed in categories
        ],
    }
    out = HERE / "suggestions.json"
    out.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
    total = sum(len(listed) for _, listed in categories)
    print(f"{out.name}: {len(categories)} categories, {total} repositories")


if __name__ == "__main__":
    main()
