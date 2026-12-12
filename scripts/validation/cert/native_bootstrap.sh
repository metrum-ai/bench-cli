#!/usr/bin/env bash
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
# Authenticate Python's initial import environment without starting Python.
set -euo pipefail
unset LD_PRELOAD LD_AUDIT LD_LIBRARY_PATH PYTHONPATH PYTHONHOME BASH_ENV ENV
export LC_ALL=C PATH=/usr/bin:/bin
fail() { echo "native bootstrap: $*" >&2; exit 1; }

[[ $# -ge 3 && ( $1 == --run || $1 == --check ) ]] || fail 'expected --run|--check descriptor sha256 [Python args]'
operation=$1 descriptor=$2 expected=$3
shift 3
[[ ! -e /etc/ld.so.preload && ! -L /etc/ld.so.preload ]] || fail 'system loader preload is present'
[[ $expected =~ ^[0-9a-f]{64}$ ]] || fail 'invalid descriptor SHA-256'
mapfile -t pin < "$descriptor"
[[ ${#pin[@]} == 10 && ${pin[1]} == native-python-bootstrap-v1 ]] || fail 'invalid bootstrap descriptor'
# Hash the same in-memory records that will be used for validation.
actual="$(printf '%s\n' "${pin[@]}" | /usr/bin/sha256sum)"
[[ ${actual%% *} == "$expected" ]] || fail 'untrusted bootstrap descriptor'
entry=${pin[2]} binary=${pin[3]} elf=${pin[4]} stdlib=${pin[5]} archive=${pin[6]} archive_hash=${pin[7]}
[[ $entry == /* && $binary == /* && $stdlib == /* && $archive == /* ]] || fail 'expected absolute runtime paths'
[[ $(/usr/bin/readlink -e -- "$entry") == "$binary" && $(/usr/bin/readlink -e -- "$binary") == "$binary" ]] || fail 'interpreter path mismatch'
actual="$(/usr/bin/sha256sum < "$binary")"
[[ ${actual%% *} == "$elf" ]] || fail 'interpreter SHA-256 mismatch'
if [[ $archive_hash == absent ]]; then
  [[ ! -e $archive && ! -L $archive ]] || fail 'unexpected standard-library zip'
else
  actual="$(/usr/bin/sha256sum < "$archive")"
  [[ ${actual%% *} == "$archive_hash" ]] || fail 'standard-library zip hash mismatch'
fi
actual="$(/usr/bin/find -P "$stdlib" -printf '%p\t%y\t%l\0' | /usr/bin/sort -z | /usr/bin/sha256sum)"
[[ ${actual%% *} == "${pin[8]}" ]] || fail 'standard-library layout mismatch'
actual="$(/usr/bin/find -P "$stdlib" \( -type f -o -type l \) -print0 |
  /usr/bin/sort -z | /usr/bin/xargs -0 -r /usr/bin/sha256sum --zero -- | /usr/bin/sha256sum)"
[[ ${actual%% *} == "${pin[9]}" ]] || fail 'standard-library content mismatch'
if [[ $operation == --run ]]; then
  export CERT_NATIVE_BOOTSTRAP_VERIFIED="$expected"
  exec "$binary" -I -S -B "$@"
fi
