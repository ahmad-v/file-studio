#!/usr/bin/env python3
"""Run install/upgrade/remove smoke acceptance for an unsigned native RPM pair."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import wave

ROOT = Path(__file__).resolve().parents[1]
CONFIG = json.loads((ROOT / "packaging/config.json").read_text(encoding="utf-8"))
APP = CONFIG["name"]
APP_ID = CONFIG["app_id"]


def run(args, *, env=None, cwd=None, output=None, check=True):
    result = subprocess.run(
        [str(value) for value in args],
        cwd=cwd,
        env=env,
        stdout=output if output is not None else subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=output is None,
        check=False,
    )
    if check and result.returncode:
        message = result.stdout if output is None else "see captured evidence log"
        raise RuntimeError(f"command failed ({result.returncode}): {args!r}\n{message}")
    return result


def verify_checksum_manifest(directory: Path, output_log: Path) -> None:
    """Verify a package manifest relative to the package output directory."""
    with output_log.open("w", encoding="utf-8") as output:
        run(["sha256sum", "-c", "SHA256SUMS"], cwd=directory, output=output)


def verify_operation(binary: Path, evidence: Path, env: dict[str, str]) -> Path:
    fixture_dir = evidence / "fixture"
    fixture_dir.mkdir()
    input_path = fixture_dir / "source"
    output_path = evidence / "operation-output"
    if APP == "document-studio":
        input_path = input_path.with_suffix(".md")
        output_path = evidence / "converted.html"
        input_path.write_text("# Package lifecycle\n\nOffline conversion check: café.\n", encoding="utf-8")
        operation = ["--cli", "markdown-html", input_path, output_path,
                     '{"title":"Package lifecycle","language":"en"}']
    elif APP == "file-studio":
        input_path = input_path.with_suffix(".txt")
        input_path.write_text("File Studio installed operation fixture\n", encoding="utf-8")
        output_path = evidence / "inspection.json"
        operation = ["--cli", "inspect", input_path, output_path, ""]
    elif APP == "data-studio":
        input_path = input_path.with_suffix(".csv")
        input_path.write_text("group,value\nA,1\nA,2\nB,3\n", encoding="utf-8")
        operation = ["--cli", "counts", input_path, "", "group"]
    elif APP == "speech-studio":
        input_path = input_path.with_suffix(".wav")
        with wave.open(str(input_path), "wb") as audio:
            audio.setnchannels(1)
            audio.setsampwidth(2)
            audio.setframerate(16000)
            audio.writeframes(bytes(16000 * 2))
        operation = ["--cli", "audio-info", input_path, "", ""]
    else:
        raise RuntimeError(f"unsupported studio smoke workflow: {APP}")

    source_hash = hashlib.sha256(input_path.read_bytes()).hexdigest()
    trace = evidence / "network.trace"
    output_log = evidence / "operation-output.txt"
    result = run(
        ["strace", "-f", "-qq", "-e", "trace=network", "-o", trace, binary, *operation],
        env=env,
        output=output_log.open("w", encoding="utf-8"),
        check=False,
    )
    if result.returncode:
        raise RuntimeError(f"headless operation failed with code {result.returncode}; see {output_log}")
    trace_text = trace.read_text(encoding="utf-8", errors="replace")
    if re.search(r"socket\(AF_INET6?,|connect\(.*sa_family=AF_INET6?|sendto\(.*sa_family=AF_INET6?|sendmsg\(.*sa_family=AF_INET6?", trace_text):
        raise RuntimeError("headless smoke operation attempted an IP network call")

    response = json.loads(output_log.read_text(encoding="utf-8"))
    if APP == "document-studio":
        if "<h1>Package lifecycle</h1>" not in output_path.read_text(encoding="utf-8"):
            raise RuntimeError("Document Studio conversion output is missing its heading")
    elif APP == "file-studio":
        report = json.loads(output_path.read_text(encoding="utf-8"))
        if not report.get("sha256") or not report.get("bytes", 0):
            raise RuntimeError("File Studio inspection output is incomplete")
    elif APP == "data-studio":
        preview = json.loads(response["preview"])
        if preview.get("rows") != 3 or preview.get("distinct_values") != 2:
            raise RuntimeError("Data Studio counts result differs from the expected fixture")
    elif APP == "speech-studio":
        if "16000 samples, 1.000 seconds" not in response.get("preview", ""):
            raise RuntimeError("Speech Studio audio-info output differs from the WAV fixture")
    if hashlib.sha256(input_path.read_bytes()).hexdigest() != source_hash:
        raise RuntimeError("smoke operation changed its source input")
    shutil.copy2(input_path, evidence / input_path.name)
    return input_path


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    if args.target not in {item["target"] for item in CONFIG["targets"]}:
        parser.error("target is not in packaging/config.json")
    if not args.binary.is_file() or not args.binary.resolve().is_relative_to(ROOT):
        parser.error("binary must exist inside this checkout")
    if args.output.exists() or args.evidence.exists():
        parser.error("output and evidence directories must be new")
    args.output.mkdir(parents=True)
    args.evidence.mkdir(parents=True)

    try:
        for suffix, version in (("v1", "0.1.0~alpha1"), ("v2", "0.1.0~alpha2")):
            output = args.output / suffix
            run([
                sys.executable, ROOT / "packaging/package.py", "--target", args.target,
                "--format", "rpm", "--development-unsigned", "--package-version", version,
                "--binary", args.binary, "--output-dir", output,
            ])
        rpm1 = next((args.output / "v1").glob("*.rpm"))
        rpm2 = next((args.output / "v2").glob("*.rpm"))
        expected_arch = "aarch64" if args.target.startswith("aarch64") else "x86_64"
        expected = {"name": APP, "arch": expected_arch}
        for package, release in ((rpm1, "1.alpha1"), (rpm2, "1.alpha2")):
            query = run(["rpm", "-qp", "--qf", "%{NAME}\n%{VERSION}\n%{RELEASE}\n%{ARCH}\n", package]).stdout.splitlines()
            if query != [expected["name"], "0.1.0", release, expected["arch"]]:
                raise RuntimeError(f"unexpected RPM identity/architecture: {query!r}")
            requirements = run(["rpm", "-qp", "--requires", package]).stdout
            if "libxkbcommon-x11" not in requirements:
                raise RuntimeError("RPM is missing the dynamically loaded XKB X11 runtime requirement")
            listing = run(["rpm", "-qlp", package]).stdout
            if f"/usr/share/doc/{APP}/THIRD_PARTY_NOTICES.md" not in listing:
                raise RuntimeError("RPM is missing third-party notices")
            if f"/usr/share/applications/{APP_ID}.desktop" not in listing:
                raise RuntimeError("RPM is missing the desktop entry")

        # A private RPM database root verifies real install/upgrade/remove transactions
        # without changing the hosted runner's system package database.
        root = Path(tempfile.mkdtemp(prefix="rpm-lifecycle-root-"))
        rpmdb = Path("/var/lib/rpm")
        run(["rpm", "--root", root, "--dbpath", rpmdb, "--initdb"])
        run(["rpm", "--root", root, "--dbpath", rpmdb, "-i", "--nodeps", rpm1])
        installed_binary = root / "usr/lib" / APP / APP
        installed_bin = root / "usr/bin" / APP
        desktop = root / "usr/share/applications" / f"{APP_ID}.desktop"
        metainfo = root / "usr/share/metainfo" / f"{APP_ID}.metainfo.xml"
        icon = root / "usr/share/icons/hicolor/scalable/apps" / f"{APP_ID}.svg"
        for path in (installed_binary, installed_bin, desktop, metainfo, icon,
                     root / "usr/share/doc" / APP / "THIRD_PARTY_NOTICES.md"):
            if not path.exists():
                raise RuntimeError(f"installed RPM payload is missing {path.relative_to(root)}")
        run(["desktop-file-validate", desktop])
        run(["ldd", installed_binary], output=(args.evidence / "ldd.txt").open("w", encoding="utf-8"))
        if "not found" in (args.evidence / "ldd.txt").read_text(encoding="utf-8"):
            raise RuntimeError("an installed binary dependency could not be resolved")
        installed_v1 = run([
            "rpm", "--root", root, "--dbpath", rpmdb, "-q", "--qf", "%{VERSION}-%{RELEASE}", APP
        ]).stdout
        if installed_v1 != "0.1.0-1.alpha1":
            raise RuntimeError(f"initial RPM install has unexpected version: {installed_v1!r}")
        (args.evidence / "installed-v1.txt").write_text(installed_v1 + "\n", encoding="utf-8")
        (args.evidence / "package-architecture.txt").write_text(expected_arch + "\n", encoding="utf-8")
        shutil.copy2(rpm1, args.evidence / rpm1.name)
        shutil.copy2(rpm2, args.evidence / rpm2.name)
        (args.evidence / "compressed-bytes.txt").write_text(str(rpm1.stat().st_size) + "\n", encoding="utf-8")
        installed_bytes = sum(path.stat().st_size for path in (root / "usr/lib" / APP).rglob("*") if path.is_file())
        (args.evidence / "installed-bytes.txt").write_text(f"{installed_bytes}\t/usr/lib/{APP}\n", encoding="utf-8")
        (args.evidence / "application-identity.txt").write_text(f"{APP}\n{APP_ID}\n", encoding="utf-8")

        user_config = Path(tempfile.mkdtemp(prefix="rpm-lifecycle-user-"))
        app_config = user_config / APP
        app_config.mkdir()
        settings = app_config / "workbench.json"
        sentinel = app_config / "lifecycle-sentinel.txt"
        settings.write_text('{"schema_version":1,"theme":"Modern Dark","scale":100,"follow_system_appearance":false}\n', encoding="utf-8")
        sentinel.write_text("preserve-me\n", encoding="utf-8")
        env = os.environ.copy()
        env["XDG_CONFIG_HOME"] = str(user_config)
        verify_operation(installed_bin, args.evidence, env)

        gui_log = args.evidence / "gui.log"
        result = run(["xvfb-run", "-a", "timeout", "--signal=TERM", "--kill-after=5s", "12s", installed_binary],
                    env=env, output=gui_log.open("w", encoding="utf-8"), check=False)
        gui_output = gui_log.read_text(encoding="utf-8", errors="replace")
        if result.returncode not in (0, 124, 143):
            raise RuntimeError(
                f"Xvfb GUI launch returned {result.returncode}; captured output:\n{gui_output[-16_000:]}"
            )
        if re.search(r"panicked at|thread .* panicked|panic occurred", gui_output, re.I):
            raise RuntimeError(f"GUI launch panicked; captured output:\n{gui_output[-16_000:]}")

        run(["rpm", "--root", root, "--dbpath", rpmdb, "-U", "--nodeps", rpm2])
        installed_version = run(["rpm", "--root", root, "--dbpath", rpmdb, "-q", "--qf", "%{VERSION}-%{RELEASE}", APP]).stdout
        if installed_version != "0.1.0-1.alpha2":
            raise RuntimeError(f"RPM upgrade did not install v2: {installed_version!r}")
        loaded_settings = json.loads(settings.read_text(encoding="utf-8"))
        if loaded_settings.get("theme") != "Modern Dark" or loaded_settings.get("scale") != 100 or sentinel.read_text(encoding="utf-8").strip() != "preserve-me":
            raise RuntimeError("user settings changed during RPM upgrade")
        run(["rpm", "--root", root, "--dbpath", rpmdb, "-e", "--nodeps", APP])
        if installed_binary.exists() or installed_bin.exists() or desktop.exists():
            raise RuntimeError("RPM uninstall left application payload files")
        if not settings.is_file() or not sentinel.is_file():
            raise RuntimeError("RPM uninstall removed user data")
        (args.evidence / "user-data-size-after-uninstall.txt").write_text(
            str(sum(path.stat().st_size for path in user_config.rglob("*") if path.is_file())) + " bytes\n",
            encoding="utf-8",
        )
        for directory in (args.output / "v1", args.output / "v2"):
            verify_checksum_manifest(
                directory, args.evidence / f"{directory.name}-sha256.txt"
            )
    except Exception as error:
        print(f"RPM lifecycle failed: {error}", file=sys.stderr)
        raise
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
