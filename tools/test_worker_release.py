"""Offline checks for the GitHub Actions release matrix."""
import contextlib
import hashlib
import io
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import worker_release as release


class ReleaseTests(unittest.TestCase):
    def test_all_channels_have_unique_archives_and_guides(self):
        items = release.select([], [])
        self.assertEqual(len(items), 11)
        self.assertEqual(len({i["archive"] for i in items}), 11)
        for item in items:
            self.assertEqual(item["tag"], "")
            self.assertTrue(Path("docs", item["guide"]).is_file())
            self.assertIn(item["archive"], Path("README.md").read_text(encoding="utf-8"))

    def test_separate_versions_and_numeric_order(self):
        past = ["v0.6.0", "amd-linux-x64-v0.9.0", "amd-windows-x64-v0.8.3"]
        tags = ["amd-windows-x64-v0.8.4", "amd-linux-x64-v0.10.0"]
        self.assertEqual([i["tag"] for i in release.select(tags, past)], tags)
        single = release.select(["cpu-android-arm64-v0.7.0"], past)
        self.assertEqual(len(single), 1)
        self.assertEqual(single[0]["archive"], "mfc-worker-android-arm64.zip")

    def test_rejects_rollbacks_duplicates_and_wrong_targets(self):
        for tags in [
            ["cpu-windows-x64-v0.6.0"],
            ["amd-linux-x64-v0.7.0"],
            ["cpu-macos-arm64-v0.7.0", "cpu-macos-arm64-v0.8.0"],
            ["metal-linux-x64-v1.0.0"], ["cpu-macos-x64-v0.07.0"],
            ["cpu-android-arm64-v0.7.0/bad"], ["v0.7.0"],
        ]:
            with self.subTest(tags=tags), self.assertRaises(ValueError):
                release.select(tags, ["amd-linux-x64-v0.8.0"])

    @patch("worker_release.output")
    def test_annotation_must_belong_to_checkout(self, output):
        tag = "metal-macos-arm64-v0.7.0"
        for responses in (["commit"], ["tag", "a", "b"], ["tag", "a", "a", ""]):
            output.side_effect = responses
            with self.assertRaises(ValueError):
                release.annotation(tag)

    def test_archive_and_executable_identity(self):
        item = release.select(["cpu-windows-x64-v0.7.0"], [])[0]
        with tempfile.TemporaryDirectory() as root, contextlib.redirect_stdout(io.StringIO()):
            folder = Path(root)
            archive = folder / item["archive"]
            checksum = folder / (archive.name + ".sha256")
            with zipfile.ZipFile(archive, "w") as z:
                z.writestr(item["executable"], "MFChain Worker " + item["tag"])
                z.writestr(item["guide"], "Guide")
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            checksum.write_text(f"{digest}  {archive.name}\n")
            self.assertEqual(release.verify(item, folder), digest)
            with self.assertRaises(ValueError):
                release.verify(dict(item, tag="cpu-windows-x64-v0.7.1"), folder)
            checksum.write_text("0" * 64 + f"  {archive.name}\n")
            with self.assertRaises(ValueError):
                release.verify(item, folder)

    @patch("worker_release.output", side_effect=AssertionError("unexpected GitHub or Git call"))
    def test_pull_request_cannot_select_releases(self, _):
        with tempfile.TemporaryDirectory() as root, contextlib.redirect_stdout(io.StringIO()):
            dest = Path(root, "out")
            with patch.dict(os.environ, {"GITHUB_EVENT_NAME": "pull_request", "GITHUB_OUTPUT": str(dest),
                                         "RELEASE_TAGS": "cpu-windows-x64-v0.7.0"}):
                release.plan()
            self.assertIn("publish=false", dest.read_text())


if __name__ == "__main__":
    unittest.main()
