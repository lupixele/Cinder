#!/bin/bash
# Makes the Arch package of a release build and installs it, as root in an Arch container (.github/workflows/build.yml):
#   package-release.sh <folder with the tarball> <folder for the package> <folder for the pictures> [<older package>]
# The package is installed over the older one when there is one, with the dependencies it names, and its login screen has
# to open on X11 and on Wayland.
set -euo pipefail
from=$1 out=$2 pictures=$3 older=${4:-}
here=$(cd "${0%/*}" && pwd)
tarball=$(ls "$from"/gravecord-*-x86_64-linux.tar.gz)
version=${tarball##*/gravecord-}
version=${version%-x86_64-linux.tar.gz}
pkgver=${version/-/.}
file=gravecord-$pkgver-1-x86_64.pkg.tar.zst

quiet() { "$@" > /tmp/step.log 2>&1 || { tail -n 40 /tmp/step.log; echo "failed: $*"; exit 1; }; }
# The only font is none of those gravecord and gpui name: text has to show on such a system too.
quiet pacman -Syu --noconfirm --needed desktop-file-utils gnu-free-fonts grim imagemagick sway vulkan-swrast \
  xorg-server-xvfb xorg-xauth xorg-xwininfo
# A container may not start a program that asks for cap_sys_nice.
setcap -r /usr/bin/sway

useradd --create-home builder
work=/home/builder/work
install -d -o builder -g builder "$work" "$work/out" "$work/build" "$work/source"
tar -xzf "$tarball" -C "$work/source" --strip-components=1 --no-same-owner
install -m 644 "$here/PKGBUILD" "$work/PKGBUILD"
cd "$work"
quiet runuser -u builder -- env GRAVECORD_PREBUILT="$work/source" GRAVECORD_PKGVER="$pkgver" BUILDDIR="$work/build" \
  PKGDEST="$work/out" makepkg --nodeps --noconfirm
package=$work/out/$file

# Only files below /usr, all of root's, none that others can write.
bsdtar -tvf "$package" | awk '$3 != "root" || $4 != "root" { print; bad = 1 } END { exit bad }'
if bsdtar -tf "$package" | grep -vE '^(usr/|\.PKGINFO$|\.BUILDINFO$|\.MTREE$)'; then echo "not below /usr"; exit 1; fi
mkdir "$work/tree"
bsdtar -xpf "$package" -C "$work/tree"
test -z "$(find "$work/tree/usr" \( -type f -o -type d \) -perm /022 -print -quit)"
diff -qr "$work/tree/usr/lib/gravecord/app/assets" "$work/source/app/assets"
desktop-file-validate "$work/tree/usr/share/applications/gravecord.desktop"

if [ -n "$older" ]; then
  quiet pacman -U --noconfirm "$older"
  echo "upgrading from $(pacman -Q gravecord)"
fi
quiet pacman -U --noconfirm "$package"
test "$(pacman -Q gravecord)" = "gravecord $pkgver-1"
pacman -Qk gravecord
test "$(readlink /usr/bin/gravecord)" = /usr/lib/gravecord/gravecord
ldd /usr/lib/gravecord/gravecord > /tmp/ldd.log
if grep -F 'not found' /tmp/ldd.log; then exit 1; fi
LC_ALL=C grep -qFa "$version" /usr/lib/gravecord/gravecord

install -d -o builder -g builder "$work/pictures"
runuser -u builder -- bash "$here/../linux/login-screens.sh" /usr/bin/gravecord "$work/pictures" arch \
  x11 sway
install -m 644 "$work"/pictures/* "$pictures/"
install -m 644 "$package" "$out/"
(cd "$out" && sha256sum "$file" | tee SHA256SUMS)
