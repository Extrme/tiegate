#!/bin/sh
# Builds the Debian package of one architecture and puts it, with the SBOMs of
# its binaries, into a folder. Before that:
#
#   cargo build --locked --release --target <target>
#   cargo cyclonedx --format json --target <target>
#
# Usage: scripts/build-deb.sh <target> <folder>
set -eu

target=$1
out=$2
case $target in
    x86_64-unknown-linux-gnu) arch=amd64 ;;
    aarch64-unknown-linux-gnu) arch=arm64 ;;
    *)
        echo "no package for $target" >&2
        exit 1
        ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
version=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$root/Cargo.toml" | head -n 1)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
package=$work/package
# Not below /usr/share/doc, which some hosts leave out.
share=$package/usr/share/tiegate

for binary in gatewayd tase2-cli tiegate-ui; do
    # cargo cyclonedx names the SBOM after the crate.
    crate=$binary
    if [ "$binary" = tiegate-ui ]; then
        crate=gw-ui
    fi
    install -Dm755 "$root/target/$target/release/$binary" "$package/usr/bin/$binary"
    install -Dm644 "$root/crates/$crate/$crate.cdx.json" "$share/$binary.cdx.json"
done
for unit in tiegate tiegate-ui; do
    install -Dm644 "$root/packaging/$unit.service" "$package/usr/lib/systemd/system/$unit.service"
done
install -Dm644 "$root/packaging/tiegate.sysusers" "$package/usr/lib/sysusers.d/tiegate.conf"
install -Dm644 "$root/packaging/tiegate.tmpfiles" "$package/usr/lib/tmpfiles.d/tiegate.conf"
for file in packaging/listen-low-port.conf config/gateway.example.toml config/points.example.csv \
    config/ui.example.toml; do
    install -m644 "$root/$file" "$share/"
done

# Our licences and those of the crates in the binaries, as each asks.
notices() {
    echo "TieGate is under MIT OR Apache-2.0, at your choice."
    cat "$root/LICENSE-MIT" "$root/LICENSE-APACHE"
    echo
    echo "The programs contain the crates below, unchanged. The source of each"
    echo "is on https://crates.io under its name and version."
    (cd "$root" && cargo tree --locked -p gatewayd -p tase2-cli -p gw-ui --target "$target" \
        -e normal --prefix none -f '{p}|{l}') | tr -d '\r' |
        sed 's/ (proc-macro)//; s/ (\*)$//' | grep '|' | grep -v ' (' | sort -u |
        while IFS='|' read -r crate licence; do
            name=${crate% v*}
            version=${crate##* v}
            printf '\n==== %s %s (%s)\n' "$name" "$version" "$licence"
            found=
            for text in "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$name-$version"/*; do
                case ${text##*/} in
                    LICENSE* | LICENCE* | COPYING* | NOTICE* | UNLICENSE*)
                        if [ -f "$text" ]; then
                            cat "$text"
                            found=yes
                        fi
                        ;;
                esac
            done
            if [ -z "$found" ]; then
                echo "The crate holds no licence file; the text of $licence is at"
                echo "https://spdx.org/licenses/"
            fi
        done
}
mkdir -p "$package/usr/share/doc/tiegate"
notices > "$package/usr/share/doc/tiegate/copyright"

# The newest symbol version of the C library that a binary asks for. readelf
# reads the binaries of either architecture.
glibc=$(readelf -V "$package"/usr/bin/* | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' |
    sort -V | tail -n 1)

mkdir "$package/DEBIAN"
cat > "$package/DEBIAN/control" <<CONTROL
Package: tiegate
Version: $version
Architecture: $arch
Maintainer: TieGate <tiegate@localhost>
Depends: libc6 (>= $glibc), libgcc-s1, systemd, init-system-helpers
Section: net
Priority: optional
Description: gateway from TASE.2/ICCP to OPC UA and MQTT
 Reads data from a partner control centre over TASE.2 and passes it on through
 a read-only OPC UA server and an MQTT 5 client.
CONTROL
for script in postinst prerm postrm; do
    install -m755 "$root/packaging/$script" "$package/DEBIAN/$script"
done

mkdir -p "$out"
name=tiegate_${version}_$arch
dpkg-deb --root-owner-group --build "$package" "$out/$name.deb"
for binary in gatewayd tase2-cli tiegate-ui; do
    cp "$share/$binary.cdx.json" "$out/${name}_$binary.cdx.json"
done
