# Maintainer: Virat Kumar <nayaksona0426@gmail.com>
pkgname=pulse-bin
pkgver=5.0.1
pkgrel=1
pkgdesc='Pulse — an ultra-fast, autonomous terminal coding agent and vibe-coding CLI'
arch=('x86_64')
url='https://github.com/DEMON-dev911/Pulse-CLI'
license=('MIT')
provides=('pulse')
conflicts=('pulse')
source=("pulse-linux-x86_64.tar.gz::https://github.com/DEMON-dev911/Pulse-CLI/releases/download/v${pkgver}/pulse-linux-x86_64.tar.gz")
sha256sums=('SKIP')

package() {
  install -Dm755 "$srcdir/pulse" "$pkgdir/usr/bin/pulse"
}
