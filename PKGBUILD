# Maintainer: FreeTube Native contributors
# VCS package for the experimental Rust implementation.
# The legacy Electron package remains available as `freetube`.

pkgname=freetube-native-git
pkgver=0.1.0.r0.g0000000
pkgrel=1
pkgdesc='Experimental native Rust YouTube client powered by yt-dlp and mpv'
arch=('x86_64' 'aarch64')
url='https://github.com/kafudz/Freetube'
license=('AGPL-3.0-or-later')
depends=(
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
provides=('freetube-native')
conflicts=('freetube-native')
source=('freetube::git+https://github.com/kafudz/Freetube.git#branch=main')
sha256sums=('SKIP')

pkgver() {
  cd "$srcdir/freetube"

  local cargo_version revision commit
  cargo_version="$(awk -F '"' '/^[[:space:]]*version[[:space:]]*=/ { print $2; exit }' native/Cargo.toml)"
  revision="$(git rev-list --count HEAD)"
  commit="$(git rev-parse --short=7 HEAD)"

  [[ -n "$cargo_version" && -n "$revision" && -n "$commit" ]] || return 1
  printf '%s.r%s.g%s\n' "$cargo_version" "$revision" "$commit"
}

build() {
  cd "$srcdir/freetube/native"

  # Keep Cargo's registry/cache and target output inside makepkg's build tree.
  export CARGO_HOME="$srcdir/cargo-home"
  export CARGO_TARGET_DIR="$srcdir/cargo-target"
  export CARGO_INCREMENTAL=0

  # Cargo.lock should be committed alongside Cargo.toml for reproducible builds.
  # Until that file is present in the upstream repository, Cargo resolves and
  # records the compatible dependency versions during this build.
  if [[ -f Cargo.lock ]]; then
    cargo build --release --locked --manifest-path Cargo.toml
  else
    cargo build --release --manifest-path Cargo.toml
  fi
}

package() {
  local repo_dir="$srcdir/freetube"
  local native_dir="$repo_dir/native"
  local binary="$srcdir/cargo-target/release/freetube-native"

  install -Dm755 "$binary" \
    "$pkgdir/usr/bin/freetube-native"

  install -Dm644 "$repo_dir/_icons/icon.svg" \
    "$pkgdir/usr/share/icons/hicolor/scalable/apps/freetube-native.svg"

  install -Dm644 "$native_dir/freetube-native.desktop" \
    "$pkgdir/usr/share/applications/freetube-native.desktop"

  install -Dm644 "$repo_dir/LICENSE" \
    "$pkgdir/usr/share/licenses/$pkgname/LICENSE"

  install -Dm644 "$native_dir/README.md" \
    "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 "$native_dir/MIGRATION_STATUS.md" \
    "$pkgdir/usr/share/doc/$pkgname/MIGRATION_STATUS.md"
}
