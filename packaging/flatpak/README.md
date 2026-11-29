# Flatpak development package

`packaging/package.py --format flatpak` renders a manifest for the native runner's locked application binary, local metadata, and license payload. Every staged file is SHA-256 pinned in the generated manifest. The build uses the Freedesktop Platform and SDK 24.08 runtime branch.

The app permission set grants Wayland/X11, GPU access, the desktop file chooser portal, and PulseAudio only for Speech Studio. It does not grant network, home, or host-filesystem access. File selection is intended to use the portal; portal interaction still needs a desktop-session test.

The application `.flatpak` bundle does not embed the Freedesktop runtime. The lifecycle workflow provisions the runtime/SDK first, disables the user remote, installs both versioned app bundles locally, launches representative CLI and GUI paths with app networking unshared, upgrades, then removes the app while checking user data remains. This establishes development lifecycle evidence for a host with the runtime installed; it is not a self-contained runtime bundle, physical desktop test, signed release, or private-engine/model-pack distribution.
