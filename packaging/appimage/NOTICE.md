## AppImage build inputs and embedded runtime notices

The developer tooling is hash-pinned in `assets.json`. `appimagetool` 1.9.1 is MIT licensed and used only during package construction; it is not copied into the application AppImage. The type-2 runtime is from AppImage/type2-runtime tag `20251108`, distributed under MIT terms. Its exact upstream `LICENSE` file is copied into each AppDir and its source archive is independently pinned and retained in the workflow artifact.

The upstream runtime license explicitly states that its statically linked runtime also contains code from musl libc, libfuse, squashfuse, libzstd and zlib, under their respective licenses. Those components and source links are listed in `type2-runtime-LICENSE.txt`; this is not an assertion that the short aggregate notice alone completes every public redistribution obligation. Before public release, preserve the applicable license texts, source materials and any corresponding-source obligations for the exact embedded runtime build.

This AppImage workflow currently packages the studio executable and its notices. It does not yet bundle every system shared library or a private engine/model pack. Its launch result is specific to the hosted Ubuntu image, and does not demonstrate broad Linux distribution compatibility or clean-host offline operation.
