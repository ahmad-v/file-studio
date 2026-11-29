import subprocess
import tempfile
import unittest
from pathlib import Path

from dmg_lifecycle import (
    collect_bundle_evidence,
    validate_info_plist,
    verify_network_denial_probe,
)
from package import CFG, macos_bundle_versions


class DmgLifecycleTests(unittest.TestCase):
    def test_bundle_evidence_is_captured_before_mounted_source_disappears(self):
        with tempfile.TemporaryDirectory() as temporary:
            app = Path(temporary) / "Example.app"
            resources = app / "Contents" / "Resources"
            resources.mkdir(parents=True)
            notice = resources / "THIRD_PARTY_NOTICES.md"
            notice.write_text("third party notice\n", encoding="utf-8")
            (app / "Contents" / "Info.plist").write_bytes(b"plist")
            content, size = collect_bundle_evidence(app)
            self.assertEqual(content, "third party notice\n")
            self.assertEqual(size, len(b"third party notice\n") + len(b"plist"))
            app.rename(Path(temporary) / "unmounted.app")
            self.assertEqual(content, "third party notice\n")
            self.assertGreater(size, 0)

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

    def test_network_probe_requires_explicit_sandbox_denial(self):
        verify_network_denial_probe(
            subprocess.CompletedProcess([], 1, "", "Operation not permitted")
        )
        with self.assertRaisesRegex(RuntimeError, "did not demonstrate network denial"):
            verify_network_denial_probe(
                subprocess.CompletedProcess([], 1, "", "Network is unreachable")
            )
        with self.assertRaisesRegex(RuntimeError, "did not demonstrate network denial"):
            verify_network_denial_probe(
                subprocess.CompletedProcess([], 0, "connected", "")
            )


if __name__ == "__main__":
    unittest.main()
