# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Pin and verify the approved previous Linux release baseline, offline."""
import hashlib
import platform
import tarfile
from pathlib import Path

from manifest_tool import sha256_file

RELEASE_TAG = 'v1.8.3'
RELEASE = {
    'x86_64': ('98667a48845be1766806efc5096419a7b37e0d50c78dd0ef6967dac4840f5ac7',
               '00450af48508fabd77073aac6af2ca17bcf6bfc11da63b7e6b7779a19e916ed7'),
    'aarch64': ('05b2e515352fe4b736db63d5d1f6da87e2ac6f377be4cd0ee30258cccb48bfac',
                'bb038d4463b804538fe8cc43ec3d004ed20c68e28e176b9eb910325b688ee757'),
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
