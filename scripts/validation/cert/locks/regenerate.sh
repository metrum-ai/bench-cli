#!/usr/bin/env bash
# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
# Resolve official binary packages for the managed Linux certification interpreter.
set -euo pipefail
[[ $# == 1 && $1 =~ ^[0-9]+\.[0-9]+\.[0-9]+([a-zA-Z0-9.]+)?$ ]] || {
    echo 'usage: regenerate.sh VLLM_VERSION' >&2
    exit 2
}
version=$1
locks=$(cd -- "$(dirname -- "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
uv=$(type -P uv)
/bin/bash -p "$locks/../native_integrity.sh" uv "$uv"
run_uv() {
    env -i HOME="$work" LANG=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin \
        UV_CACHE_DIR="$work/cache" UV_PYTHON_INSTALL_DIR="$work/python" \
        "$uv" --no-config "$@"
}
run_uv python install 3.12.12 --no-bin
(cd "$work/python" && sha256sum --check "$locks/cpython-3.12.12-linux-x86_64.sha256")
interpreter="$work/python/cpython-3.12.12-linux-x86_64-gnu/bin/python3.12"
# Resolve the compiler, headers and device libraries from one CUDA toolkit
# release. FlashInfer compiles its sampling kernel during server warm-up.
printf '%s\n' "vllm==$version" 'cuda-toolkit[nvcc,cccl]==13.0.3' 'nvidia-nvjitlink==13.0.*' > "$work/requirements.in"
run_uv pip compile "$work/requirements.in" --python "$interpreter" \
    --python-platform x86_64-manylinux_2_35 --only-binary=:all: \
    --default-index https://pypi.org/simple --generate-hashes --no-header --no-annotate \
    --output-file "$work/compiled.txt" >/dev/null
{
    echo '# Copyright (c) 2026 Metrum AI, Inc.'
    echo '# SPDX-License-Identifier: Apache-2.0'
    cat "$work/compiled.txt"
} > "$work/result.txt"
destination="$locks/vllm-$version-cp312-linux-x86_64.txt"
cp -- "$work/result.txt" "$destination"
sha256sum "$destination"
