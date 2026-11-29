"""Exercise the native Linux package staging tree without compiling Rust."""
import tempfile
import unittest
from pathlib import Path
import shutil
import subprocess
import sys
from unittest.mock import patch

from package import CFG, R, build, flatpak_build, linux_tree, rpm_version_release
from rpm_lifecycle import verify_checksum_manifest


class RpmLifecycleChecksumTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which("sha256sum"), "sha256sum is not installed")
    def test_checksum_manifest_is_verified_from_its_package_directory(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary) / "rpm"
            directory.mkdir()
            package = directory / "studio.rpm"
            package.write_bytes(b"verified package fixture")
            import hashlib

            digest = hashlib.sha256(package.read_bytes()).hexdigest()
            (directory / "SHA256SUMS").write_text(
                f"{digest}  {package.name}\n", encoding="utf-8"
            )
            output = Path(temporary) / "sha256.log"
            verify_checksum_manifest(directory, output)
            self.assertIn("studio.rpm: OK", output.read_text(encoding="utf-8"))

            package.write_bytes(b"tampered package fixture")
            with self.assertRaises(RuntimeError):
                verify_checksum_manifest(directory, output)
            self.assertIn("FAILED", output.read_text(encoding="utf-8"))


class LinuxPackageStagingTests(unittest.TestCase):
    def test_rpm_prerelease_release_increments_for_upgrade(self):
        first = rpm_version_release("0.1.0~alpha1")
        second = rpm_version_release("0.1.0~alpha2")
        self.assertEqual(first, ("0.1.0", "1.alpha1"))
        self.assertEqual(second, ("0.1.0", "1.alpha2"))
        self.assertNotEqual(first, second)
        self.assertEqual(rpm_version_release("2.0.0"), ("2.0.0", "1"))

    def test_unapproved_identity_still_blocks_configured_package_path(self):
        self.assertIs(CFG["approved_identity"], False)
        result = subprocess.run(
            [
                sys.executable,
                R / "packaging/package.py",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--format",
                "deb",
            ],
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Set reviewed package identity", result.stderr)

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

    @unittest.skipUnless(shutil.which("dpkg-deb"), "dpkg-deb is not installed")
    def test_builds_unsigned_deb_with_architecture_notices_and_provisional_marker(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / CFG["name"]
            binary.write_bytes(b"ELF fixture, not executable")
            output = root / "packages"
            output.mkdir()

            build("deb", "x86_64-unknown-linux-gnu", binary, output, "0.1.0~alpha1", True)

            package = next(output.glob("*.deb"))
            self.assertEqual(subprocess.check_output(["dpkg-deb", "-f", package, "Architecture"], text=True).strip(), "amd64")
            self.assertEqual(subprocess.check_output(["dpkg-deb", "-f", package, "Version"], text=True).strip(), "0.1.0~alpha1")
            dependencies = subprocess.check_output(["dpkg-deb", "-f", package, "Depends"], text=True)
            self.assertIn("libxkbcommon-x11-0", dependencies)
            if CFG["name"] == "speech-studio":
                self.assertIn("libasound2", dependencies)
            members = subprocess.check_output(["dpkg-deb", "-c", package], text=True)
            self.assertIn(f"usr/share/doc/{CFG['name']}/THIRD_PARTY_NOTICES.md", members)
            extracted = root / "extracted"
            subprocess.run(["dpkg-deb", "-x", package, extracted], check=True)
            marker = extracted / "usr/lib" / CFG["name"] / "PROVISIONAL_PACKAGE_IDENTITY.txt"
            self.assertIn(CFG["app_id"], marker.read_text(encoding="utf-8"))

    def test_flatpak_bundle_ref_matches_the_builder_branch(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            payload = root / "payload"
            payload.mkdir()
            (payload / CFG["name"]).write_bytes(b"native fixture")
            output = root / "out"
            output.mkdir()
            with patch("package.need", return_value="flatpak-tool"), patch("package.call") as call:
                result = flatpak_build("x86_64-unknown-linux-gnu", root / CFG["name"], payload,
                                       output, "0.1.0")

            build_args = call.call_args_list[0].args
            bundle_args = call.call_args_list[1].args
            self.assertIn("--default-branch=stable", build_args)
            self.assertEqual(bundle_args[-1], "stable")
            self.assertEqual(result.name, f"{CFG['name']}-0.1.0-x86_64-unknown-linux-gnu.flatpak")


if __name__ == "__main__":
    unittest.main()
