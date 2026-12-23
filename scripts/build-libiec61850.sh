#!/usr/bin/env bash
# Fetches and builds libIEC61850 as an external peer for the interop tests.
#
#   build-libiec61850.sh DIRECTORY
#
# libIEC61850 is licensed under the GPLv3. It is only ever run as a separate
# program in tests: keep the directory outside this repository, copy nothing
# from it and ship nothing of it.
set -euo pipefail

directory=$1
# Release v1.6.3.
commit=852d5ec6b7b434e9c7ddd1869a1959482cbe41a8

if [ ! -d "$directory/.git" ]; then
  git init -q "$directory"
  git -C "$directory" fetch -q --depth 1 https://github.com/mz-automation/libiec61850 "$commit"
  git -C "$directory" checkout -q "$commit"
fi
if [ "$(git -C "$directory" rev-parse HEAD)" != "$commit" ]; then
  echo "$directory holds another version of libIEC61850" >&2
  exit 1
fi
make -C "$directory" -j"$(nproc)" examples >/dev/null
