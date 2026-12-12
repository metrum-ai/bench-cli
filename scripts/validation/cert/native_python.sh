# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
# Run a native lane controller with its frozen inputs and operational environment.
cert_native_python() (
  local name python
  while IFS= read -r name; do
    case "$name" in
      HOME|CUDA_VISIBLE_DEVICES|NVIDIA_VISIBLE_DEVICES|NVIDIA_DRIVER_CAPABILITIES|HF_HOME|HF_HUB_CACHE|HF_TOKEN|HF_HUB_OFFLINE|HF_HUB_DISABLE_XET|OMP_NUM_THREADS|POD_NAME) ;;
      CERT_MODE|CERT_NATIVE_ROOT|CERT_MANIFEST|CERT_MANIFEST_SHA|CERT_LANE|CERT_SHA|CERT_CANDIDATE|CERT_BASELINE|CERT_HF_HUB_CACHE|CERT_NATIVE_OCI_LAYOUT|CERT_NATIVE_CONTROLLER_RECEIPTS) ;;
      CERT_INPUT_MANIFEST|CERT_CASE_ID|CERT_PHASE_ROOT|CERT_ATTEMPT|SERVE_OUT|CARGO_NET_OFFLINE|RUSTUP_HOME) ;;
      *) export -n "$name" ;;
    esac
  done < <(compgen -e)
  # Bash exports functions separately from variables.
  while IFS= read -r name; do export -nf "$name"; done < <(compgen -A function)
  export PATH=/usr/local/cuda/bin:/usr/local/bin:/usr/bin:/bin LANG=C.UTF-8
  for python in /usr/local/bin/python3 /usr/bin/python3; do
    if [[ -x "$python" ]]; then exec "$python" -I -S "$@"; fi
  done
  echo 'native controller requires a system Python interpreter' >&2
  return 1
)
