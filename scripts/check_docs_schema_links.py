#!/usr/bin/env python3
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Check published schema links in both generated external documentation trees."""

import argparse
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urljoin, urlsplit

SITE = "https://docs.metrum.ai/metrum-ai-bench-cli/"


class Links(HTMLParser):
    def __init__(self):
        super().__init__()
        self.hrefs = []

    def handle_starttag(self, tag, attrs):
        if tag == "a":
            href = dict(attrs).get("href")
            if href:
                self.hrefs.append(href)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version")
    args = parser.parse_args()
    trees = {args.version: Path("build"), "latest": Path("build-latest")}
    roots = {urlsplit(urljoin(SITE, version + "/")).path: tree for version, tree in trees.items()}
    errors = []
    for base, tree in roots.items():
        if not (tree / "index.html").is_file():
            parser.error(f"missing documentation build in {tree}")
        for page in tree.rglob("*.html"):
            path = page.relative_to(tree)
            route = path.parent.as_posix() + "/" if path.name == "index.html" else path.with_suffix("").as_posix()
            url = urljoin(SITE, base + route)
            links = Links()
            links.feed(page.read_text(encoding="utf-8"))
            for href in links.hrefs:
                target = urlsplit(urljoin(url, href))
                target_path = unquote(target.path)
                if target.hostname != urlsplit(SITE).hostname or "schemas" not in target_path.split("/"):
                    continue
                for prefix, root in roots.items():
                    if target_path.startswith(prefix):
                        file = (root / target_path[len(prefix):]).resolve()
                        if file.is_relative_to(root.resolve()) and file.is_file():
                            break
                else:
                    errors.append(f"{page}: {href}")
    if errors:
        raise SystemExit("Broken internal schema links:\n" + "\n".join(errors))


if __name__ == "__main__":
    main()
