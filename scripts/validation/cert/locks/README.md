<!-- Copyright (c) 2026 Metrum AI, Inc. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Native engine locks

The vLLM 0.30.0 lock targets CPython 3.12.12 on Linux x86_64 with glibc 2.35 or newer. It resolves exclusively against the official PyPI index. Every requirement has an exact version and SHA-256 hashes. The installer accepts binary wheels only. The managed Python pin identifies the interpreter ELF from uv's CPython distribution. Both generation and installation were exercised with uv 0.13.10.

FlashInfer compiles sampling kernels when vLLM warms up. The resolver requests the `nvcc` and `cccl` extras from NVIDIA's CUDA toolkit for the CUDA release used by Torch. This keeps the compiler, device libraries and headers on the same release. When changing CUDA versions, update this requirement and verify that the installed compiler can build the FlashInfer sampling kernels for the target GPU architecture.

To generate the vLLM lock for a release, run this command from the repository root on Linux x86_64. Replace the version with the desired release.

```bash
bash scripts/validation/cert/locks/regenerate.sh 0.30.0
```

The script acquires a private managed CPython, checks its SHA-256, resolves binary dependencies with `uv pip compile --generate-hashes`, and prints the resulting lock digest. Review the complete dependency and hash diff before committing the lock. Re-resolving later can select newer dependency versions allowed by the engine. Use the committed lock to reproduce an existing run.

Native configuration pins the lock by filename and SHA-256. The builder authenticates the supplied bytes against the committed copy, creates a fresh environment, installs with `--require-hashes`, and checks the installed distribution names and versions against the lock. Changing the managed interpreter requires a matching reviewed ELF pin and updates to the bootstrap and builder. A source-only dependency fails binary-only resolution.
