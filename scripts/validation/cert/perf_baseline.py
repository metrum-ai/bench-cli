# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Pin and verify the approved previous Linux release baseline, offline."""
import hashlib
import platform
import tarfile
from pathlib import Path

from manifest_tool import sha256_file

RELEASE_TAG = 'v1.8.1'
RELEASE = {
    'x86_64': ('45da4902ea9a15f1c87b714772de7f89dd048296445e5df22828733e34f90499',
               '488773017b3d785e604fb684170d52ad7e8cc8b654dfb86923fe9f91030fb0ca'),
    'aarch64': ('11e3882ee921e0e30c5d73c3f26ce575fbbc0a0e7182cdb413fb8d79273c7b4f',
                'dd401aab6cc9fdba5f7f66c6997aab88e8e67cb0506529545207f9e5802cea34'),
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
