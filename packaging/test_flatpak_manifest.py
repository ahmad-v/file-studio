"""Validate the generated Flatpak surface without downloading the runtime."""
import hashlib
import tempfile
import unittest
from pathlib import Path

from package import CFG, R, flatpak_manifest


class FlatpakManifestTests(unittest.TestCase):
    def test_manifest_pins_local_files_and_uses_portal_scoped_permissions(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);payload=root/"payload";payload.mkdir()
            (payload/CFG["name"]).write_bytes(b"native executable fixture")
            (payload/"THIRD_PARTY_NOTICES.md").write_text("notice fixture\n",encoding="utf-8")
            manifest=flatpak_manifest(payload,root/"sources","0.1.0")
            self.assertEqual(manifest["app-id"],CFG["app_id"])
            self.assertEqual(manifest["runtime-version"],"24.08")
            self.assertNotIn("--share=network",manifest["finish-args"])
            self.assertIn("--talk-name=org.freedesktop.portal.Desktop",manifest["finish-args"])
            self.assertFalse(any(arg in ("--filesystem=host","--filesystem=home") for arg in manifest["finish-args"]))
            sources=manifest["modules"][0]["sources"]
            self.assertGreaterEqual(len(sources),5)
            for source in sources:
                staged=root/"sources"/source["path"]
                self.assertTrue(staged.is_file())
                self.assertEqual(hashlib.sha256(staged.read_bytes()).hexdigest(),source["sha256"])
            commands="\n".join(manifest["modules"][0]["build-commands"])
            self.assertIn("THIRD_PARTY_NOTICES.md",commands)
            self.assertIn("PACKAGE_VERSION.txt",commands)
            for suffix in (".desktop",".metainfo.xml",".svg"):
                self.assertTrue((R/"packaging/linux"/(CFG["app_id"]+suffix)).is_file())

    def test_audio_permission_is_narrow_and_network_remains_disabled(self):
        with tempfile.TemporaryDirectory() as temporary:
            root=Path(temporary);payload=root/"payload";payload.mkdir()
            (payload/CFG["name"]).write_bytes(b"executable")
            manifest=flatpak_manifest(payload,root/"sources","0.1.0")
            if CFG["name"]=="speech-studio":
                self.assertIn("--socket=pulseaudio",manifest["finish-args"])
            else:
                self.assertNotIn("--socket=pulseaudio",manifest["finish-args"])
            self.assertNotIn("--share=network",manifest["finish-args"])


if __name__=="__main__":unittest.main()
