#!/usr/bin/env bash
# Lets tshark decode captures and objects to what it cannot take.
#
#   check-pcap.sh CAPTURES [EXPECTED]
#       Every capture in the directory CAPTURES has to decode cleanly. With the
#       directory EXPECTED, every NAME.layers in it needs CAPTURES/NAME.pcap and
#       the reverse, and tshark has to see those layers, frame by frame. A
#       message it silently skips shows up only there.
#
#   check-pcap.sh --damaged CAPTURES LAYERS
#       Every capture in CAPTURES has to be objected to, compared with the file
#       LAYERS of the undamaged exchange.
#
#   check-pcap.sh --with-gaps CAPTURES
#       As the first, for captures that leave out messages and say so: that a
#       segment is missing is not objected to, everything else is.
#
# Exit code 0: as demanded. 1: not as demanded. 2: could not check.
#
# The captures of our own traffic come from the tests:
#
#   TIEGATE_PCAP_DIR="$PWD/target/pcap" cargo test -p tase2-osi --test capture
#   scripts/check-pcap.sh target/pcap crates/tase2-osi/tests/captures
set -uo pipefail

give_up() {
  echo "$1" >&2
  exit 2
}

decode() {
  tshark -n -r "$@" || give_up "tshark failed on $1"
}

# Succeeds if there is nothing to object to; prints the objections otherwise.
# The second argument, the expected layers, is optional.
check() {
  local file=$1 expected=${2:-} findings layers differences

  local expert='(_ws.expert.severity == "Error" ||
    _ws.expert.severity == "Warning")'
  if [ -n "$gaps" ]; then
    # Only these notes are excused: a packet next to a gap that cannot be
    # decoded is still objected to.
    expert="($expert && !(tcp.analysis.lost_segment ||
      tcp.analysis.ack_lost_segment))"
  fi
  findings=$(decode "$file" -Y "_ws.malformed || _ws.unreassembled || $expert") ||
    exit 2
  if [ -n "$findings" ]; then
    echo "$findings"
    return 1
  fi
  if [ -n "$expected" ]; then
    layers=$(decode "$file" -T fields -e frame.protocols) || exit 2
    if ! differences=$(diff <(tr -d '\r' <"$expected") <(echo "$layers")); then
      echo "tshark sees other layers than expected (< expected, > seen):"
      echo "$differences"
      return 1
    fi
  fi
}

damaged=
gaps=
if [ "${1:-}" = --damaged ]; then
  damaged=yes
  shift
elif [ "${1:-}" = --with-gaps ]; then
  gaps=yes
  shift
fi
directory=${1:?no capture directory given}
expected=${2:-}
[ -z "$damaged" ] || [ -f "$expected" ] || give_up "no layer file: $expected"

files=("$directory"/*.pcap)
[ -e "${files[0]}" ] || give_up "no captures in $directory"

if [ -z "$damaged" ] && [ -n "$expected" ]; then
  [ -d "$expected" ] || give_up "no directory: $expected"
  for layers in "$expected"/*.layers; do
    name=$(basename "$layers" .layers)
    [ -f "$directory/$name.pcap" ] || give_up "missing capture: $name.pcap"
  done
fi

status=0
for file in "${files[@]}"; do
  name=$(basename "$file" .pcap)
  if [ -n "$damaged" ]; then
    if report=$(check "$file" "$expected"); then
      echo "passed although damaged: $file"
      status=1
    else
      [ $? -eq 1 ] || exit 2
      echo "objected to  $file"
    fi
    continue
  fi

  layers=
  if [ -n "$expected" ]; then
    layers="$expected/$name.layers"
    [ -f "$layers" ] || give_up "no expected layers for $file"
  fi
  if report=$(check "$file" "$layers"); then
    echo "ok  $file"
  else
    [ $? -eq 1 ] || exit 2
    echo "== $file"
    echo "$report"
    status=1
  fi
done

exit "$status"
