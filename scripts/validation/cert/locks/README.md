<!-- Copyright (c) 2026 Metrum AI, Inc. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# Native engine locks

The vLLM 0.30.0 and 0.35.0 locks target CPython 3.12.12 on Linux x86_64. The resolver accepts wheels for `manylinux_2_35` and uses the official PyPI index. Every requirement has an exact version and SHA-256 hashes. The installer accepts binary wheels only. The managed Python pin identifies the interpreter ELF from uv's CPython distribution. Both generation and installation were exercised with uv 0.13.10.

Native serving requires glibc 2.36 or newer and working libc `pidfd_open` and `pidfd_send_signal` operations. Before installing the managed environment, startup checks these operations with a C compiler (`cc`) and libc development headers. Use Docker mode on Ubuntu 22.04.

FlashInfer compiles sampling kernels when vLLM warms up. The resolver requests the `nvcc` and `cccl` extras from NVIDIA's CUDA toolkit for the CUDA release used by Torch. The resolver also constrains the JIT linker, `nvidia-nvjitlink`, to the same CUDA major and minor release as the compiler, device libraries and runtime headers. In the 0.30.0 lock, the standalone disassembler, `nvidia-cuda-nvdisasm`, is pinned at 13.5.76: CUTLASS DSL 4.7.1 requires a disassembler in the range `>=13.3,<14`. Its wheel supplies the `nvdisasm` executable independently of the compiler headers and link libraries. The offline lock test checks the disassembler pin separately. When changing CUDA versions, update this requirement and verify that the installed compiler can build the FlashInfer sampling kernels for the target GPU architecture.

To generate the vLLM lock for a release, run this command from the repository root on Linux x86_64. Replace the version with the desired release.

```bash
bash scripts/validation/cert/locks/regenerate.sh 0.35.0
```

The script acquires a private managed CPython, checks its SHA-256, resolves binary dependencies with `uv pip compile --generate-hashes`, and prints the resulting lock digest. Review the complete dependency and hash diff before committing the lock. Re-resolving later can select newer dependency versions allowed by the engine. Use the committed lock to reproduce an existing run.

Native configuration pins the lock by filename and SHA-256. The builder authenticates the supplied bytes against the committed copy, creates a fresh environment, installs with `--require-hashes`, and checks the installed distribution names and versions against the lock. Changing the managed interpreter requires reviewed executable and installation-tree pins. The native tools pin file also identifies the required uv binary. A source-only dependency fails binary-only resolution.

The vLLM 0.30.0 wheel set has three conflicting upstream RECORD entries. Two shared libraries in PyNvVideoCodec 2.0.4 have stale hashes and sizes in the published wheel metadata. The installer substitutes the SHA-256 and size of the corresponding files from the hash-locked wheel. FlashInfer and torch-c-dlpack-ext also ship different files named `build_backend.py`. The installer checks the installed copy against both known wheel entries and retains its matching owner. It performs these corrections only during a fresh installation. Every subsequent inspection verifies the installed RECORD hashes and rejects unowned files.

The 0.35.0 lock contains FlashInfer 0.7.6.post1 and torch-c-dlpack-ext 0.1.5. Both publish `build_backend.py`. The fresh installer checks the installed bytes against the SHA-256 and size recorded for each of these wheels and retains the matching owner. The normal inventory check still rejects unrecognized bytes or changed files.
