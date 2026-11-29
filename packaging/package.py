#!/usr/bin/env python3
"""Experimental packaging only. Runs on the native build host, never inside the studio."""
import argparse, hashlib, json, os, pathlib, platform, plistlib, re, shlex, shutil, subprocess, tempfile, zipfile
R=pathlib.Path(__file__).resolve().parents[1]
CFG=json.loads((R/'packaging/config.json').read_text())
TARGETS={x['target']:x for x in CFG['targets']}

def call(*args): subprocess.run([str(a) for a in args],check=True)
def need(tool):
    p=shutil.which(tool)
    if not p: raise SystemExit(f'Missing reviewed build tool: {tool}')
    return p

def validate_host(target):
    arch=platform.machine().lower(); osname=platform.system()
    expected_arch='arm64' if target.startswith('aarch64') else 'x64'
    actual='arm64' if arch in ('arm64','aarch64') else 'x64' if arch in ('amd64','x86_64') else arch
    expected_os='Windows' if 'windows' in target else 'Darwin' if 'apple' in target else 'Linux'
    if (actual,osname)!=(expected_arch,expected_os): raise SystemExit(f'Native host required: {expected_os}/{expected_arch}; got {osname}/{arch}')

def check_binary(path,target):
    with path.open('rb') as f:
        header=f.read(64)
        arm=target.startswith('aarch64')
        if 'windows' in target:
            if header[:2]!=b'MZ': raise SystemExit('Not PE')
            f.seek(int.from_bytes(header[60:64],'little')); pe=f.read(6)
            if pe[:4]!=b'PE\0\0' or int.from_bytes(pe[4:6],'little')!=(0xaa64 if arm else 0x8664): raise SystemExit('Wrong PE architecture')
        elif 'linux' in target:
            if header[:6]!=b'\x7fELF\x02\x01' or int.from_bytes(header[18:20],'little')!=(183 if arm else 62): raise SystemExit('Wrong ELF architecture')
        else:
            if header[:4]!=b'\xcf\xfa\xed\xfe' or int.from_bytes(header[4:8],'little')!=0x0100000c: raise SystemExit('Not native ARM64 Mach-O')

def payload(dest,binpath,development_unsigned=False):
    dest.mkdir(parents=True,exist_ok=True);shutil.copy2(binpath,dest/binpath.name)
    for p in ('README.md','LICENSE','LICENSE-MIT','LICENSE-APACHE','THIRD_PARTY_NOTICES.md','CITATION.cff'):
        shutil.copy2(R/p,dest/p)
    shutil.copy2(R/'docs/MANUAL.md',dest/'MANUAL.md')
    shutil.copy2(R/'docs/capabilities.json',dest/'capabilities.json')
    # No private engines are enabled in baseline builds, including Speech optional ASR.
    status='UNSIGNED INTERNAL DEVELOPMENT PACKAGE. Package identity remains provisional and unapproved.\n' if development_unsigned else 'UNVERIFIED DEVELOPMENT ARTIFACT. No private model or engine pack included. Not for release.\n'
    (dest/'PAYLOAD_STATUS.txt').write_text(status+'No private model or engine pack included. Not for release.\n')
    (dest/'PROVISIONAL_PACKAGE_IDENTITY.txt').write_text(f"{CFG['app_id']} is a provisional package identifier; ownership and release identity have not been approved.\n")

def linux_tree(root,binpath,development_unsigned=False):
    n=CFG['name'];d=root/'usr/lib'/n;payload(d,binpath,development_unsigned)
    docs=root/'usr/share/doc'/n;docs.mkdir(parents=True,exist_ok=True)
    for name in ('LICENSE','LICENSE-MIT','LICENSE-APACHE','THIRD_PARTY_NOTICES.md'):
        shutil.copy2(R/name,docs/name)
    (root/'usr/bin').mkdir(parents=True,exist_ok=True);(root/'usr/bin'/n).symlink_to(f'../lib/{n}/{n}')
    for relative,src in [('usr/share/applications',CFG['app_id']+'.desktop'),('usr/share/metainfo',CFG['app_id']+'.metainfo.xml'),('usr/share/icons/hicolor/scalable/apps',CFG['app_id']+'.svg')]:
        dest=root/relative;dest.mkdir(parents=True,exist_ok=True);shutil.copy2(R/'packaging/linux'/src,dest/src)

    for path in [root, *root.rglob('*')]:
        if not path.is_symlink():
            path.chmod(0o755 if path.is_dir() else 0o644)
    (d/binpath.name).chmod(0o755)

def rpm_version_release(value):
    """Map the package version to RPM Version/Release fields while preserving upgrade order."""
    version, separator, prerelease = value.partition('~')
    return version, (f'1.{prerelease.replace("~", ".")}' if separator else '1')

def macos_bundle_versions(value):
    """Convert the package's prerelease-aware SemVer into Apple bundle version keys."""
    short = value.partition('~')[0]
    if not re.fullmatch(r'\d+(?:\.\d+){0,2}', short):
        raise SystemExit(f'Package version cannot be represented in Info.plist: {value}')
    return short, short

def windows_msi_version(value):
    """Map a SemVer release core to MSI's three numeric version fields.

    MSI cannot represent SemVer prerelease/build identifiers. Internal upgrade
    lifecycle tests pass explicit increasing numeric versions (for example
    0.1.0 then 0.1.1); normal alpha package versions use their numeric core.
    """
    core = value.split('+', 1)[0].split('~', 1)[0]
    parts = core.split('.')
    if len(parts) != 3 or any(not p.isdigit() or int(p) > 65535 for p in parts):
        raise SystemExit(f'Version cannot be represented by MSI: {value}')
    return '.'.join(str(int(p)) for p in parts)

def windows_bundle_version(value):
    """Produce Burn's four-part numeric version from an MSI-compatible version."""
    return windows_msi_version(value) + '.0'

def rtf_license(text):
    """Encode the repository's license text as a self-contained Unicode RTF."""
    pieces=[]
    for char in text:
        if char == '\\': pieces.append(r'\\')
        elif char == '{': pieces.append(r'\{')
        elif char == '}': pieces.append(r'\}')
        elif char == '\n': pieces.append(r'\par ')
        elif char == '\r': continue
        elif ord(char) < 128: pieces.append(char)
        else:
            encoded=char.encode('utf-16-le')
            units=[int.from_bytes(encoded[i:i+2], 'little') for i in range(0,len(encoded),2)]
            for unit in units:
                signed=unit if unit < 0x8000 else unit-0x10000
                pieces.append(f'\\u{signed}?')
    return r'{\rtf1\ansi\deff0{\fonttbl{\f0 Arial;}}\f0\fs18 ' + ''.join(pieces) + '}'

def flatpak_source(path, staging):
    """Stage a local, hash-pinned input for the Flatpak build sandbox."""
    staged=staging/path.name
    shutil.copy2(path,staged)
    return {'type':'file','path':path.name,'sha256':hashlib.sha256(staged.read_bytes()).hexdigest()}

def flatpak_manifest(tree,staging,version):
    """Render a portal-only manifest with hash-pinned local payload and metadata."""
    n=CFG['name'];app_id=CFG['app_id'];staging.mkdir(parents=True,exist_ok=True)
    sources=[flatpak_source(item,staging) for item in sorted(tree.iterdir()) if item.is_file()]
    version_file=staging/'PACKAGE_VERSION.txt';version_file.write_text(version+'\n',encoding='utf-8')
    sources.append({'type':'file','path':version_file.name,'sha256':hashlib.sha256(version_file.read_bytes()).hexdigest()})
    for filename in (app_id+'.desktop',app_id+'.metainfo.xml',app_id+'.svg'):
        sources.append(flatpak_source(R/'packaging/linux'/filename,staging))
    q=shlex.quote
    commands=[f'install -Dm755 {q(n)} /app/bin/{q(n)}']
    for filename in sorted(item.name for item in tree.iterdir() if item.is_file()):
        if filename!=n:commands.append(f'install -Dm644 {q(filename)} /app/share/doc/{q(n)}/{q(filename)}')
    commands.extend([
        f'install -Dm644 PACKAGE_VERSION.txt /app/share/{q(n)}/PACKAGE_VERSION.txt',
        f'install -Dm644 {q(app_id + ".desktop")} /app/share/applications/{q(app_id + ".desktop")}',
        f'install -Dm644 {q(app_id + ".metainfo.xml")} /app/share/metainfo/{q(app_id + ".metainfo.xml")}',
        f'install -Dm644 {q(app_id + ".svg")} /app/share/icons/hicolor/scalable/apps/{q(app_id + ".svg")}',
    ])
    finish_args=['--socket=wayland','--socket=fallback-x11','--device=dri','--talk-name=org.freedesktop.portal.Desktop']
    if n=='speech-studio':finish_args.append('--socket=pulseaudio')
    return {'id':app_id,'runtime':'org.freedesktop.Platform','runtime-version':'24.08',
        'sdk':'org.freedesktop.Sdk','command':n,'finish-args':finish_args,
        'modules':[{'name':n,'buildsystem':'simple','build-commands':commands,'sources':sources}]}

def flatpak_build(target,binpath,tree,out,version):
    """Build an unsigned Flatpak from the locked native binary and license payload."""
    n=CFG['name'];app_id=CFG['app_id'];arm=target.startswith('aarch64')
    stem=f'{n}-{version}-'+('aarch64-unknown-linux-gnu' if arm else 'x86_64-unknown-linux-gnu')
    flatpak_arch='aarch64' if arm else 'x86_64'
    with tempfile.TemporaryDirectory(prefix='studio-flatpak-') as temporary:
        t=pathlib.Path(temporary);staging=t/'sources'
        manifest=flatpak_manifest(tree,staging,version)
        manifest_path=staging/'manifest.json';manifest_path.write_text(json.dumps(manifest,indent=2)+'\n',encoding='utf-8')
        repo=t/'repo';build_dir=t/'build'
        # Keep the exported OSTree ref aligned with the branch consumed by
        # build-bundle and the versioned local-install lifecycle test.
        call(need('flatpak-builder'),'--force-clean','--default-branch=stable',f'--repo={repo}',build_dir,manifest_path)
        dest=out/(stem+'.flatpak')
        call(need('flatpak'),'build-bundle',f'--arch={flatpak_arch}',repo,dest,app_id,'stable')
        return dest

def build(fmt,target,binpath,out,version,development_unsigned=False):
    n,title,ver=CFG['name'],CFG['title'],version;arm=target.startswith('aarch64');stem=f'{n}-{ver}-{target}'
    with tempfile.TemporaryDirectory(prefix='studio-package-') as tmp:
        t=pathlib.Path(tmp);tree=t/'payload';payload(tree,binpath,development_unsigned)
        if fmt=='zip':
            dest=out/(stem+'-portable.zip')
            with zipfile.ZipFile(dest,'x',zipfile.ZIP_DEFLATED) as z:
                for p in sorted(tree.rglob('*')):
                    if p.is_file():z.write(p,arcname=f'{n}/{p.relative_to(tree).as_posix()}')
        elif fmt=='deb':
            root=t/'deb';linux_tree(root,binpath,development_unsigned);control=root/'DEBIAN';control.mkdir()
            control.chmod(0o755)
            maintainer=CFG.get('maintainer') or ('Localwright Development Team <packages@localwright.invalid>' if development_unsigned else None)
            if not maintainer:raise SystemExit('Maintainer is not approved')
            dependencies=['libc6','libgcc-s1','libxkbcommon0','libxkbcommon-x11-0','libwayland-client0','libx11-6','libfontconfig1']
            if n=='speech-studio':dependencies.append('libasound2')
            (control/'control').write_text(f'Package: {n}\nVersion: {ver}\nArchitecture: {"arm64" if arm else "amd64"}\nMaintainer: {maintainer}\nSection: utils\nPriority: optional\nDepends: {", ".join(dependencies)}\nDescription: {title} experimental development package\n')
            (control/'control').chmod(0o644)
            call(need('dpkg-deb'),'--root-owner-group','--build',root,out/(stem+'.deb'))
        elif fmt=='rpm':
            root=t/'rpm';linux_tree(root,binpath,development_unsigned);top=t/'rpmbuild'
            for sub in ('BUILD','BUILDROOT','RPMS','SOURCES','SPECS','SRPMS'):(top/sub).mkdir(parents=True)
            rpm_version, rpm_release = rpm_version_release(ver)
            source=top/'SPECS'/f'{n}.spec'
            source.write_text(
                f'Name: {n}\n'
                f'Version: {rpm_version}\n'
                f'Release: {rpm_release}\n'
                f'Summary: {title} development snapshot\n'
                'License: MIT OR Apache-2.0\n'
                'AutoReqProv: yes\n'
                'Requires: libxkbcommon-x11\n'
                '%description\nExperimental, unverified.\n'
                '%install\nmkdir -p %{buildroot}\n'
                f'cp -a "{root}/." %{{buildroot}}/\n'
                '%files\n'
                f'/usr/lib/{n}\n'
                f'/usr/share/doc/{n}\n'
                f'/usr/bin/{n}\n'
                f'/usr/share/applications/{CFG["app_id"]}.desktop\n'
                f'/usr/share/metainfo/{CFG["app_id"]}.metainfo.xml\n'
                f'/usr/share/icons/hicolor/scalable/apps/{CFG["app_id"]}.svg\n'
            )
            call(need('rpmbuild'),'--define',f'_topdir {top}','--target','aarch64' if arm else 'x86_64','-bb',source)
            rpms=list((top/'RPMS').rglob('*.rpm'))
            if len(rpms)!=1:raise SystemExit('Unexpected RPM outputs')
            shutil.copy2(rpms[0],out/rpms[0].name)
        elif fmt=='dmg':
            app=t/(title+'.app');mac=app/'Contents/MacOS';mac.mkdir(parents=True);shutil.copy2(binpath,mac/n);resources=app/'Contents/Resources';payload(resources,binpath,development_unsigned);(resources/binpath.name).unlink()
            bundle_version, short_version = macos_bundle_versions(ver)
            with (app/'Contents/Info.plist').open('wb') as f:plistlib.dump({'CFBundleIdentifier':CFG['app_id'],'CFBundleName':title,'CFBundleExecutable':n,'CFBundlePackageType':'APPL','CFBundleInfoDictionaryVersion':'6.0','CFBundleVersion':bundle_version,'CFBundleShortVersionString':short_version,'LSArchitecturePriority':['arm64'],'NSHighResolutionCapable':True},f)
            call(need('codesign'),'--force','--sign','-',app);call('codesign','--verify','--strict',app)
            image=t/'image';image.mkdir();shutil.move(app,image/app.name);(image/'Applications').symlink_to('/Applications');call(need('hdiutil'),'create','-volname',title,'-srcfolder',image,'-format','UDZO',out/(stem+'.dmg'))
        elif fmt=='msi':
            source=R/'packaging/windows/product.wxs'
            args=[need('wix'),'build','-arch','arm64' if arm else 'x64',
                '-d',f'Payload={tree}','-d',f'Executable={binpath.name}',
                '-d',f'ProductName={title}','-d','Manufacturer=Localwright Development (unapproved)',
                '-d',f'ProductVersion={windows_msi_version(ver)}','-d',f'AppFolder={n}',
                '-o',out/(stem+'.msi'),source]
            call(*args)
        elif fmt=='exe':
            wix=need('wix');is_arm='arm64' if arm else 'x64'
            msi=out/(stem+'.msi')
            call(wix,'build','-arch',is_arm,'-d',f'Payload={tree}','-d',f'Executable={binpath.name}',
                '-d',f'ProductName={title}','-d','Manufacturer=Localwright Development (unapproved)',
                '-d',f'ProductVersion={windows_msi_version(ver)}','-d',f'AppFolder={n}',
                '-o',msi,R/'packaging/windows/product.wxs')
            license_path=t/'license.rtf'
            license_source=R/'LICENSE'
            if not license_source.is_file(): raise SystemExit('Repository license is required for the offline installer UI')
            license_path.write_text(rtf_license(license_source.read_text(encoding='utf-8',errors='replace')),encoding='ascii')
            bundle_args=[wix,'build','-arch',is_arm,'-ext','WixToolset.BootstrapperApplications.wixext',
                '-d',f'ProductName={title}','-d','Manufacturer=Localwright Development (unapproved)',
                '-d',f'BundleVersion={windows_bundle_version(ver)}','-d',f'MsiPath={msi}',
                '-d',f'LicenseRtf={license_path}','-o',out/(stem+'-setup.exe'),
                R/'packaging/windows/bundle.wxs.template']
            call(*bundle_args)
        elif fmt=='appimage':
            tool=os.environ.get('APPIMAGETOOL');digest=os.environ.get('APPIMAGETOOL_SHA256')
            runtime=os.environ.get('APPIMAGETOOL_RUNTIME_FILE');runtime_digest=os.environ.get('APPIMAGETOOL_RUNTIME_SHA256')
            if not tool or not digest or not runtime or not runtime_digest:raise SystemExit('Hash-pinned native appimagetool and type-2 runtime paths are required')
            p=pathlib.Path(tool);rt=pathlib.Path(runtime)
            if not p.is_absolute() or not p.is_file() or hashlib.sha256(p.read_bytes()).hexdigest()!=digest:raise SystemExit('Invalid appimagetool path or digest')
            if not rt.is_absolute() or not rt.is_file() or hashlib.sha256(rt.read_bytes()).hexdigest()!=runtime_digest:raise SystemExit('Invalid AppImage runtime path or digest')
            check_binary(p,target);check_binary(rt,target)
            expected_arch='aarch64' if arm else 'x86_64'
            if os.environ.get('ARCH')!=expected_arch:raise SystemExit('AppImage tool architecture does not match package target')
            appdir=t/'AppDir';linux_tree(appdir,binpath,development_unsigned);(appdir/'AppRun').symlink_to(f'usr/lib/{n}/{n}')
            shutil.copy2(R/'packaging/linux'/(CFG['app_id']+'.desktop'),appdir/(CFG['app_id']+'.desktop'));shutil.copy2(R/'packaging/linux'/(CFG['app_id']+'.svg'),appdir/(CFG['app_id']+'.svg'))
            runtime_notices=appdir/'usr/share/doc'/n;runtime_notices.mkdir(parents=True,exist_ok=True)
            shutil.copy2(R/'packaging/appimage/type2-runtime-LICENSE.txt',runtime_notices/'APPIMAGE_RUNTIME_LICENSE.txt')
            shutil.copy2(R/'packaging/appimage/NOTICE.md',runtime_notices/'APPIMAGE_RUNTIME_NOTICE.md')
            call(p,'--appimage-extract-and-run','--runtime-file',str(rt),appdir,out/(stem+'.AppImage'))
        elif fmt=='flatpak':
            flatpak_build(target,binpath,tree,out,ver)
        else:raise SystemExit('Unknown format')

def main():
    a=argparse.ArgumentParser(description=__doc__)
    a.add_argument('--target',choices=TARGETS,required=True)
    a.add_argument('--format',required=True)
    a.add_argument('--binary',type=pathlib.Path)
    a.add_argument('--development-unsigned',action='store_true',help='Build an internal unsigned package while keeping the configured identity unapproved.')
    a.add_argument('--package-version',help='Override the package version for isolated upgrade-lifecycle testing.')
    a.add_argument('--output-dir',type=pathlib.Path,help='Output directory below dist/ (must not already exist).')
    args=a.parse_args();target=args.target;validate_host(target)
    if not (R/'Cargo.lock').is_file():raise SystemExit('Reviewed Cargo.lock required')
    if not args.development_unsigned and (not CFG.get('approved_identity') or not CFG.get('maintainer')):raise SystemExit('Set reviewed package identity and maintainer in config before packaging (all IDs provisional)')
    version=args.package_version or CFG['package_version']
    if not re.fullmatch(r'[0-9][A-Za-z0-9.+:~-]*',version):raise SystemExit('Invalid package version')
    ext='.exe' if 'windows' in target else '';binary=args.binary or R/'target'/target/'release'/(CFG['name']+ext)
    if not binary.is_file():raise SystemExit('Build locked payload first')
    check_binary(binary,target);formats=TARGETS[target]['formats'];requested=TARGETS[target]['baseline'] if args.format=='baseline' else [args.format]
    if any(f not in formats for f in requested):raise SystemExit('Format not valid for target')
    out=(args.output_dir or pathlib.Path('dist')/target)
    if not out.is_absolute():out=R/out
    out=out.resolve();dist=(R/'dist').resolve()
    if out==dist or dist not in out.parents:raise SystemExit('Output directory must be a child of dist/')
    out.mkdir(parents=True,exist_ok=False)
    for fmt in requested:build(fmt,target,binary,out,version,args.development_unsigned)
    with (out/'SHA256SUMS').open('w') as f:
        for p in sorted(out.iterdir()):
            if p.is_file() and p.name!='SHA256SUMS':f.write(f'{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n')
if __name__=='__main__':main()
