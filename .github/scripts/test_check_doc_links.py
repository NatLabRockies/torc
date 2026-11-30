#!/usr/bin/env python3
"""Tests for check-doc-links.py helpers."""

from __future__ import annotations

import importlib.util
import sys
import unittest
import urllib.error
from unittest import mock
from pathlib import Path


SCRIPT = Path(__file__).with_name("check-doc-links.py")
SPEC = importlib.util.spec_from_file_location("check_doc_links", SCRIPT)
assert SPEC is not None
check_doc_links = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
sys.modules[SPEC.name] = check_doc_links
SPEC.loader.exec_module(check_doc_links)


class NonCodeLinesTest(unittest.TestCase):
    def test_ignores_blockquoted_fenced_code(self) -> None:
        text = "\n".join(
            [
                "visible [link](target.md)",
                "> ```console",
                "> hidden [link](missing.md)",
                "> https://example.invalid",
                "> ```",
                "also visible",
            ]
        )

        self.assertEqual(
            check_doc_links.non_code_lines(text, strip_inline_code=False),
            [(1, "visible [link](target.md)"), (6, "also visible")],
        )


class OwnRepoPathTest(unittest.TestCase):
    def test_maps_main_branch_file_links_to_the_checkout(self) -> None:
        root = check_doc_links.REPO_ROOT
        base = "https://github.com/NatLabRockies/torc"
        self.assertEqual(
            check_doc_links.own_repo_path(f"{base}/blob/main/docs/README.md#L3"),
            root / "docs/README.md",
        )
        self.assertEqual(
            check_doc_links.own_repo_path(f"{base}/tree/main/examples"), root / "examples"
        )

    def test_leaves_other_links_to_the_external_check(self) -> None:
        for url in (
            "https://github.com/NatLabRockies/torc/releases",
            "https://github.com/NatLabRockies/torc/blob/v1.0.0/README.md",
            "https://github.com/other/torc/blob/main/README.md",
        ):
            self.assertIsNone(check_doc_links.own_repo_path(url))


class CheckExternalUrlTest(unittest.TestCase):
    def check(self, *outcomes: object) -> tuple[str, bool] | None:
        """Check a URL whose requests (HEAD, GET, HEAD, ...) have these outcomes."""
        with (
            mock.patch.object(check_doc_links, "open_url", side_effect=outcomes),
            mock.patch.object(check_doc_links.time, "sleep"),
        ):
            return check_doc_links.check_external_url("https://example.invalid", 1, retries=1)

    @staticmethod
    def http(code: int) -> urllib.error.HTTPError:
        return urllib.error.HTTPError("https://example.invalid", code, "", None, None)

    def test_not_found_is_dead_without_retrying(self) -> None:
        self.assertEqual(self.check(self.http(404), self.http(404)), ("HTTP 404", True))

    def test_server_error_and_timeout_are_not_dead(self) -> None:
        self.assertEqual(self.check(*[self.http(503)] * 4), ("HTTP 503", False))
        self.assertEqual(self.check(*[TimeoutError("timed out")] * 4)[1], False)

    def test_recovers_on_retry(self) -> None:
        self.assertIsNone(self.check(self.http(503), self.http(503), mock.MagicMock()))

    def test_bot_block_counts_as_reachable(self) -> None:
        self.assertIsNone(self.check(self.http(403)))


if __name__ == "__main__":
    unittest.main()
