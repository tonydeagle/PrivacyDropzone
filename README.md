<p align="center">
  <img src="data/icons/io.github.tonydeagle.PrivacyDropzone.svg" width="128" alt="">
</p>

<h1 align="center">Privacy Dropzone</h1>

<p align="center">
  Drop a file in. Get it back without the metadata.<br>
  <a href="https://tonydeagle.github.io/PrivacyDropzone/">Website</a> ·
  <a href="https://github.com/tonydeagle/PrivacyDropzone/releases">Download</a>
</p>

<p align="center">
  <img src="docs/screenshots/queue.png" width="420" alt="The Privacy Dropzone window with queued files and the metadata found in each">
</p>

Privacy Dropzone is a small native Linux app that removes GPS coordinates, camera details, timestamps and document authorship from photos, videos and PDFs. It is a single Rust binary built with GTK4 and libadwaita. It runs entirely on your computer and contains no networking code.

## Features

HEIC and video support is new in 1.2, which is [in beta](https://github.com/tonydeagle/PrivacyDropzone/releases).

- **Lossless image stripping.** Keeps only what JPEG, PNG and WebP need to display the image (pixels, colour profile, transparency, animation) and removes everything else: EXIF, XMP, IPTC, C2PA content credentials, comments, thumbnails and vendor data. Pixels are not re-encoded. The rotation tag is kept so photos stay upright, and Ultra HDR photos keep only their main picture.
- **HEIC photos.** Keeps the main picture, its transparency and its standard HDR version, and removes everything else: Exif, XMP, thumbnails, depth maps, portrait masks, Apple's older HDR gain map, motion photo clips and any additional pictures in the file.
- **MP4 and MOV videos.** Removes location, dates, device details and vendor data, plus whole data tracks such as GoPro telemetry, timecode and iPhone face-detection data. Subtitles stay, unless they are a drone's GPS log. Picture and sound are copied bit for bit, and videos are never loaded into memory whole.
- **PDF scrubbing.** Removes the document info dictionary, XMP metadata, document ID, editor private data, the names and dates on comments, and the metadata of JPEG photos inside the PDF, then saves with object-stream compression.
- **Shows what it finds.** Each queued file is labelled with what it contains, such as GPS location or PDF metadata. Click a file to see everything in it: coordinates, dates, camera and serial numbers, authors, XMP and more.
- **Convert and compress.** Switch on Convert images and Clean also converts JPEG, PNG and WebP images to JPG or WebP, with a quality slider and an optional maximum size.
- **Merge PDFs** into one `merged_clean.pdf`, in the order you choose.
- **Never touches originals.** Cleaned copies are saved as `photo_clean.jpg`, `photo_clean_1.jpg` and so on. Files are written to a temporary file and renamed into place, so an interrupted run never leaves a half-written file.
- **File manager actions** for Dolphin, Nautilus, Nemo and Thunar, installed per user from the app with no root access.

## Install

### Flatpak (any distro)

Download `privacy-dropzone-<version>-x86_64.flatpak` from the [releases page](https://github.com/tonydeagle/PrivacyDropzone/releases) and install it:

```sh
flatpak install --user privacy-dropzone-*-x86_64.flatpak
```

If you have only just installed Flatpak itself, log out and back in so the app shows up in your launcher.

The GNOME runtime it needs is fetched from Flathub automatically. The app runs sandboxed with no network access. It can read and write your home folder and mounted drives, so cleaned copies can be saved next to the originals. The file manager integrations are not available in the Flatpak. Updates are not automatic: install the newer file over the old one when a new release comes out.

### Prebuilt binary

Download `privacy-dropzone-<version>-x86_64-linux.tar.gz` from the [releases page](https://github.com/tonydeagle/PrivacyDropzone/releases). You need GTK4 and libadwaita installed (they are already present on most GNOME and KDE desktops).

```sh
tar xzf privacy-dropzone-*-x86_64-linux.tar.gz
cd privacy-dropzone-*-x86_64-linux
sudo cp -r bin share /usr/local/
```

### Build from source

You need Rust 1.92 or newer and the GTK4 and libadwaita development packages.

```sh
# Arch / CachyOS
sudo pacman -S gtk4 libadwaita pkgconf
# Fedora
sudo dnf install gtk4-devel libadwaita-devel dbus-devel
# Debian / Ubuntu
sudo apt install libgtk-4-dev libadwaita-1-dev libdbus-1-dev pkgconf

git clone https://github.com/tonydeagle/PrivacyDropzone.git
cd PrivacyDropzone
cargo build --release
```

To add it to your application menu with its icon:

```sh
id=io.github.tonydeagle.PrivacyDropzone
sudo install -Dm755 target/release/privacy-dropzone /usr/local/bin/privacy-dropzone
sudo install -Dm644 data/$id.desktop /usr/local/share/applications/$id.desktop
sudo install -Dm644 data/$id.metainfo.xml /usr/local/share/metainfo/$id.metainfo.xml
sudo install -Dm644 data/icons/$id.svg /usr/local/share/icons/hicolor/scalable/apps/$id.svg
```

## Limits

- HEIC photos and videos can be cleaned but not converted.
- Data that an encoder writes inside the compressed picture itself is not changed. Some cameras put settings there, and removing it would mean rewriting the video.
- Cleaning an iPhone photo or video breaks its Live Photo pairing, which relies on a shared ID.
- 360° videos may lose the tag that makes players show them as 360°.
- In PDFs, the text of comments stays, and so do attached files, digital signature details and any metadata in JPEG 2000 images.
- PDFs containing a JPEG too damaged to clean are refused rather than partly cleaned.
- Fragmented (streaming-style) videos that carry a separate data track are refused rather than partly cleaned.

## Command line

Every feature also works from the terminal. Put `--` before file names so names starting with `-` are treated as files.

```sh
# Show what metadata an image or video contains
privacy-dropzone --inspect -- beach_trip.jpg

# Clean without opening the window (shows a desktop notification)
privacy-dropzone --quick-clean -- beach_trip.jpg

# Convert to WebP, fit inside 1920×1920, write to another folder
privacy-dropzone --quick-clean --format webp --max-dimension 1920 --output-dir ~/Shared -- *.jpg

# Merge PDFs in argument order into merged_clean.pdf
privacy-dropzone --merge -- cover.pdf report.pdf appendix.pdf

# Open the window with files queued (sent to the running window if one is open)
privacy-dropzone -- photo.jpg scan.pdf
```

| Option | Description |
| --- | --- |
| `--quick-clean` | Clean files without opening the window, then show a desktop notification. |
| `--inspect` | Print a metadata summary for each image or video. |
| `--merge` | Merge PDFs in argument order into `merged_clean.pdf`. |
| `--format jpg\|webp` | Convert JPEG, PNG and WebP images while cleaning. |
| `--max-dimension N` | Shrink images to fit inside an N×N square. Smaller images are not enlarged. |
| `--output-dir DIR` | Save output files in this existing folder. |
| `--overwrite` | Replace the output file instead of making a numbered copy. When cleaning without converting, this replaces the original atomically. Off by default. |

## How this app was made

Privacy Dropzone was built largely with AI coding agents, including Anthropic's Claude, working under my direction. That covers most of the code, tests, packaging, icon and documentation. I designed the app, set its rules (offline only, never touch the originals), tested it, and maintain it. Every change is reviewed, tested and released by me. The commit history shows which commits were co-authored by an AI agent.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution you submit for inclusion in this project shall be dual licensed as above, without any additional terms or conditions.
