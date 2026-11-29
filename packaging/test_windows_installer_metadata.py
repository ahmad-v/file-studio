"""Platform-independent checks for Windows MSI and Burn build metadata."""
import unittest

from package import rtf_license, windows_bundle_version, windows_msi_version


class WindowsInstallerMetadataTests(unittest.TestCase):
    def test_msi_version_is_numeric_and_prerelease_core_is_explicit(self):
        self.assertEqual(windows_msi_version("0.1.0~alpha1"), "0.1.0")
        self.assertEqual(windows_msi_version("0.1.1"), "0.1.1")
        self.assertEqual(windows_bundle_version("0.1.1"), "0.1.1.0")
        for invalid in ("1.2", "1.2.3.4", "1.2.65536", "x.y.z"):
            with self.subTest(invalid=invalid), self.assertRaises(SystemExit):
                windows_msi_version(invalid)

    def test_bundle_license_rtf_escapes_unicode_and_delimiters(self):
        rendered = rtf_license("MIT {license}\\ café\nnext")
        self.assertTrue(rendered.startswith(r"{\rtf1"))
        self.assertIn(r"\{license\}", rendered)
        self.assertIn(r"\\", rendered)
        self.assertIn(r"\u233?", rendered)
        self.assertIn(r"\par", rendered)


if __name__ == "__main__":
    unittest.main()
