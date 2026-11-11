# Maintainer: Pulse contributors
pkgname=pulse-bin
pkgver=0.2.0
pkgrel=1
pkgdesc='Autonomous terminal coding agent'
arch=('x86_64')
url='https://github.com/DEMON-dev911/Pulse-CLI-Source'
license=('MIT')
provides=('pulse')
conflicts=('pulse')
source=("pulse-linux-x86_64.tar.gz::https://github.com/DEMON-dev911/Pulse-CLI-Source/releases/download/v${pkgver}/pulse-linux-x86_64.tar.gz")
# Replace SKIP with the release archive's SHA-256 checksum before publishing.
sha256sums=('SKIP')

package() {
  install -Dm755 "$srcdir/pulse" "$pkgdir/usr/bin/pulse"
}
