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
doc=$package/usr/share/doc/tiegate

for binary in gatewayd tase2-cli; do
    install -Dm755 "$root/target/$target/release/$binary" "$package/usr/bin/$binary"
    install -Dm644 "$root/crates/$binary/$binary.cdx.json" "$doc/$binary.cdx.json"
done
install -Dm644 "$root/packaging/tiegate.service" "$package/usr/lib/systemd/system/tiegate.service"
install -Dm644 "$root/packaging/tiegate.sysusers" "$package/usr/lib/sysusers.d/tiegate.conf"
for file in packaging/listen-low-port.conf config/gateway.example.toml config/points.example.csv \
    LICENSE-MIT LICENSE-APACHE; do
    install -m644 "$root/$file" "$doc/"
done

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
Depends: libc6 (>= $glibc), libgcc-s1, systemd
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
for binary in gatewayd tase2-cli; do
    cp "$doc/$binary.cdx.json" "$out/${name}_$binary.cdx.json"
done
