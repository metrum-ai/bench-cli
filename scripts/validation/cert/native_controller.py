# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Bind native OCI verification to evidence collected on the controller."""
import hashlib
import json
import os
from pathlib import Path

import native_oci_reference as oci


def verify(case, frozen_path, config):
    directory = os.environ.get('CERT_NATIVE_CONTROLLER_RECEIPTS')
    if not directory:
        raise ValueError('native OCI verification requires independent controller receipts')
    receipt_path = Path(directory) / (case + '.json')
    launch_bytes = receipt_path.read_bytes()
    frozen_bytes = Path(frozen_path).read_bytes()
    launch = json.loads(launch_bytes)
    frozen = json.loads(frozen_bytes)
    identity = config['native']
    ref = oci.trusted(config['image'], identity)
    _, binding = oci.binding(config['image'], identity)
    if (case not in frozen['cases'] or frozen.get('native_oci_reference') != binding
            or launch.get('case') != case or not launch.get('allocation_id')
            or launch.get('observed_image') != config['image']
            or launch.get('freeze_sha256') != hashlib.sha256(frozen_bytes).hexdigest()):
        raise ValueError('controller image or frozen native OCI reference mismatch')
    return ref, {'native_controller': hashlib.sha256(launch_bytes).hexdigest(), 'native_freeze': launch['freeze_sha256'],
                 'native_oci_reference': binding['sha256']}


def record_launch(case, frozen_path, report, allocation_field, image_field, directory):
    import re
    if not re.fullmatch(r'BC-[A-Z]+-[0-9]{3}', case):
        raise ValueError('invalid case ID')
    allocation = report[allocation_field]
    observed = report[image_field]
    if (type(allocation) not in (int, str) or not str(allocation).strip()
            or not isinstance(observed, str) or not re.fullmatch(r'[^\s@]+@sha256:[0-9a-f]{64}', observed)):
        raise ValueError('provider report requires an allocation and immutable image')
    frozen_bytes = frozen_path.read_bytes()
    frozen = json.loads(frozen_bytes)
    if case not in frozen['cases'] or observed != frozen['native_oci_reference']['image']:
        raise ValueError('provider image or case differs from the frozen manifest')
    receipt = {'case': case, 'allocation_id': allocation, 'observed_image': observed,
               'freeze_sha256': hashlib.sha256(frozen_bytes).hexdigest()}
    with (directory / (case + '.json')).open('x', encoding='utf-8') as stream:
        json.dump(receipt, stream, sort_keys=True)
        stream.write('\n')


if __name__ == '__main__':
    import argparse
    import sys
    parser = argparse.ArgumentParser(description='Record an authenticated instance report supplied on standard input.')
    parser.add_argument('--case', required=True)
    parser.add_argument('--freeze', required=True, type=Path)
    parser.add_argument('--allocation-field', required=True)
    parser.add_argument('--image-field', required=True)
    parser.add_argument('--directory', required=True, type=Path)
    args = parser.parse_args()
    record_launch(args.case, args.freeze, json.load(sys.stdin), args.allocation_field, args.image_field, args.directory)
