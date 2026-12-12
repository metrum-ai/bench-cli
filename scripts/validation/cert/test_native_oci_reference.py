# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Verify the complete reference chain and reject changed installation bytes."""
import argparse
import base64
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import subprocess
import shutil
import sysconfig
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import native_oci_reference as oci
import native_server


def digest(data):
    return hashlib.sha256(data).hexdigest()


class OciFixture:
    def __init__(self, root, engine_source=None):
        self.root = root
        self.layout = self.root / 'layout'
        self.blobs = self.layout / 'blobs/sha256'
        self.blobs.mkdir(parents=True)
        self.site = self.root / f'lib/python{sys.version_info.major}.{sys.version_info.minor}/site-packages'
        self.package = self.site / 'vllm'
        self.info = self.site / 'vllm-1.0.dist-info'
        self.init = self.package / '__init__.py'
        self.torch_kernel = self.site / 'torch' / 'lib' / 'kernel.so'
        files = []
        for name, version in (('vllm', '1.0'), ('torch', '2.10.0+cu130'), ('dep', '1.1')):
            info = self.site / f'{name}-{version}.dist-info'
            package = self.site / name
            info.mkdir(parents=True)
            package.mkdir()
            init = package / '__init__.py'
            init.write_bytes(b'"""Fixture distribution."""\n')
            metadata = info / 'METADATA'
            metadata.write_text(f'Name: {name}\nVersion: {version}\n')
            contents = [init, metadata]
            if name == 'vllm':
                cli = self.root / 'bin' / 'vllm'
                cli.parent.mkdir()
                cli.write_text('# Fixture console script\n')
                init.write_text(engine_source or 'import json, os, sys\n'
                                'def main():\n'
                                '    print(json.dumps([sys.flags.no_site, sys.flags.isolated, '
                                '"LD_PRELOAD" in os.environ, "PYTHONPATH" in os.environ]))\n')
                entrypoints = info / 'entry_points.txt'
                entrypoints.write_text('[console_scripts]\nvllm = vllm:main\n'
                                       '[vllm.general_plugins]\nexample = vllm:main\n')
                contents.extend([cli, entrypoints])
            if name == 'dep':
                init.write_text('import sys, os\ndef worker(pipe):\n'
                                '    pipe.send([sys.flags.isolated, sys.flags.no_site, os.readlink("/proc/self/exe"), sys.path])\n')
            if name == 'torch':
                self.torch_kernel.parent.mkdir()
                self.torch_kernel.write_bytes(b'fixture torch library')
                contents.append(self.torch_kernel)
            record = info / 'RECORD'
            rows = []
            for path in contents:
                data = path.read_bytes()
                hash_text = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).decode().rstrip('=')
                rows.append(f'{os.path.relpath(path, self.site)},sha256={hash_text},{len(data)}')
            rows.append(f'{record.relative_to(self.site)},,')
            record.write_text('\n'.join(rows) + '\n')
            files.extend([*contents, record])
        # A small real interpreter installation keeps the host stdlib and any
        # ambient site packages outside the system under test.
        self.interpreter = self.root / 'bin' / Path(sys.executable).resolve().name
        if self.interpreter.name == 'python3':
            self.interpreter = self.interpreter.with_name('python3.fixture')
        shutil.copy2(Path(sys.executable).resolve(), self.interpreter)
        alias = self.root / 'bin/python3'
        alias.symlink_to(self.interpreter.name)
        files.extend([self.interpreter, alias])
        library = Path(sysconfig.get_path('stdlib'))
        modules = []
        # Modules move between single files and packages across Python releases.
        # Keep the interpreter's own library layout while isolating third-party code.
        excluded = {'site-packages', 'dist-packages', 'test', 'tests', '__pycache__', 'lib-dynload'}
        for directory, subdirs, names in os.walk(library):
            subdirs[:] = [name for name in subdirs if name not in excluded]
            modules.extend(Path(directory) / name for name in names
                           if name.endswith('.py') and name not in {'sitecustomize.py', 'usercustomize.py'})
        modules.extend(Path(sysconfig.get_config_var('DESTSHARED')).glob('*.so'))
        for source in modules:
            target = self.site.parent / source.relative_to(library)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, target)
            files.append(target)
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode='w') as tar:
            for path in files:
                tar.add(path, arcname=str(path).lstrip('/'))
        self.layer = self.store(archive.getvalue())
        self.arch = {'x86_64': 'amd64', 'aarch64': 'arm64'}[platform.machine()]
        self.platform = 'linux/' + self.arch
        self.rev = 'a' * 40
        config = self.store(oci.encoded({'architecture': self.arch, 'os': 'linux',
                                        'config': {'Labels': {'org.opencontainers.image.revision': self.rev}}}))
        self.manifest = self.store(oci.encoded({'config': {'digest': config}, 'layers': [{'digest': self.layer}]}))
        index = self.store(oci.encoded({'manifests': [{'digest': self.manifest,
                                                       'platform': {'os': 'linux', 'architecture': self.arch}}]}))
        self.image = 'fixture/engine@' + index
        self.reference = oci.freeze_reference(self.layout, self.image, self.platform, 'vllm', self.layer)
        self.ref_path = self.root / 'reference.json'
        self.ref_path.write_bytes(oci.encoded(self.reference))
        self.config = {'engine': 'vllm', 'version': '1.0', 'source_revision': self.rev,
                       'oci_reference': {'path': str(self.ref_path), 'sha256': oci.hashed(self.ref_path)}}

    def store(self, data):
        sha = digest(data)
        (self.blobs / sha).write_bytes(data)
        return 'sha256:' + sha


class NativeOciTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.fixture = OciFixture(Path(temporary.name))

    def test_file_proof_and_rejected_changes(self):
        with patch.object(sys, 'path', [str(self.fixture.site), *sys.path]):
            evidence = oci.verify_files(self.fixture.reference)
            self.assertEqual(evidence['verified_files'], 9)
            world = evidence['verified_python_environment']
            self.assertIn(['dep', '1.1'], world['distributions'].values())
            self.assertEqual([ep[1:] for ep in world['vllm_plugins']], [['vllm.general_plugins', 'example', 'vllm:main']])
            versions = {name: item['version'] for name, item in evidence['verified_distributions'].items()}
            self.assertEqual(versions, {'vllm': '1.0', 'torch': '2.10.0+cu130'})
            torch = evidence['verified_distributions']['torch']
            self.assertEqual(torch['verified_files'], 4)
            self.assertEqual(torch['files_sha256'], self.fixture.reference['distributions']['torch']['files_sha256'])
            self.assertEqual(evidence['reference_image'], self.fixture.image)
            self.assertNotIn('runtime_image_digest', evidence)
            extra = self.fixture.package / 'plugin.py'
            extra.touch()
            with self.assertRaisesRegex(ValueError, 'installed Python environment'):
                oci.verify_files(self.fixture.reference)
            extra.unlink()
            self.fixture.init.write_text('altered')
            with self.assertRaisesRegex(ValueError, 'installed Python environment'):
                oci.verify_files(self.fixture.reference)
            (self.fixture.info / 'RECORD').write_text('vllm-1.0.dist-info/RECORD,,\n')
            with self.assertRaisesRegex(ValueError, 'installed Python environment'):
                oci.verify_files(self.fixture.reference)

    def test_missing_torch_record_coverage_fails_before_file_checks(self):
        ref = json.loads(self.fixture.ref_path.read_bytes())
        del ref['distributions']['torch']
        for schema in (1, 2, 3, 4):
            ref['schema_version'] = schema
            self.fixture.ref_path.write_bytes(oci.encoded(ref))
            self.fixture.config['oci_reference']['sha256'] = oci.hashed(self.fixture.ref_path)
            with self.assertRaisesRegex(ValueError, 'must cover the engine and torch'):
                oci.freeze_binding(self.fixture.image, self.fixture.config, self.fixture.layout)
            with self.assertRaisesRegex(ValueError, 'must cover the engine and torch'):
                oci.verify_files(ref)

    def test_receipt_requires_frozen_torch(self):
        with patch.object(sys, 'path', [str(self.fixture.site), *sys.path]):
            proof = oci.verify_files(self.fixture.reference)
        proof['reference_sha256'] = self.fixture.config['oci_reference']['sha256']
        oci.check_receipt(self.fixture.reference, proof)
        packages = proof['verified_distributions']
        del packages['torch']
        with self.assertRaisesRegex(ValueError, 'differs from the frozen reference'):
            oci.check_receipt(self.fixture.reference, proof)
        packages['torch'] = dict(packages['vllm'])
        with self.assertRaisesRegex(ValueError, 'differs from the frozen reference'):
            oci.check_receipt(self.fixture.reference, proof)

    def test_changed_and_missing_torch_library_fail(self):
        with patch.object(sys, 'path', [str(self.fixture.site), *sys.path]):
            self.fixture.torch_kernel.write_bytes(b'replaced library')
            with self.assertRaisesRegex(ValueError, 'installed Python environment'):
                oci.verify_files(self.fixture.reference)
            self.fixture.torch_kernel.unlink()
            with self.assertRaisesRegex(ValueError, 'installed Python environment'):
                oci.verify_files(self.fixture.reference)

    def test_shadowing_engine_import_fails_with_valid_record(self):
        shadow = self.fixture.root / 'shadow'
        (shadow / 'vllm').mkdir(parents=True)
        (shadow / 'vllm/__init__.py').touch()
        with patch.object(sys, 'path', [str(shadow), str(self.fixture.site), *sys.path]):
            with self.assertRaisesRegex(ValueError, 'import path mismatch'):
                oci.verify_files(self.fixture.reference)

    def test_forged_reference_rejected_even_if_operator_repins_it(self):
        identity = oci.freeze_binding(self.fixture.image, self.fixture.config, self.fixture.layout)
        self.assertEqual(identity['sha256'], oci.hashed(self.fixture.ref_path))
        forged = json.loads(self.fixture.ref_path.read_bytes())
        forged['distributions']['vllm']['files_sha256'] = '0' * 64
        self.fixture.ref_path.write_bytes(oci.encoded(forged))
        with self.assertRaisesRegex(ValueError, 'reference hash mismatch'):
            oci.trusted(self.fixture.image, self.fixture.config)
        self.fixture.config['oci_reference']['sha256'] = oci.hashed(self.fixture.ref_path)
        with patch.dict(os.environ, {}, clear=True):
            with self.assertRaisesRegex(ValueError, 'requires a verified OCI layout'):
                oci.trusted(self.fixture.image, self.fixture.config)
        # Re-pin both manifests as well as the modified reference. The independent
        # OCI digest still commits to the original file bytes.
        _, forged_pin = oci.binding(self.fixture.image, self.fixture.config)
        lane = self.fixture.root / 'lane.json'
        lane.write_text(json.dumps({'lanes': {'P1': {'native': self.fixture.config}}}))
        execution = self.fixture.root / 'execution.json'
        execution.write_text(json.dumps({'native_oci_reference': forged_pin,
                                         'lane_manifest': {'path': str(lane), 'sha256': oci.hashed(lane)}}))
        with patch.dict(os.environ, {'CERT_INPUT_MANIFEST': str(execution), 'CERT_MANIFEST': str(lane)}, clear=True):
            with self.assertRaisesRegex(ValueError, 'requires a verified OCI layout'):
                oci.trusted(self.fixture.image, self.fixture.config)
            with self.assertRaisesRegex(ValueError, 'differs from verified OCI'):
                oci.trusted(self.fixture.image, self.fixture.config, self.fixture.layout)
        with self.assertRaisesRegex(ValueError, 'differs from verified OCI'):
            oci.freeze_binding(self.fixture.image, self.fixture.config, self.fixture.layout)

    def test_controller_digest_and_freeze_are_independent_inputs(self):
        import native_controller
        case = 'BC-PERF-001'
        binding = oci.freeze_binding(self.fixture.image, self.fixture.config, self.fixture.layout)
        case_path = self.fixture.root / 'frozen.json'
        case_path.write_text(json.dumps({'cases': {case: {}}, 'native_oci_reference': binding}))
        receipt_path = self.fixture.root / (case + '.json')
        receipt = {'case': case, 'allocation_id': 'fixture-1', 'observed_image': self.fixture.image,
                   'freeze_sha256': oci.hashed(case_path)}
        config = {'native': self.fixture.config, 'image': self.fixture.image}
        with patch.dict(os.environ, {'CERT_NATIVE_CONTROLLER_RECEIPTS': str(self.fixture.root),
                                     'CERT_NATIVE_OCI_LAYOUT': str(self.fixture.layout)}):
            report = {'id': 'fixture-1', 'image': self.fixture.image, 'unrelated': 'discard'}
            native_controller.record_launch(case, case_path, report, 'id', 'image', self.fixture.root, self.fixture.ref_path)
            self.assertEqual(json.loads(receipt_path.read_bytes()), receipt)
            staged = self.fixture.root / (binding['bootstrap_sha256'] + '.bootstrap')
            self.assertEqual(staged.read_bytes(), oci.bootstrap_descriptor(self.fixture.reference))
            self.assertEqual(oci.hashed(staged), binding['bootstrap_sha256'])
            _, hashes = native_controller.verify(case, case_path, config)
            self.assertEqual(hashes['native_oci_reference'], binding['sha256'])
            receipt_path.write_text(json.dumps({**receipt, 'observed_image': 'another-image'}))
            with self.assertRaisesRegex(ValueError, 'controller image'):
                native_controller.verify(case, case_path, config)
            receipt_path.write_text(json.dumps(receipt))
            case_path.write_text(case_path.read_text() + '\n')
            with self.assertRaisesRegex(ValueError, 'controller image'):
                native_controller.verify(case, case_path, config)

    def test_execution_record_rejects_replaced_controller_or_freeze(self):
        import execution_evidence
        case, candidate = 'BC-PERF-001', '1' * 40
        frozen = self.fixture.root / 'freeze.json'
        binding = oci.freeze_binding(self.fixture.image, self.fixture.config, self.fixture.layout)
        lane = self.fixture.root / 'lane.json'
        lane.write_text(json.dumps({'lanes': {'P1': {'image': self.fixture.image, 'native': self.fixture.config}}}))
        frozen.write_text(json.dumps({'cases': {case: {}}, 'candidate_sha': candidate,
                                     'native_oci_reference': binding}))
        receipt = self.fixture.root / (case + '.json')
        launch = {'case': case, 'allocation_id': 'unit-test', 'observed_image': self.fixture.image,
                  'freeze_sha256': oci.hashed(frozen)}
        receipt.write_text(json.dumps(launch))
        output = self.fixture.root / 'output'
        output.mkdir()
        record = {'ID': case, 'candidate_sha': candidate, 'result': 'PASS', 'evidence_paths': [],
                  'start_utc': 'ignored', 'end_utc': 'ignored'}
        with patch.dict(os.environ, {'CERT_CASE_ID': case, 'CERT_LANE': 'P1', 'CERT_MANIFEST': str(lane),
                                     'CERT_INPUT_MANIFEST': str(frozen), 'CERT_NATIVE_OCI_LAYOUT': str(self.fixture.layout),
                                     'CERT_NATIVE_CONTROLLER_RECEIPTS': str(self.fixture.root)}, clear=True):
            result = execution_evidence.enrich(output, record)
            self.assertEqual(result['input_hashes']['native_freeze'], launch['freeze_sha256'])
            self.assertEqual(result['output_hashes']['evidence/native-freeze.json'], launch['freeze_sha256'])
            receipt.write_text(json.dumps({**launch, 'observed_image': 'unrelated/image'}))
            with self.assertRaisesRegex(ValueError, 'controller image'):
                execution_evidence.enrich(output, record)
            receipt.write_text(json.dumps(launch))
            frozen.write_text(frozen.read_text() + '\n')
            with self.assertRaisesRegex(ValueError, 'retained native freeze differs'):
                execution_evidence.enrich(output, record)

    def test_changed_oci_blob_rejected(self):
        (self.fixture.blobs / self.fixture.layer[7:]).write_bytes(b'corrupt image layer')
        with self.assertRaisesRegex(ValueError, 'OCI blob hash mismatch'):
            oci.freeze_binding(self.fixture.image, self.fixture.config, self.fixture.layout)

    def test_trusted_file_route_uses_isolated_source_and_keeps_digest_distinct(self):
        path = self.fixture.root / 'config.json'
        path.write_bytes(oci.encoded(self.fixture.config))
        args = argparse.Namespace(modality='llm', config=path, image=self.fixture.image, state_dir=self.fixture.root,
                                  model='model', revision=self.fixture.rev, flags=[], port=8000,
                                  oci_layout=self.fixture.layout, verify_runtime_image=False)
        with patch.dict(os.environ, {'LD_PRELOAD': '/nonexistent-test-library.so', 'PYTHONPATH': '/fixture-shadow',
                                     'VLLM_PLUGINS': 'unexpected', 'CERT_FAKE_HOST_VALUE': 'drop'}):
            command, observed = native_server.server_command(args)
            environment = native_server.server_environment()
            self.assertFalse({'LD_PRELOAD', 'PYTHONPATH', 'VLLM_PLUGINS', 'CERT_FAKE_HOST_VALUE'} & environment.keys())
            result = subprocess.run(command, env=environment, check=True, capture_output=True, text=True)
        self.assertEqual(json.loads(result.stdout), [1, 1, False, False])
        self.assertEqual(command[:2], ['/bin/bash', '-p'])
        self.assertIn('--run', command)
        self.assertEqual(observed['verification_method'], 'oci_engine_files')
        self.assertEqual(observed['reference_sha256'], self.fixture.config['oci_reference']['sha256'])
        self.assertNotIn('runtime_image_digest', observed)

    def test_stock_hooks_pass_and_modified_sitecustomize_fails(self):
        hook = self.fixture.site / 'stock.pth'
        hook.write_text('import sys; raise RuntimeError("startup hook executed")\n')
        custom = self.fixture.site / 'sitecustomize.py'
        custom.write_text('raise RuntimeError("sitecustomize executed")\n')
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode='w:gz') as tar:
            for item in (custom, hook):
                tar.add(item, arcname=str(item).lstrip('/'))
        overlay = self.fixture.store(archive.getvalue())
        manifest = json.loads((self.fixture.blobs / self.fixture.manifest[7:]).read_text())
        manifest['layers'].append({'digest': overlay})
        image = 'fixture/engine@' + self.fixture.store(oci.encoded(manifest))
        ref = oci.freeze_reference(self.fixture.layout, image, self.fixture.platform, 'vllm', self.fixture.layer)
        def verify():
            return subprocess.run([self.fixture.interpreter, '-I', '-S', '-B', oci.__file__, '--verify-installed'],
                                  input=json.dumps(ref), capture_output=True, text=True,
                                  env=native_server.server_environment())
        checked = verify()
        self.assertEqual(checked.returncode, 0, checked.stderr)
        proof = json.loads(checked.stdout)
        oci.check_receipt(ref, proof)
        for item in (custom, hook, self.fixture.info / 'entry_points.txt'):
            self.assertEqual(proof['allowed_hooks'][str(item)], oci.hashed(item))
        proof['allowed_hooks'].pop(str(custom))
        with self.assertRaisesRegex(ValueError, 'differs from the frozen reference'):
            oci.check_receipt(ref, proof)
        custom.write_text('# modified stock customization\n')
        changed = verify()
        self.assertNotEqual(changed.returncode, 0)
        self.assertIn('differs from frozen site-packages', changed.stderr)


    def verifier(self, flags=('-I', '-S'), extra_env=None):
        env = native_server.server_environment()
        env.update(extra_env or {})
        return subprocess.run([self.fixture.interpreter, *flags, '-B', oci.__file__, '--verify-installed'],
                              input=json.dumps(self.fixture.reference), capture_output=True, text=True, env=env)

    def test_verifier_requires_both_isolation_flags(self):
        baseline = self.verifier()
        self.assertEqual(baseline.returncode, 0, baseline.stderr)
        for flags in (('-I',), ('-S',)):
            with self.subTest(flags=flags):
                result = self.verifier(flags)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('verification requires python -I -S', result.stderr)

    def test_verifier_rejects_contaminated_environment(self):
        baseline = self.verifier()
        self.assertEqual(baseline.returncode, 0, baseline.stderr)
        result = self.verifier(extra_env={'PYTHONPATH': '/unused-test-path'})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('unexpected verifier process environment', result.stderr)

    def test_verifier_rejects_changed_initial_import_order(self):
        baseline = self.verifier()
        self.assertEqual(baseline.returncode, 0, baseline.stderr)
        code = ('import sys,runpy; sys.argv=sys.argv[1:]; '
                'sys.path.insert(0,sys.path.pop()); runpy.run_path(sys.argv[0],run_name="__main__")')
        result = subprocess.run([self.fixture.interpreter, '-I', '-S', '-B', '-c', code,
                                 oci.__file__, '--verify-installed'], input=json.dumps(self.fixture.reference),
                                capture_output=True, text=True, env=native_server.server_environment())
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('verifier base import path mismatch', result.stderr)

    def test_active_plugin_finder_checks_full_path(self):
        ref = self.fixture.reference
        world = oci.scan_environment(ref)
        with patch.object(sys, 'path', oci.runtime_paths(ref)):
            oci.check_discovered_plugins(ref, world)
            plugin = self.fixture.site.parent / 'added-1.0.dist-info'
            plugin.mkdir()
            (plugin / 'METADATA').write_text('Name: added\nVersion: 1.0\n')
            (plugin / 'entry_points.txt').write_text('[vllm.general_plugins]\nextra = fixture:unused\n')
            with self.assertRaisesRegex(ValueError, 'discovered vLLM entry points differ'):
                oci.check_discovered_plugins(ref, world)

    def test_interpreter_identity_and_system_preload(self):
        ref = self.fixture.reference
        binary = self.fixture.interpreter
        runtime = ref['python_runtime']
        self.assertEqual(oci.check_interpreter(ref), str(binary))
        with patch.dict(runtime, entrypoint=str(self.fixture.init)):
            with self.assertRaisesRegex(ValueError, 'resolved interpreter path mismatch'):
                oci.check_interpreter(ref)
        with binary.open('ab') as stream:
            stream.write(b'fixture change')
        with self.assertRaisesRegex(ValueError, 'interpreter SHA-256 mismatch'):
            oci.check_interpreter(ref)
        preload = self.fixture.root / 'ld.so.preload'
        oci.require_no_preload(preload)
        preload.touch()
        with self.assertRaisesRegex(ValueError, 'ld.so.preload'):
            oci.require_no_preload(preload)
        preload.unlink()
        preload.symlink_to('missing')
        with self.assertRaisesRegex(ValueError, 'ld.so.preload'):
            oci.require_no_preload(preload)

    def test_bootstrap_rejects_layout_content_and_zip_changes(self):
        ref = self.fixture.reference
        command = oci.bootstrap_command(ref, self.fixture.root, [])
        command[command.index('--run')] = '--check'
        def check():
            return subprocess.run(command, text=True, capture_output=True, env=native_server.server_environment())
        result = check()
        self.assertEqual(result.returncode, 0, result.stderr)
        for rel, message in [('extra.py', 'layout mismatch'), ('os.py', 'content mismatch')]:
            item = self.fixture.site.parent / rel
            old = item.read_bytes() if item.exists() else None
            item.write_bytes(b'# inert change\n')
            result = check()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(message, result.stderr)
            if old is None:
                item.unlink()
            else:
                item.write_bytes(old)
        Path(ref['python_runtime']['isolated_sys_path'][0]).touch()
        result = check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('unexpected standard-library zip', result.stderr)

    def test_compile_worker_inherits_isolation_and_import_order(self):
        ref = self.fixture.reference
        script = """import json, multiprocessing, os, sys
sys.path[:] = PATHS
import dep
ctx = multiprocessing.get_context(os.environ['TORCHINDUCTOR_WORKER_START'])
reader, writer = ctx.Pipe(False)
child = ctx.Process(target=dep.worker, args=(writer,))
child.start()
writer.close()
assert reader.poll(10)
print(json.dumps(reader.recv()))
child.join(10)
assert child.exitcode == 0
""".replace('PATHS', repr(oci.runtime_paths(ref)))
        command = oci.bootstrap_command(ref, self.fixture.root, ['-c', script])
        with patch.dict(os.environ, TORCHINDUCTOR_WORKER_START='subprocess'):
            result = subprocess.run(command, env=native_server.server_environment(), text=True, capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), [1, 1, str(self.fixture.interpreter), oci.runtime_paths(ref)])

    def test_measured_stdlib_rejects_added_shadow_and_plugin(self):
        stdlib = self.fixture.site.parent
        clean = self.verifier()
        self.assertEqual(clean.returncode, 0, clean.stderr)
        for rel in ('transformers/__init__.py', 'unexpected-1.0.dist-info/entry_points.txt'):
            with self.subTest(rel=rel):
                path = stdlib / rel
                path.parent.mkdir()
                path.write_text('# Inert extra file.\n')
                try:
                    with patch.object(sys, 'path', [str(stdlib), str(self.fixture.site), *sys.path]):
                        with self.assertRaisesRegex(ValueError, 'installed Python environment'):
                            oci.verify_files(self.fixture.reference)
                finally:
                    path.unlink()
                    path.parent.rmdir()

    def test_actual_verifier_rejects_extra_distribution_hooks_plugin_and_bytecode(self):
        path = self.fixture.root / 'config.json'
        path.write_bytes(oci.encoded(self.fixture.config))
        baseline = self.fixture.root / 'baseline'
        baseline.mkdir()
        args = argparse.Namespace(modality='llm', config=path, image=self.fixture.image, state_dir=baseline,
                                  model='model', revision=self.fixture.rev, flags=[], port=8000,
                                  oci_layout=self.fixture.layout, verify_runtime_image=False)
        _, observed = native_server.server_command(args)
        oci.check_receipt(self.fixture.reference, observed)
        changes = {'vllm/__init__.py': None,
                   'dep-1.1.dist-info/METADATA': 'Name: dep\nVersion: 2.0\n',
                   'extra-1.0.dist-info/METADATA': 'Name: extra\nVersion: 1.0\n',
                   'unreviewed.pth': '# inert extra startup hook\n',
                   'sitecustomize.py': '# inert extra customization module\n',
                   'vllm-1.0.dist-info/entry_points.txt': '[vllm.general_plugins]\nextra = vllm:main\n',
                   'vllm/__pycache__/unapproved.pyc': 'inert unexpected bytes'}
        for index, (name, contents) in enumerate(changes.items()):
            with self.subTest(name=name):
                item = self.fixture.site / name
                parent_existed = item.parent.exists()
                previous = item.read_bytes() if item.is_file() else None
                item.parent.mkdir(parents=True, exist_ok=True)
                if contents is None:
                    item.unlink()
                else:
                    item.write_text(contents)
                state = self.fixture.root / f'attempt-{index}'
                state.mkdir()
                args = argparse.Namespace(modality='llm', config=path, image=self.fixture.image, state_dir=state,
                                          model='model', revision=self.fixture.rev, flags=[], port=8000,
                                          oci_layout=self.fixture.layout, verify_runtime_image=False)
                with self.assertRaisesRegex(ValueError, 'installed OCI engine file verification failed'):
                    native_server.server_command(args)
                self.assertFalse((state / 'native-provenance.json').exists())
                if previous is None:
                    item.unlink()
                else:
                    item.write_bytes(previous)
                if not parent_existed:
                    item.parent.rmdir()


if __name__ == '__main__':
    unittest.main()
