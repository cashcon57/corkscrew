# Third-party notices

Corkscrew bundles the following third-party component.

## 7-Zip (`7zz`)

Corkscrew bundles the official 7-Zip console binary (`7zz`, version 23.01) as a
Tauri sidecar and invokes it as a separate process to extract `.7z` mod archives
quickly. When the bundled binary is unavailable, Corkscrew falls back to a
system `7z`/`7zz` if present, and finally to a pure-Rust decoder.

- **Project:** 7-Zip — https://www.7-zip.org
- **Copyright:** Copyright (c) 1999-2023 Igor Pavlov
- **License:** GNU LGPL, with the LZMA SDK in the public domain and the unRAR
  decompression code under the unRAR license. The unRAR license permits
  extraction but forbids using that code to create a program that produces RAR
  archives — Corkscrew only extracts, so this is satisfied.
- **Full license text:** [`src-tauri/resources/7-Zip-License.txt`](src-tauri/resources/7-Zip-License.txt)
  (also shipped inside the application bundle).
- **Source:** The unmodified official binary is downloaded from
  https://www.7-zip.org/download.html by [`scripts/fetch-7zz.sh`](scripts/fetch-7zz.sh),
  which pins the release version and verifies its SHA-256. The binary is not
  committed to this repository.

### LGPL compliance notes

- 7-Zip is bundled as a **separate, unmodified executable** and invoked as a
  child process — it is not linked into Corkscrew's own code.
- The complete corresponding source for 7-Zip is available from the project
  site above.
- 7-Zip is not rebranded or represented as Corkscrew's own work.
