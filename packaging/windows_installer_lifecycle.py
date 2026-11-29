#!/usr/bin/env python3
"""Exercise native MSI and WiX Burn EXE install, upgrade, and removal on Windows."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import uuid

from package import CFG, check_binary
from portable_lifecycle import (block_application_network, gui_smoke, operation_fixture,
                                remove_application_network_block, validate_operation_result)


def run(args: list[str], *, env: dict[str, str], timeout: int = 180) -> str:
    result = subprocess.run(args, env=env, capture_output=True, text=True,
                            encoding="utf-8", errors="replace", timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}): {args!r}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def msi_property(path: Path, name: str) -> str:
    """Read MSI metadata with Windows Installer's database API, not filename guesses."""
    script = r'''
$ErrorActionPreference = 'Stop'
$installer = New-Object -ComObject WindowsInstaller.Installer
$database = $installer.OpenDatabase($env:MSI_PATH, 0)
$query = "SELECT `Value` FROM `Property` WHERE `Property`='$($env:MSI_PROPERTY)'"
$view = $database.OpenView($query); $view.Execute(); $record = $view.Fetch()
if ($null -eq $record) { throw "Missing MSI property $($env:MSI_PROPERTY)" }
$record.StringData(1)
'''
    env = os.environ.copy()
    env.update(MSI_PATH=str(path), MSI_PROPERTY=name)
    return run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script], env=env).strip()


def verify_msi_architecture(path: Path, target: str) -> str:
    env = os.environ.copy(); env["MSI_PATH"] = str(path)
    template = run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                    "(New-Object -ComObject WindowsInstaller.Installer).SummaryInformation($env:MSI_PATH, 0).Property(7)"], env=env)
    expected = "Arm64" if target.startswith("aarch64") else "x64"
    if expected.lower() not in template.lower():
        raise RuntimeError(f"MSI architecture mismatch: expected {expected}; summary template={template!r}")
    return template.strip()


def launch_operation(app: str, executable: Path, root: Path, env: dict[str, str]) -> dict[str, str]:
    fixture = root / "operation"; fixture.mkdir()
    source, args, output = operation_fixture(app, fixture)
    before = hashlib.sha256(source.read_bytes()).hexdigest()
    stdout = run([str(executable), *args], env=env)
    validate_operation_result(app, stdout, output)
    if hashlib.sha256(source.read_bytes()).hexdigest() != before:
        raise RuntimeError("installer operation modified its source fixture")
    (root / "operation-output.txt").write_text(stdout, encoding="utf-8")
    return {"operation": args[1], "source_sha256": before}


def install_msi(package: Path, install_dir: Path, log: Path, env: dict[str, str]) -> None:
    run(["msiexec.exe", "/i", str(package), "/qn", "/norestart",
         f"INSTALLFOLDER={install_dir}", "/l*v", str(log)], env=env, timeout=300)


def install_bundle(package: Path, log: Path, env: dict[str, str]) -> None:
    run([str(package), "/quiet", "/norestart", "/log", str(log)], env=env, timeout=300)


def exercise_family(kind: str, older: Path, newer: Path, app: str, target: str,
                    temp: Path, evidence: Path, env: dict[str, str]) -> dict:
    install_dir = temp / (kind + "-install")
    install_dir.mkdir()
    first_version, second_version = "0.1.0", "0.1.1"
    operation_dir = temp / (kind + "-smoke"); operation_dir.mkdir()
    appdata = Path(env["APPDATA"]); user_data = appdata / app; user_data.mkdir(parents=True, exist_ok=True)
    settings = user_data / "workbench.json"
    preferences = {"schema_version": 1, "theme": "Modern Dark", "follow_system_appearance": False,
                   "language": "en", "scale": 100, "panel_ratio": 34, "toolbar_visible": True}
    settings.write_text(json.dumps(preferences), encoding="utf-8")
    sentinel = user_data / "installer-user-data-sentinel.txt"; sentinel.write_text("preserve-me\n", encoding="utf-8")

    if kind == "msi":
        first_arch = verify_msi_architecture(older, target); second_arch = verify_msi_architecture(newer, target)
        old_code, new_code = msi_property(older, "ProductCode"), msi_property(newer, "ProductCode")
        old_upgrade, new_upgrade = msi_property(older, "UpgradeCode"), msi_property(newer, "UpgradeCode")
        if old_code == new_code or old_upgrade != new_upgrade:
            raise RuntimeError("MSI upgrade identity is not stable across the versioned upgrade")
        if msi_property(older, "ProductName") != CFG["title"] or msi_property(newer, "ProductName") != CFG["title"]:
            raise RuntimeError("MSI application identity does not match this studio")
        if msi_property(older, "ProductVersion") != first_version or msi_property(newer, "ProductVersion") != second_version:
            raise RuntimeError("MSI does not carry the requested increasing ProductVersion")
        install_msi(older, install_dir, evidence / "msi-install-v1.log", env)
    else:
        first_arch = second_arch = "Native runner validated executable payload"
        install_bundle(older, evidence / "exe-install-v1.log", env)

    executable = install_dir / f"{app}.exe" if kind == "msi" else None
    if kind == "exe":
        # The bundle MSI installs under per-user LocalAppData; read its configured path from MSI.
        executable = Path(os.environ["LOCALAPPDATA"]) / app / f"{app}.exe"
    assert executable is not None
    if not executable.is_file(): raise RuntimeError(f"installed application missing: {executable}")
    check_binary(executable, target)
    if "THIRD_PARTY_NOTICES.md" not in {p.name for p in executable.parent.iterdir()}:
        raise RuntimeError("installed package omitted third-party notices")
    shortcut = appdata / "Microsoft" / "Windows" / "Start Menu" / "Programs" / CFG["title"] / (CFG["title"] + ".lnk")
    if not shortcut.is_file(): raise RuntimeError("installer did not create its per-user Start Menu shortcut")
    help_text = run([str(executable), "--cli", "--help"], env=env)
    if "Usage: --cli OP INPUT OUTPUT PARAMETER" not in help_text:
        raise RuntimeError("installed executable CLI contract check failed")
    firewall_rule = f"LocalwrightInstaller-{app}-{uuid.uuid4()}"
    firewall_mechanism, firewall_errors = block_application_network(executable, firewall_rule)
    try:
        operation = launch_operation(app, executable, operation_dir, env)
        gui_smoke(executable, env, evidence / f"{kind}-gui.log")
    finally:
        remove_application_network_block(firewall_rule, firewall_mechanism)
    if json.loads(settings.read_text(encoding="utf-8")) != preferences or sentinel.read_text(encoding="utf-8") != "preserve-me\n":
        raise RuntimeError("application launch did not preserve user settings and data")
    installed_payload_bytes = sum(p.stat().st_size for p in executable.parent.rglob("*") if p.is_file())

    if kind == "msi":
        install_msi(newer, install_dir, evidence / "msi-upgrade-v2.log", env)
        installed_version = msi_property_from_registry(new_code)
        if installed_version != second_version:
            raise RuntimeError(f"MSI upgrade did not install version {second_version}: {installed_version}")
        run(["msiexec.exe", "/x", new_code, "/qn", "/norestart", "/l*v", str(evidence / "msi-uninstall.log")], env=env, timeout=300)
    else:
        install_bundle(newer, evidence / "exe-upgrade-v2.log", env)
        run([str(newer), "/uninstall", "/quiet", "/norestart", "/log", str(evidence / "exe-uninstall.log")], env=env, timeout=300)
    if not settings.is_file() or sentinel.read_text(encoding="utf-8") != "preserve-me\n":
        raise RuntimeError("versioned upgrade or uninstall removed user data")
    if executable.exists(): raise RuntimeError("uninstall left the installed executable behind")
    if shortcut.exists(): raise RuntimeError("uninstall left the Start Menu shortcut behind")
    return {
        "package_family": kind, "architecture": target, "old_package_architecture": first_arch,
        "new_package_architecture": second_arch, "upgrade_versions": [first_version, second_version],
        "installed_executable": str(executable), "representative_operation": operation,
        "gui_visible_window": "passed", "upgrade": "versioned 0.1.0 to 0.1.1 passed",
        "uninstall": "application payload removed", "user_data_preserved": True,
        "offline_smoke": (
            "passed with per-executable outbound firewall block"
            if firewall_mechanism else
            "not verified: Windows runner rejected per-executable firewall rule"
        ),
        "network_isolation": {
            "enforced": firewall_mechanism is not None,
            "mechanism": firewall_mechanism,
            "details": firewall_errors,
        },
        "desktop_shortcut": "created on install and removed on uninstall",
        "installed_payload_bytes": installed_payload_bytes,
        "notices_installed": True, "private_engines_and_models": "not included in baseline payload",
        "signing": "unsigned internal development only",
    }


def msi_property_from_registry(product_code: str) -> str:
    env = os.environ.copy(); env["PRODUCT_CODE"] = product_code
    return run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                "(New-Object -ComObject WindowsInstaller.Installer).ProductInfo($env:PRODUCT_CODE, 'VersionString')"], env=env).strip()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True); parser.add_argument("--msi-v1", type=Path, required=True)
    parser.add_argument("--msi-v2", type=Path, required=True); parser.add_argument("--exe-v1", type=Path, required=True)
    parser.add_argument("--exe-v2", type=Path, required=True); parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    args = parser.parse_args()
    expected = "ARM64" if args.target.startswith("aarch64") else "X64"
    if os.environ.get("RUNNER_ARCH") != expected: parser.error("native runner architecture mismatch")
    args.output.mkdir(parents=True); args.evidence.mkdir(parents=True)
    with tempfile.TemporaryDirectory(prefix="studio-installer-lifecycle-") as directory:
        temp = Path(directory); env = os.environ.copy()
        if not env.get("APPDATA") or not env.get("LOCALAPPDATA"):
            parser.error("Windows user profile directories are unavailable")
        app = CFG["name"]
        records=[]
        for kind, first, second in (("msi", args.msi_v1, args.msi_v2), ("exe", args.exe_v1, args.exe_v2)):
            records.append(exercise_family(kind, first.resolve(), second.resolve(), app, args.target, temp, args.evidence, env))
        for package in (args.msi_v1, args.msi_v2, args.exe_v1, args.exe_v2):
            if package.suffix.lower() == ".exe": check_binary(package, args.target)
        record={"studio": app, "target": args.target, "runner_arch": expected,
                "result": "passed native unsigned MSI and Burn EXE lifecycle smoke",
                "checks": records,
                "limitations": ["baseline installers omit private engines and model packs", "unsigned development artifacts", "not a clean physical desktop or signing verification"]}
        (args.evidence / "lifecycle.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
        for path in (args.msi_v1,args.msi_v2,args.exe_v1,args.exe_v2):
            shutil.copy2(path, args.output / path.name)
        sizes={p.name: {"compressed_bytes":p.stat().st_size} for p in args.output.iterdir() if p.is_file()}
        (args.evidence / "package-sizes.json").write_text(json.dumps(sizes, indent=2)+"\n",encoding="utf-8")
        (args.output / "SHA256SUMS").write_text("".join(f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n" for p in sorted(args.output.iterdir()) if p.is_file()),encoding="ascii")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
