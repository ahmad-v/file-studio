#!/usr/bin/env python3
"""Verify a local Flatpak bundle install, offline operation, update, and removal."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from package import CFG
from portable_lifecycle import operation_fixture, validate_operation_result


def run(args: list[str], *, env: dict[str, str], timeout: int = 180) -> str:
    result = subprocess.run(args, env=env, capture_output=True, text=True,
                            encoding="utf-8", errors="replace", timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}): {args!r}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def gui_launch(app_id: str, log: Path, env: dict[str, str]) -> str:
    """Launch the installed app under Xvfb and ensure it survives GUI startup."""
    command=["xvfb-run","-a","dbus-run-session","--","timeout","--signal=TERM","--kill-after=5s","12s",
             "flatpak","run","--unshare=network",app_id]
    with log.open("w",encoding="utf-8") as stream:
        proc=subprocess.Popen(command,env=env,stdout=stream,stderr=subprocess.STDOUT)
        try:
            try: proc.wait(timeout=20)
            except subprocess.TimeoutExpired:
                proc.terminate();proc.wait(timeout=10)
            status=proc.returncode
            if status not in (0,124,143):
                raise RuntimeError(f"GUI failed to stay open during startup (exit {status}); see {log}")
        finally:
            if proc.poll() is None: proc.kill();proc.wait()
    output=log.read_text(encoding="utf-8",errors="replace")
    if "panicked at" in output.lower(): raise RuntimeError("application panicked during Flatpak GUI startup")
    return "process remained alive for startup smoke under Xvfb; visible window not inspected"


def main() -> int:
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target",required=True);parser.add_argument("--v1",type=Path,required=True)
    parser.add_argument("--v2",type=Path,required=True);parser.add_argument("--output",type=Path,required=True)
    parser.add_argument("--evidence",type=Path,required=True)
    args=parser.parse_args()
    expected="ARM64" if args.target.startswith("aarch64") else "X64"
    if os.environ.get("RUNNER_ARCH")!=expected:parser.error("native runner architecture mismatch")
    args.output.mkdir(parents=True);args.evidence.mkdir(parents=True)
    app_id=CFG["app_id"];app=CFG["name"];env=os.environ.copy()
    with tempfile.TemporaryDirectory(prefix="flatpak-lifecycle-") as temporary:
        data=Path.home()/".var"/"app"/app_id/"data";data.mkdir(parents=True,exist_ok=True)
        config=Path.home()/".var"/"app"/app_id/"config"/app;config.mkdir(parents=True,exist_ok=True)
        settings=config/"workbench.json"
        prefs={"schema_version":1,"theme":"Modern Dark","follow_system_appearance":False,
               "language":"en","scale":100,"panel_ratio":34,"toolbar_visible":True}
        settings.write_text(json.dumps(prefs),encoding="utf-8")
        sentinel=data/"flatpak-user-data-sentinel.txt";sentinel.write_text("preserve-me\n",encoding="utf-8")
        # Disable remotes after the runtime/SDK are present: app install/upgrade must use local bundles.
        run(["flatpak","remote-modify","--user","--disable","flathub"],env=env)
        records=[]
        for label,bundle,expected_version in (("v1",args.v1,"0.1.0"),("v2",args.v2,"0.1.1")):
            bundle=bundle.resolve()
            run(["flatpak","install","--user","--assumeyes","--noninteractive","--bundle",str(bundle)],env=env,timeout=600)
            permissions=run(["flatpak","info","--show-permissions",app_id],env=env)
            if "network" in permissions.lower() or "filesystem=host" in permissions.lower() or "filesystem=home" in permissions.lower():
                raise RuntimeError(f"Flatpak requests network or broad filesystem permissions:\n{permissions}")
            version=run(["flatpak","run","--unshare=network","--command=cat",app_id,
                         f"/app/share/{app}/PACKAGE_VERSION.txt"],env=env).strip()
            if version!=expected_version:raise RuntimeError(f"installed Flatpak version expected {expected_version}, found {version}")
            commit=run(["flatpak","info","--show-commit",app_id],env=env).strip()
            location=Path(run(["flatpak","info","--show-location",app_id],env=env).strip()).resolve(strict=True)
            if not (location/"files/share/applications"/(app_id+".desktop")).is_file():
                raise RuntimeError("installed Flatpak desktop entry is missing")
            notices=location/"files/share/doc"/app/"THIRD_PARTY_NOTICES.md"
            if not notices.is_file():raise RuntimeError("installed Flatpak omitted third-party notices")
            installed_bytes=sum(path.stat().st_size for path in location.rglob("*") if path.is_file())
            operation={}
            gui="not run"
            if label=="v1":
                fixture=data/"smoke";fixture.mkdir()
                source,op_args,output=operation_fixture(app,fixture)
                before=hashlib.sha256(source.read_bytes()).hexdigest()
                stdout=run(["flatpak","run","--unshare=network","--command="+app,app_id,*op_args],env=env)
                validate_operation_result(app,stdout,output)
                if hashlib.sha256(source.read_bytes()).hexdigest()!=before:raise RuntimeError("operation modified its source fixture")
                (args.evidence/"operation-output.txt").write_text(stdout,encoding="utf-8")
                operation={"operation":op_args[1],"source_sha256":before}
                gui=gui_launch(app_id,args.evidence/"gui.log",env)
                if json.loads(settings.read_text(encoding="utf-8"))!=prefs:raise RuntimeError("Flatpak launch changed settings")
            records.append({"bundle":bundle.name,"version":version,"commit":commit,
                "bundle_sha256":hashlib.sha256(bundle.read_bytes()).hexdigest(),"compressed_bytes":bundle.stat().st_size,
                "installed_app_bytes":installed_bytes,"desktop_entry":"passed","third_party_notices":"passed",
                "permissions":permissions,"operation":operation,"gui_launch":gui})
        if records[0]["commit"]==records[1]["commit"]:raise RuntimeError("versioned Flatpak upgrade did not change the deployed commit")
        run(["flatpak","uninstall","--user","--assumeyes","--noninteractive",app_id],env=env,timeout=300)
        if settings.read_text(encoding="utf-8")!=json.dumps(prefs) or sentinel.read_text(encoding="utf-8")!="preserve-me\n":
            raise RuntimeError("Flatpak uninstall failed to preserve user data")
        installed=run(["flatpak","list","--user","--app","--columns=application"],env=env)
        if any(line.strip()==app_id for line in installed.splitlines()):
            raise RuntimeError("Flatpak application ref remains installed after uninstall")
        for bundle in (args.v1,args.v2):shutil.copy2(bundle,args.output/bundle.name)
        files=sorted(path for path in args.output.iterdir() if path.is_file())
        checksums="".join(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n" for path in files)
        (args.output/"SHA256SUMS").write_text(checksums,encoding="ascii")
        record={"studio":app,"app_id":app_id,"target":args.target,"runner_arch":expected,
            "result":"passed local-bundle Flatpak install, offline operation, versioned update and uninstall smoke",
            "bundles":records,"upgrade":"0.1.0 to 0.1.1 with local remote disabled","uninstall":"app removed; user data retained",
            "limitations":["runtime/SDK were provisioned before remote disable; runtime bundle not embedded","portal file chooser interaction not exercised","unsigned internal development packages","private engine/model packs not included","GUI process startup was checked but visible window was not inspected"]}
        (args.evidence/"lifecycle.json").write_text(json.dumps(record,indent=2)+"\n",encoding="utf-8")
    return 0


if __name__=="__main__":raise SystemExit(main())
