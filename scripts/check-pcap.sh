#!/usr/bin/env bash
# Lets tshark decode every capture in a directory and fails on anything it
# objects to.
#
#   check-pcap.sh DIRECTORY
#
# The captures of our own traffic come from the tests:
#
#   TIEGATE_PCAP_DIR="$PWD/target/pcap" cargo test -p tase2-osi --test capture
#   scripts/check-pcap.sh target/pcap
set -euo pipefail

directory=$1
files=("$directory"/*.pcap)
if [ ! -e "${files[0]}" ]; then
  echo "no captures in $directory" >&2
  exit 1
fi

status=0
for file in "${files[@]}"; do
  findings=$(tshark -n -r "$file" \
    -Y '_ws.malformed || _ws.expert.severity == "Error" || _ws.expert.severity == "Warning"')
  if [ -n "$findings" ]; then
    echo "== $file"
    echo "$findings"
    tshark -n -r "$file" -V -Y '_ws.expert' | grep -i -B3 'expert info' | head -40 || true
    status=1
  else
    echo "ok  $file"
  fi
done

# A clean result only counts if the layers were really decoded.
association="$directory/association.pcap"
if [ -e "$association" ]; then
  for protocol in tpkt cotp ses pres acse mms; do
    if [ -z "$(tshark -n -r "$association" -Y "$protocol")" ]; then
      echo "$association: tshark decoded no $protocol" >&2
      status=1
    fi
  done
fi

exit "$status"
