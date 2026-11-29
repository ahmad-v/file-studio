#!/usr/bin/env python3
"""Verify a native AppImage using extraction mode when FUSE is unavailable."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import shutil
import subprocess
import tempfile
import time

from package import CFG, check_binary
from portable_lifecycle import operation_fixture, validate_operation_result


def run(args: list[str], *, cwd: Path, env: dict[str, str], timeout: int = 120) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True,
                            encoding="utf-8", errors="replace", timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}): {args!r}\n{result.stdout}\n{result.stderr}")
    return result


def resolve_lifecycle_paths(output: Path, evidence: Path) -> tuple[Path, Path]:
    """Make artifacts absolute because child processes run from temporary directories."""
    return output.expanduser().resolve(), evidence.expanduser().resolve()


def gui_startup_error(log_path: Path, returncode: int) -> str:
    """Surface captured GUI stderr when a packaged GUI exits during smoke testing."""
    details = log_path.read_text(encoding="utf-8", errors="replace").strip()
    return f"GUI process exited during startup ({returncode}); captured output:\n{details[-4000:]}"


def has_external_network_syscall(trace: str) -> bool:
    return bool(re.search(r"(?:socket|connect|sendto|recvfrom|sendmsg|recvmsg)\([^\n]*(?:AF_INET6?|sin6?_port)", trace))


def verify_appdir(root: Path, target: str) -> dict[str, object]:
    app = CFG["name"]
    executable = root / "usr/lib" / app / app
    app_run = root / "AppRun"
    desktop = root / f"{CFG['app_id']}.desktop"
    icon = root / f"{CFG['app_id']}.svg"
    runtime_license = root / "usr/share/doc" / app / "APPIMAGE_RUNTIME_LICENSE.txt"
    runtime_notice = root / "usr/share/doc" / app / "APPIMAGE_RUNTIME_NOTICE.md"
    if not executable.is_file() or not app_run.is_symlink() or app_run.resolve() != executable:
        raise RuntimeError("AppDir executable or AppRun link is missing or inconsistent")
    check_binary(executable, target)
    if not desktop.is_file() or not icon.is_file():
        raise RuntimeError("AppDir is missing desktop metadata or its SVG icon")
    desktop_text = desktop.read_text(encoding="utf-8")
    if f"Exec={app}" not in desktop_text or f"Icon={CFG['app_id']}" not in desktop_text:
        raise RuntimeError("desktop entry does not identify the AppDir executable and icon")
    if not runtime_license.is_file() or not runtime_notice.is_file():
        raise RuntimeError("AppDir is missing AppImage runtime license notices")
    return {
        "executable_architecture": "passed",
        "app_run_link": "passed",
        "desktop_metadata": "passed",
        "svg_icon": "present",
        "runtime_license_and_notice": "passed",
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"))
    parser.add_argument("--image", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    image = args.image.resolve()
    if not image.is_file() or not os.access(image, os.X_OK):
        parser.error("an executable AppImage is required")
    if args.output.exists() or args.evidence.exists():
        parser.error("output and evidence paths must not already exist")
    args.output, args.evidence = resolve_lifecycle_paths(args.output, args.evidence)
    app = CFG["name"]
    expected_arch = "ARM64" if args.target.startswith("aarch64") else "X64"
    if os.environ.get("RUNNER_ARCH") != expected_arch:
        parser.error("native runner architecture does not match the AppImage target")
    check_binary(image, args.target)
    if shutil.which("strace") is None or shutil.which("xvfb-run") is None:
        parser.error("strace and xvfb-run are required for offline and headless GUI evidence")

    args.output.mkdir(parents=True)
    args.evidence.mkdir(parents=True)
    with tempfile.TemporaryDirectory(prefix="appimage-lifecycle-") as directory:
        temp = Path(directory)
        installed = temp / f"{app}.AppImage"
        shutil.copy2(image, installed)
        installed.chmod(0o755)
        home = temp / "home"
        config_home = temp / "config"
        data_home = temp / "data"
        for path in (home, config_home, data_home):
            path.mkdir()
        sentinel = data_home / "user-data-sentinel.txt"
        sentinel.write_text("preserve-across-replacement-and-removal\n", encoding="utf-8")
        env = {**os.environ, "HOME": str(home), "XDG_CONFIG_HOME": str(config_home),
               "XDG_DATA_HOME": str(data_home), "APPIMAGE_EXTRACT_AND_RUN": "1"}

        extraction_env = env.copy()
        extraction_env.pop("APPIMAGE_EXTRACT_AND_RUN", None)
        run([str(installed), "--appimage-extract"], cwd=temp, env=extraction_env, timeout=120)
        appdir = temp / "squashfs-root"
        appdir_details = verify_appdir(appdir, args.target)
        help_trace = args.evidence / "help-network.trace"
        help_result = run(["strace", "-f", "-e", "trace=network", "-o", str(help_trace),
                           str(installed), "--cli", "--help"], cwd=temp, env=env)
        if "Usage: --cli OP INPUT OUTPUT PARAMETER" not in help_result.stdout:
            raise RuntimeError("AppImage CLI help did not match the application contract")
        if has_external_network_syscall(help_trace.read_text(encoding="utf-8", errors="replace")):
            raise RuntimeError("AppImage CLI help attempted an IPv4/IPv6 network operation")

        fixture = temp / "fixture"
        fixture.mkdir()
        source, command, expected_output = operation_fixture(app, fixture)
        source_hash = hashlib.sha256(source.read_bytes()).hexdigest()
        operation_trace = args.evidence / "operation-network.trace"
        operation = run(["strace", "-f", "-e", "trace=network", "-o", str(operation_trace),
                         str(installed), *command], cwd=temp, env=env)
        validate_operation_result(app, operation.stdout, expected_output)
        if hashlib.sha256(source.read_bytes()).hexdigest() != source_hash:
            raise RuntimeError("representative local operation modified its source")
        if has_external_network_syscall(operation_trace.read_text(encoding="utf-8", errors="replace")):
            raise RuntimeError("representative operation attempted an IPv4/IPv6 network operation")

        gui_log = args.evidence / "gui-launch.log"
        with gui_log.open("w", encoding="utf-8") as log:
            process = subprocess.Popen(["xvfb-run", "-a", str(installed)], cwd=temp, env=env,
                                       stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            try:
                time.sleep(8)
                if process.poll() is not None:
                    raise RuntimeError(gui_startup_error(gui_log, process.returncode))
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=5)

        # Same-payload replacement is a smoke check, not a versioned package upgrade.
        replacement = temp / "replacement.AppImage"
        shutil.copy2(image, replacement)
        replacement.chmod(0o755)
        os.replace(replacement, installed)
        run([str(installed), "--cli", "--help"], cwd=temp, env=env)
        installed_bytes = sum(path.stat().st_size for path in appdir.rglob("*") if path.is_file())
        archive_bytes = image.stat().st_size
        digest = hashlib.file_digest(image.open("rb"), "sha256").hexdigest()
        shutil.copy2(image, args.output / image.name)
        installed.unlink()
        if installed.exists() or sentinel.read_text(encoding="utf-8") != "preserve-across-replacement-and-removal\n":
            raise RuntimeError("removing the AppImage changed independent user data")
        record = {
            "schema_version": 1,
            "studio": app,
            "target": args.target,
            "runner_arch": expected_arch,
            "result": "passed for extracted AppImage lifecycle smoke",
            "execution_mode": "APPIMAGE_EXTRACT_AND_RUN=1; FUSE mount execution not tested",
            "appdir": appdir_details,
            "package_sha256": digest,
            "compressed_bytes": archive_bytes,
            "appdir_bytes": installed_bytes,
            "representative_cli_operation": command[1],
            "gui_launch": "passed (process remained alive for 8 seconds under Xvfb; visible window not inspected)",
            "network_trace": "passed (no IPv4/IPv6 network socket/connect/send/receive calls in help or operation paths)",
            "same_payload_replacement": "passed; versioned upgrade not tested",
            "uninstall": "passed (AppImage file removed)",
            "user_data_preservation": "passed (external data sentinel preserved)",
            "private_engines_and_model_assets": "not included in baseline AppImage",
            "native_dependencies": "launched on the matching hosted Ubuntu runner; AppDir does not yet bundle all system shared libraries and cross-distribution closure is unverified",
            "desktop_integration": "AppDir desktop metadata present; system menu installation not tested",
            "limitations": ["extraction-based execution; FUSE mount path not tested",
                            "hosted Ubuntu only; clean-host/cross-distribution runtime dependencies unverified",
                            "settings persistence and physical desktop behavior not tested",
                            "unsigned internal development package; no release identity approval"],
        }
        (args.evidence / "lifecycle.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
        (args.evidence / "THIRD_PARTY_NOTICES.md").write_text(
            (appdir / "usr/share/doc" / app / "APPIMAGE_RUNTIME_NOTICE.md").read_text(encoding="utf-8"),
            encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
