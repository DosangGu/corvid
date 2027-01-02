"""Unit tests for tools/check_doc_links.py."""

from __future__ import annotations

from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_doc_links


class CheckDocLinksTest(unittest.TestCase):
    def test_accepts_valid_relative_links_and_ignores_external_or_anchor(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs" / "images").mkdir(parents=True)
            (root / "docs" / "guide.md").write_text("# Guide\n", encoding="utf-8")
            (root / "docs" / "images" / "pic.png").write_bytes(b"png")
            readme = root / "README.md"
            readme.write_text(
                "\n".join(
                    [
                        "[guide](docs/guide.md)",
                        "[section](docs/guide.md#guide)",
                        "[dir](docs)",
                        "![pic](docs/images/pic.png)",
                        "[titled](docs/guide.md \"Guide title\")",
                        "[wrapped](<docs/guide.md>)",
                        "[anchor](#local)",
                        "[web](https://example.com/missing.md)",
                        "[mail](mailto:test@example.com)",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )

            checked, broken = check_doc_links.find_broken_links(root, [readme])
            self.assertEqual(checked, 6)
            self.assertEqual(broken, [])

    def test_reports_missing_and_escaping_links_with_line_numbers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            parent = Path(tmp)
            root = parent / "repo"
            root.mkdir()
            (parent / "outside.md").write_text("outside\n", encoding="utf-8")
            doc = root / "README.md"
            doc.write_text(
                "\n".join(
                    [
                        "line 1",
                        "[missing](docs/nope.md)",
                        "[escape](../outside.md)",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )

            checked, broken = check_doc_links.find_broken_links(root, [doc])
            self.assertEqual(checked, 2)
            self.assertEqual(
                [(item.file, item.line, item.target) for item in broken],
                [
                    ("README.md", 2, "docs/nope.md"),
                    ("README.md", 3, "../outside.md"),
                ],
            )
            self.assertIn("does not exist", broken[0].reason)
            self.assertIn("escapes repository root", broken[1].reason)

    def test_ignores_links_in_code_fences_and_inline_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            doc = root / "README.md"
            doc.write_text(
                "\n".join(
                    [
                        "Inline `[broken](missing-inline.md)` should be ignored.",
                        "```markdown",
                        "[broken](missing-backtick-fence.md)",
                        "```",
                        "~~~~markdown",
                        "[broken](missing-tilde-fence.md)",
                        "~~~~",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )

            checked, broken = check_doc_links.find_broken_links(root, [doc])
            self.assertEqual(checked, 0)
            self.assertEqual(broken, [])

    def test_repository_has_no_broken_relative_markdown_links(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        md_files = check_doc_links.collect_markdown_files(repo_root)
        self.assertGreater(len(md_files), 0)
        checked, broken = check_doc_links.find_broken_links(repo_root, md_files)
        self.assertGreater(checked, 0)
        self.assertEqual(broken, [])


if __name__ == "__main__":
    unittest.main()
