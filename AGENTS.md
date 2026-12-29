# AGENTS.md — Privacy Dropzone (Pure-Native Linux v1.0)

## 1. Mission & Non-Negotiables
Privacy Dropzone is a fast, minimal, 100% offline Linux desktop utility for stripping image/video/PDF metadata, converting/compressing images, and merging PDFs locally.

**Strict Rules (Do Not Violate):**
1. **Pure Native Rust + GTK4:** Single Rust binary built with `gtk4` and `libadwaita`. Zero Electron, zero Tauri, zero WebViews, zero JavaScript, and zero networking crates (`reqwest`, `ureq`, `hyper`, etc. are strictly banned).
2. **Non-Destructive Default:** Never overwrite or truncate original files unless `--overwrite` is explicitly passed. Write outputs alongside originals (`photo_clean.jpg`, `merged_clean.pdf`) or to a chosen directory. If `photo_clean.jpg` already exists, increment cleanly (`photo_clean_1.jpg`, `photo_clean_2.jpg`) instead of overwriting.
3. **Atomic Writes:** Write processed output to a temporary file in the target directory and rename atomically so interrupted runs never leave half-written files.
4. **Dual Mode (Headless Fast-Path + Native Window):**
   - `privacy-dropzone --quick-clean -- <files...>` strips metadata headlessly without initializing GTK or opening a Wayland surface, writes cleaned outputs, and fires a native D-Bus notification.
   - `privacy-dropzone -- [files...]` launches (or forwards files via single-instance D-Bus to) the compact GTK4/libadwaita Dropzone window.

---

## 2. Dependencies (`Cargo.toml`)
Requires Rust `1.92+` and system dev packages (`gtk4`, `libadwaita`, `pkgconf`).

- `gtk4` (`0.11.5`, package `"gtk4"`) + `libadwaita` (`0.9.2`, package `"libadwaita"`)
- `clap` (`4`, features `["derive"]`) — CLI argument parsing (must handle `--` end-of-options for filenames starting with `-`)
- `img-parts` (`0.4`) — lossless byte-level EXIF/XMP/IPTC stripping (JPEG, PNG, WebP)
- `kamadak-exif` (`0.6`) — read-only EXIF inspection (GPS, Camera Make/Model, DateTime, tag count)
- `image` (`0.25`) — optional format conversion (`JPG`/`WebP`) and max-dimension resizing
- `lopdf` — PDF metadata scrubbing, multi-PDF merging, and `save_modern()` object-stream compression
- `notify-rust` (`4`) — Linux desktop notifications for headless `--quick-clean`
- `async-channel` (`2`) — background worker to GTK main-thread messaging
- `thiserror` (`2`) — structured error types

---

## 3. Folder Structure
```text
privacy-dropzone/
├── AGENTS.md
├── Cargo.toml
└── src/
    ├── main.rs                 # CLI parsing; fast-path headless --quick-clean vs GTK4 launch
    ├── processor/
    │   ├── mod.rs              # File router, batch runner, atomic/safe output naming, MetadataSummary
    │   ├── details.rs          # Readable metadata listing (sections of fields) for the details window
    │   ├── image_clean.rs      # Lossless EXIF/XMP/IPTC strip, metadata inspector, convert/resize
    │   ├── isobmff.rs          # HEIC/HEIF and MP4/MOV: scan index boxes, blank metadata in place, verify the copy
    │   └── pdf_clean.rs        # PDF info/XMP strip, multi-PDF merge, save_modern()
    ├── integrations/
    │   ├── mod.rs              # Detect installed file managers (Dolphin, Nautilus, Nemo, Thunar)
    │   └── desktop.rs          # User-level XDG .desktop + Dolphin/Nautilus/Nemo/Thunar actions
    └── ui/
        ├── mod.rs              # adw::Application with ApplicationFlags::HANDLES_OPEN
        ├── metadata.rs         # Metadata details window opened from a queued file
        ├── window.rs           # Compact 460x540 Dropzone window + gtk4::DropTarget (gdk::FileList)
        └── settings.rs         # Integrations dialog (one-click install/uninstall)
```

---

## 4. Apple Check
Before merging changes to `src/processor`, run the Apple check on a local Mac, not on a GitHub macOS runner: download the `samples` artifact from the PR's latest "Apple check samples" run (kept 3 days), then on the Mac run `swiftc -O main.swift -o apple-check` with `.github/apple-check/main.swift` and `./apple-check original cleaned`. It passes only with exit code 0. A green "Apple check samples" run only means the samples are ready.
