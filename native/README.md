# Veytune (Rust)

This directory contains the first native Rust implementation. It does not embed Electron, Chromium, Node.js, or Vue.

## Current scope

- YouTube search through `yt-dlp` (`ytsearch` support), with a 60s timeout and cancellable (Esc) searches.
- Video metadata parsing from `yt-dlp` JSON output (including view counts and channel IDs when available).
- Background downloads with progress reporting (progress is read from yt-dlp's stdout — see a note in `src/ytdlp.rs`), duplicate-download protection, and per-task cancellation.
- Playback via one persistent `mpv` process combined into the app over its IPC socket: in-app player bar (play/pause, seek slider, volume, time), reused across plays, with watch-progress recorded to history. On X11 the video is embedded inside the app window (Watch-page player area, via an X11 child window + `--wid`); on Wayland/Windows mpv uses its own window with the same IPC controls where available. `--hwdec=auto-safe` and a format selector prefer H.264 at or below the configured maximum height, so Intel iGPUs without AV1/VP9 hardware decode avoid software-decoding an 8K stream. (See the player decision in MIGRATION_STATUS.md.)
- Local download library view, read-only NeDB import of all six legacy stores — subscriptions, profiles, playlists, watch history, search history, subscription feed cache, plus `defaultQuality`/`defaultProfile` settings (Settings → *Import legacy subscriptions & history*) — local history/search recording, subscribe/unsubscribe and add-to-playlist actions, a subscription feed view backed by the cache with on-demand yt-dlp refresh (one call per channel, cancellable), optional SponsorBlock marking, and persistent settings (download directory, maximum height, SponsorBlock, active profile). An experimental embedded-JS backend (Settings toggle, off by default) runs the youtubei.js browser bundle in-process via Deno/V8 (rustyscript) for search, URL resolution, and comments instead of yt-dlp, with automatic yt-dlp fallback on any failure; playback and downloads always use yt-dlp. It adds ~62MB to the binary.
- Native desktop UI built with `eframe`/`egui`, laid out like YouTube in the browser: collapsible sidebar, centered pill search, thumbnail card grid on Home/Subscriptions, wide-row search results, and a Watch page (channel row with Subscribe pill, Download/+List/Share actions, description card with chapters/captions, Up-next rail). Thumbnails are fetched in parallel (allowlisted i.ytimg.com/googleusercontent hosts, via curl) and decoded with the `image` crate; flat yt-dlp entries carry no thumbnail field, so canonical `i.ytimg.com/vi/<id>/hqdefault.jpg` URLs are synthesised from validated IDs.

This is an incremental rewrite, not yet a feature-complete replacement for the legacy FreeTube application. See [`MIGRATION_STATUS.md`](MIGRATION_STATUS.md) for the Electron/Vue-to-Rust component map, unported features, and recommended migration order.

| Area | Native implementation status |
|---|---|
| YouTube search | Implemented through `yt-dlp` |
| Video metadata | Implemented for YouTube URLs |
| Downloading | Implemented with progress reporting |
| Playback | Opens the video in `mpv` using its `yt-dlp` hook |
| Local downloads view | Implemented |
| Settings | Download directory + max. height + SponsorBlock toggle + active profile |
| Subscriptions | Imported + subscribe/unsubscribe; feed view from cache with yt-dlp refresh |
| Profiles | Imported; switchable in Library (filters the feed) |
| Playlists | Imported and listed; videos can be added (“+ List” → Favorites) |
| Watch history | Imported + recorded locally on play; listed in Library |
| Search history | Imported + recorded locally; listed/clearable in Library |
| SponsorBlock | Opt-in segment marking for downloads and mpv playback |
| Captions/chapters | Parsed and summarised for URL-resolved videos (rendering is mpv's job) |
| Invidious backend | Not ported |
| DeArrow | Not ported |
| Comments and community posts | Not ported |
| Picture-in-picture and embedded video surface | Not ported (mpv window, IPC-combined controls — see MIGRATION_STATUS.md) |
| Legacy NeDB import | Implemented for all six stores; read-only, legacy files untouched |

## Dependencies

On Arch Linux:

```sh
sudo pacman -S --needed rust cargo yt-dlp mpv ffmpeg
```

Build and run:

```sh
cd native
cargo build --release
./target/release/veytune
```

For an Arch Linux package, copy `native/PKGBUILD` and `native/.SRCINFO` to a clean build directory, then run `makepkg -si`. Do not replace the existing root `PKGBUILD`: it continues to package the legacy Electron application until the native implementation reaches feature and data-migration parity.

`yt-dlp` must be in `PATH`, or `VEYTUNE_YT_DLP_PATH` can point to its executable (the pre-rename `RUSTUBE_YT_DLP_PATH`/`FREETUBE_YT_DLP_PATH` are still honoured). `mpv` is needed for playback and `ffmpeg` is recommended for merging separate audio/video streams.

## Data and privacy

The native implementation stores its settings at the platform configuration directory under `veytune/settings.json`, and imported/recorded library state (subscriptions, profiles, playlists, history, search history, feed cache) in `veytune/library.json` schema v2 (written atomically, with fsync; v1 files load with empty v2 fields). If the new files don't exist yet, the pre-rename `rustube/` (≤0.2.x) and `freetube-native/` (≤0.1.0) copies are read as fallbacks. The legacy importer (`src/importer.rs`) reads — and only reads — all six NeDB stores from Electron's user-data directory (`VEYTUNE_LEGACY_USER_DATA` overrides the location, e.g. for portable builds; the pre-rename `RUSTUBE_LEGACY_USER_DATA`/`FREETUBE_LEGACY_USER_DATA` still work); it never modifies, compacts, or deletes them. It imports the subscription cache's `videos` lists only (shorts/liveStreams/community posts have no native equivalent yet). No browser cookies are imported; yt-dlp is invoked with `--ignore-config` for the operations managed directly by this app, except SponsorBlock segment lookup when that opt-in toggle is on. YouTube requests still reveal the connecting IP address to the service, so this client does not make network requests anonymous.

## Security decisions

- External programs are started with `std::process::Command` argument arrays, never through a shell.
- Search input is length-limited and passed as one argument.
- Download and metadata URLs are restricted to HTTPS YouTube / youtu.be hosts.
- Download destination is a filesystem path, not interpolated into a shell command.
- JSON from yt-dlp is treated as untrusted input and deserialized into typed application structures.

## Compatibility note

Do not remove the legacy `src/` tree or change the default package to this implementation until the missing FreeTube features are ported and the migration is validated on more databases. The importer covers all six stores (validated against one real installation plus fixtures); playlist editing, export, and the remaining features are still outstanding. The old databases remain untouched by this prototype.

## Checks

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

(`./test.sh` at the repository root runs the same set.) CI configuration for these checks is in `../.gitlab-ci.yml` on the GitLab mirror (GitHub is the default remote); tag pipelines additionally publish the release binary as a GitLab generic package and attach it to a GitLab Release.
