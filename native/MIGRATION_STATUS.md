# Electron/Vue to Rust migration status

This is a staged rewrite of the existing FreeTube application. The native code is a new application under `native/`; it is not a line-by-line translation and it does not yet replace the legacy client.

## Architecture mapping

| Existing application | Native Rust direction | Current state |
|---|---|---|
| Electron main process (`src/main/`) | Rust process entry point and application lifecycle (`native/src/main.rs`, `native/src/app.rs`) | Basic native window and lifecycle implemented |
| Electron preload and renderer IPC (`src/preload/`, main IPC handlers) | In-process Rust state and worker channels | Search, download, import, and feed-refresh workers use Rust channels; legacy IPC contracts are not ported |
| Vue renderer (`src/renderer/`) | `egui` desktop interface | Search, Subscriptions (feed), Downloads, Library, and Settings screens implemented |
| `youtubei.js` local extractor and optional Invidious API | `yt-dlp` subprocess interface (`native/src/ytdlp.rs`) | Search, URL metadata (incl. chapters/captions for single videos), channel feeds, and downloads implemented |
| Shaka video player | `mpv` launched as an external player using its `yt-dlp` hook | External playback only; decided for now (see "Player decision"); no embedded player or in-app controls |
| NeDB settings and application stores | Rust persistence layer (`native/src/storage.rs`) + read-only NeDB replay importer (`native/src/importer.rs`) | Settings JSON + `library.json` v2 (subscriptions, profiles, playlists, history, search history, feed cache); importer covers all six legacy stores, validated against real legacy data files |

## Important legacy data stores

The Electron application has these NeDB stores in its user-data directory:

- `settings.db`
- `profiles.db`
- `playlists.db`
- `history.db`
- `search-history.db`
- `subscription-cache.db`

The importer opens them read-only and replays NeDB's append-only JSONL format (last `_id` write wins, `$$deleted` honoured, `$set` merged; standalone `$push`/`$pull` lines are counted and skipped — see `src/importer.rs`). From them it builds: profiles (with per-profile channel membership; the flat subscription list is the union), watch history, playlists (videos normalised to videoId/title/author/duration/timeAdded), search history, the subscription feed cache (`videos` only — shorts/live/community-post caches are not ported), and a portable settings subset (`defaultQuality` → max height, `defaultProfile` → active profile). It never opens any legacy file for writing, so a legacy install keeps working unchanged.

Validation against copies of one real legacy installation: 58 subscriptions, 1 profile, 2 playlists, 204 history records, 1,724 cached feed videos across 58 channels, `defaultQuality=1080` — matching an independent Python replay, 0 malformed lines.

## Feature gaps to close before replacement

Export/import of the native format, Invidious support, DeArrow, comments, community posts, trending feeds, PiP, keyboard shortcuts beyond Esc-cancel, localization, theming, an integrated player, playlist creation/editing UI (imported playlists are listed and videos can be added to Favorites, but not created/renamed/reordered), and channel pages are not yet implemented. SponsorBlock now exists as an opt-in yt-dlp `--sponsorblock-mark` toggle (downloads + mpv); captions/chapters are parsed and summarised for URL-resolved videos but there is no caption rendering (playback is external mpv). Watch progress cannot be recorded while playback is external mpv; history records the open event only.

## Player decision

**Stay with external mpv for now.** An embedded player means either libmpv IPC (a second C ABI + build/packaging surface per OS) or a pure-Rust decoder/player stack that does not match mpv's format/codec coverage — a large step that blocks the data/features parity work above. Cost accepted: no in-app playback controls, no PiP, and no watch-progress reporting. Revisit once data parity lands; the natural trigger is needing resume-position or PiP.

## Recommended porting sequence

1. Stabilize the Rust application and add CI builds/tests on Linux, Windows, and macOS. *(GitLab CI added (`.gitlab-ci.yml`): fmt/test/clippy/release-build jobs, all green on the hosted Linux pipeline; tag pipelines publish the binary to the generic package registry + a GitLab Release (not yet exercised). Windows/macOS jobs pending.)*
2. Design versioned native data models and a read-only NeDB importer; verify record counts and preserve backups. *(Done for all six stores; `library.json` schema v2 with back-compatible loading.)*
3. Port the remaining settings, profiles, playlists and subscription feeds with import/export tests. *(Feeds: legacy cache imported; “Refresh feeds” does one sequential yt-dlp call per subscribed channel on a worker thread and persists into the cache — 58 channels is minutes, not seconds, hence cache-first. Parallelising (bounded workers) or an Invidious feed path remain open if refresh latency hurts.)*
4. Add channel pages, comments, DeArrow, and other user-facing features; decide on playlist editing UI.
5. Revisit the player decision (above) once parity work no longer blocks on it.
6. Only after feature parity and data-migration validation, consider changing the default package and removing Electron/Vue code.

## Validation boundary

Validation performed: `cargo fmt --check`, `cargo test` (21 tests: URL/channel-ID validation, progress parsing, a stub-`yt-dlp` stdout regression test, format selection, SponsorBlock args, chapter/caption parsing, settings/library back-compat, importer replay incl. per-store fixtures), `cargo clippy --all-targets -- -D warnings` clean, release builds, and GUI launch smoke tests. The importer was run against copies of one real legacy installation (counts above). yt-dlp's stdout-vs-stderr progress behaviour was verified against the installed yt-dlp 2026.x with a real (audio-only) download. Not yet validated: search/play/download/feed-refresh flows driven through the GUI end-to-end (the feed worker's per-channel yt-dlp call is unit-covered only at the parsing layer), Windows/macOS builds, and a tag pipeline's package-publish/release jobs.
