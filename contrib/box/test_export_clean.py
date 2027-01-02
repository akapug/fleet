#!/usr/bin/env python3
# gate-suite: 15 contrib/box
"""Verify tracked non-test files under contrib/box/ contain no internal markers."""

from pathlib import Path
import re
import subprocess
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
BOX_DIR = REPO_ROOT / "contrib" / "box"

FORBIDDEN_PATTERNS = (
    ("internal task ID", re.compile(r"\btask/\d{4,}\b")),
    ("internal date marker", re.compile(r"\b12-30\b")),
)


def tracked_box_files() -> list[Path]:
    if (REPO_ROOT / ".git").exists():
        out = subprocess.check_output(
            ["git", "-C", str(REPO_ROOT), "ls-files", "-z", "contrib/box"],
            text=True,
        )
        candidates = [REPO_ROOT / rel for rel in out.split("\0") if rel]
    else:
        candidates = [
            p for p in BOX_DIR.rglob("*")
            if "__pycache__" not in p.parts and p.suffix != ".pyc"
        ]
    files: list[Path] = []
    for path in candidates:
        if path.name == Path(__file__).name or path.name.startswith("test_"):
            continue
        if path.is_file():
            files.append(path)
    return sorted(files)


class TestBoxExportClean(unittest.TestCase):
    def test_no_internal_markers_in_contrib_box(self) -> None:
        files = tracked_box_files()
        self.assertGreater(len(files), 0, "expected tracked files under contrib/box/")

        findings: list[str] = []
        for path in files:
            rel = path.relative_to(REPO_ROOT).as_posix()
            text = path.read_text(encoding="utf-8", errors="replace")
            for lineno, line in enumerate(text.splitlines(), start=1):
                for label, pattern in FORBIDDEN_PATTERNS:
                    if pattern.search(line):
                        findings.append(f"{rel}:{lineno} [{label}]: {line.strip()}")

        if findings:
            summary = "\n".join(findings)
            self.fail(
                f"found {len(findings)} internal marker(s) under contrib/box/:\n{summary}"
            )


if __name__ == "__main__":
    unittest.main()
