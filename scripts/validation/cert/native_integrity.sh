#!/usr/bin/env bash
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
# Verify the managed toolchain before starting Python (including its stdlib).
set -euo pipefail
export LC_ALL=C
pins=$(realpath -m -- "${BASH_SOURCE[0]%/*}/locks/native-tools-linux-x86_64.sha256")
# Bind a successful host check to this private state directory and boot.
platform_receipt() {
  printf 'glibc=%s\nboot_id=%s\nstate=%s\ndirectory=%s\nprobe_sha256=%s\npidfd_open=ok\npidfd_send_signal=ok\n' \
    "$version" "$(< /proc/sys/kernel/random/boot_id)" "$state" "$(stat -c '%d:%i' -- "$state")" "$probe_digest"
}

case "${1:-}" in
  platform)
    version=$(getconf GNU_LIBC_VERSION 2>/dev/null || :)
    if [[ ! $version =~ ^glibc[[:space:]]+([0-9]+)\.([0-9]+)$ ]] ||
       (( BASH_REMATCH[1] < 2 || (BASH_REMATCH[1] == 2 && BASH_REMATCH[2] < 36) )); then
      echo "native mode requires glibc 2.36 or newer; detected ${version:-unknown libc}" >&2
      exit 1
    fi
    state=${2:-}
    if [[ -n $state ]]; then
      state=$(realpath -m -- "$state")
      receipt="$state/platform-probe.receipt"
      probe_digest=$(sha256sum < "${BASH_SOURCE[0]}")
      probe_digest=${probe_digest%% *}
      # The parent exists before a successful bootstrap creates state. Lock
      # its directory inode so a refused probe leaves no controller files.
      parent=$(dirname -- "$state")
      while [[ ! -d $parent ]]; do parent=$(dirname -- "$parent"); done
      exec 8<"$parent"
      flock -x 8
      if [[ ${3:-} != refresh && -f $receipt && ! -L $receipt && -O $receipt ]] &&
         [[ $(stat -c '%a:%h' -- "$receipt") == 600:1 ]] &&
         cmp -s -- "$receipt" <(platform_receipt); then
        exit 0
      fi
    fi
    # Probe the actual libc and kernel before bootstrapping any Python.
    work=$(mktemp -d)
    trap 'rm -rf -- "$work"' EXIT
    if ! env -i PATH=/usr/bin:/bin /usr/bin/cc -x c - -o "$work/pidfd" <<'C'
#define _GNU_SOURCE
#include <stdio.h>
#include <sys/pidfd.h>
#include <unistd.h>

int main(void) {
    int fd = pidfd_open(getpid(), 0);
    if (fd < 0) {
        perror("pidfd_open");
        return 1;
    }
    int rc = pidfd_send_signal(fd, 0, NULL, 0);
    if (rc < 0) perror("pidfd_send_signal");
    close(fd);
    return rc < 0;
}
C
    then
      echo 'native mode requires a C compiler and glibc development files with pidfd support' >&2
      exit 1
    fi
    "$work/pidfd" || { echo 'native mode requires working pidfd_open and pidfd_send_signal' >&2; exit 1; }
    if [[ -n $state ]]; then
      umask 077
      mkdir -p -- "$state"
      temp_receipt=$(mktemp -- "$state/.platform-probe.XXXXXXXX")
      trap 'rm -f -- "$temp_receipt"; rm -rf -- "$work"' EXIT
      platform_receipt > "$temp_receipt"
      mv -T -- "$temp_receipt" "$receipt"
    fi
    ;;
  clean-probe-bytecode)
    # Only call this on a private, freshly installed interpreter, before use.
    find "$2" -type f -name '*.pyc' -delete
    find "$2" -depth -type d -name __pycache__ -empty -delete
    ;;
  uv)
    uv=$2
    expected=$(awk '$2 == "uv-0.13.10" {print $1}' "$pins")
    actual=$(sha256sum < "$uv")
    [[ ${actual%% *} == "$expected" ]] || { echo 'uv executable hash mismatch' >&2; exit 1; }
    [[ $("$uv" --version) == 'uv 0.13.10 (x86_64-unknown-linux-gnu)' ]] || {
      echo 'uv version mismatch' >&2; exit 1; }
    ;;
  tree|tree-hash)
    root=$(realpath -e -- "$2")
    cd -- "$root"
    # uv relocates one CPython build-configuration file at install time.
    # Normalize the exact installation prefix to a NUL (illegal in Python
    # source). GNU tar includes all other names, symlinks, and file contents.
    sysconfig=./lib/python3.12/_sysconfigdata__linux_x86_64-linux-gnu.py
    tree=$(tar --format=gnu --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
               --mode='u=rwX,go=rX' --hard-dereference --exclude="$sysconfig" -cf - . | sha256sum)
    config=absent
    if [[ -e $sysconfig || -L $sysconfig ]]; then
      [[ -f $sysconfig && ! -L $sysconfig ]] || exit 1
      config=$(CERT_PYTHON_PREFIX="$root" perl -pe '
          die "invalid CPython build configuration" if /\x00/;
          s/\Q$ENV{CERT_PYTHON_PREFIX}\E/\x00/g' -- "$sysconfig" | sha256sum)
    fi
    actual=$(printf '%s\n%s\n' "${tree%% *}" "${config%% *}" | sha256sum)
    if [[ $1 == tree-hash ]]; then
      printf '%s\n' "${actual%% *}"
    else
      expected=$(awk '$2 == "cpython-3.12.12-tree" {print $1}' "$pins")
      [[ ${actual%% *} == "$expected" ]] || { echo 'managed CPython installation tree hash mismatch' >&2; exit 1; }
    fi
    ;;
  *) exit 2 ;;
esac
