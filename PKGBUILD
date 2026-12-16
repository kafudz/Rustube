# Maintainer: Rustube contributors
# VCS package for Rustube (tracks the main branch).
# Build from a clean, empty directory (never from the repository root).

pkgname=rustube-git
pkgver=0.2.0.r0.g0000000
pkgrel=1
pkgdesc='Native Rust YouTube client powered by yt-dlp and mpv'
arch=('x86_64' 'aarch64')
url='https://github.com/kafudz/Rustube'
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
makedepends=('cargo' 'git')
provides=('rustube')
optdepends=('noto-fonts: default UI font'
            'noto-fonts-cjk: CJK fallback font (second loaded)'
            'ttf-dejavu: fallback font for sidebar icon glyphs')
conflicts=('rustube')
# The Cargo release profile already strips the binary.
options=('!strip' '!debug')
source=("rustube::git+$url.git#branch=main")
sha256sums=('SKIP')

pkgver() {
  cd "$srcdir/rustube"
  local ver rev commit
  ver="$(awk -F '"' '/^version[[:space:]]*=/ { print $2; exit }' native/Cargo.toml)"
  rev="$(git rev-list --count HEAD)"
  commit="$(git rev-parse --short=7 HEAD)"
  [[ -n "$ver" && -n "$rev" && -n "$commit" ]] || return 1
  printf '%s.r%s.g%s\n' "$ver" "$rev" "$commit"
}

prepare() {
  cd "$srcdir/rustube/native"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_HOME="$srcdir/cargo-home"
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/^host: //p')"
}

build() {
  cd "$srcdir/rustube/native"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_HOME="$srcdir/cargo-home"
  export CARGO_INCREMENTAL=0
  # Remap build-dir paths baked into the binary (panic locations) so the
  # package contains no $srcdir references (makepkg lint warning).
  export RUSTFLAGS="--remap-path-prefix=$srcdir=/build"
  cargo build --frozen --release --target-dir "$srcdir/cargo-target"
}

check() {
  cd "$srcdir/rustube/native"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_HOME="$srcdir/cargo-home"
  export CARGO_INCREMENTAL=0
  export RUSTFLAGS="--remap-path-prefix=$srcdir=/build"
  cargo test --frozen --target-dir "$srcdir/cargo-target"
}

package() {
  local repo="$srcdir/rustube"

  install -Dm755 "$srcdir/cargo-target/release/rustube" "$pkgdir/usr/bin/rustube"
  install -Dm644 "$repo/_icons/icon.svg" \
    "$pkgdir/usr/share/icons/hicolor/scalable/apps/rustube.svg"
  install -Dm644 "$repo/native/rustube.desktop" \
    "$pkgdir/usr/share/applications/rustube.desktop"
  install -Dm644 "$repo/LICENSE" "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  install -Dm644 "$repo/native/README.md" "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 "$repo/native/MIGRATION_STATUS.md" \
    "$pkgdir/usr/share/doc/$pkgname/MIGRATION_STATUS.md"
}
