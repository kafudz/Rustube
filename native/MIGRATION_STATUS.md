# Electron/Vue to Rust migration status

This is a staged rewrite of the existing FreeTube application. The native code is a new application under `native/`; it is not a line-by-line translation and it does not yet replace the legacy client.

## Architecture mapping

| Existing application | Native Rust direction | Current state |
|---|---|---|
| Electron main process (`src/main/`) | Rust process entry point and application lifecycle (`native/src/main.rs`, `native/src/app.rs`) | Basic native window and lifecycle implemented |
| Electron preload and renderer IPC (`src/preload/`, main IPC handlers) | In-process Rust state and worker channels | Search, download, import, and feed-refresh workers use Rust channels; legacy IPC contracts are not ported |
| Vue renderer (`src/renderer/`) | `egui` desktop interface modelled on YouTube web (sidebar, pill search, card grid, watch page, Up-next) | Home, Search results, Watch, Subscriptions (feed), Downloads, Library, and Settings screens implemented; thumbnails fetched/decoded in-app |
| `youtubei.js` local extractor and optional Invidious API | `yt-dlp` subprocess interface (`native/src/ytdlp.rs`) | Search, URL metadata (incl. chapters/captions for single videos), channel feeds, and downloads implemented |
| Shaka video player | One persistent `mpv` process controlled over its JSON IPC socket; video embedded in-window on X11 (`--wid` + OpenGL VO), mpv's own window elsewhere | Integrated control bar (play/pause/seek/volume), watch-progress recording (see "Player decision") |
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

Export/import of the native format, community posts, keyboard shortcuts beyond Esc-cancel, localization, theming, and channel pages are not yet implemented. Trending exists as a page: YouTube removed `/feed/trending` (now redirects home, verified live), so it tries yt-dlp's feed URL and falls back to an enabled Invidious instance's `/trending` endpoint, with an explanatory error state when neither works (public instances were unreachable/403 from the dev host). SponsorBlock exists as an opt-in yt-dlp `--sponsorblock-mark` toggle (downloads + mpv); captions/chapters are parsed for URL-resolved videos, caption *selection* is a persisted preference passed to mpv (`--sub-lang`), and rendering is mpv's. Watch progress is recorded from mpv IPC position events while the integrated player session is active. Comments load on demand via yt-dlp extraction (top 20, slow by nature). DeArrow applies crowdsourced titles/thumbnails when enabled in Settings. Invidious can replace yt-dlp for search/feed when enabled with a chosen instance. Playlists support create/rename/delete/remove-video; drag-reordering is not implemented. PiP exists on X11 (embed child reparented as a floating window); Wayland/Windows keep mpv's own window.

## Player decision

**One persistent mpv process, combined into the app via its JSON IPC socket** (`src/player.rs`): the first Play launches mpv with `--input-ipc-server`, later Plays `loadfile` into the same process, and an in-app player bar drives play/pause, seek, and volume while `time-pos`/`duration` events record watch progress into history.

**Player controls**: two-row bar — transport/seek/volume plus ±10s skip, speed presets (0.5–2×), loop, fullscreen, screenshot (to `~/Pictures`), live stream dimensions, PiP (X11), and a **quality menu** (Auto/settings-cap, 2160p…240p, audio-only) persisted in settings; switching quality respawns mpv at the chosen yt-dlp format and seeks back to the previous position.

**Video surface: embedded on X11, own-window elsewhere.** When the app runs on X11 (detected from the native window handle), it creates an X11 child window inside its Watch-page player area and hands it to mpv via `--wid`, syncing geometry each frame (physical pixels) and mapping/unmapping it with the Watch tab. Two findings from bringing this up: mpv's default Vulkan VO (`gpu-next`/libplacebo) cannot create a swapchain on a child window carrying the parent's GL visual (`VK_ERROR_INITIALIZATION_FAILED`, black surface), and `--vo=gpu` alone still routes to libplacebo — embedded mode therefore forces `--vo=gpu --gpu-api=opengl`. On Wayland (no `--wid` equivalent) and Windows (no std IPC client), playback falls back to mpv's own window with the same IPC control where available. Cost accepted: no PiP; a pure-Rust player stack would not match mpv's codec coverage, so libmpv embedding remains the only future step if Wayland needs it.

## Recommended porting sequence

1. Stabilize the Rust application and add CI builds/tests on Linux, Windows, and macOS. *(GitLab CI added (`.gitlab-ci.yml`): fmt/test/clippy/release-build jobs, all green on the hosted Linux pipeline; tag pipelines publish the binary to the generic package registry + a GitLab Release (not yet exercised). Windows/macOS jobs pending.)*
2. Design versioned native data models and a read-only NeDB importer; verify record counts and preserve backups. *(Done for all six stores; `library.json` schema v2 with back-compatible loading.)*
3. Port the remaining settings, profiles, playlists and subscription feeds with import/export tests. *(Feeds: legacy cache imported; “Refresh feeds” does one sequential yt-dlp call per subscribed channel on a worker thread and persists into the cache — 58 channels is minutes, not seconds, hence cache-first. Parallelising (bounded workers) or an Invidious feed path remain open if refresh latency hurts.)*
4. Add channel pages, comments, DeArrow, and other user-facing features; decide on playlist editing UI.
5. Revisit the player decision (above) once parity work no longer blocks on it.
6. Only after feature parity and data-migration validation, consider changing the default package and removing Electron/Vue code.

## Validation boundary

Worker shutdown is centralised: every spawned thread (version probe, search, downloads, feed refresh, import, thumbnails, mpv reapers) is registered in a `Workers` registry that is reaped during operation and joined with a bounded deadline from `eframe::App::on_exit`, after cancellation flags are set on downloads/feed and the mpv IPC threads are joined (`PlayerHandle::join_threads`). As a second layer, yt-dlp/mpv children get Linux `PR_SET_PDEATHSIG` (verified live: yt-dlp dies with the parent even under `SIGKILL`; mpv dies promptly on window-close and in the plain parent-SIGTERM case, but can wedge in X teardown against its destroyed embed window when the parent is SIGKILLed/SIGTERMed while embedded playback is active — the normal window-close path escalates to `child.kill()` after a bounded join and is clean).

Validation performed: `cargo fmt --check`, `cargo test` (31 tests: URL/channel-ID validation, progress parsing, a stub-`yt-dlp` stdout regression test, format selection, SponsorBlock args, chapter/caption parsing, settings/library back-compat, importer replay incl. per-store fixtures, player IPC incl. a fake-mpv socket round-trip), `cargo clippy --all-targets -- -D warnings` clean, release builds, and GUI launch smoke tests. The importer was run against copies of one real legacy installation (counts above). yt-dlp's stdout-vs-stderr progress behaviour was verified against the installed yt-dlp 2026.x with a real (audio-only) download. Not yet validated: search/play/download/feed-refresh flows driven through the GUI end-to-end (the feed worker's per-channel yt-dlp call is unit-covered only at the parsing layer), Windows/macOS builds, and a tag pipeline's package-publish/release jobs.
