# FreeTube Native (Rust)

This directory contains the first native Rust implementation. It does not embed Electron, Chromium, Node.js, or Vue.

## Current scope

- YouTube search through `yt-dlp` (`ytsearch` support), with a 60s timeout and cancellable (Esc) searches.
- Video metadata parsing from `yt-dlp` JSON output (including view counts and channel IDs when available).
- Background downloads with progress reporting (progress is read from yt-dlp's stdout — see a note in `src/ytdlp.rs`), duplicate-download protection, and per-task cancellation.
- Playback handoff to `mpv` with `--hwdec=auto-safe` and a format selector that prefers H.264 at or below the configured maximum height, so Intel iGPUs without AV1/VP9 hardware decode avoid software-decoding an 8K stream.
- Local download library view, read-only NeDB import of legacy subscriptions/history (Settings → *Import legacy subscriptions & history*), local history recording on play, and persistent settings (download directory, maximum height).
- Native desktop UI built with `eframe`/`egui`.

This is an incremental rewrite, not yet a feature-complete replacement for the legacy FreeTube application. See [`MIGRATION_STATUS.md`](MIGRATION_STATUS.md) for the Electron/Vue-to-Rust component map, unported features, and recommended migration order.

| Area | Native implementation status |
|---|---|
| YouTube search | Implemented through `yt-dlp` |
| Video metadata | Implemented for YouTube URLs |
| Downloading | Implemented with progress reporting |
| Playback | Opens the video in `mpv` using its `yt-dlp` hook |
| Local downloads view | Implemented |
| Settings | Download directory + max. height |
| Subscriptions | Imported (read-only NeDB) and listed; no live feed fetching yet |
| Profiles | Not ported (import unions all profiles' subscriptions) |
| Playlists | Not ported |
| Watch history | Imported + recorded locally on play; listed in Library |
| Invidious backend | Not ported |
| SponsorBlock and DeArrow | Not ported |
| Captions, chapters, comments and community posts | Not ported |
| Picture-in-picture and integrated player | Not ported |
| Legacy NeDB import | Implemented for subscriptions + history; read-only, legacy files untouched |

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

The native implementation stores its settings at the platform configuration directory under `freetube-native/settings.json`, and imported/recorded subscriptions and history in `freetube-native/library.json` (written atomically, with fsync). The legacy importer (`src/importer.rs`) reads — and only reads — `profiles.db` and `history.db` from Electron's user-data directory (`FREETUBE_LEGACY_USER_DATA` overrides the location, e.g. for portable builds); it never modifies, compacts, or deletes them. Playlists, profiles-as-profiles, search history and the subscription cache are not imported yet. No browser cookies are imported; yt-dlp is invoked with `--ignore-config` for the operations managed directly by this app. YouTube requests still reveal the connecting IP address to the service, so this client does not make network requests anonymous.

## Security decisions

- External programs are started with `std::process::Command` argument arrays, never through a shell.
- Search input is length-limited and passed as one argument.
- Download and metadata URLs are restricted to HTTPS YouTube / youtu.be hosts.
- Download destination is a filesystem path, not interpolated into a shell command.
- JSON from yt-dlp is treated as untrusted input and deserialized into typed application structures.

## Compatibility note

Do not remove the legacy `src/` tree or change the default package to this implementation until the missing FreeTube features and a tested NeDB-to-Rust data migration are completed. The importer covers subscriptions + history; playlists/profiles/search-history migration and validation on more databases are still outstanding. The old databases remain untouched by this prototype.

## Checks

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

(`./test.sh` at the repository root runs the same set.) CI configuration for these checks is in `../.gitlab-ci.yml`; tag pipelines additionally publish the release binary as a GitLab generic package and attach it to a GitLab Release.
