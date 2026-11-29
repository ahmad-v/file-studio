import unittest

from dmg_lifecycle import validate_info_plist
from package import CFG, macos_bundle_versions


class DmgLifecycleTests(unittest.TestCase):
    def test_accepts_configured_application_bundle_identity(self):
        validate_info_plist({
            "CFBundleExecutable": CFG["name"],
            "CFBundleIdentifier": CFG["app_id"],
            "CFBundleName": CFG["title"],
            "CFBundlePackageType": "APPL",
            "CFBundleVersion": "0.1.0",
            "CFBundleShortVersionString": "0.1.0",
        })

    def test_rejects_different_bundle_identifier(self):
        with self.assertRaisesRegex(RuntimeError, "identity"):
            validate_info_plist({
                "CFBundleExecutable": CFG["name"],
                "CFBundleIdentifier": "org.example.unrelated",
                "CFBundleName": CFG["title"],
                "CFBundlePackageType": "APPL",
                "CFBundleVersion": "0.1.0",
                "CFBundleShortVersionString": "0.1.0",
            })

    def test_rejects_non_application_bundle(self):
        with self.assertRaisesRegex(RuntimeError, "application bundle"):
            validate_info_plist({
                "CFBundleExecutable": CFG["name"],
                "CFBundleIdentifier": CFG["app_id"],
                "CFBundleName": CFG["title"],
                "CFBundlePackageType": "BNDL",
                "CFBundleVersion": "0.1.0",
                "CFBundleShortVersionString": "0.1.0",
            })

    def test_package_prerelease_maps_to_valid_bundle_versions(self):
        self.assertEqual(macos_bundle_versions("2.4.1~alpha2"), ("2.4.1", "2.4.1"))

    def test_rejects_version_with_non_numeric_bundle_suffix(self):
        with self.assertRaisesRegex(SystemExit, "Info.plist"):
            macos_bundle_versions("2.4.1-beta+build")

    def test_rejects_bundle_version_drift(self):
        with self.assertRaisesRegex(RuntimeError, "versions"):
            validate_info_plist({
                "CFBundleExecutable": CFG["name"],
                "CFBundleIdentifier": CFG["app_id"],
                "CFBundleName": CFG["title"],
                "CFBundlePackageType": "APPL",
                "CFBundleVersion": "1",
                "CFBundleShortVersionString": "0.1.0",
            })


if __name__ == "__main__":
    unittest.main()
