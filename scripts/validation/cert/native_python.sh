#!/usr/bin/env bash
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
# Run a native lane controller with its frozen inputs and operational environment.
cert_native_python() (
  local name option config='' state='' expected='' oci=false
  [[ ! -e /etc/ld.so.preload && ! -L /etc/ld.so.preload ]] || { echo 'system loader preload is present' >&2; return 1; }
  while IFS= read -r name; do
    case "$name" in
      HOME|CUDA_VISIBLE_DEVICES|NVIDIA_VISIBLE_DEVICES|NVIDIA_DRIVER_CAPABILITIES|HF_HOME|HF_HUB_CACHE|HF_TOKEN|HF_HUB_OFFLINE|HF_HUB_DISABLE_XET|OMP_NUM_THREADS|POD_NAME) ;;
      CERT_MODE|CERT_NATIVE_ROOT|CERT_MANIFEST|CERT_MANIFEST_SHA|CERT_LANE|CERT_SHA|CERT_CANDIDATE|CERT_BASELINE|CERT_HF_HUB_CACHE|CERT_NATIVE_OCI_LAYOUT|CERT_NATIVE_CONTROLLER_RECEIPTS|CERT_NATIVE_BOOTSTRAP|CERT_NATIVE_BOOTSTRAP_SHA256) ;;
      CERT_INPUT_MANIFEST|CERT_CASE_ID|CERT_PHASE_ROOT|CERT_ATTEMPT|SERVE_OUT|CARGO_NET_OFFLINE|RUSTUP_HOME) ;;
      *) export -n "${name?}" ;;
    esac
  done < <(compgen -e)
  # Bash exports functions separately from variables.
  while IFS= read -r name; do export -nf "${name?}"; done < <(compgen -A function)
  export PATH=/usr/local/cuda/bin:/usr/local/bin:/usr/bin:/bin LANG=C.UTF-8
  if [[ -n ${CERT_INPUT_MANIFEST:-} ]]; then
    expected=$(/usr/bin/jq -er 'if has("native_oci_reference") then .native_oci_reference.bootstrap_sha256
      | select(type == "string" and test("^[a-f0-9]{64}$")) else "none" end' "$CERT_INPUT_MANIFEST") || return 1
    if [[ $expected != none ]]; then
      oci=true
      [[ $expected == "${CERT_NATIVE_BOOTSTRAP_SHA256:-}" ]] || {
        echo 'frozen native OCI case requires the controller bootstrap descriptor SHA-256' >&2; return 1; }
    fi
  fi
  if [[ -n ${CERT_NATIVE_BOOTSTRAP:-} || -n ${CERT_NATIVE_BOOTSTRAP_SHA256:-} ]]; then
    [[ -n ${CERT_NATIVE_BOOTSTRAP:-} && -n ${CERT_NATIVE_BOOTSTRAP_SHA256:-} ]] || {
      echo 'native OCI requires the controller bootstrap descriptor and SHA-256' >&2; return 1; }
    exec /bin/bash -p "${BASH_SOURCE[0]%/*}/native_bootstrap.sh" --run \
      "$CERT_NATIVE_BOOTSTRAP" "$CERT_NATIVE_BOOTSTRAP_SHA256" "$@"
  fi
  # Without a controller declaration, classify the lane before any Python starts.
  if [[ -n ${CERT_MANIFEST:-} && -n ${CERT_LANE:-} ]]; then
    oci=$(/usr/bin/jq -er --arg lane "$CERT_LANE" '.lanes[$lane].native | has("oci_reference") | tostring' "$CERT_MANIFEST") || return 1
  fi
  # Standalone xtask passes the engine config at start and the state directory at teardown.
  if [[ ${1##*/} == native_server.py ]]; then
    local previous=''
    for option in "$@"; do
      [[ $option != -- ]] || break
      case $previous in --config) config=$option ;; --state-dir) state=$option ;; esac
      case $option in --config=*) config=${option#*=} ;; --state-dir=*) state=${option#*=} ;; esac
      previous=$option
    done
    if [[ -n $config ]]; then
      local configured
      configured=$(/usr/bin/jq -er 'has("oci_reference") | tostring' "$config") || return 1
      if [[ $configured == true ]]; then oci=true; fi
    elif [[ -n $state && -f $state/native-ownership.json ]]; then
      local owned
      owned=$(/usr/bin/jq -er 'has("oci_reference_sha256") | tostring' "$state/native-ownership.json") || return 1
      if [[ $owned == true ]]; then oci=true; fi
    fi
  fi
  if [[ $oci == true ]]; then
    echo 'native OCI requires the controller bootstrap descriptor and SHA-256' >&2
    return 1
  fi
  exec /usr/bin/python3 -I -S "$@"
)

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  set -euo pipefail
  cert_native_python "$@"
fi
