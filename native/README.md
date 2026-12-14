# FreeTube Native (Rust)

This directory contains the first native Rust implementation. It does not embed Electron, Chromium, Node.js, or Vue.

## Current scope

- YouTube search through `yt-dlp` (`ytsearch` support).
- Video metadata parsing from `yt-dlp` JSON output.
- Background downloads with progress reporting.
- Playback handoff to `mpv`.
- Local download library view and persistent download-directory setting.
- Native desktop UI built with `eframe`/`egui`.

This is an incremental rewrite, not yet a feature-complete replacement for the legacy FreeTube application. See [`MIGRATION_STATUS.md`](MIGRATION_STATUS.md) for the Electron/Vue-to-Rust component map, unported features, and recommended migration order.

| Area | Native implementation status |
|---|---|
| YouTube search | Implemented through `yt-dlp` |
| Video metadata | Implemented for YouTube URLs |
| Downloading | Implemented with progress reporting |
| Playback | Opens the video in `mpv` using its `yt-dlp` hook |
| Local downloads view | Implemented |
| Settings | Download directory only |
| Subscriptions and profiles | Not ported |
| Playlists and watch history | Not ported |
| Invidious backend | Not ported |
| SponsorBlock and DeArrow | Not ported |
| Captions, chapters, comments and community posts | Not ported |
| Picture-in-picture and integrated player | Not ported |
| Legacy NeDB import | Not implemented; legacy database files are left untouched |

## Dependencies

On Arch Linux:

```sh
sudo pacman -S --needed rust cargo yt-dlp mpv ffmpeg
```

Build and run:

```sh
cd native
cargo build --release
./target/release/freetube-native
```

For an Arch Linux package, copy `native/PKGBUILD` and `native/.SRCINFO` to a clean build directory, then run `makepkg -si`. Do not replace the existing root `PKGBUILD`: it continues to package the legacy Electron application until the native implementation reaches feature and data-migration parity.

`yt-dlp` must be in `PATH`, or `FREETUBE_YT_DLP_PATH` can point to its executable. `mpv` is needed for playback and `ffmpeg` is recommended for merging separate audio/video streams.

## Data and privacy

The native implementation stores its setting at the platform configuration directory under `freetube-native/settings.json`. It does not read, modify, or delete the legacy Electron NeDB databases (`settings.db`, `profiles.db`, `playlists.db`, `history.db`, `search-history.db`, and `subscription-cache.db`, stored under Electron's user-data directory). A tested importer is still required before this rewrite can claim to preserve existing profiles, subscriptions, playlists, and history. No browser cookies are imported; yt-dlp is invoked with `--ignore-config` for the operations managed directly by this app. YouTube requests still reveal the connecting IP address to the service, so this client does not make network requests anonymous.

## Security decisions

- External programs are started with `std::process::Command` argument arrays, never through a shell.
- Search input is length-limited and passed as one argument.
- Download and metadata URLs are restricted to HTTPS YouTube / youtu.be hosts.
- Download destination is a filesystem path, not interpolated into a shell command.
- JSON from yt-dlp is treated as untrusted input and deserialized into typed application structures.

## Compatibility note

Do not remove the legacy `src/` tree or change the default package to this implementation until the missing FreeTube features and a tested NeDB-to-Rust data migration are completed. The old databases remain untouched by this prototype.
