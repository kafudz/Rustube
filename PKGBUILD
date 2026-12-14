# Maintainer: Rustube contributors
# VCS package for Rustube, the native Rust implementation.
# (The legacy Electron FreeTube app in src/ is the upstream reference
# implementation and is not packaged by this file.)

pkgname=rustube-git
pkgver=0.1.0.r0.g0000000
pkgrel=1
pkgdesc='Native Rust YouTube client powered by yt-dlp and mpv'
arch=('x86_64' 'aarch64')
url='https://gitlab.com/kafudz/freetube-rs'
license=('AGPL-3.0-or-later')
depends=(
  'curl'
  'ffmpeg'
  'libglvnd'
  'libx11'
  'libxcb'
  'libxcursor'
  'libxi'
  'libxinerama'
  'libxkbcommon'
  'libxrandr'
  'mpv'
  'wayland'
  'yt-dlp'
)
makedepends=('cargo' 'git' 'rust')
provides=('rustube')
conflicts=('rustube')
optdepends=('ttf-dejavu: DejaVu fallback font for sidebar icon glyphs')
# Binary is already stripped by Cargo's release profile; avoid an
# empty -debug split package for it.
options=('!strip' '!debug')
source=('rustube::git+https://gitlab.com/kafudz/freetube-rs.git#branch=main')
sha256sums=('SKIP')

pkgver() {
  cd "$srcdir/rustube"

  local cargo_version revision commit
  cargo_version="$(awk -F '"' '/^[[:space:]]*version[[:space:]]*=/ { print $2; exit }' native/Cargo.toml)"
  revision="$(git rev-list --count HEAD)"
  commit="$(git rev-parse --short=7 HEAD)"

  [[ -n "$cargo_version" && -n "$revision" && -n "$commit" ]] || return 1
  printf '%s.r%s.g%s\n' "$cargo_version" "$revision" "$commit"
}

build() {
  cd "$srcdir/rustube/native"

  # Keep Cargo's registry/cache inside makepkg's build tree. The target
  # dir is passed explicitly (not via env) so package() can always find
  # the binary — makepkg function env persistence is not relied upon.
  export CARGO_HOME="$srcdir/cargo-home"
  export CARGO_INCREMENTAL=0

  # Cargo.lock is committed alongside Cargo.toml for reproducible builds.
  cargo build --release --locked --target-dir "$srcdir/cargo-target" --manifest-path Cargo.toml
}

check() {
  cd "$srcdir/rustube/native"

  export CARGO_HOME="$srcdir/cargo-home"
  export CARGO_INCREMENTAL=0

  cargo test --locked --target-dir "$srcdir/cargo-target" --manifest-path Cargo.toml
}

package() {
  local repo_dir="$srcdir/rustube"
  local native_dir="$repo_dir/native"

  # Resolve the built binary, tolerating both target-dir layouts. The
  # freetube-native fallbacks cover trees built before the Rustube rename.
  local binary=""
  local candidate
  for candidate in \
    "$srcdir/cargo-target/release/rustube" \
    "$srcdir/rustube/native/target/release/rustube" \
    "$srcdir/cargo-target/release/freetube-native" \
    "$srcdir/rustube/native/target/release/freetube-native"; do
    if [[ -f "$candidate" ]]; then
      binary="$candidate"
      break
    fi
  done
  if [[ -z "$binary" ]]; then
    error "rustube binary not found under $srcdir/cargo-target/release or $srcdir/rustube/native/target/release"
    return 1
  fi

  install -Dm755 "$binary" \
    "$pkgdir/usr/bin/rustube"

  install -Dm644 "$repo_dir/_icons/icon.svg" \
    "$pkgdir/usr/share/icons/hicolor/scalable/apps/rustube.svg"

  install -Dm644 "$native_dir/rustube.desktop" \
    "$pkgdir/usr/share/applications/rustube.desktop"

  install -Dm644 "$repo_dir/LICENSE" \
    "$pkgdir/usr/share/licenses/$pkgname/LICENSE"

  install -Dm644 "$native_dir/README.md" \
    "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 "$native_dir/MIGRATION_STATUS.md" \
    "$pkgdir/usr/share/doc/$pkgname/MIGRATION_STATUS.md"
}
