"""Check local Markdown links in the checkout and the native package's asset set."""
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]


def read_page(path):
    """Read this project's ATX headings and inline links outside fenced examples."""
    headings = set()
    links = []
    fence = None
    for number, line in enumerate((ROOT / path).read_text(encoding="utf8").splitlines(), 1):
        stripped = line.lstrip()
        if fence:
            if stripped.rstrip() == fence:
                fence = None
            continue
        if match := re.match(r"^(`{3,}|~{3,})", stripped):
            fence = match[1]
            continue
        if match := re.match(r"^#{1,6}\s+(.+)", stripped):
            base = re.sub(r"[^\w -]", "", match[1].strip().lower()).replace(" ", "-")
            slug = base
            suffix = 0
            while slug in headings:
                suffix += 1
                slug = f"{base}-{suffix}"
            headings.add(slug)
        for url in re.findall(r"\]\(([^)\s]+)\)", line):
            link = urlsplit(url)
            if link.scheme or link.netloc:
                continue
            target = path.parent / unquote(link.path) if link.path else path
            links.append((number, url, Path(os.path.normpath(target)), unquote(link.fragment)))
    if fence:
        raise ValueError(f"{path}: unclosed code fence")
    return headings, links


def config_links(path):
    """TOML comments point to docs/ from the checkout or package root."""
    for number, line in enumerate((ROOT / path).read_text(encoding="utf8").splitlines(), 1):
        if line.lstrip().startswith("#"):
            for url in re.findall(r"\bdocs/[\w./-]+\.md(?:#[\w-]+)?", line):
                target, _, fragment = url.partition("#")
                yield number, url, Path(target), fragment


def check(label, files, pages):
    paths = files | {parent for path in files for parent in path.parents}
    count = 0
    errors = []
    for page, (_, links) in pages.items():
        if page not in files:
            continue
        for number, url, target, fragment in links:
            count += 1
            missing_anchor = fragment and (target not in pages or fragment not in pages[target][0])
            if target not in paths or missing_anchor:
                errors.append(f"{label} {page}:{number}: broken link {url}")
    print(f"{label}: {count} local links")
    return errors


def main():
    tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT)
    files = {Path(os.fsdecode(path)) for path in tracked.split(b"\0") if path}
    pages = {path: read_page(path) for path in sorted(files) if path.suffix == ".md"}
    for path in sorted(files):
        if path.suffix == ".toml":
            pages[path] = (set(), list(config_links(path)))
    errors = check("source", files, pages)

    # package.py stages Git assets, then notices.py supplies the license files.
    assets = runpy.run_path(str(ROOT / "scripts/package.py"))["ASSETS"]
    package = {Path("LICENSE"), Path("THIRD_PARTY_NOTICES")}
    for name in assets:
        root = Path(name)
        matches = {path for path in files if path == root or root in path.parents}
        if not matches:
            errors.append(f"package: missing asset {name}")
        package.update(matches)
    errors.extend(check("package", package, pages))
    if errors:
        sys.exit("\n".join(errors))


if __name__ == "__main__":
    main()
