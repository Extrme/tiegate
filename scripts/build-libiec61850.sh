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
# The programs the tests run. The library's own makefile carries on after a
# failed build, so each of them is checked for below.
programs=(
  server_example_basic_io/server_example_basic_io
  mms_utility/mms_utility
  iec61850_client_example_async/client_example_async
)

if ! git -C "$directory" cat-file -e "$commit^{commit}" 2>/dev/null; then
  git init -q "$directory"
  git -C "$directory" fetch -q --depth 1 https://github.com/mz-automation/libiec61850 "$commit"
fi
git -C "$directory" checkout -q "$commit"

for program in "${programs[@]}"; do
  rm -f "$directory/examples/$program"
done
make -C "$directory" -j"$(nproc)" examples >/dev/null
# Not every example is part of that target.
for program in "${programs[@]}"; do
  make -C "$directory/examples/${program%/*}" >/dev/null
done
for program in "${programs[@]}"; do
  if [ ! -x "$directory/examples/$program" ]; then
    echo "libIEC61850 did not build $program" >&2
    exit 1
  fi
done
