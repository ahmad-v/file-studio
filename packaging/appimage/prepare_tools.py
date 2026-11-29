#!/usr/bin/env python3
"""Download only hash-pinned native AppImage build tools for a matching runner."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from package import check_binary


def fetch(url: str, destination: Path, expected_hash: str) -> None:
    digest = hashlib.sha256()
    request = urllib.request.Request(url, headers={"User-Agent": "Localwright-AppImage-build/1"})
    with urllib.request.urlopen(request, timeout=60) as response, destination.open("xb") as output:
        while chunk := response.read(1024 * 1024):
            digest.update(chunk)
            output.write(chunk)
    if digest.hexdigest() != expected_hash:
        destination.unlink(missing_ok=True)
        raise ValueError(f"SHA-256 mismatch for pinned AppImage asset {url}")
    destination.chmod(0o755)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"), required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    arch = "aarch64" if args.target.startswith("aarch64") else "x86_64"
    if args.output.exists():
        parser.error("tool output directory must be new")
    manifest = json.loads((Path(__file__).with_name("assets.json")).read_text(encoding="utf-8"))
    args.output.mkdir(parents=True)
    tool = args.output / f"appimagetool-{arch}.AppImage"
    runtime = args.output / f"runtime-{arch}"
    source = args.output / "type2-runtime-source.tar.gz"
    try:
        tool_record = manifest["appimagetool"]["assets"][arch]
        runtime_record = manifest["type2_runtime"]["assets"][arch]
        source_record = manifest["type2_runtime"]["source"]
        fetch(tool_record["url"], tool, tool_record["sha256"])
        fetch(runtime_record["url"], runtime, runtime_record["sha256"])
        fetch(source_record["url"], source, source_record["sha256"])
        check_binary(tool, args.target)
        check_binary(runtime, args.target)
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as error:
        parser.error(str(error))
    evidence = {
        "target": args.target,
        "appimagetool_version": manifest["appimagetool"]["version"],
        "appimagetool_sha256": tool_record["sha256"],
        "appimagetool_license": manifest["appimagetool"]["license"],
        "runtime_version": manifest["type2_runtime"]["version"],
        "runtime_sha256": runtime_record["sha256"],
        "runtime_license": manifest["type2_runtime"]["license"],
        "runtime_source_url": source_record["url"],
        "runtime_source_sha256": source_record["sha256"],
        "execution_mode": "native host architecture",
    }
    (args.output / "tool-assets.json").write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    github_env = os.environ.get("GITHUB_ENV")
    if github_env:
        with open(github_env, "a", encoding="utf-8") as target:
            target.write(f"APPIMAGETOOL={tool}\n")
            target.write(f"APPIMAGETOOL_SHA256={tool_record['sha256']}\n")
            target.write(f"APPIMAGETOOL_RUNTIME_FILE={runtime}\n")
            target.write(f"APPIMAGETOOL_RUNTIME_SHA256={runtime_record['sha256']}\n")
            target.write(f"APPIMAGETOOL_SOURCE_ARCHIVE={source}\n")
            target.write("APPIMAGE_EXTRACT_AND_RUN=1\n")
            target.write(f"ARCH={'aarch64' if arch == 'aarch64' else 'x86_64'}\n")
    print(json.dumps(evidence, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
