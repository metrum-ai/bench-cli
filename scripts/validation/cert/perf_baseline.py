# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Pin and verify the approved previous Linux release baseline, offline."""
import hashlib
import platform
import tarfile
from pathlib import Path

from manifest_tool import sha256_file

RELEASE_TAG = 'v1.8.2'
RELEASE = {
    'x86_64': ('63acc5420a55d693a3287daf5eaaf79142a52b6931f8fef1ac4c5379ab3de19d',
               '896377144cb74df133d30584270654089a5b3ba046871053b8baabaea85147ea'),
    'aarch64': ('deb1ecb3550c48e5f6947946e0d97062e2041b1e25b3d2d85a687f683f542474',
                'fdeec25af8814ff42ec5a3f4c6df9add9c7546126668077146e273bdf9a4f2f5'),
}


def verify(archive, binary):
    arch = platform.machine()
    if arch not in RELEASE:
        raise ValueError(f'no pinned {RELEASE_TAG} release for this CPU architecture')
    archive_hash, binary_hash = RELEASE[arch]
    if sha256_file(archive) != archive_hash or sha256_file(binary) != binary_hash:
        raise ValueError(f'{RELEASE_TAG} release archive or binary hash mismatch')
    member_name = f'metrum-ai-bench-cli-{RELEASE_TAG}-{arch}-unknown-linux-gnu/bin/metrum-ai-bench-cli-llm'
    with tarfile.open(Path(archive), 'r:gz') as tar:
        members = [member for member in tar.getmembers() if member.name == member_name]
        if len(members) != 1 or not members[0].isfile():
            raise ValueError('release archive lacks unique regular LLM binary')
        stream = tar.extractfile(members[0])
        if stream is None:
            raise ValueError('release binary is unreadable')
        digest = hashlib.sha256()
        with stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b''):
                digest.update(chunk)
        if digest.hexdigest() != binary_hash:
            raise ValueError('baseline binary is not the verified release asset member')
    return {'release': RELEASE_TAG, 'architecture': arch, 'asset_sha256': archive_hash, 'binary_sha256': binary_hash}
