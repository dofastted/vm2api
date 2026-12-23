import io
from pathlib import Path
import unittest
from unittest.mock import patch

from mirror import check_prefix


class PrefixTests(unittest.TestCase):
    def verify(self, old, new, manifest):
        previous, current = Path("previous"), Path("current")

        def reader(path, mode):
            self.assertEqual(mode, "rb")
            return io.BytesIO(old if path == previous / "log" else new)

        with patch.object(Path, "is_dir", return_value=True), \
                patch.object(Path, "rglob", return_value=[previous / "log"]), \
                patch.object(Path, "is_symlink", return_value=False), \
                patch.object(Path, "is_file", return_value=True), \
                patch.object(Path, "open", reader), patch("mirror.BLOCK", 3):
            check_prefix(previous, current, manifest)

    def test_only_append_accepted(self):
        self.verify(b"entry", b"entry next", {"log": "verified"})
        for data in (b"ent", b"entrX next", b"other"):
            with self.subTest(data=data), self.assertRaises(ValueError):
                self.verify(b"entry", data, {"log": "verified"})

    def test_reject_missing_file_or_empty_prefix(self):
        with self.assertRaises(ValueError):
            self.verify(b"log", b"log", {})
        with self.assertRaises(ValueError):
            self.verify(b"", b"log", {"log": "verified"})
