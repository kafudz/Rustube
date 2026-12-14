# PKGBUILD for FreeTube, built from GitHub source.
#
# Source is this repo (kafudz/Freetube) on GitHub at the pinned commit
# below; its code is identical to the FreeTube development checkout
# including the SABR / HTTP 403 fixes. Electron 45.6.0 is bundled
# (Arch has no electron45 package yet), so this does not use the system
# Electron like the AUR `freetube` package.
#
# Do NOT run makepkg in the repo root (its src/ is the project source).
# Copy PKGBUILD to a clean directory first, then run: makepkg -si

pkgname=freetube
pkgver=0.26.1
pkgrel=3
pkgdesc='An open source desktop YouTube player built with privacy in mind.'
arch=('x86_64')
url='https://github.com/kafudz/Freetube'
license=('AGPL-3.0-or-later')
depends=('gtk3' 'nss' 'libnotify' 'libxss' 'libxtst' 'xdg-utils' 'at-spi2-core' 'libsecret' 'alsa-lib' 'libxkbcommon' 'mesa')
makedepends=('git' 'nodejs' 'pnpm' 'python')
conflicts=('freetube-bin' 'freetube-git' 'freetube-local')
options=('!strip' '!debug' '!lto' '!emptydirs')
source=("git+https://github.com/kafudz/Freetube.git#commit=74822968ea47c0fd2c2ae8667715d3df4d1aca87")
sha256sums=('SKIP')

prepare() {
  cd "$srcdir/Freetube"

  export PNPM_HOME="$srcdir/.pnpm-home"
  pnpm config set store-dir "$srcdir/.pnpm-store" --location project >/dev/null 2>&1 || true
  pnpm install --frozen-lockfile
}

build() {
  cd "$srcdir/Freetube"

  export ELECTRON_CACHE="$srcdir/.electron-cache"
  export ELECTRON_BUILDER_CACHE="$srcdir/.electron-builder-cache"
  export NODE_ENV=production

  pnpm run pack

  node --input-type=module -e "
    import { Arch, build, Platform } from 'electron-builder'
    import config from './_scripts/ebuilder.config.mjs'

    await build({
      targets: Platform.LINUX.createTarget(['dir'], Arch.x64),
      config: { ...config, linux: { ...config.linux, target: ['dir'] } },
      publish: 'never'
    })
  "
}

package() {
  cd "$srcdir/Freetube"

  install -d "$pkgdir/usr/lib/$pkgname" "$pkgdir/usr/bin"
  cp -a build/linux-unpacked/. "$pkgdir/usr/lib/$pkgname/"
  chmod 4755 "$pkgdir/usr/lib/$pkgname/chrome-sandbox"
  ln -s "/usr/lib/$pkgname/$pkgname" "$pkgdir/usr/bin/$pkgname"

  install -Dm644 _icons/icon.svg "$pkgdir/usr/share/icons/hicolor/scalable/apps/$pkgname.svg"
  install -Dm644 _icons/iconColor.png "$pkgdir/usr/share/icons/hicolor/256x256/apps/$pkgname.png"

  cat > "$srcdir/$pkgname.desktop" <<DESKTOP
[Desktop Entry]
Name=FreeTube
Comment=A private YouTube client
Exec=$pkgname %U
Terminal=false
Type=Application
Icon=$pkgname
StartupWMClass=FreeTube
Categories=AudioVideo;Video;Player;Feed;Network;
MimeType=x-scheme-handler/freetube;
DESKTOP
  install -Dm644 "$srcdir/$pkgname.desktop" "$pkgdir/usr/share/applications/$pkgname.desktop"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}
