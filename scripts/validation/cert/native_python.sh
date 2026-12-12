#!/usr/bin/env bash
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
# Run a native lane controller with its frozen inputs and operational environment.
cert_native_python() (
  local name state=${CERT_NATIVE_ROOT:-} previous='' argument
  if [[ -z $state ]]; then
    for argument in "$@"; do
      [[ $argument != -- ]] || break
      if [[ $previous == --state-dir ]]; then state=$argument; break; fi
      if [[ $argument == --state-dir=* ]]; then state=${argument#*=}; break; fi
      previous=$argument
    done
  fi
  [[ -n $state ]] || { echo 'native controller state directory required' >&2; return 1; }
  [[ ! -e /etc/ld.so.preload && ! -L /etc/ld.so.preload ]] || { echo 'system loader preload is present' >&2; return 1; }
  while IFS= read -r name; do
    case "$name" in
      CUDA_VISIBLE_DEVICES|NVIDIA_VISIBLE_DEVICES|NVIDIA_DRIVER_CAPABILITIES|HF_HOME|HF_HUB_CACHE|HF_TOKEN|HF_HUB_OFFLINE|HF_HUB_DISABLE_XET|OMP_NUM_THREADS) ;;
      CERT_MODE|CERT_NATIVE_ROOT|CERT_MANIFEST|CERT_MANIFEST_SHA|CERT_LANE|CERT_SHA|CERT_CANDIDATE|CERT_BASELINE|CERT_HF_HUB_CACHE) ;;
      CERT_INPUT_MANIFEST|CERT_CASE_ID|CERT_PHASE_ROOT|CERT_ATTEMPT|CERT_SUT|CERT_SUT_SHA256|CERT_G1_ATTEMPT3_EVIDENCE|CERT_TEST_LLM_BIN) ;;
      CERT_PERF_SEQUENCE|PERF_OWNER|PERF_OFFLINE|DATASETS_DIR|TELEMETRY_YAML|WARMUP|DURATION) ;;
      SERVE_OUT|CARGO_NET_OFFLINE|CARGO_HOME|RUSTUP_HOME|RUSTUP_TOOLCHAIN) ;;
      *) export -n "${name?}" ;;
    esac
  done < <(compgen -e)
  # Bash exports functions separately from variables.
  while IFS= read -r name; do export -nf "${name?}"; done < <(compgen -A function)
  export PATH=/usr/local/bin:/usr/bin:/bin LANG=C.UTF-8
  local controller="$state/.controller" pin="${BASH_SOURCE[0]%/*}/locks/cpython-3.12.12-linux-x86_64.sha256"
  local integrity="${BASH_SOURCE[0]%/*}/native_integrity.sh"
  local script=${1:-} control_only=false
  case "${script##*/}" in
    native_lane.py|native_server.py)
      case ${2:-} in stop|kill|finish|status|logs|verify) control_only=true ;; esac ;;
  esac
  if [[ $control_only == false ]]; then
    /bin/bash -p "$integrity" platform "$state" || return 1
  fi
  local digest relative extra binary
  local -a records
  mapfile -t records < <(grep -vE '^(#|$)' "$pin")
  [[ ${#records[@]} == 1 ]] || { echo 'missing managed controller interpreter pin' >&2; return 1; }
  read -r digest relative extra <<< "${records[0]}" || return 1
  [[ $digest =~ ^[0-9a-f]{64}$ && $relative == cpython-3.12.12-linux-x86_64-gnu/bin/python3.12 && -z $extra ]] || {
    echo 'invalid managed controller interpreter pin' >&2; return 1; }
  umask 077
  binary="$controller/python/$relative"
  if [[ $control_only == true && ! -e $binary ]]; then
    echo 'native control requires the existing managed controller interpreter' >&2
    return 1
  fi
  mkdir -p -- "$controller" || return 1
  (
    flock -x 9 || exit 1
    if [[ ! -e $binary ]]; then
      [[ $control_only == false ]] || exit 1
      mkdir -p -- "$controller/home" || exit 1
      local uv
      uv=$(type -P uv) || { echo 'pinned uv required' >&2; exit 1; }
      /bin/bash -p "$integrity" uv "$uv" || exit 1
      env -i HOME="$controller/home" PATH="$PATH" "$uv" --no-config --no-cache python install \
        --no-bin --install-dir "$controller/python" 3.12.12 >&2 || exit 1
      /bin/bash -p "$integrity" clean-probe-bytecode "${binary%/bin/*}" || exit 1
    fi
    [[ $(realpath -e "$binary") == "$(realpath -e "$controller")/python/$relative" ]] || {
      echo 'foreign managed controller interpreter' >&2; exit 1; }
    local actual
    actual=$(sha256sum < "$binary") || exit 1
    [[ ${actual%% *} == "$digest" ]] || { echo 'managed controller interpreter hash mismatch' >&2; exit 1; }
    /bin/bash -p "$integrity" tree "${binary%/bin/*}" || exit 1
  ) 9>"$controller/lock" || return 1
  export HOME="$controller/home"
  mkdir -p -- "$HOME" || return 1
  exec "$binary" -I -S -B "$@"
)

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  set -euo pipefail
  cert_native_python "$@"
fi
