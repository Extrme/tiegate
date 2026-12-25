#!/bin/sh
# Installs the package on this host, gives it a configuration and checks that
# the service does everything that writes. For a host that is thrown away
# afterwards, as in CI; runs as root. All names and values are invented.
#
# Usage: sudo scripts/try-package.sh <package.deb>
set -eux

umask 022
package=$(realpath "$1")
apt-get install -y "$package"
[ "$(stat -c '%U:%G %a' /etc/tiegate)" = 'root:tiegate 750' ]

cd /etc/tiegate
certificate() {
    # RSA: an OPC UA user's certificate has to be.
    openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
        -subj "/CN=$1" -keyout "$1.key" -out "$1.pem"
    openssl x509 -in "$1.pem" -outform der -out "$1.der"
    chgrp tiegate "$1.key"
    chmod 640 "$1.key"
}
certificate operator
certificate broker-client
cat > points.csv <<'POINTS'
partner,domain,name,type
north,PARTNER_1,voltage,real
POINTS
# Nobody listens at the partner's and the broker's ports: the gateway keeps
# trying. The paths of what is written are left at their defaults.
cat > gateway.toml <<'CONFIGURATION'
points = "points.csv"
[opcua]
host = "localhost"
users = ["operator.der"]
[mqtt]
host = "127.0.0.1"
ca = "broker-client.pem"
certificate = "broker-client.pem"
key = "broker-client.key"
[metrics]
[capture]
[[partner]]
name = "north"
tase2_version = "2000-08"
bilateral_table_id = "TABLE_1"
domain = "PARTNER_1"
connect = "127.0.0.1:10102"
insecure_without_tls = true
CONFIGURATION
# As the service's user, which finds the files it may not read.
runuser -u tiegate -- gatewayd check --config /etc/tiegate/gateway.toml

running() {
    for _ in $(seq 60); do
        if curl -sf http://127.0.0.1:9464/metrics > /dev/null; then
            return 0
        fi
        sleep 1
    done
    journalctl -u tiegate --no-pager
    return 1
}
systemctl start tiegate
running
systemctl is-enabled tiegate

# The running gateway takes requests, also from within its sandbox.
[ "$(stat -c '%U:%G %a' /var/lib/tiegate-exchange)" = 'root:tiegate-config 2770' ]
gatewayd reload | grep 'nothing differs'
printf 'north,PARTNER_1,current,real\n' >> points.csv
gatewayd reload | grep '1 point is added'
running
[ "$(ps -o user= -p "$(systemctl show -p MainPID --value tiegate)" | tr -d ' ')" = tiegate ]

# What it writes is where the service may write.
test -f /var/lib/tiegate/buffer.redb
test -d /var/lib/tiegate/pki/own
test -d /var/lib/tiegate/captures
if journalctl -u tiegate --no-pager | grep -iE 'read-only file system|permission denied'; then
    exit 1
fi

# It comes back after a failure.
first=$(systemctl show -p MainPID --value tiegate)
kill -9 "$first"
sleep 8
running
[ "$(systemctl show -p MainPID --value tiegate)" != "$first" ]

# The score, in tenths, stays at what it is with the network and the families
# of sockets it needs. A right that weighs 0.1 or more shows here; some weigh
# less.
systemd-analyze security --no-pager --threshold=11 tiegate.service

# A configuration that cannot be started is not tried again and again.
sed -i 's/TABLE_1//' gateway.toml
systemctl restart tiegate || true
sleep 8
[ "$(systemctl show -p ExecMainStatus --value tiegate)" = 78 ]
[ "$(systemctl show -p ActiveState --value tiegate)" = failed ]

apt-get remove -y tiegate
test -d /var/lib/tiegate
test -f /etc/tiegate/gateway.toml

# Installed again it starts at boot again, unless the operator has said no.
apt-get install -y "$package"
systemctl is-enabled tiegate
systemctl disable tiegate
apt-get install -y --reinstall "$package"
if systemctl is-enabled tiegate; then
    exit 1
fi
