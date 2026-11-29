#!/usr/bin/env python3
"""Exercise an unsigned Apple Silicon DMG in a temporary macOS profile."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import time
import wave

from package import CFG, check_binary, macos_bundle_versions
from portable_lifecycle import operation_fixture, validate_operation_result

NETWORK_DENY_PROFILE = "(version 1) (allow default) (deny network*)"


def sandboxed_command(command: list[str]) -> list[str]:
    sandbox = shutil.which("sandbox-exec")
    if sandbox is None:
        raise RuntimeError("macOS sandbox-exec is required to verify offline operation")
    return [sandbox, "-p", NETWORK_DENY_PROFILE, *command]


def verify_network_denial_probe(result: subprocess.CompletedProcess[str]) -> None:
    diagnostic = f"{result.stdout}\n{result.stderr}".lower()
    if result.returncode == 0 or not any(
        marker in diagnostic for marker in ("operation not permitted", "network-outbound", "network-inbound")
    ):
        raise RuntimeError(
            "macOS sandbox did not demonstrate network denial for the numeric-IP probe; "
            f"exit={result.returncode}, output={diagnostic[-1000:]}"
        )


def call(args: list[str], *, env: dict[str, str], timeout: int = 90) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(args, capture_output=True, text=True, encoding="utf-8",
                            errors="replace", env=env, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}): {args!r}\n{result.stdout}\n{result.stderr}")
    return result


def validate_info_plist(info: dict[str, object]) -> None:
    executable_name = CFG["name"]
    if info.get("CFBundleExecutable") != executable_name or info.get("CFBundleIdentifier") != CFG["app_id"]:
        raise RuntimeError("application identity does not match the reviewed package configuration")
    if info.get("CFBundleName") != CFG["title"]:
        raise RuntimeError("application display name does not match the reviewed package configuration")
    if info.get("CFBundlePackageType") != "APPL":
        raise RuntimeError("Info.plist does not identify an application bundle")
    expected_version, expected_short_version = macos_bundle_versions(CFG["package_version"])
    if (info.get("CFBundleVersion"), info.get("CFBundleShortVersionString")) != (
        expected_version,
        expected_short_version,
    ):
        raise RuntimeError("Info.plist versions do not match the package configuration")


def collect_bundle_evidence(app: Path) -> tuple[str, int]:
    """Capture bundle notices and size before the mounted DMG is detached."""
    resources = app / "Contents" / "Resources"
    notices = resources / "THIRD_PARTY_NOTICES.md"
    if not notices.is_file() or notices.stat().st_size == 0:
        raise RuntimeError("application bundle is missing third-party notices")
    bundle_bytes = sum(path.stat().st_size for path in app.rglob("*") if path.is_file())
    return notices.read_text(encoding="utf-8"), bundle_bytes


def verify_bundle(app: Path, target: str) -> tuple[Path, dict[str, object]]:
    executable_name = CFG["name"]
    executable = app / "Contents" / "MacOS" / executable_name
    plist_path = app / "Contents" / "Info.plist"
    if not executable.is_file() or not plist_path.is_file():
        raise RuntimeError("DMG application bundle is missing its executable or Info.plist")
    with plist_path.open("rb") as stream:
        info = plistlib.load(stream)
    validate_info_plist(info)
    architectures = call(["lipo", "-archs", str(executable)], env=os.environ.copy()).stdout.strip().split()
    if target == "aarch64-apple-darwin" and architectures != ["arm64"]:
        raise RuntimeError(f"expected native arm64 only; executable architectures are {architectures!r}")
    check_binary(executable, target)
    notices = app / "Contents" / "Resources" / "THIRD_PARTY_NOTICES.md"
    if not notices.is_file() or notices.stat().st_size == 0:
        raise RuntimeError("application bundle is missing third-party notices")
    call(["codesign", "--verify", "--deep", "--strict", str(app)], env=os.environ.copy())
    linked = call(["otool", "-L", str(executable)], env=os.environ.copy()).stdout.splitlines()[1:]
    dependencies = [line.strip().split(" ", 1)[0] for line in linked]
    return executable, {"info_plist": str(plist_path), "bundle_identifier": info["CFBundleIdentifier"],
                        "architectures": architectures, "notices": True,
                        "ad_hoc_signature_valid": True, "linked_libraries": dependencies}


def mount_dmg(image: Path, mountpoint: Path) -> Path:
    call(["hdiutil", "verify", str(image)], env=os.environ.copy())
    call(["hdiutil", "attach", "-readonly", "-nobrowse", "-noverify", "-mountpoint",
          str(mountpoint), "-plist", str(image)], env=os.environ.copy())
    applications = mountpoint / "Applications"
    if not applications.is_symlink() or os.readlink(applications) != "/Applications":
        raise RuntimeError("DMG does not provide the expected Applications shortcut")
    candidates = list(mountpoint.glob("*.app"))
    if len(candidates) != 1:
        raise RuntimeError(f"mounted DMG must contain exactly one .app, found {len(candidates)}")
    return candidates[0]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=("aarch64-apple-darwin",))
    parser.add_argument("--image", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    image = args.image.resolve()
    if not image.is_file() or image.suffix != ".dmg":
        parser.error("a built .dmg image is required")
    if args.evidence.exists():
        parser.error("evidence directory must not already exist")
    if os.environ.get("RUNNER_ARCH") != "ARM64":
        parser.error("an Apple Silicon hosted runner is required")

    args.evidence.mkdir(parents=True)
    with tempfile.TemporaryDirectory(prefix="studio-dmg-lifecycle-") as temporary:
        root = Path(temporary)
        mountpoint = root / "mounted"
        mountpoint.mkdir()
        home = root / "home"
        home.mkdir()
        user_record = home / "user-data-sentinel.txt"
        user_record.write_text("preserve-across-app-replacement-and-removal\n", encoding="utf-8")
        env = {**os.environ, "HOME": str(home)}
        app = mount_dmg(image, mountpoint)
        installed = root / "Applications" / app.name
        installed.parent.mkdir()
        shutil.copytree(app, installed, symlinks=True)
        executable, details = verify_bundle(installed, args.target)
        notice_text, bundle_bytes = collect_bundle_evidence(installed)

        help_result = call([str(executable), "--cli", "--help"], env=env)
        if "Usage: --cli OP INPUT OUTPUT PARAMETER" not in help_result.stdout:
            raise RuntimeError("installed CLI help did not match the application contract")
        fixture_dir = root / "fixture"
        fixture_dir.mkdir()
        source, command, output = operation_fixture(CFG["name"], fixture_dir)
        original_hash = hashlib.sha256(source.read_bytes()).hexdigest()
        probe = subprocess.run(
            sandboxed_command([
                sys.executable,
                "-c",
                "import socket; s=socket.socket(); s.settimeout(3); s.connect(('203.0.113.1',443))",
            ]),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            timeout=10,
        )
        verify_network_denial_probe(probe)
        cli = call(sandboxed_command([str(executable), *command]), env=env, timeout=120)
        validate_operation_result(CFG["name"], cli.stdout, output)
        if hashlib.sha256(source.read_bytes()).hexdigest() != original_hash:
            raise RuntimeError("representative operation modified its source file")

        gui_log = args.evidence / "gui-launch.log"
        with gui_log.open("w", encoding="utf-8") as log:
            process = subprocess.Popen([str(executable)], cwd=installed, env=env,
                                       stdout=log, stderr=subprocess.STDOUT)
            try:
                time.sleep(8)
                if process.poll() is not None:
                    raise RuntimeError(f"GUI executable exited during launch ({process.returncode})")
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)

        # Exercise a replacement using the same mounted development payload. This is not an installer upgrade.
        replacement = root / "replacement.app"
        shutil.copytree(app, replacement, symlinks=True)
        shutil.rmtree(installed)
        replacement.rename(installed)
        verify_bundle(installed, args.target)
        shutil.rmtree(installed)
        if installed.exists() or user_record.read_text(encoding="utf-8") != "preserve-across-app-replacement-and-removal\n":
            raise RuntimeError("app removal did not preserve independent user data")
        call(["hdiutil", "detach", str(mountpoint), "-quiet"], env=env)

        record = {
            "schema_version": 1,
            "package": "unsigned-development-dmg",
            "target": args.target,
            "image": image.name,
            "image_sha256": hashlib.sha256(image.read_bytes()).hexdigest(),
            "compressed_bytes": image.stat().st_size,
            "application_bundle_bytes": bundle_bytes,
            "mount": "passed",
            "disk_image_integrity": "passed (hdiutil verify)",
            "bundle_validation": details,
            "installation": "copied from mounted image to isolated Applications directory",
            "native_cli_help": "passed",
            "representative_operation": command[1],
            "source_preservation": "passed",
            "gui_process_launch": "passed (process remained alive for 8 seconds; visible-window/accessibility state not inspected)",
            "same_payload_replacement": "passed; not an installer upgrade",
            "uninstall": "passed (isolated application bundle removed)",
            "user_data_preservation": "passed for independent sentinel; application settings persistence not exercised",
            "offline_operation": "passed (representative CLI operation and numeric-IP denial probe under macOS sandbox-exec network-deny profile)",
            "private_engines_and_models": "not included in baseline package",
            "signing": "ad hoc signature verified; Developer ID signing and notarization not performed",
            "icon": "not present in current package configuration",
            "network_isolation": {
                "mechanism": "sandbox-exec per-process profile: (allow default) (deny network*)",
                "denial_probe": "numeric-IP connect attempt failed with an explicit sandbox network denial",
                "application_operation": "representative CLI operation succeeded under the same profile",
            },
            "limitations": ["Hosted runner verification only; not a physical user device.",
                            "No Developer ID signing, notarization, Gatekeeper acceptance, or application settings persistence test."],
        }
        (args.evidence / "lifecycle.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
        (args.evidence / "THIRD_PARTY_NOTICES.md").write_text(notice_text, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
