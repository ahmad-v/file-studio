# Packaging preparation

The target matrix retains all 15 combinations. The experimental driver checks native host and executable architecture and requires Cargo.lock. The configured package path still requires approved identity and maintainer metadata. The `--development-unsigned` path is limited to internal unsigned testing, leaves identity approval unchanged, and stamps the provisional identity into the package. Native DEB lifecycle workflows test package installation, upgrade, removal, application launch, dependencies and user-data preservation on Linux x64 and ARM64; generated packages remain development artifacts and are not release packages. Baseline payloads include no private engine or model assets, so this package test does not establish offline engine acceptance.

| Recipe | Status |
|---|---|
| Windows portable ZIP x64/ARM64 | Driver present; unverified |
| Windows MSI x64/ARM64 | WiX v5 package and native lifecycle workflow implemented; runner verification pending |
| Windows setup EXE x64/ARM64 | WiX Burn bundle over the same MSI payload; runner verification pending |
| Linux DEB/RPM x64/ARM64 | Driver present; dependencies and distro QA pending |
| Linux AppImage x64/ARM64 | Driver present; reviewed pinned tool/runtime and ABI testing required |
| Linux Flatpak x64/ARM64 | Hash-pinned local payload build and offline bundle lifecycle workflow implemented; hosted run pending |
| macOS ARM64 DMG | APP/DMG driver; ad hoc signing, not notarized, unverified |

A manually dispatched `windows-installer-lifecycle` workflow now builds two increasing package versions on native x64 and ARM64 Windows runners and exercises MSI plus WiX Burn setup installation, application launch, per-user Start Menu integration, upgrade, uninstall, and user-data preservation. It enforces a per-executable outbound firewall rule during smoke operations. This is unsigned development evidence only; the workflow has not yet executed on this change. Flatpak now builds a local bundle against Freedesktop 24.08 and tests local bundle installation, no-network app execution, versioned update and removal on native x64/ARM64 runners; lifecycle and portal interaction remain unverified until the workflow runs. No public release workflow is provided.

Windows MSI and EXE use the same product identity and payload, with stable per-studio upgrade codes. The workflow checks native package and executable architecture and exercises a versioned upgrade and uninstall. The proposed product IDs and GUIDs still require maintainer identity review before release. Candidate application ID `org.localwright.FileStudio` is not a verified owner namespace or trademark. The current MSI and Burn upgrade GUIDs are stable development identifiers, not approval of product ownership. Linux and macOS require real-device validation. No signing keys, service accounts or secrets are included.

## Manually triggered portable previews

The **Distribution preview** workflow is manually triggered. It builds an optimized binary on each of the five native targets, assembles and extracts an unsigned portable archive, runs CLI help from the extracted payload, and uploads the preview with SHA-256 checksums for seven days. These temporary artifacts are for evaluation and are not installable release packages. Linux may require system libraries, and macOS Gatekeeper may block an unsigned executable.

The **Check** workflow is the quick Linux x64 development gate and avoids release builds. **Integration** runs default and headless tests plus a virtual-display GUI launch when manually dispatched or when a PR receives the `integration` label. **Native platform validation** runs the five-target build and test matrix when manually dispatched or when a PR receives the `native-validation` label. **Security and dependency review** runs weekly and on demand; it audits the locked Rust graph and uploads CycloneDX and declared-license/notice inventory evidence. The generated license inventory is not a license approval.


## Windows portable ZIP lifecycle

The manually triggered `windows-portable-lifecycle` distribution mode builds and tests native x64 and ARM64 portable ZIPs on matching Windows runners. It checks executable architecture, ZIP CRC, clean extraction, third-party notices, an application-specific local CLI operation, a per-executable outbound firewall block during smoke operations when the hosted runner allows rule creation, and a visible GUI window. If the runner denies firewall privileges, the artifact records that limitation and offline isolation remains unverified. It uses an isolated `APPDATA` profile to check settings survive launch and same-payload replacement, then removes the extracted app and verifies that external user data remains. This is portable extraction/replacement/removal evidence; it is not MSI/EXE installer upgrade evidence. The baseline ZIP does not include private engines or model assets. Artifacts are unsigned internal development builds and do not establish release signing or identity approval.

## Apple Silicon unsigned DMG lifecycle

The manually triggered `macos-dmg-lifecycle` mode builds the native ARM64 application, creates an unsigned development DMG, mounts it read-only, validates its app bundle identity, architecture, ad-hoc code signature and third-party notices, copies it into an isolated Applications directory, runs CLI help and a representative operation, launches the GUI process, exercises same-payload replacement, and removes the copied application while checking independent user data remains. This is not a signed/notarized release test or a conventional installer-upgrade test. Current packaging has no custom `.icns` asset; visible-window inspection, application-settings persistence, network isolation, private engine/model inclusion, and physical-device verification remain unverified. The runner records these limitations and exact package sizes in `lifecycle.json`.

## Linux AppImage lifecycle

The manually triggered `linux-appimage-lifecycle` mode acquires native, hash-pinned appimagetool and type-2 runtime assets for x64 or ARM64, preserves the runtime source archive and license, builds an unsigned development AppImage, extracts it without requiring FUSE, validates the native AppDir and metadata, runs a representative CLI operation under IPv4/IPv6 syscall tracing, and starts the GUI under Xvfb. The workflow records exact hashes and sizes. This is extraction-based hosted Ubuntu evidence: FUSE execution, cross-distribution library closure, settings lifecycle, system desktop-menu integration, private engine/model packs, and release signing are not verified. The embedded type-2 runtime includes statically linked third-party code; its aggregate notice is included, while public redistribution still requires final license/source compliance review.


### Windows installer lifecycle

The manual `windows-installer-lifecycle` mode pins WiX Toolset 5.0.2 and its matching Burn extension. It builds MSI and Burn setup executables from the same native payload at versions 0.1.0 and 0.1.1, installs each family on a matching x64 or ARM64 runner, verifies application launch and a representative offline CLI operation, upgrades to the higher version, uninstalls, and checks that settings and user data remain. The generated artifacts are unsigned internal packages; private engine/model packs, clean-host dependency closure, code signing, and release identity are not established by this workflow. Results must be read from the exact successful run and artifact before any matrix cells are changed.


### Linux Flatpak lifecycle

The manual `linux-flatpak-lifecycle` mode provisions the Freedesktop Platform/SDK 24.08 on the matching native runner, builds two SHA-256-pinned local-input bundles, disables the Flatpak remote, then tests local bundle install, sandbox permissions, offline CLI smoke, GUI process startup, versioned update, removal, and user-data preservation. The app requests Wayland/X11, GPU, the desktop file chooser portal, and PulseAudio only in Speech Studio; no network or broad filesystem permission is requested. The app bundle does not embed the runtime, and portal chooser interaction, visible-window verification, private engines/models, and signed release status remain outside this evidence.
