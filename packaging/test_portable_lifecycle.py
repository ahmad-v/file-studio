"""Pure fixture/result checks for the Windows portable lifecycle driver."""
from __future__ import annotations

import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import wave
import zipfile

from portable_lifecycle import (block_application_network, operation_fixture,
                                validate_operation_result, verify_zip_members)


class PortableLifecycleTests(unittest.TestCase):
    def test_each_studio_has_a_real_local_operation_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for app in ("file-studio", "data-studio", "document-studio", "speech-studio"):
                with self.subTest(app=app):
                    fixture_dir = root / app
                    fixture_dir.mkdir()
                    source, args, output = operation_fixture(app, fixture_dir)
                    self.assertTrue(source.is_file())
                    self.assertEqual(args[0], "--cli")
                    self.assertTrue(args[1])
                    if app == "speech-studio":
                        with wave.open(str(source), "rb") as audio:
                            self.assertEqual((audio.getnchannels(), audio.getsampwidth(), audio.getframerate()), (1, 2, 16000))
                            self.assertEqual(audio.getnframes(), 16000)
                    if app == "data-studio":
                        self.assertEqual(source.read_text(encoding="utf-8").count("\n"), 4)
                    if app == "document-studio":
                        self.assertEqual(output.suffix, ".html")

    def test_operation_results_are_checked_against_known_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            file_report = root / "file.json"
            file_report.write_text(json.dumps({"sha256": "abc", "bytes": 5}), encoding="utf-8")
            validate_operation_result("file-studio", "{}", file_report)

            validate_operation_result("data-studio", json.dumps({"preview": json.dumps({"rows": 3, "distinct_values": 2})}), None)

            html = root / "document.html"
            html.write_text("<h1>Portable package</h1>", encoding="utf-8")
            validate_operation_result("document-studio", "{}", html)

            validate_operation_result("speech-studio", json.dumps({"preview": "16000 samples, 1.000 seconds"}), None)

    def test_incorrect_application_result_is_rejected(self) -> None:
        with self.assertRaises(RuntimeError):
            validate_operation_result("data-studio", json.dumps({"preview": "{}"}), None)

    def test_zip_path_traversal_is_rejected_before_extraction(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "unsafe.zip"
            with zipfile.ZipFile(archive, "w") as bundle:
                bundle.writestr("../outside.txt", "unsafe")
            with zipfile.ZipFile(archive) as bundle:
                with self.assertRaises(RuntimeError):
                    verify_zip_members(bundle)

    def test_firewall_fallback_uses_canonical_quoted_executable_path(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            executable = Path(directory) / "studio with spaces.exe"
            executable.write_bytes(b"fixture")
            denied = subprocess.CompletedProcess([], 1, "", "policy denied")
            with patch("portable_lifecycle.subprocess.run", return_value=denied) as run:
                mechanism, errors = block_application_network(executable, "test-firewall-rule")

        self.assertIsNone(mechanism)
        self.assertEqual(len(errors), 2)
        powershell_call, netsh_call = run.call_args_list
        self.assertEqual(powershell_call.kwargs["env"]["LW_PORTABLE_EXECUTABLE"], str(executable.resolve()))
        self.assertIn("Get-Item -LiteralPath", powershell_call.args[0][-1])
        self.assertIn(f'program="{executable.resolve()}"', netsh_call.args[0])


if __name__ == "__main__":
    unittest.main()
