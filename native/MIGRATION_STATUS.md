# Electron/Vue to Rust migration status

This is a staged rewrite of the existing FreeTube application. The native code is a new application under `native/`; it is not a line-by-line translation and it does not yet replace the legacy client.

## Architecture mapping

| Existing application | Native Rust direction | Current state |
|---|---|---|
| Electron main process (`src/main/`) | Rust process entry point and application lifecycle (`native/src/main.rs`, `native/src/app.rs`) | Basic native window and lifecycle implemented |
| Electron preload and renderer IPC (`src/preload/`, main IPC handlers) | In-process Rust state and worker channels | Search and download workers use Rust channels; legacy IPC contracts are not ported |
| Vue renderer (`src/renderer/`) | `egui` desktop interface | Search, Downloads, Library, and Settings screens implemented |
| `youtubei.js` local extractor and optional Invidious API | `yt-dlp` subprocess interface (`native/src/ytdlp.rs`) | Search, URL metadata, and downloads implemented |
| Shaka video player | `mpv` launched as an external player using its `yt-dlp` hook | External playback only; no embedded player or in-app controls |
| NeDB settings and application stores | Rust persistence layer (`native/src/storage.rs`) | Native settings JSON only; no legacy database importer |

## Important legacy data stores

The Electron application has these NeDB stores in its user-data directory:

- `settings.db`
- `profiles.db`
- `playlists.db`
- `history.db`
- `search-history.db`
- `subscription-cache.db`

The native prototype does not open, mutate, migrate, or delete those files. A migration tool must be implemented and tested against copies of real databases before the native application can replace the legacy client safely.

## Feature gaps to close before replacement

Subscriptions and profiles, local playlists, watch/search history, export/import, Invidious support, SponsorBlock, DeArrow, captions, chapters, comments, community posts, trending feeds, PiP, keyboard shortcuts, localization, theming, and an integrated player are not yet implemented in the native prototype.

## Recommended porting sequence

1. Stabilize the Rust application and add CI builds/tests on Linux, Windows, and macOS.
2. Design versioned native data models and a read-only NeDB importer; verify record counts and preserve backups.
3. Port settings, profiles, subscriptions, playlists, and history with import/export tests.
4. Add channel/feed pages, captions, chapters, comments, SponsorBlock, and other user-facing features.
5. Decide whether playback remains delegated to `mpv` or move to an embedded Rust-compatible media layer.
6. Only after feature parity and data-migration validation, consider changing the default package and removing Electron/Vue code.

## Validation boundary

Static source and package checks are useful but do not replace `cargo test`, release builds, or live `yt-dlp`/`mpv` integration tests. Run those checks on a host with the Rust toolchain and external media tools installed before using this as a daily-driver replacement.
