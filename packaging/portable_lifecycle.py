#!/usr/bin/env python3
"""Verify an unsigned Windows portable ZIP in an isolated user profile."""
from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
from pathlib import PurePosixPath
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
import wave
import zipfile

from package import CFG, check_binary


def run(args: list[str], *, cwd: Path, env: dict[str, str], timeout: int = 90) -> str:
    result = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True,
                           encoding="utf-8", errors="replace", timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}): {args!r}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def operation_fixture(app: str, root: Path) -> tuple[Path, list[str], Path | None]:
    source = root / "input"
    output = root / "result"
    if app == "file-studio":
        source = source.with_suffix(".txt")
        source.write_text("Portable package operation fixture\n", encoding="utf-8")
        return source, ["--cli", "inspect", str(source), str(output.with_suffix(".json")), ""], output.with_suffix(".json")
    if app == "data-studio":
        source = source.with_suffix(".csv")
        source.write_text("group,value\nA,1\nA,2\nB,3\n", encoding="utf-8")
        return source, ["--cli", "counts", str(source), "", "group"], None
    if app == "document-studio":
        source = source.with_suffix(".md")
        source.write_text("# Portable package\n\nOffline conversion: café.\n", encoding="utf-8")
        destination = output.with_suffix(".html")
        return source, ["--cli", "markdown-html", str(source), str(destination),
                        '{"title":"Portable package","language":"en"}'], destination
    if app == "speech-studio":
        source = source.with_suffix(".wav")
        with wave.open(str(source), "wb") as audio:
            audio.setnchannels(1)
            audio.setsampwidth(2)
            audio.setframerate(16000)
            audio.writeframes(bytes(32000))
        return source, ["--cli", "audio-info", str(source), "", ""], None
    raise RuntimeError(f"unsupported studio: {app}")


def verify_operation(app: str, executable: Path, temp: Path, env: dict[str, str]) -> dict[str, str]:
    fixture = temp / "operation"
    fixture.mkdir()
    source, args, output = operation_fixture(app, fixture)
    before = hashlib.sha256(source.read_bytes()).hexdigest()
    stdout = run([str(executable), *args], cwd=executable.parent, env=env)
    validate_operation_result(app, stdout, output)
    if hashlib.sha256(source.read_bytes()).hexdigest() != before:
        raise RuntimeError("the application changed its source fixture")
    (temp / "operation-output.txt").write_text(stdout, encoding="utf-8")
    return {"source_sha256": before, "operation": args[1]}


def validate_operation_result(app: str, stdout: str, output: Path | None) -> None:
    response = json.loads(stdout)
    if app == "file-studio":
        if output is None:
            raise RuntimeError("File Studio smoke result has no report path")
        report = json.loads(output.read_text(encoding="utf-8"))
        if not report.get("sha256") or report.get("bytes", 0) <= 0:
            raise RuntimeError("File Studio inspection report is incomplete")
    elif app == "data-studio":
        preview = json.loads(response["preview"])
        if preview.get("rows") != 3 or preview.get("distinct_values") != 2:
            raise RuntimeError("Data Studio counts result differs from the fixture")
    elif app == "document-studio":
        if output is None or "<h1>Portable package</h1>" not in output.read_text(encoding="utf-8"):
            raise RuntimeError("Document Studio conversion output is incomplete")
    elif app == "speech-studio":
        if "16000 samples, 1.000 seconds" not in response.get("preview", ""):
            raise RuntimeError("Speech Studio audio-info result differs from the fixture")
    else:
        raise RuntimeError(f"unsupported studio result: {app}")


def has_visible_window(pid: int) -> bool:
    user32 = ctypes.windll.user32
    callback_type = ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_ssize_t)
    found = False

    def visit(hwnd: int, _lparam: int) -> bool:
        nonlocal found
        process_id = ctypes.c_ulong()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(process_id))
        if process_id.value == pid and user32.IsWindowVisible(hwnd):
            found = True
            return False
        return True

    callback = callback_type(visit)
    user32.EnumWindows(callback, 0)
    return found


def verify_zip_members(bundle: zipfile.ZipFile) -> None:
    """Reject traversal, absolute paths and symlinks before extracting the bundle."""
    for info in bundle.infolist():
        path = PurePosixPath(info.filename)
        mode = (info.external_attr >> 16) & 0xFFFF
        if path.is_absolute() or ".." in path.parts or (mode & 0o170000) == 0o120000:
            raise RuntimeError(f"unsafe path in portable ZIP: {info.filename!r}")


def gui_smoke(executable: Path, env: dict[str, str], log: Path) -> None:
    with log.open("w", encoding="utf-8") as output:
        process = subprocess.Popen([str(executable)], cwd=executable.parent, env=env,
                                   stdout=output, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    raise RuntimeError(f"GUI exited during startup ({process.returncode}); see {log}")
                if has_visible_window(process.pid):
                    return
                time.sleep(0.25)
            raise RuntimeError(f"GUI process did not create a visible window; see {log}")
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)


def block_application_network(executable: Path, display_name: str) -> tuple[str | None, list[str]]:
    """Try a narrow outbound block; report lack of runner privilege without hiding it."""
    executable = executable.resolve(strict=True)
    env = os.environ.copy()
    env["LW_PORTABLE_FIREWALL_RULE"] = display_name
    env["LW_PORTABLE_EXECUTABLE"] = str(executable)
    powershell = (
        "$ErrorActionPreference='Stop'; "
        "$program = (Get-Item -LiteralPath $env:LW_PORTABLE_EXECUTABLE -ErrorAction Stop).FullName; "
        "New-NetFirewallRule -DisplayName $env:LW_PORTABLE_FIREWALL_RULE "
        "-Direction Outbound -Program $program -Action Block "
        "-Profile Domain,Private,Public -Enabled True | Out-Null"
    )
    attempts: list[str] = []
    result = subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", powershell],
        env=env, capture_output=True, text=True, encoding="utf-8", errors="replace",
    )
    if result.returncode == 0:
        return "powershell", attempts
    attempts.append(f"New-NetFirewallRule: {result.stdout.strip()} {result.stderr.strip()}".strip())

    result = subprocess.run(
        ["netsh", "advfirewall", "firewall", "add", "rule", f"name={display_name}",
         "dir=out", "action=block", f'program="{executable}"', "enable=yes", "profile=any"],
        env=env, capture_output=True, text=True, encoding="utf-8", errors="replace",
    )
    if result.returncode == 0:
        return "netsh", attempts
    attempts.append(f"netsh advfirewall: {result.stdout.strip()} {result.stderr.strip()}".strip())
    return None, attempts


def remove_application_network_block(display_name: str, mechanism: str | None) -> None:
    if mechanism == "powershell":
        subprocess.run(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
             "Remove-NetFirewallRule -DisplayName $env:LW_PORTABLE_FIREWALL_RULE -ErrorAction SilentlyContinue"],
            env={**os.environ, "LW_PORTABLE_FIREWALL_RULE": display_name},
            capture_output=True, check=False,
        )
    elif mechanism == "netsh":
        subprocess.run(["netsh", "advfirewall", "firewall", "delete", "rule",
                        f"name={display_name}"], capture_output=True, check=False)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"))
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    if args.output.exists() or args.evidence.exists():
        parser.error("output and evidence paths must not already exist")
    if not args.binary.is_file():
        parser.error("native executable does not exist")
    check_binary(args.binary, args.target)
    app = CFG["name"]
    expected_arch = "ARM64" if args.target.startswith("aarch64") else "X64"
    if os.environ.get("RUNNER_ARCH") != expected_arch:
        parser.error("the runner architecture does not match the requested native target")

    args.output.mkdir(parents=True)
    args.evidence.mkdir(parents=True)
    with tempfile.TemporaryDirectory(prefix="portable-lifecycle-") as directory:
        temp = Path(directory)
        packed = temp / "packed"
        subprocess.run([sys.executable, Path(__file__).with_name("portable.py"),
                        "--target", args.target, "--binary", str(args.binary),
                        "--output", str(packed)], check=True, timeout=300)
        archives = list(packed.glob("*.zip"))
        if len(archives) != 1:
            raise RuntimeError("portable builder did not produce exactly one ZIP")
        archive = archives[0]
        with zipfile.ZipFile(archive) as bundle:
            bad_member = bundle.testzip()
            if bad_member:
                raise RuntimeError(f"ZIP CRC check failed for {bad_member}")
            verify_zip_members(bundle)
            names = set(bundle.namelist())
            executable_name = f"{app}.exe"
            if not any(name.endswith("/" + executable_name) for name in names):
                raise RuntimeError("portable ZIP does not contain the application executable")
            if not any(name.endswith("/THIRD_PARTY_NOTICES.md") for name in names):
                raise RuntimeError("portable ZIP is missing third-party notices")
            bundle.extractall(temp / "install")
        install_root = temp / "install"
        install_dir = install_root / app
        executable = install_dir / f"{app}.exe"
        check_binary(executable, args.target)
        help_text = run([str(executable), "--cli", "--help"], cwd=install_dir, env=os.environ.copy())
        if "Usage: --cli OP INPUT OUTPUT PARAMETER" not in help_text:
            raise RuntimeError("extracted CLI help did not match the application contract")

        user_data = temp / "profile"
        settings_dir = user_data / app
        settings_dir.mkdir(parents=True)
        settings_path = settings_dir / "workbench.json"
        preferences = {"schema_version": 1, "theme": "Modern Dark", "follow_system_appearance": False,
                       "language": "en", "scale": 100, "panel_ratio": 34, "toolbar_visible": True}
        settings_path.write_text(json.dumps(preferences), encoding="utf-8")
        sentinel = settings_dir / "user-data-sentinel.txt"
        sentinel.write_text("preserve-me\n", encoding="utf-8")
        env = os.environ.copy()
        env["APPDATA"] = str(user_data)

        firewall_rule = f"LocalwrightPortable-{app}-{uuid.uuid4()}"
        firewall_mechanism, firewall_errors = block_application_network(executable, firewall_rule)
        try:
            operation_evidence = verify_operation(app, executable, temp, env)
            gui_smoke(executable, env, temp / "gui.log")
        finally:
            remove_application_network_block(firewall_rule, firewall_mechanism)

        persisted = json.loads(settings_path.read_text(encoding="utf-8"))
        if persisted.get("theme") != "Modern Dark" or persisted.get("scale") != 100:
            raise RuntimeError("application settings changed during launch")
        initial_files = sorted(path.relative_to(install_dir).as_posix() for path in install_dir.rglob("*") if path.is_file())
        # Re-extract the same package as a replacement smoke; this is not a versioned upgrade.
        with zipfile.ZipFile(archive) as bundle:
            verify_zip_members(bundle)
            bundle.extractall(temp / "replacement")
        replacement = temp / "replacement" / app
        if sorted(path.relative_to(replacement).as_posix() for path in replacement.rglob("*") if path.is_file()) != initial_files:
            raise RuntimeError("replacement extraction changed the portable payload inventory")
        if json.loads(settings_path.read_text(encoding="utf-8")) != preferences or sentinel.read_text(encoding="utf-8") != "preserve-me\n":
            raise RuntimeError("external user settings/data did not survive replacement")

        archive_bytes = archive.stat().st_size
        extracted_bytes = sum(path.stat().st_size for path in install_dir.rglob("*") if path.is_file())
        digest = hashlib.file_digest(archive.open("rb"), "sha256").hexdigest()
        shutil.copy2(archive, args.output / archive.name)
        shutil.rmtree(temp / "install")
        if not settings_path.is_file() or not sentinel.is_file():
            raise RuntimeError("removing portable app files removed external user data")
        shutil.copy2(temp / "gui.log", args.evidence / "gui.log")
        shutil.copy2(temp / "operation-output.txt", args.evidence / "operation-output.txt")
        record = {
            "studio": app, "target": args.target, "runner_arch": expected_arch,
            "result": "passed for unsigned portable ZIP lifecycle smoke",
            "checks": {
                "native_executable_architecture": "passed",
                "zip_crc_and_extraction": "passed",
                "third_party_notices": "passed",
                "representative_cli_operation": "passed",
                "offline_local_operation": (
                    "passed with per-executable outbound firewall block active"
                    if firewall_mechanism else
                    "not verified: runner did not permit an outbound firewall rule"
                ),
                "gui_visible_window_launch": "passed",
                "isolated_user_settings_loaded_and_retained": "passed",
                "same_payload_replacement_smoke": "passed (not a versioned upgrade)",
                "portable_removal_preserved_external_user_data": "passed",
                "private_engines_and_model_assets": "not included in this baseline bundle",
                "msi_or_exe_installer_lifecycle": "not tested by portable ZIP workflow",
                "signing_or_release_acceptance": "unsigned development artifact only",
            },
            "operation": operation_evidence,
            "network_isolation": {
                "enforced": firewall_mechanism is not None,
                "mechanism": firewall_mechanism,
                "details": firewall_errors,
            },
            "sha256": digest,
            "compressed_bytes": archive_bytes,
            "extracted_application_bytes": extracted_bytes,
            "limitations": ["same-version replacement only", "baseline payload omits private engines and model packs", "no signing/notarization claim"],
        }
        (args.evidence / "lifecycle.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
        (args.output / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
        (args.evidence / "size.txt").write_text(f"compressed_bytes={archive_bytes}\nextracted_application_bytes={extracted_bytes}\n", encoding="ascii")
        print("PORTABLE_LIFECYCLE_EVIDENCE=" + json.dumps(record, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
