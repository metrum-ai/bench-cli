# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Build an isolated native engine with a managed CPython and hash-locked wheels."""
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
    inventory = subprocess.run([str(python), '-I', '-S', '-B', '-c', INVENTORY, str(site)],
                               env={'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'}, cwd=directory,
                               check=True, text=True, stdout=subprocess.PIPE)
    observed = json.loads(inventory.stdout)
    if observed['version'] != version:
        raise ValueError('installed interpreter version differs from the native lock')
    installed = check_inventory(observed['packages'], expected)
    executable = venv / 'bin/vllm'
    if not executable.is_file() or executable.resolve() != executable or not os.access(executable, os.X_OK):
        raise ValueError('locked engine console script missing')
    return {'engine': config['engine'], 'version': installed[config['engine']], 'python': str(python),
            'executable': str(executable), 'python_version': version, 'interpreter_sha256': actual_sha,
            'lock_sha256': config['lock']['sha256'], 'installed_distributions': installed}


def build(directory, config):
    """Create a fresh installation and publish independently measured provenance."""
    directory = _runtime_path(directory, config)
    uv = shutil.which('uv')
    if uv is None:
        raise ValueError('native runtime requires uv on the harness PATH')
    data = reviewed_lock(config['lock'])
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
        run(uv, '--no-config', 'venv', '--no-python-downloads', '--python', str(base), str(venv))
        python, _ = _venv_python(directory, version)
        run(uv, '--no-config', 'pip', 'install', '--python', str(python), '--no-python-downloads',
            '--only-binary=:all:', '--require-hashes', '--default-index', INDEX, '--link-mode', 'copy',
            '--requirements', str(lock))
        run(uv, '--no-config', '--offline', 'pip', 'check', '--python', str(python))
