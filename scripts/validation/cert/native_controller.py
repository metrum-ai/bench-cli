# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Bind native OCI verification to evidence collected on the controller."""
import hashlib
import json
import os
import re
import tempfile
from pathlib import Path

import native_oci_reference as oci


def verify(case, frozen_path, config=None, *, candidate_sha=None):
    directory = os.environ.get('CERT_NATIVE_CONTROLLER_RECEIPTS')
    if not directory:
        raise ValueError('native OCI verification requires independent controller receipts')
    if not re.fullmatch(r'BC-[A-Z]+-[0-9]{3}', case):
        raise ValueError('invalid case ID')
    receipt_path = Path(directory) / (case + '.json')
    launch_bytes = receipt_path.read_bytes()
    frozen_bytes = Path(frozen_path).read_bytes()
    launch = json.loads(launch_bytes)
    frozen = json.loads(frozen_bytes)
    binding = frozen.get('native_oci_reference', {})
    # Authenticate the guest's freeze before consulting anything it says.
    if (not re.fullmatch(r'[a-f0-9]{64}', binding.get('sha256', ''))
            or launch.get('freeze_sha256') != hashlib.sha256(frozen_bytes).hexdigest()):
        raise ValueError('controller image or frozen native OCI reference mismatch')
    if config is None:
        # This content-addressed copy was checked on the controller at allocation.
        path = Path(directory) / (binding['sha256'] + '.reference.json')
        if path.is_symlink():
            raise ValueError('independent native OCI reference must be a regular file')
        data = path.read_bytes()
        if hashlib.sha256(data).hexdigest() != binding['sha256']:
            raise ValueError('independent native OCI reference hash mismatch')
        ref = json.loads(data)
        oci.check_packages(ref)
        binding = {k: ref[k] for k in ('image', 'engine', 'platform')} | {
            'sha256': binding['sha256'], 'bootstrap_sha256': hashlib.sha256(oci.bootstrap_descriptor(ref)).hexdigest()}
    else:
        identity = config['native']
        ref = oci.trusted(config['image'], identity)
        _, binding = oci.binding(config['image'], identity)
    if (case not in frozen['cases'] or frozen.get('native_oci_reference') != binding
            or (candidate_sha is not None and frozen.get('candidate_sha') != candidate_sha)
            or launch.get('case') != case or not launch.get('allocation_id')
            or launch.get('observed_image') != binding['image']):
        raise ValueError('controller image or frozen native OCI reference mismatch')
    return ref, {'native_controller': hashlib.sha256(launch_bytes).hexdigest(), 'native_freeze': launch['freeze_sha256'],
                 'native_oci_reference': binding['sha256']}


def record_launch(case, frozen_path, report, allocation_field, image_field, directory, reference=None):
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
    if reference is None:
        lane_pin = frozen['lane_manifest']
        lane_bytes = Path(lane_pin['path']).read_bytes()
        if hashlib.sha256(lane_bytes).hexdigest() != lane_pin['sha256']:
            raise ValueError('controller lane manifest differs from original freeze')
        lane = json.loads(lane_bytes)['lanes'][frozen['lane']]
        reference = Path(lane['native']['oci_reference']['path'])
    data = reference.read_bytes()
    binding = frozen['native_oci_reference']
    ref = json.loads(data)
    pin = {'path': str(reference), 'sha256': hashlib.sha256(data).hexdigest()}
    config = {'engine': ref['engine'], 'version': ref['distributions'][ref['engine']]['version'],
              'source_revision': ref['source_revision'], 'oci_reference': pin}
    if oci.freeze_binding(observed, config, os.environ.get('CERT_NATIVE_OCI_LAYOUT')) != binding:
        raise ValueError('controller reference differs from original freeze')
    # The controller supplies both digests independently of the guest. Multiple
    # cases may share these files. Readers must always observe complete bytes.
    sidecars = ((pin['sha256'] + '.reference.json', data),
                (binding['bootstrap_sha256'] + '.bootstrap', oci.bootstrap_descriptor(ref)))
    for name, payload in sidecars:
        sidecar = directory / name
        with tempfile.NamedTemporaryFile(dir=directory) as temporary:
            temporary.write(payload)
            temporary.flush()
            try:
                os.link(temporary.name, sidecar)
            except FileExistsError:
                if sidecar.is_symlink() or sidecar.read_bytes() != payload:
                    raise ValueError('independent native OCI sidecar changed')
    receipt = {'case': case, 'allocation_id': allocation, 'observed_image': observed,
               'freeze_sha256': hashlib.sha256(frozen_bytes).hexdigest()}
    with (directory / (case + '.json')).open('x', encoding='utf-8') as stream:
        json.dump(receipt, stream, sort_keys=True)
        stream.write('\n')


def check_result(root, record, *, required=False):
    """Revalidate all inference generations using the comparison host's inputs."""
    from result_writer import with_native_receipts

    case = record.get('ID', '')
    versions = record.get('versions', {})
    servers = versions.get('native_servers', {}) if isinstance(versions, dict) else {}
    if not isinstance(servers, dict) or not all(isinstance(v, dict) for v in servers.values()):
        raise ValueError('invalid native server inventory')
    inputs = record.get('input_hashes', {})
    directory = os.environ.get('CERT_NATIVE_CONTROLLER_RECEIPTS')
    if not re.fullmatch(r'BC-[A-Z]+-[0-9]{3}', case):
        raise ValueError('invalid case ID')
    receipt = Path(directory) / (case + '.json') if directory else None
    freeze_key = 'evidence/native-freeze.json'
    paths = record.get('evidence_paths', [])
    required = (required or (receipt is not None and receipt.exists()) or freeze_key in paths
                or (root / freeze_key).is_file()
                or any(k in inputs for k in ('native_controller', 'native_freeze', 'native_oci_reference'))
                or any('reference_sha256' in v or v.get('verification_method') == 'oci_engine_files'
                       for v in servers.values()))
    if not required:
        return
    if (receipt is None or not receipt.is_file() or receipt.is_symlink()
            or receipt.resolve().is_relative_to(root.resolve())):
        raise ValueError('independent controller receipt is required for native OCI comparison')
    freeze = root / freeze_key
    if freeze_key not in paths or freeze.resolve() != root.resolve() / freeze_key:
        raise ValueError('retained native OCI freeze is missing or unsafe')
    ref, hashes = verify(case, freeze, candidate_sha=record['candidate_sha'])
    if (any(inputs.get(k) != v for k, v in hashes.items())
            or record.get('output_hashes', {}).get(freeze_key) != hashes['native_freeze']):
        raise ValueError('native controller or frozen input hashes differ')
    checked = with_native_receipts(root, record)
    if checked['versions'] != versions or set(checked['evidence_paths']) != set(paths):
        raise ValueError('native server evidence differs from verified receipts')
    declared = {f'{name}-native-{kind}.json' for name in servers for kind in ('provenance', 'cleanup')}
    retained = {p.name for kind in ('provenance', 'cleanup') for p in (root / 'evidence').glob(f'*-native-{kind}.json')}
    if declared != retained:
        raise ValueError('native generation inventory differs from retained evidence')
    for name, source in servers.items():
        if name.startswith('exporter-'):
            if set(source) != {'binary_sha256'} or not re.fullmatch(r'[a-f0-9]{64}', source['binary_sha256']):
                raise ValueError('native exporter evidence is not a binary measurement')
            continue
        if (source.get('reference_sha256') != hashes['native_oci_reference'] or source.get('engine') != ref['engine']
                or source.get('version') != ref['distributions'][ref['engine']]['version']
                or source.get('source_revision') != ref['source_revision']):
            raise ValueError(f'{name} engine identity differs from the frozen reference')
        oci.check_receipt(ref, source)
        cleanup = json.loads((root / 'evidence' / (name + '-native-cleanup.json')).read_bytes())
        oci.check_receipt(ref, cleanup.get('stop_measurement', {}))


if __name__ == '__main__':
    import argparse
    import sys
    parser = argparse.ArgumentParser(description='Record an authenticated instance report supplied on standard input.')
    parser.add_argument('--reference', type=Path, help='controller-side frozen reference; defaults to the original pinned lane manifest')
    parser.add_argument('--case', required=True)
    parser.add_argument('--freeze', required=True, type=Path)
    parser.add_argument('--allocation-field', required=True)
    parser.add_argument('--image-field', required=True)
    parser.add_argument('--directory', required=True, type=Path)
    args = parser.parse_args()
    record_launch(args.case, args.freeze, json.load(sys.stdin), args.allocation_field, args.image_field, args.directory, args.reference)
