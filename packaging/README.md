# Packaging preparation

The target matrix retains all 15 combinations. The experimental driver checks native host and executable architecture and requires Cargo.lock. The configured package path still requires approved identity and maintainer metadata. The `--development-unsigned` path is limited to internal unsigned testing, leaves identity approval unchanged, and stamps the provisional identity into the package. Native DEB lifecycle workflows test package installation, upgrade, removal, application launch, dependencies and user-data preservation on Linux x64 and ARM64; generated packages remain development artifacts and are not release packages. Baseline payloads include no private engine or model assets, so this package test does not establish offline engine acceptance.

| Recipe | Status |
|---|---|
| Windows portable ZIP x64/ARM64 | Driver present; unverified |
| Windows MSI x64/ARM64 | WiX source candidate; unverified |
| Windows offline setup EXE x64/ARM64 | Burn template only; native tool validation blocked |
| Linux DEB/RPM x64/ARM64 | Driver present; dependencies and distro QA pending |
| Linux AppImage x64/ARM64 | Driver present; reviewed pinned tool/runtime and ABI testing required |
| Linux Flatpak x64/ARM64 | Manifest template; vendor source and pinned runtime required |
| macOS ARM64 DMG | APP/DMG driver; ad hoc signing, not notarized, unverified |

Installable packages are not currently assembled by CI. The identity in `config.json` remains unapproved, and the package driver refuses to run until that is resolved. RPM, WiX, AppImage and Flatpak tooling also need separate audited provisioning and validation. No public release workflow is provided. The Flatpak template omits network permission and grants no blanket filesystem access; portal integration is missing. These recipes are not release ready.

Windows MSI and EXE must use the same product identity and payload, separately verify repair/upgrade/uninstall and architecture, and embed all payloads. Candidate application ID `org.localwright.FileStudio` is not a verified owner namespace or trademark. Product GUID generated deterministically as a proposed identifier, not an existing registered product. Review before fixing identity. Linux and macOS require real-device validation. No signing keys, service accounts or secrets are included.

## Manually triggered portable previews

The **Distribution preview** workflow is manually triggered. It builds an optimized binary on each of the five native targets, assembles and extracts an unsigned portable archive, runs CLI help from the extracted payload, and uploads the preview with SHA-256 checksums for seven days. These temporary artifacts are for evaluation and are not installable release packages. Linux may require system libraries, and macOS Gatekeeper may block an unsigned executable.

The **Check** workflow is the quick Linux x64 development gate and avoids release builds. **Integration** runs default and headless tests plus a virtual-display GUI launch when manually dispatched or when a PR receives the `integration` label. **Native platform validation** runs the five-target build and test matrix when manually dispatched or when a PR receives the `native-validation` label. **Security and dependency review** runs weekly and on demand; it audits the locked Rust graph and uploads CycloneDX and declared-license/notice inventory evidence. The generated license inventory is not a license approval.


## Windows portable ZIP lifecycle

The manually triggered `windows-portable-lifecycle` distribution mode builds and tests native x64 and ARM64 portable ZIPs on matching Windows runners. It checks executable architecture, ZIP CRC, clean extraction, third-party notices, an application-specific local CLI operation, a per-executable outbound firewall block during smoke operations when the hosted runner allows rule creation, and a visible GUI window. If the runner denies firewall privileges, the artifact records that limitation and offline isolation remains unverified. It uses an isolated `APPDATA` profile to check settings survive launch and same-payload replacement, then removes the extracted app and verifies that external user data remains. This is portable extraction/replacement/removal evidence; it is not MSI/EXE installer upgrade evidence. The baseline ZIP does not include private engines or model assets. Artifacts are unsigned internal development builds and do not establish release signing or identity approval.

## Apple Silicon unsigned DMG lifecycle

The manually triggered `macos-dmg-lifecycle` mode builds the native ARM64 application, creates an unsigned development DMG, mounts it read-only, validates its app bundle identity, architecture, ad-hoc code signature and third-party notices, copies it into an isolated Applications directory, runs CLI help and a representative operation, launches the GUI process, exercises same-payload replacement, and removes the copied application while checking independent user data remains. This is not a signed/notarized release test or a conventional installer-upgrade test. Current packaging has no custom `.icns` asset; visible-window inspection, application-settings persistence, network isolation, private engine/model inclusion, and physical-device verification remain unverified. The runner records these limitations and exact package sizes in `lifecycle.json`.

## Linux AppImage lifecycle

The manually triggered `linux-appimage-lifecycle` mode acquires native, hash-pinned appimagetool and type-2 runtime assets for x64 or ARM64, preserves the runtime source archive and license, builds an unsigned development AppImage, extracts it without requiring FUSE, validates the native AppDir and metadata, runs a representative CLI operation under IPv4/IPv6 syscall tracing, and starts the GUI under Xvfb. The workflow records exact hashes and sizes. This is extraction-based hosted Ubuntu evidence: FUSE execution, cross-distribution library closure, settings lifecycle, system desktop-menu integration, private engine/model packs, and release signing are not verified. The embedded type-2 runtime includes statically linked third-party code; its aggregate notice is included, while public redistribution still requires final license/source compliance review.
