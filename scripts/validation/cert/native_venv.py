# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Build an isolated native engine with a managed CPython and hash-locked wheels."""
import base64
import csv
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile


LOCKS = Path(__file__).resolve().parent / 'locks'
PYTHON_VERSION = '3.12.12'
INDEX = 'https://pypi.org/simple'
NAME = r'[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?'
HASH = r'[0-9a-f]{64}'
# uv 0.13.10 creates these data files for interactive shell activation.
UV_ACTIVATION_FILES = {
    'activate', 'activate.bat', 'activate.csh', 'activate.fish', 'activate.nu',
    'activate.ps1', 'activate.xsh', 'activate_this.py', 'deactivate.bat', 'pydoc.bat',
}


def normalized(name):
    return re.sub(r'[-_.]+', '-', name).lower()


def sha256(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def interpreter_sha256(version):
    if version != PYTHON_VERSION:
        raise ValueError(f'unsupported managed CPython version: {version}')
    records = (LOCKS / f'cpython-{version}-linux-x86_64.sha256').read_text().splitlines()
    pin = ' '.join(line for line in records if not line.startswith('#')).split()
    if len(pin) != 2 or pin[1] != f'cpython-{version}-linux-x86_64-gnu/bin/python3.12' or not re.fullmatch(HASH, pin[0]):
        raise ValueError('invalid managed CPython pin')
    return pin[0]


def reviewed_lock(pin):
    """Read and authenticate the bytes that will actually be passed to uv."""
    path = Path(pin['path'])
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != pin['sha256']:
        raise ValueError('native lock SHA-256 mismatch')
    committed = LOCKS / path.name
    if (committed.suffix != '.txt' or committed.is_symlink() or not committed.is_file()
            or committed.read_bytes() != data):
        raise ValueError('native requirements differ from the committed lock')
    return data


def locked_packages(path):
    """Accept exact pins and wheel hashes only. Index and resolver settings belong to the harness."""
    text = path.read_text(encoding='utf-8')
    packages = {}
    for line in text.replace('\\\n', ' ').splitlines():
        line = line.strip()
        if not line or line.startswith('#'):
            continue
        match = re.fullmatch(rf'({NAME})==([A-Za-z0-9.+!_-]+)((?:\s+--hash=sha256:{HASH})+)', line)
        if not match:
            raise ValueError('expected an exact version and SHA-256 hashes in native lock')
        name = normalized(match[1])
        if name in packages:
            raise ValueError(f'duplicate native lock package: {name}')
        packages[name] = match[2]
    if not packages:
        raise ValueError('empty native lock')
    return packages


def check_python(path, directory, version):
    expected = directory / 'python' / f'cpython-{version}-linux-x86_64-gnu' / 'bin' / 'python3.12'
    if expected.resolve(strict=True) != expected or path.resolve(strict=True) != expected:
        raise ValueError('interpreter is outside the pinned managed installation')
    digest = sha256(expected)
    if digest != interpreter_sha256(version):
        raise ValueError('managed interpreter SHA-256 mismatch')
    return digest


# Under Python 3.12, -S suppresses venv activation. Query only this venv's
# explicit site-packages and avoid executing any startup or wheel hooks.
INVENTORY = """import importlib.metadata as m, json, sys
print(json.dumps({"version": ".".join(map(str, sys.version_info[:3])),
                  "packages": [[d.metadata["Name"], d.version] for d in m.distributions(path=[sys.argv[1]])]}))
"""


def check_inventory(rows, expected):
    installed = {}
    for name, version in rows:
        key = normalized(name)
        if key in installed:
            raise ValueError(f'duplicate installed distribution: {key}')
        installed[key] = version
    if installed != expected:
        changed = sorted(k for k in installed.keys() | expected.keys() if installed.get(k) != expected.get(k))
        raise ValueError('installed distribution inventory differs from lock: ' + ', '.join(changed))
    return installed


def tool_pins():
    pins = {}
    for line in (LOCKS / 'native-tools-linux-x86_64.sha256').read_text().splitlines():
        if line and not line.startswith('#'):
            digest, name = line.split()
            if not re.fullmatch(HASH, digest) or name in pins:
                raise ValueError('invalid managed toolchain pin')
            pins[name] = digest
    return {'uv_version': '0.13.10', 'uv_sha256': pins['uv-0.13.10'],
            'interpreter_tree_sha256': pins['cpython-3.12.12-tree']}


def verify_uv(path):
    # Authenticate the executable before even asking it for a version.
    if sha256(Path(path)) != tool_pins()['uv_sha256']:
        raise ValueError('uv executable hash mismatch')
    result = subprocess.run([str(path), '--version'], check=True, text=True, capture_output=True,
                            env={'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'})
    if result.stdout.strip() != 'uv 0.13.10 (x86_64-unknown-linux-gnu)':
        raise ValueError('uv version mismatch')


def check_tree(root, action='tree'):
    result = subprocess.run(['/bin/bash', '-p', str(Path(__file__).with_name('native_integrity.sh')),
                             action, str(root)], env={'PATH': '/usr/bin:/bin'}, capture_output=True)
    if result.returncode:
        raise ValueError('managed CPython installation tree hash mismatch')


def record_hash(path):
    return 'sha256=' + base64.urlsafe_b64encode(bytes.fromhex(sha256(path))).decode().rstrip('=')


def normalize_wheel_records(site):
    """Correct three known packaging conflicts, only during a fresh hash-locked install."""
    backend = 'build_backend.py'
    records = {
        'flashinfer_python-0.6.18.post1.dist-info': {backend: ('sha256=3Po9Z-ACzqdMgnwBRFkhc7QC-rLbNJBDAFoY3L8d488', '47324')},
        'torch_c_dlpack_ext-0.1.5.dist-info': {backend: ('sha256=WUgBRce7i-K7htTdoJJ2OVPSLVUAVv8Dv-cEta8gT4k', '3802')},
    }
    # The 0.35.0 wheel lock contains a newer FlashInfer build script.
    newer = 'flashinfer_python-0.7.6.post1.dist-info'
    if (site / newer / 'RECORD').is_file():
        del records['flashinfer_python-0.6.18.post1.dist-info']
        records[newer] = {backend: ('sha256=eu74gzPjvqkBjMMFFj50jP5nU6jC5e9l8hQFafKTWzk', '58696')}
    # Both wheels contain the same top-level build script name. Keep the
    # installed file in exactly its actual owner's RECORD. The other wheel's
    # copy was never installed. Wheel file hashes are known from the lock.
    if all((site / dist / 'RECORD').is_file() for dist in records):
        content = (record_hash(site / backend), str((site / backend).stat().st_size))
        if not any(content == files[backend] for files in records.values()):
            raise ValueError('unrecognized shared wheel build backend')
        for dist, files in records.items():
            if files[backend] != content:
                update_record(site / dist / 'RECORD', {backend: (files[backend], None)})

    # The cp312 x86_64 PyNvVideoCodec wheel on PyPI carries stale RECORD
    # rows for two post-processed shared objects. These hashes are of the
    # actual ZIP entries from wheel b59cec7a1a3f78fad13fead78cad8b6d9686827f9ff4477080245457675a01d0.
    record = site / 'pynvvideocodec-2.0.4.dist-info/RECORD'
    if record.is_file():
        updates = {}
        for cuda, old_hash, old_size, new_hex, new_size in (
                ('121', 'xHGpsXTzQ7UrIn9fMPOPHQ6LDpkChEOndoAOlWlVpJU', '2407041',
                 '2fb85f8bcd33c13e240ef2a8c6277f4d5a0260b629ecf9a242a04f1403f582a8', '2443232'),
                ('130', 'IjqUR4p79WBAgGu86xwJfQFEo88rgPrpl4hdb06yuMI', '2423425',
                 '14f12a7977c2f681fb01693e41434308bfb5cf0e2c31ed2c29d1176337c86462', '2459616')):
            name = f'PyNvVideoCodec/PyNvVideoCodec_{cuda}.cpython-312-x86_64-linux-gnu.so'
            new_hash = base64.urlsafe_b64encode(bytes.fromhex(new_hex)).decode().rstrip('=')
            updates[name] = (('sha256=' + old_hash, old_size), ('sha256=' + new_hash, new_size))
        update_record(record, updates)


def update_record(record, changes):
    with record.open(encoding='utf-8', newline='') as stream:
        rows = list(csv.reader(stream))
    normalized_rows = []
    seen = set()
    for name, digest, size in rows:
        if name not in changes:
            normalized_rows.append((name, digest, size))
            continue
        before, after = changes[name]
        if name in seen or (digest, size) != before:
            raise ValueError(f'unexpected upstream wheel RECORD entry: {name}')
        seen.add(name)
        if after:
            normalized_rows.append((name, *after))
    if seen != changes.keys():
        raise ValueError('missing upstream wheel RECORD entry')
    # Replace instead of mutating an inode that another installation may share.
    with tempfile.NamedTemporaryFile(dir=record.parent, mode='w', encoding='utf-8', newline='', delete=False) as stream:
        csv.writer(stream).writerows(normalized_rows)
    Path(stream.name).replace(record)


def verify_records(venv, site):
    """Verify installed wheel bytes, including scripts installed outside site-packages."""
    owned = set()
    records = hashlib.sha256()
    for record in sorted(site.glob('*.dist-info/RECORD')):
        if record.is_symlink() or record.parent.is_symlink():
            raise ValueError('foreign wheel RECORD')
        records.update(record.parent.name.encode() + b'\0' + bytes.fromhex(sha256(record)))
        with record.open(encoding='utf-8', newline='') as stream:
            for name, digest, size in csv.reader(stream):
                if Path(name).is_absolute():
                    raise ValueError('absolute wheel RECORD path')
                path = Path(os.path.normpath(site / name))
                if not path.is_relative_to(venv) or path.resolve() != path or not path.is_file():
                    raise ValueError(f'missing or foreign wheel RECORD file: {name}')
                owned.add(path)
                if path == record and not digest and not size:
                    continue
                algorithm, _, expected = digest.partition('=')
                if algorithm != 'sha256' or not re.fullmatch(r'[A-Za-z0-9_-]{43}', expected):
                    raise ValueError(f'invalid hash in wheel RECORD: {name}')
                if str(path.stat().st_size) != size:
                    raise ValueError(f'wheel RECORD size mismatch: {name}')
                if record_hash(path) != digest:
                    raise ValueError(f'wheel RECORD hash mismatch: {name}')
    for base, directories, files in os.walk(site):
        for name in directories:
            if (Path(base) / name).is_symlink():
                raise ValueError(f'unowned site-packages symlink: {name}')
        for name in files:
            path = Path(base) / name
            if path not in owned:
                raise ValueError(f'unowned site-packages file: {path.relative_to(site)}')
    # Every command on the venv PATH must come from a checked wheel RECORD
    # or resolve to the same managed interpreter authenticated by _venv_python.
    bin_dir = venv / 'bin'
    if bin_dir.resolve() != bin_dir:
        raise ValueError('foreign venv/bin directory')
    managed = venv.parent / 'python' / f'cpython-{PYTHON_VERSION}-linux-x86_64-gnu/bin/python3.12'
    aliases = {bin_dir / name for name in ('python', 'python3', 'python3.12')}
    for path in aliases:
        if not path.is_symlink() or path.resolve() != managed or not managed.is_file():
            raise ValueError(f'missing or foreign venv/bin interpreter alias: {path.name}')
    for path in bin_dir.iterdir():
        if path in aliases or path in owned:
            continue
        if (path.name not in UV_ACTIVATION_FILES or path.is_symlink() or not path.is_file()
                or path.stat().st_mode & 0o111):
            raise ValueError(f'unowned venv/bin entry: {path.name}')
    return records.hexdigest()


def _runtime_path(directory, config):
    directory = Path(directory).absolute()
    if directory.resolve() != directory:
        raise ValueError('native runtime directory must not use a symlink')
    if platform.system() != 'Linux' or platform.machine() != 'x86_64':
        raise ValueError('native wheel lock requires Linux x86_64')
    if os.path.lexists('/etc/ld.so.preload'):
        raise ValueError('system loader preload is present')
    interpreter_sha256(config['python_version'])
    if config['engine'] not in ('vllm', 'vllm-omni'):
        raise ValueError('unsupported native engine')
    return directory


def _expected(directory, config):
    lock = directory / 'requirements.lock'
    if lock.resolve() != lock or lock.read_bytes() != reviewed_lock(config['lock']):
        raise ValueError('retained native requirements differ from the committed lock')
    packages = locked_packages(lock)
    if packages.get(config['engine']) != config['version'] or not {'vllm', 'torch'}.issubset(packages):
        raise ValueError('native engine, version or Torch is missing from wheel lock')
    return packages


def _venv_python(directory, version):
    venv = directory / 'venv'
    python = venv / 'bin/python'
    digest = check_python(python, directory, version)
    cfg = venv / 'pyvenv.cfg'
    if cfg.resolve() != cfg:
        raise ValueError('foreign native venv configuration')
    settings = {}
    for line in cfg.read_text().splitlines():
        key, sep, value = line.partition('=')
        key = key.strip().lower()
        if not sep or key in settings:
            raise ValueError('ambiguous native venv configuration')
        settings[key] = value.strip()
    if (settings.get('include-system-site-packages', '').lower() != 'false'
            or Path(settings.get('home', '')).resolve() != python.resolve().parent):
        raise ValueError('unexpected native venv configuration')
    return python, digest


def inspect(directory, config):
    """Recheck a lane-owned installation without downloading, installing or executing wheel hooks."""
    directory = _runtime_path(directory, config)
    expected = _expected(directory, config)
    version = config['python_version']
    python, actual_sha = _venv_python(directory, version)
    venv = directory / 'venv'
    site = venv / 'lib/python3.12/site-packages'
    if site.resolve() != site:
        raise ValueError('foreign native site-packages directory')
    check_tree(python.resolve().parent.parent)
    executable = venv / 'bin/vllm'
    if not executable.is_file() or executable.resolve() != executable or not os.access(executable, os.X_OK):
        raise ValueError('locked engine console script missing')
    records = verify_records(venv, site)
    inventory = subprocess.run([str(python), '-I', '-S', '-B', '-c', INVENTORY, str(site)],
                               env={'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'}, cwd=directory,
                               check=True, text=True, stdout=subprocess.PIPE)
    observed = json.loads(inventory.stdout)
    if observed['version'] != version:
        raise ValueError('installed interpreter version differs from the native lock')
    installed = check_inventory(observed['packages'], expected)
    return {'engine': config['engine'], 'version': installed[config['engine']], 'python': str(python),
            'executable': str(executable), 'python_version': version, 'interpreter_sha256': actual_sha,
            'lock_sha256': config['lock']['sha256'], 'installed_distributions': installed,
            'wheel_records_sha256': records, **tool_pins()}


def build(directory, config):
    """Create a fresh installation and publish independently measured provenance."""
    probe = subprocess.run(['/bin/bash', '-p', str(Path(__file__).with_name('native_integrity.sh')), 'platform'],
                           env={'PATH': '/usr/bin:/bin'}, capture_output=True, text=True)
    if probe.returncode:
        raise ValueError(probe.stderr.strip() or 'native platform preflight failed')
    directory = _runtime_path(directory, config)
    uv = shutil.which('uv')
    if uv is None:
        raise ValueError('native runtime requires uv on the harness PATH')
    data = reviewed_lock(config['lock'])
    verify_uv(uv)
    directory.mkdir(mode=0o700)
    try:
        lock = directory / 'requirements.lock'
        lock.write_bytes(data)
        _expected(directory, config)
        _install(directory, config['python_version'], uv, lock)
        return inspect(directory, config)
    except BaseException:
        shutil.rmtree(directory)
        raise


def _install(directory, version, uv, lock):
    managed = directory / 'python'
    base = managed / f'cpython-{version}-linux-x86_64-gnu' / 'bin/python3.12'
    venv = directory / 'venv'
    with tempfile.TemporaryDirectory(dir=directory, prefix='install-') as temporary:
        env = {'HOME': temporary, 'PATH': '/usr/local/bin:/usr/bin:/bin', 'LANG': 'C.UTF-8',
               'UV_CACHE_DIR': str(Path(temporary) / 'cache'), 'UV_PYTHON_INSTALL_DIR': str(managed)}
        def run(*args):
            subprocess.run(args, env=env, cwd=directory, check=True, text=True)

        run(uv, '--no-config', 'python', 'install', version, '--no-bin', '--install-dir', str(managed))
        check_python(base, directory, version)
        # uv probes CPython during installation. Bytecode is local to that probe.
        # Only a newly created installation may be normalized.
        check_tree(base.parent.parent, 'clean-probe-bytecode')
        check_tree(base.parent.parent)
        run(uv, '--no-config', 'venv', '--no-python-downloads', '--python', str(base), str(venv))
        python, _ = _venv_python(directory, version)
        run(uv, '--no-config', 'pip', 'install', '--python', str(python), '--no-python-downloads',
            '--only-binary=:all:', '--require-hashes', '--default-index', INDEX, '--link-mode', 'copy',
            '--requirements', str(lock))
        normalize_wheel_records(venv / 'lib/python3.12/site-packages')
        run(uv, '--no-config', '--offline', 'pip', 'check', '--python', str(python))
        # uv's interpreter queries can write caches even when run in isolated mode.
        # Leave only installed, authenticated files when the lane is published.
        check_tree(base.parent.parent, 'clean-probe-bytecode')
