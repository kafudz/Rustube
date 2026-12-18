# Veytune

A native Rust YouTube client with privacy in mind — no Electron, no Chromium, no Node.js, no Vue. Watch YouTube without advertisements and reduce Google tracking by avoiding a logged-in browser session.

Veytune is the native rewrite of [FreeTube](https://github.com/FreeTubeApp/FreeTube): an `egui`/`eframe` desktop interface in Rust, YouTube search/metadata/downloads through [`yt-dlp`](https://github.com/yt-dlp/yt-dlp), and playback in a persistent `mpv` process combined into the app over its IPC socket (in-app play/pause/seek/volume, watch-progress recording; video embedded in the app window on X11). The legacy Electron/Vue application remains in `src/` as the reference implementation during the migration; the packages in this repository build the native app.

> Neither Veytune nor upstream FreeTube makes network requests anonymous: YouTube can still observe requests and the connecting IP address. A VPN or Tor is recommended.

## Interface

Modelled on YouTube in the browser (dark theme):

- Collapsible sidebar (Home, Subscriptions, Downloads, Library, Settings) and a centered pill search
- Home and Subscriptions as thumbnail card grids with duration badges, channel avatars, and compact view/time meta
- Search results as wide rows, stacking vertically on narrow windows
- A Watch page: player area, channel row with Subscribe pill, Download / +List / Share actions, description card with chapters and captions, and an Up-next rail
- An integrated mpv control bar (play/pause, seek, volume, position) while the video surface is mpv's window

Thumbnails are fetched from allowlisted image hosts (i.ytimg.com, *.googleusercontent.com, *.ggpht.com) and decoded in-app. Flat yt-dlp search entries carry no thumbnail field, so canonical `i.ytimg.com/vi/<id>/hqdefault.jpg` URLs are synthesised from validated video IDs.

## Features

- Watch videos without ads, via mpv's yt-dlp hook (H.264-preferred format selection with hardware decode where available, e.g. VA-API/QSV on Intel iGPUs)
- Search YouTube or paste a video URL; metadata includes chapters and caption tracks when available
- Background downloads with progress and cancellation; optional SponsorBlock segment marking (`--sponsorblock-mark`)
- Subscriptions without an account: subscribe/unsubscribe in-app, plus a feed view backed by a persistent cache with on-demand refresh (one yt-dlp call per channel)
- Profiles (imported, switchable — they filter the feed), playlists (imported; add videos with “+ List”), watch history (recorded locally, including playback position), and search history
- Read-only import of all six legacy FreeTube NeDB stores — see [Data and migration](#data-and-migration)
- No browser cookies are read; yt-dlp is invoked with `--ignore-config` (except SponsorBlock lookup when that opt-in toggle is on)

## Parity with upstream FreeTube

Veytune is a staged rewrite and is **not yet at feature parity** with upstream FreeTube. Current status against the upstream feature list:

| Upstream FreeTube feature | Veytune |
|---|---|
| Watch videos without ads | ✅ via mpv |
| No Google tracking (no cookies/JS session) | ✅ |
| Built-in extractor (youtubei.js) | ✅ replaced by yt-dlp |
| Invidious API backend | ✅ opt-in per-instance (search + feed) |
| Subscribe without an account | ✅ + feed refresh |
| External proxy (e.g. Tor) | ❌ not ported |
| Local subscriptions/playlists/history search | ✅ imported + recorded locally |
| Profiles | ✅ imported, switchable |
| Export/import subscriptions | ❌ not yet (legacy NeDB import ✅) |
| Trending / most-popular pages | ◐ via Invidious `/trending` when an instance is configured (YouTube removed `/feed/trending`; yt-dlp attempt retained) |
| Video chapters | ✅ parsed/displayed for URL-resolved videos |
| SponsorBlock | ✅ opt-in marking (downloads + mpv) |
| DeArrow | ✅ opt-in titles/thumbnails |
| Browser-extension deep links | ❌ |
| External player | ✅ mpv integrated via IPC (also the player) |
| Full theme support | ❌ (fixed dark theme) |
| Video screenshot | ❌ |
| Multiple windows | ❌ |
| Mini player (PiP) | ✅ on X11 (floating embed window) |
| Keyboard shortcuts | ◐ Esc cancels search/refresh |
| Family-friendly filter | ❌ |
| Distraction-free settings | ❌ |
| Comments | ✅ top comments on Watch page (yt-dlp extraction) |
| Channel posts | ❌ |
| Captions | ✅ selectable preference (`--sub-lang`); rendering is mpv's |
| Integrated player with watch progress | ✅ controls + progress; video embedded in-window on X11 |

See [`native/MIGRATION_STATUS.md`](native/MIGRATION_STATUS.md) for the component map, the mpv player decision, and the remaining porting sequence.

## Install

Runtime dependencies: `yt-dlp`, `mpv`, `ffmpeg` (recommended for merging streams), plus `curl` (thumbnail fetching) and a system DejaVu font for sidebar icon glyphs.

### Arch Linux

Release package (from the `v0.2.0` tag):

```sh
# copy native/PKGBUILD into a clean directory, then:
makepkg -si
```

VCS package (tracks `main`):

```sh
# copy the repository-root PKGBUILD into a clean directory, then:
makepkg -si
```

These install the `veytune` binary, desktop entry, and icon. They do **not** replace upstream FreeTube packages.

> **Never run `makepkg` in the repository root.** makepkg uses `$startdir/src` as its build tree, which in this repository is the legacy Electron `src/` directory — building there pollutes/confuses the reference tree (and stale PKGBUILD copies pre-dating the Veytune rename will look for the old `freetube-native` binary and fail in `package()`). Always copy the PKGBUILD to a clean empty directory and build there, as shown above. If you previously built in the repo root, delete the resulting `src/cargo-target` and `src/cargo-home` directories.

### From source

```sh
sudo pacman -S --needed rust cargo yt-dlp mpv ffmpeg curl   # Arch example
cd native
cargo build --release
./target/release/veytune
```

`yt-dlp` must be on `PATH`, or set `VEYTUNE_YT_DLP_PATH` (the pre-rename `RUSTUBE_YT_DLP_PATH`/`FREETUBE_YT_DLP_PATH` are still honoured). Playback needs `mpv`.

## Data and migration

Veytune stores its settings and library at `<config>/veytune/settings.json` and `library.json` (schema v2, written atomically with fsync). For seamless upgrades, if those files don't exist there yet, the pre-rename `<config>/rustube/` copies (≤0.2.x under its old name) and `<config>/freetube-native/` copies (≤0.1.0) are read as fallbacks; writes always go to the new location.

On first use, go to **Settings → Import legacy subscriptions & history**. The importer reads — and only reads — the six legacy FreeTube NeDB stores (`profiles.db`, `history.db`, `playlists.db`, `search-history.db`, `subscription-cache.db`, `settings.db`) from Electron's user-data directory, e.g. `~/.config/FreeTube/` on Linux. `VEYTUNE_LEGACY_USER_DATA` (or the old `RUSTUBE_LEGACY_USER_DATA`/`FREETUBE_LEGACY_USER_DATA`) overrides the location for portable builds. The legacy files are never modified, compacted, or deleted, so a legacy install keeps working unchanged. From `settings.db` only the portable subset is imported (`defaultQuality` → maximum height, `defaultProfile` → active profile).

## Development

```sh
./test.sh   # cargo fmt --check, cargo test, cargo clippy -D warnings, release build
```

GitHub is the default remote. The GitLab mirror retains `.gitlab-ci.yml` (fmt/test/clippy/release-build on every pipeline; tag pipelines additionally publish the binary to the generic package registry and create a GitLab Release); there is no GitHub Actions workflow yet.

## Relationship to upstream FreeTube

Veytune is developed from the FreeTube codebase and is distributed under the same license. The Electron/Vue application in `src/` is the upstream reference implementation; official FreeTube downloads and documentation remain at [freetubeapp.io](https://freetubeapp.io/) and [github.com/FreeTubeApp/FreeTube](https://github.com/FreeTubeApp/FreeTube). This repository does not replace the upstream packages until feature and data-migration parity is reached.

## License

[![GNU AGPLv3 Image](https://www.gnu.org/graphics/agplv3-155x51.png)](https://www.gnu.org/licenses/agpl-3.0-or-later)

FreeTube and Veytune are Free Software under the GNU Affero General Public License v3 or later (AGPL-3.0-or-later). See [`LICENSE`](LICENSE).
