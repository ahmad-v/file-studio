"""Exercise the native Linux package staging tree without compiling Rust."""
import tempfile
import unittest
from pathlib import Path

from package import CFG, R, linux_tree


class LinuxPackageStagingTests(unittest.TestCase):
    def test_unsigned_development_package_includes_notices_and_provisional_identity(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "root"
            binary = Path(temporary) / CFG["name"]
            binary.write_bytes(b"development fixture")

            linux_tree(root, binary, development_unsigned=True)

            app_root = root / "usr/lib" / CFG["name"]
            self.assertTrue((app_root / "PAYLOAD_STATUS.txt").is_file())
            self.assertIn("identity remains provisional", (app_root / "PAYLOAD_STATUS.txt").read_text())
            self.assertIn(CFG["app_id"], (app_root / "PROVISIONAL_PACKAGE_IDENTITY.txt").read_text())
            notice = root / "usr/share/doc" / CFG["name"] / "THIRD_PARTY_NOTICES.md"
            self.assertEqual(notice.read_bytes(), (R / "THIRD_PARTY_NOTICES.md").read_bytes())


if __name__ == "__main__":
    unittest.main()
