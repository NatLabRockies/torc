#!/usr/bin/env python3
"""Check documentation links.

The internal checker validates Markdown links to local files and headings under docs/src plus
docs/README.md, and GitHub links to files of this repository on main, which it resolves in the
checkout instead of over HTTP. The external checker validates the other HTTP(S) URLs that appear
outside fenced code blocks and inline code spans. A dead external link (HTTP 404 or 410) is an
error. Any other failure (5xx, timeout, connection error) may be an outage or throttling, so it is
a warning unless --strict is given.
"""

from __future__ import annotations

import argparse
import os
import re
import sys
import time
import unicodedata
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
DOCS_ROOT = REPO_ROOT / "docs"
DOCS_SRC = DOCS_ROOT / "src"
LOCALHOST_NAMES = ("localhost", "127.0.0.1", "::1")
# Statuses that indicate the server is blocking automated checkers (bot detection, auth walls, or
# rate limiting) rather than a genuinely broken link. Treat these as reachable.
BOT_BLOCK_STATUSES = frozenset({401, 403, 429})
# Statuses that say the page is gone. Other failures may be temporary.
DEAD_STATUSES = frozenset({404, 410})
# Links to this repository's files on main. They are checked in the checkout: github.com throttles
# CI runners with HTTP 503, and the checkout is the tree a pull request will put on main.
OWN_REPO_FILE_RE = re.compile(
    r"^https://github\.com/NatLabRockies/torc/(?:blob|tree)/main/([^#?]*)"
)


@dataclass(frozen=True)
class LinkProblem:
    path: Path
    line: int
    target: str
    kind: str
    detail: str
    warning: bool = False


def docs_files() -> list[Path]:
    return sorted(DOCS_SRC.rglob("*.md")) + [DOCS_ROOT / "README.md"]


def fence_marker(line: str) -> tuple[str, int] | None:
    match = re.match(r"^\s*(?:>\s*)*([`~]{3,})", line)
    if not match:
        return None
    marker = match.group(1)
    return marker[0], len(marker)


def non_code_lines(text: str, *, strip_inline_code: bool) -> list[tuple[int, str]]:
    lines: list[tuple[int, str]] = []
    fence: tuple[str, int] | None = None
    for line_no, line in enumerate(text.splitlines(), 1):
        marker = fence_marker(line)
        if marker and fence is None:
            fence = marker
            continue
        if marker and fence is not None and marker[0] == fence[0] and marker[1] >= fence[1]:
            fence = None
            continue
        if fence is not None:
            continue
        if strip_inline_code:
            line = re.sub(r"`[^`]*`", "", line)
        lines.append((line_no, line))
    return lines


def mdbook_slug(heading: str) -> str:
    heading = re.sub(r"<[^>]+>", "", heading)
    heading = re.sub(r"`([^`]*)`", r"\1", heading)
    heading = re.sub(r"\[([^\]]+)\]\([^\)]*\)", r"\1", heading)
    heading = heading.strip().lower()
    heading = "".join(
        char
        for char in unicodedata.normalize("NFKD", heading)
        if not unicodedata.combining(char)
    )
    heading = re.sub(r"[^\w\s-]", "", heading, flags=re.UNICODE)
    return re.sub(r"\s+", "-", heading)


def collect_anchors(files: list[Path]) -> dict[Path, set[str]]:
    anchors: dict[Path, set[str]] = {}
    for path in files:
        counts: dict[str, int] = {}
        file_anchors = {""}
        for _, line in non_code_lines(path.read_text(errors="replace"), strip_inline_code=False):
            match = re.match(r"^(#{1,6})\s+(.*?)\s*#*\s*$", line)
            if not match:
                continue
            base = mdbook_slug(match.group(2))
            count = counts.get(base, 0)
            counts[base] = count + 1
            file_anchors.add(base if count == 0 else f"{base}-{count}")
        anchors[path.resolve()] = file_anchors
    return anchors


def check_internal_links(files: list[Path]) -> list[LinkProblem]:
    anchors = collect_anchors(files)
    problems: list[LinkProblem] = []
    link_re = re.compile(r'(?<!!)\[[^\]]+\]\(([^)\s]+)(?:\s+"[^"]*")?\)')

    for path in files:
        for line_no, line in non_code_lines(
            path.read_text(errors="replace"), strip_inline_code=True
        ):
            for match in link_re.finditer(line):
                raw = match.group(1).strip("<>")
                if not raw or raw.startswith(("http://", "https://", "mailto:", "tel:")):
                    continue

                if raw.startswith("#"):
                    target = path.resolve()
                    fragment = raw[1:]
                else:
                    raw_path, _, fragment = raw.partition("#")
                    raw_path = urllib.parse.unquote(raw_path)
                    if raw_path.startswith("/"):
                        target = (DOCS_SRC / raw_path.lstrip("/")).resolve()
                    else:
                        target = (path.parent / raw_path).resolve()

                if not target.exists():
                    problems.append(
                        LinkProblem(path, line_no, raw, "missing file", display_path(target))
                    )
                elif fragment:
                    fragment = urllib.parse.unquote(fragment)
                    if fragment not in anchors.get(target, {""}):
                        problems.append(
                            LinkProblem(path, line_no, raw, "missing anchor", fragment)
                        )

    return problems


def collect_external_urls(files: list[Path]) -> list[tuple[Path, int, str]]:
    urls: list[tuple[Path, int, str]] = []
    seen: set[str] = set()
    url_re = re.compile(r'https?://[^\s)>"\]]+')

    for path in files:
        for line_no, line in non_code_lines(
            path.read_text(errors="replace"), strip_inline_code=True
        ):
            for match in url_re.finditer(line):
                url = match.group(0).rstrip(".,;:")
                host = urllib.parse.urlparse(url).hostname or ""
                if host in LOCALHOST_NAMES:
                    continue
                if url in seen:
                    continue
                seen.add(url)
                urls.append((path, line_no, url))

    return urls


def own_repo_path(url: str) -> Path | None:
    """The checkout path a GitHub link to this repository's main branch points at, if it is one."""
    match = OWN_REPO_FILE_RE.match(url)
    if not match:
        return None
    return REPO_ROOT / urllib.parse.unquote(match.group(1))


def check_repo_links(files: list[Path]) -> list[LinkProblem]:
    problems: list[LinkProblem] = []
    for path, line_no, url in collect_external_urls(files):
        target = own_repo_path(url)
        if target is not None and not target.exists():
            problems.append(LinkProblem(path, line_no, url, "missing file", display_path(target)))
    return problems


def open_url(url: str, method: str, timeout: int) -> urllib.response.addinfourl:
    request = urllib.request.Request(
        url,
        method=method,
        headers={"User-Agent": "Mozilla/5.0 (compatible; torc-doc-link-check/1.0)"},
    )
    return urllib.request.urlopen(request, timeout=timeout)


def check_external_url(url: str, timeout: int, retries: int) -> tuple[str, bool] | None:
    """None when the URL is reachable, else the error and whether the link is dead."""
    last_error = ""
    for attempt in range(retries + 1):
        for method in ("HEAD", "GET"):
            try:
                with open_url(url, method, timeout):
                    return None
            except urllib.error.HTTPError as err:
                if err.code in BOT_BLOCK_STATUSES:
                    return None
                last_error = f"HTTP {err.code}"
                # Some servers answer HEAD with an error for a page GET serves, so only GET decides.
                if method == "GET" and err.code in DEAD_STATUSES:
                    return last_error, True
            except Exception as err:  # noqa: BLE001 - diagnostics should preserve the source error.
                last_error = f"{type(err).__name__}: {str(err)[:120]}"

        if attempt < retries:
            time.sleep(1 + attempt)

    return last_error, False


def check_external_links(
    files: list[Path], timeout: int, retries: int, strict: bool
) -> list[LinkProblem]:
    problems: list[LinkProblem] = []
    for path, line_no, url in collect_external_urls(files):
        if own_repo_path(url) is not None:
            continue
        failure = check_external_url(url, timeout, retries)
        if failure:
            error, dead = failure
            problems.append(
                LinkProblem(
                    path,
                    line_no,
                    url,
                    "external link failed" if dead or strict else "external link unreachable",
                    error,
                    warning=not dead and not strict,
                )
            )
    return problems


def display_path(path: Path) -> str:
    try:
        return str(path.relative_to(REPO_ROOT))
    except ValueError:
        return str(path)


def print_problems(problems: list[LinkProblem]) -> None:
    annotate = os.environ.get("GITHUB_ACTIONS") == "true"
    for problem in problems:
        file = display_path(problem.path)
        message = f"{problem.kind}: {problem.target} ({problem.detail})"
        if problem.warning and annotate:
            # A workflow command, so the warning shows on the run summary and the file.
            message = message.replace("%", "%25")
            print(f"::warning file={file},line={problem.line}::{message}")
        else:
            prefix = "warning: " if problem.warning else ""
            print(f"{file}:{problem.line}: {prefix}{message}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--internal", action="store_true", help="check local file and anchor links")
    parser.add_argument("--external", action="store_true", help="check HTTP(S) links")
    parser.add_argument("--timeout", type=int, default=12, help="external URL timeout in seconds")
    parser.add_argument("--retries", type=int, default=2, help="external URL retry count")
    parser.add_argument(
        "--strict",
        action="store_true",
        help="fail on any external link failure, not only on dead links",
    )
    args = parser.parse_args()

    if not args.internal and not args.external:
        args.internal = True
        args.external = True

    files = docs_files()
    problems: list[LinkProblem] = []
    if args.internal:
        problems.extend(check_internal_links(files))
        problems.extend(check_repo_links(files))
    if args.external:
        problems.extend(check_external_links(files, args.timeout, args.retries, args.strict))

    print_problems(problems)
    if any(not problem.warning for problem in problems):
        return 1

    checks = []
    if args.internal:
        checks.append("internal")
    if args.external:
        checks.append("external")
    warnings = f" with {len(problems)} warning(s)" if problems else ""
    print(f"Documentation link check passed ({', '.join(checks)}){warnings}.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
