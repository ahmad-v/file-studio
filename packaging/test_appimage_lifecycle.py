import json
import subprocess
import tempfile
import sys
import unittest
from pathlib import Path

from appimage_lifecycle import gui_startup_error, has_external_network_syscall, resolve_lifecycle_paths


class AppImageLifecycleTests(unittest.TestCase):
    def test_resolved_evidence_paths_work_from_a_different_child_directory(self):
        import os
        with tempfile.TemporaryDirectory() as root:
            workspace = Path(root) / "workspace"
            child_cwd = Path(root) / "child"
            workspace.mkdir()
            child_cwd.mkdir()
            previous = Path.cwd()
            try:
                os.chdir(workspace)
                output, evidence = resolve_lifecycle_paths(Path("dist/output"), Path("dist/evidence"))
            finally:
                os.chdir(previous)
            self.assertTrue(output.is_absolute())
            self.assertTrue(evidence.is_absolute())
            output.mkdir(parents=True)
            evidence.mkdir(parents=True)
            trace = evidence / "help-network.trace"
            subprocess.run([sys.executable, "-c", "from pathlib import Path; import sys; Path(sys.argv[1]).write_text('ok')", str(trace)], cwd=child_cwd, check=True)
            self.assertEqual(trace.read_text(), "ok")

    def test_gui_failure_includes_captured_stderr_tail(self):
        with tempfile.TemporaryDirectory() as temporary:
            log = Path(temporary) / "gui.log"
            log.write_text("renderer initialization failed\n", encoding="utf-8")
            message = gui_startup_error(log, 101)
        self.assertIn("startup (101)", message)
        self.assertIn("renderer initialization failed", message)

    def test_network_trace_detects_inet_sockets_and_connects(self):
        self.assertTrue(has_external_network_syscall('socket(AF_INET, SOCK_STREAM, IPPROTO_TCP) = 3'))
        self.assertTrue(has_external_network_syscall('connect(3, {sa_family=AF_INET6, sin6_port=htons(443)}, 28) = 0'))

    def test_network_trace_allows_unix_local_sockets(self):
        self.assertFalse(has_external_network_syscall('socket(AF_UNIX, SOCK_STREAM, 0) = 3'))

    def test_native_assets_and_runtime_source_are_pinned(self):
        manifest = json.loads((Path(__file__).parent / 'appimage/assets.json').read_text())
        for architecture in ('x86_64', 'aarch64'):
            for component in ('appimagetool', 'type2_runtime'):
                record = manifest[component]['assets'][architecture]
                self.assertRegex(record['sha256'], r'^[0-9a-f]{64}$')
                self.assertIn(architecture, record['url'])
        self.assertRegex(manifest['type2_runtime']['source']['sha256'], r'^[0-9a-f]{64}$')
        license_text = (Path(__file__).parent / 'appimage/type2-runtime-LICENSE.txt').read_text()
        for component in ('musl libc', 'libfuse', 'squashfuse', 'libzstd', 'zlib'):
            self.assertIn(component, license_text)

    def test_tool_preparer_imports_from_repository_root(self):
        script = Path(__file__).parent / 'appimage/prepare_tools.py'
        result = subprocess.run([sys.executable, str(script), '--help'], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('--target', result.stdout)


if __name__ == '__main__':
    unittest.main()
