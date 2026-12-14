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
| NeDB settings and application stores | Rust persistence layer (`native/src/storage.rs`) + read-only NeDB replay importer (`native/src/importer.rs`) | Settings JSON + `library.json` (subscriptions/history); importer covers `profiles.db` subscriptions and `history.db`, validated against real legacy data files; playlists/profiles/search-history/cache not yet imported |

## Important legacy data stores

The Electron application has these NeDB stores in its user-data directory:

- `settings.db`
- `profiles.db`
- `playlists.db`
- `history.db`
- `search-history.db`
- `subscription-cache.db`

The importer opens `profiles.db`/`history.db` read-only and replays NeDB's append-only JSONL format (last `_id` write wins, `$$deleted` honoured, `$set` merged; standalone `$push`/`$pull` lines are counted and skipped — see `src/importer.rs`). Imported subscriptions are the union over all legacy profiles. It never opens any legacy file for writing, so a legacy install keeps working unchanged. Playlists, per-profile separation, search history and the subscription cache still need importers.

## Feature gaps to close before replacement

Subscriptions are imported and listed but have no live feed fetching; profiles (as separate lists), local playlists, search history, export/import, Invidious support, SponsorBlock, DeArrow, captions, chapters, comments, community posts, trending feeds, PiP, keyboard shortcuts (Esc-to-cancel-search exists), localization, theming, and an integrated player are not yet implemented in the native prototype. Playback remains delegated to `mpv`; watch progress therefore cannot be recorded (history records the open event only).

## Recommended porting sequence

1. Stabilize the Rust application and add CI builds/tests on Linux, Windows, and macOS. *(GitLab CI added (`.gitlab-ci.yml`): fmt/test/clippy/release-build jobs, and tag pipelines publish the binary to the generic package registry + a GitLab Release. The exact command set passes locally on Linux and in the hosted GitLab pipeline (fmt/test/clippy/release-build all green); Windows/macOS jobs are still pending.)*
2. Design versioned native data models and a read-only NeDB importer; verify record counts and preserve backups. *(Done for subscriptions/history; extend to playlists/profiles/search-history with per-file fixtures.)*
3. Port the remaining settings, profiles, playlists and subscription feeds with import/export tests. Subscription feed fetching via `yt-dlp` is one subprocess per channel — batch/parallelise and cache, or evaluate the Invidious API path for feeds.
4. Add channel/feed pages, captions, chapters, comments, SponsorBlock, and other user-facing features.
5. Decide whether playback remains delegated to `mpv` or move to an embedded Rust-compatible media layer.
6. Only after feature parity and data-migration validation, consider changing the default package and removing Electron/Vue code.

## Validation boundary

Validation performed: `cargo fmt --check`, `cargo test` (13 tests: URL validation, progress parsing, a stub-`yt-dlp` stdout regression test, format selection, settings back-compat, importer replay against synthetic fixtures), `cargo clippy --all-targets -- -D warnings` clean, and a release build (7.8 MB stripped binary) whose GUI launches and stays up. The importer was additionally run against copies of one real legacy database pair: 58 subscriptions / 204 history records, 0 malformed lines, matching an independent Python replay. yt-dlp's stdout-vs-stderr progress behaviour was verified against the installed yt-dlp 2026.x with a real (audio-only) download. Not yet validated: search/play/download flows driven through the GUI, Windows/macOS builds, and a tag pipeline's package-publish/release jobs (the branch pipeline jobs are green).
