# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Freeze and check engine package bytes from an immutable OCI image layout."""
import argparse
import base64
import configparser
import csv
import email.parser
import hashlib
import importlib.metadata as md
import importlib.util
import io
import json
import os
from pathlib import Path, PurePosixPath
import platform
import posixpath
import re
import sys
import stat
import tarfile
import zipfile


# Reviewed compact references can be used by standalone runners without
# transferring image layers. Other images use a freeze receipt or local replay.
REVIEWED = {
    ('vllm/vllm-openai@sha256:8a69ffad015f138d7170c4ddc429e230a3bc1c1719f67e14324749df200a4b90',
     'vllm', 'linux/amd64'): '4c26ccaa7c27a8d6a5bef4167f5287ee0b14186c946d9a67278b932e8b4f1d65',
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def hashed(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def encoded(value):
    return (json.dumps(value, indent=2, sort_keys=True) + '\n').encode()


def blob(layout, digest):
    require(re.fullmatch(r'sha256:[a-f0-9]{64}', digest), 'invalid OCI descriptor')
    path = layout / 'blobs' / 'sha256' / digest[7:]
    require(hashed(path) == digest[7:], 'OCI blob hash mismatch')
    return path


SITE = re.compile(r'^(.+?/(?:site|dist)-packages)(?:/|$)')
DIRECTORY = b'directory'
LINK = b'symlink:'
HARD = b'hardlink:'


def metadata_file(path):
    return (path.endswith(('.dist-info/METADATA', '.egg-info/PKG-INFO', '.egg-info', '.pth'))
            or path.endswith(('.dist-info/entry_points.txt', '.egg-info/entry_points.txt')))


def startup_file(path):
    name = PurePosixPath(path).name
    return name.endswith('.pth') or name.split('.', 1)[0] in ('sitecustomize', 'usercustomize')


def read_layer(path, names):
    """Hash members in memory. Never execute or extract image code on the host."""
    added, whiteouts, opaque = {}, [], []
    with tarfile.open(path, mode='r|*') as archive:
        for member in archive:
            name = PurePosixPath(member.name)
            require(not name.is_absolute() and '..' not in name.parts, 'invalid OCI member path')
            absolute = '/' + str(name)
            if name.name == '.wh..wh..opq':
                opaque.append(posixpath.dirname(absolute))
            elif name.name.startswith('.wh.'):
                whiteouts.append(posixpath.join(posixpath.dirname(absolute), name.name[4:]))
            elif member.isfile():
                stream = archive.extractfile(member)
                if (re.search(r'/python[0-9]+\.zip$', absolute) or metadata_file(absolute) or
                        any(re.search(rf'/{dist}-[^/]+\.dist-info/RECORD$', absolute) for dist in names)):
                    data = stream.read()
                    added[absolute] = (hashlib.sha256(data).hexdigest(), data)
                else:
                    added[absolute] = (hashlib.file_digest(stream, 'sha256').hexdigest(), None)
            elif member.isdir():
                added[absolute] = (None, DIRECTORY)
            elif member.issym() or member.islnk():
                kind = LINK if member.issym() else HARD
                added[absolute] = (None, kind + os.fsencode(member.linkname))
            else:
                added[absolute] = (None, None)
    return added, whiteouts, opaque


def resolve_image_file(installed, path):
    links = {}
    while True:
        require(path not in links and path in installed, 'missing or circular OCI file link: ' + path)
        digest, data = installed[path]
        if digest is not None:
            return path, digest, data, links
        require(data and data.startswith(LINK), 'OCI link does not resolve to a regular file: ' + path)
        links[path] = os.fsdecode(data[len(LINK):])
        path = posixpath.normpath(posixpath.join(posixpath.dirname(path), links[path]))


def image_runtime(installed, record, executable=None):
    require('/etc/ld.so.preload' not in installed, 'OCI image contains /etc/ld.so.preload')
    version = re.search(r'/lib(?:64)?/(python[0-9]+\.[0-9]+)/', record)
    require(version, 'cannot determine engine Python ABI')
    prefix = record[:version.start()]
    entry = executable or ('/usr/bin/python3' if '/usr/bin/python3' in installed else prefix + '/bin/python3')
    require(entry.startswith('/') and posixpath.normpath(entry) == entry, 'invalid interpreter path')
    resolved, digest, _, links = resolve_image_file(installed, entry)
    prefix = posixpath.dirname(posixpath.dirname(resolved))
    dirs = [f'{prefix}/{lib}/{version[1]}' for lib in ('lib', 'lib64')]
    dirs = [path for path in dirs if path + '/os.py' in installed and path + '/site.py' in installed]
    require(len(dirs) == 1, 'expected one installed standard library for the selected interpreter')
    stdlib, = dirs
    dynload = stdlib + '/lib-dynload'
    require(any(path.startswith(dynload + '/') for path in installed), 'missing Python extension directory')
    archive = posixpath.dirname(stdlib) + '/' + version[1].replace('.', '') + '.zip'
    archive_hash = None
    zip_plugins = []
    if archive in installed:
        _, archive_hash, archive_bytes, _ = resolve_image_file(installed, archive)
        with zipfile.ZipFile(io.BytesIO(archive_bytes)) as library:
            for name in library.namelist():
                if re.fullmatch(r'[^/]+\.(?:dist|egg)-info/entry_points\.txt', name):
                    zip_plugins.extend(plugin_entries(archive + '/' + name, library.read(name)))
    return {'entrypoint': entry, 'executable': resolved, 'sha256': digest, 'links': links,
            'isolated_sys_path': [archive, stdlib, dynload], 'zip_sha256': archive_hash,
            'zip_plugins': sorted(zip_plugins), 'ld_so_preload': 'absent', 'torch_worker_start': 'spawn'}


def bootstrap_hashes(entries, stdlib):
    layout = []
    contents = []
    for path, value in sorted(entries.items()):
        if not matches_root(path, stdlib):
            continue
        kind, target, digest = 'f', '', value
        if value == 'directory':
            kind = 'd'
        elif value.startswith('link:'):
            kind = 'l'
            target, digest = value[5:].rsplit(':', 1)
        require(not any(char in path + target for char in '\t\r\n'), 'unsupported bootstrap filename')
        layout.append(os.fsencode(f'{path}\t{kind}\t{target}\0'))
        if kind != 'd':
            contents.append(os.fsencode(f'{digest}  {path}\0'))
    return {'layout': hashlib.sha256(b''.join(sorted(layout))).hexdigest(),
            'contents': hashlib.sha256(b''.join(contents)).hexdigest()}


def bootstrap_descriptor(ref):
    r = ref['python_runtime']
    archive, stdlib, _ = r['isolated_sys_path']
    fields = ['# Copyright (c) 2026 Metrum AI, Inc. SPDX-License-Identifier: Apache-2.0',
              'native-python-bootstrap-v1', r['entrypoint'], r['executable'], r['sha256'], stdlib, archive,
              r['zip_sha256'] or 'absent', r['bootstrap']['layout'], r['bootstrap']['contents']]
    return ('\n'.join(fields) + '\n').encode()


def bootstrap_command(ref, cache, python_args):
    # Supply the descriptor digest independently of the mutable guest path.
    # A replacement or a concurrent write fails the shell's in-memory check.
    data = bootstrap_descriptor(ref)
    sha = hashlib.sha256(data).hexdigest()
    descriptor = Path(cache) / ('bootstrap-' + sha)
    try:
        with descriptor.open('xb') as stream:
            stream.write(data)
    except FileExistsError:
        pass
    return ['/bin/bash', '-p', str(Path(__file__).with_name('native_bootstrap.sh')), '--run',
            str(descriptor), sha, *python_args]


def matches_root(path, root):
    return path == root or path.startswith(root + '/')


def root_for(path, python_dirs):
    site = SITE.match(path)
    candidates = [root for root in python_dirs if matches_root(path, root)]
    if site:
        candidates.append(site[1])
    return max(candidates, key=len, default=None)


def plugin_entries(path, raw):
    parser = configparser.ConfigParser(interpolation=None, delimiters=('=',))
    parser.optionxform = str
    parser.read_string(raw.decode())
    return [[path, group, name, target] for group in parser.sections()
            if group == 'vllm' or group.startswith('vllm.')
            for name, target in parser[group].items()]


def image_tree(installed, python_dirs):
    entries, contents = {}, {}
    for path, (digest, data) in installed.items():
        if not root_for(path, python_dirs) and not startup_file(path):
            continue
        if digest is not None:
            entries[path] = digest
            if metadata_file(path):
                contents[path] = data
        elif data == DIRECTORY:
            entries[path] = 'directory'
        elif data and data.startswith((LINK, HARD)):
            symbolic = data.startswith(LINK)
            target = os.fsdecode(data[len(LINK if symbolic else HARD):])
            target_path = posixpath.normpath(posixpath.join(posixpath.dirname(path) if symbolic else '/', target))
            _, target_digest, target_data, _ = resolve_image_file(installed, target_path)
            entries[path] = f'link:{target}:{target_digest}' if symbolic else target_digest
            if metadata_file(path):
                contents[path] = target_data
        else:
            raise ValueError('unsupported package file type: ' + path)
    # OCI tar streams may omit directory headers. Those parent directories
    # still exist when a regular file is materialized.
    for path in list(entries):
        parent = posixpath.dirname(path)
        while root_for(parent, python_dirs) and parent not in entries:
            entries[parent] = 'directory'
            parent = posixpath.dirname(parent)
    return entries, contents


def environment_inventory(entries, contents, python_dirs):
    roots = {}
    distributions, plugins, hooks, pth_paths = {}, [], {}, []
    allowed_hooks = {}
    for path, value in sorted(entries.items()):
        root = root_for(path, python_dirs)
        if root:
            roots.setdefault(root, {})[path] = value
            if value == 'directory':
                continue
            rel = path[len(root) + 1:]
            if (re.fullmatch(r'[^/]+\.(?:dist-info/METADATA|egg-info/PKG-INFO|egg-info)', rel)):
                meta = email.parser.BytesParser().parsebytes(contents[path])
                require(meta['Name'] and meta['Version'], 'distribution metadata lacks name/version: ' + path)
                distributions[path] = [meta['Name'], meta['Version']]
            elif re.fullmatch(r'[^/]+\.(?:dist|egg)-info/entry_points\.txt', rel):
                plugins.extend(plugin_entries(path, contents[path]))
            if '/' not in rel and rel.endswith('.pth'):
                for raw in contents[path].decode().splitlines():
                    line = raw.strip()
                    if not line or line.startswith(('#', 'import ', 'import\t')):
                        continue
                    target = posixpath.normpath(posixpath.join(root, line))
                    require(target.startswith(root + '/') and entries.get(target) == 'directory',
                            'path hook extends beyond the verified site tree: ' + path)
                    pth_paths.append(target)
        if value != 'directory':
            if startup_file(path):
                hooks[path] = value
            if startup_file(path) or (root and path.endswith(('.dist-info/entry_points.txt', '.egg-info/entry_points.txt'))):
                allowed_hooks[path] = value.rsplit(':', 1)[-1]
    return {
        'roots': {root: {'entries': len(items), 'sha256': hashlib.sha256(encoded(items)).hexdigest()}
                  for root, items in roots.items()},
        'distributions': distributions, 'vllm_plugins': sorted(plugins),
        'allowed_hooks': allowed_hooks, 'startup_hooks': hooks, 'startup_dirs': sorted(python_dirs), 'package_paths': sorted(set(pth_paths)),
    }


def scan_environment(ref):
    entries, contents = {}, {}
    def observe(path):
        key = str(path)
        mode = path.lstat().st_mode
        if stat.S_ISDIR(mode):
            entries[key] = 'directory'
        elif stat.S_ISREG(mode):
            entries[key] = hashed(path)
        elif stat.S_ISLNK(mode) and path.resolve(strict=True).is_file():
            entries[key] = f'link:{os.readlink(path)}:{hashed(path)}'
        else:
            raise ValueError('unsupported installed package file: ' + key)
        if metadata_file(key) and entries[key] != 'directory':
            contents[key] = path.read_bytes()

    # A stdlib walk already covers nested roots such as lib-dynload.
    scanned = []
    for name in sorted(ref['python_environment']['roots']):
        if any(matches_root(name, root) for root in scanned):
            continue
        scanned.append(name)
        root = Path(name)
        require(root.resolve(strict=True) == root, 'unexpected package root link')
        observe(root)
        for directory, subdirs, files in os.walk(root, followlinks=False, onerror=raise_walk_error):
            for item in subdirs + files:
                observe(Path(directory) / item)
    for name in ref['python_environment']['startup_hooks']:
        if not SITE.match(name):
            observe(Path(name))
    # The full standard-library walk includes startup files, extension modules,
    # zip alternatives, and importable leaf directories.
    world = environment_inventory(entries, contents, ref['python_runtime']['isolated_sys_path'][1:])
    require(world == ref['python_environment'], 'installed Python environment differs from frozen site-packages')
    return world


def package_paths(record_path, record, engine):
    site = posixpath.dirname(posixpath.dirname(record_path))
    require(re.fullmatch(r'/.+/python[0-9]+\.[0-9]+/(dist|site)-packages', site), 'invalid OCI installation path')
    roots = [site + '/' + engine.replace('-', '_'), posixpath.dirname(record_path)]
    paths = {}
    for row in csv.reader(io.StringIO(record.decode())):
        require(len(row) == 3 and row[0] and not posixpath.isabs(row[0]), 'invalid distribution RECORD')
        path = posixpath.normpath(site + '/' + row[0])
        require(path not in paths, 'duplicate distribution RECORD entry')
        paths[path] = row[1]
    require(record_path in paths and roots[0] + '/__init__.py' in paths, 'distribution RECORD lacks package identity')
    return roots, paths


def is_bytecode(path):
    return path.endswith('.pyc') and '/__pycache__/' in path


def fingerprint(hashes):
    require(hashes and all(re.fullmatch(r'[a-f0-9]{64}', value or '') for value in hashes.values()),
            'engine file is missing, linked or unreadable')
    return hashlib.sha256(encoded(hashes)).hexdigest()


def required_packages(engine):
    require(engine in ('vllm', 'vllm-omni'), 'unsupported OCI engine')
    return ('torch', 'vllm') if engine == 'vllm' else ('torch', 'vllm', 'vllm-omni')


def check_packages(ref):
    require(ref.get('schema_version') == 5 and ref.get('python_environment', {}).get('roots') and
            set(ref.get('distributions', {})) == set(required_packages(ref['engine'])),
            'OCI reference must cover the engine and torch distributions')
    hooks = ref['python_environment'].get('allowed_hooks')
    require(isinstance(hooks, dict) and all(isinstance(path, str) and path.startswith('/')
            and re.fullmatch(r'[a-f0-9]{64}', digest) for path, digest in hooks.items()),
            'OCI reference requires hook paths and SHA-256 hashes')


def freeze_reference(layout, image, requested_platform, engine, first_layer, executable=None):
    packages = required_packages(engine)
    image_digest = image.rpartition('@')[2]
    index = json.loads(blob(layout, image_digest).read_bytes())
    if 'manifests' in index:
        selected = [item for item in index['manifests'] if
                    '/'.join(item.get('platform', {}).get(k, '') for k in ('os', 'architecture')) == requested_platform]
        require(len(selected) == 1, 'OCI index must select one platform manifest')
        manifest_digest = selected[0]['digest']
        manifest = json.loads(blob(layout, manifest_digest).read_bytes())
    else:
        manifest_digest, manifest = image_digest, index
    config_digest = manifest['config']['digest']
    config = json.loads(blob(layout, config_digest).read_bytes())
    require(requested_platform == config['os'] + '/' + config['architecture'], 'OCI config platform mismatch')
    revision = (config['config'].get('Labels') or {}).get('org.opencontainers.image.revision', '')
    require(re.fullmatch('[0-9a-f]{40}', revision), 'OCI config lacks source revision')
    layers = [item['digest'] for item in manifest['layers']]
    require(first_layer == layers[0], 'closed-world verification requires the entire OCI image')
    installed = {}
    for digest in layers:
        added, whiteouts, opaque = read_layer(blob(layout, digest), [p.replace('-', '_') for p in packages])
        for removed in whiteouts + opaque:
            for path in list(installed):
                if (removed in whiteouts and path == removed) or path.startswith(removed.rstrip('/') + '/'):
                    del installed[path]
        for path, (digest, content) in added.items():
            if content != DIRECTORY and installed.get(path) == (None, DIRECTORY):
                for child in [entry for entry in installed if entry.startswith(path + '/')]:
                    del installed[child]
            if not digest and content and content.startswith(HARD):
                target = '/' + os.fsdecode(content[len(HARD):]).lstrip('/')
                digest, content = added.get(target, installed.get(target, (None, None)))
                require(digest is not None, 'unsupported OCI hard link target: ' + path)
            installed[path] = (digest, content)
    distributions = {}
    for package in packages:
        name = package.replace('-', '_')
        records = [path for path in installed if re.search(rf'/(?:dist|site)-packages/{name}-[^/]+\.dist-info/RECORD$', path)]
        require(len(records) == 1, 'OCI layers must contain a unique installed engine RECORD')
        record, = records
        roots, entries = package_paths(record, installed[record][1], package)
        files = {}
        for path, expected in entries.items():
            if is_bytecode(path):
                continue
            actual = installed.get(path, (None,))[0]
            require(actual is not None, 'engine file absent from verified OCI layer suffix: ' + path)
            if expected:
                want = 'sha256=' + base64.urlsafe_b64encode(bytes.fromhex(actual)).decode().rstrip('=')
                require(expected == want, 'OCI RECORD disagrees with installed file: ' + path)
            files[path] = actual
        for path, (actual, kind) in installed.items():
            if kind != DIRECTORY and not is_bytecode(path) and any(path.startswith(root + '/') for root in roots):
                files[path] = actual
        metadata = email.parser.BytesParser().parsebytes(installed[posixpath.join(roots[1], 'METADATA')][1])
        require(metadata['Name'].lower().replace('_', '-') == package, 'OCI distribution name mismatch')
        distributions[package] = {'record': record, 'record_sha256': installed[record][0], 'version': metadata['Version'],
                                  'files_sha256': fingerprint(files), 'files': len(files)}
    runtime = image_runtime(installed, distributions[engine]['record'], executable)
    python_dirs = runtime['isolated_sys_path'][1:]
    entries, contents = image_tree(installed, python_dirs)
    runtime['bootstrap'] = bootstrap_hashes(entries, python_dirs[0])
    world = environment_inventory(entries, contents, python_dirs)
    return {'$comment': 'Copyright (c) 2026 Metrum AI, Inc. SPDX-License-Identifier: Apache-2.0',
            'schema_version': 5, 'python_runtime': runtime, 'python_environment': world, 'image': image, 'platform': requested_platform, 'manifest_digest': manifest_digest,
            'config_digest': config_digest, 'first_layer': first_layer, 'engine': engine,
            'source_revision': revision, 'distributions': distributions}


def binding(image, config):
    pin = config['oci_reference']
    path = Path(pin['path'])
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == pin['sha256'], 'OCI engine reference hash mismatch')
    ref = json.loads(data)
    check_packages(ref)
    require(ref['image'] == image and ref['engine'] == config['engine']
            and ref['distributions'][ref['engine']]['version'] == config['version']
            and ref['source_revision'] == config['source_revision'], 'OCI reference identity mismatch')
    return ref, {'image': image, 'engine': ref['engine'], 'platform': ref['platform'], 'sha256': pin['sha256'],
                 'bootstrap_sha256': hashlib.sha256(bootstrap_descriptor(ref)).hexdigest()}


def freeze_binding(image, config, layout=None):
    ref, identity = binding(image, config)
    if layout is not None:
        derived = freeze_reference(Path(layout), image, ref['platform'], config['engine'], ref['first_layer'], ref['python_runtime']['entrypoint'])
        require(derived == ref, 'engine reference differs from verified OCI content')
    else:
        require(REVIEWED.get((image, identity['engine'], identity['platform'])) == identity['sha256'],
                'unreviewed engine reference requires a verified OCI layout')
    return identity


def trusted(image, config, layout=None):
    # A guest-supplied case manifest can be rewritten along with its file pins.
    # New images must replay immutable OCI bytes or have a source-reviewed pin.
    layout = layout or os.environ.get('CERT_NATIVE_OCI_LAYOUT')
    ref, identity = binding(image, config)
    if REVIEWED.get((image, identity['engine'], identity['platform'])) != identity['sha256'] or layout:
        freeze_binding(image, config, layout)
    return ref


def check_measurements(start, cleanup):
    stop = cleanup.get('stop_measurement')
    if (not isinstance(stop, dict) or stop.get('verification_method') != 'oci_engine_files'
            or hashlib.sha256(encoded(stop)).hexdigest() != start.get('start_measurement_sha256')
            or any(key not in start or start[key] != value for key, value in stop.items())):
        raise ValueError('native start and stop OCI measurements differ')


def check_receipt(ref, server):
    expected = {
        name: {'version': dist['version'], 'verified_files': dist['files'],
               'record_sha256': dist['record_sha256'], 'files_sha256': dist['files_sha256']}
        for name, dist in ref['distributions'].items()
    }
    if (server.get('verification_method') != 'oci_engine_files' or server.get('reference_image') != ref['image']
            or server.get('reference_manifest_digest') != ref['manifest_digest']
            or server.get('verified_python_environment') != ref['python_environment']
            or server.get('verified_python_runtime') != ref['python_runtime']
            or server.get('allowed_hooks') != ref['python_environment']['allowed_hooks']
            or server.get('verified_distributions') != expected
            or server.get('verified_files') != sum(dist['verified_files'] for dist in expected.values())):
        raise ValueError('native OCI distribution evidence differs from the frozen reference')


def import_paths(ref):
    engine_root = posixpath.dirname(posixpath.dirname(ref['distributions'][ref['engine']]['record']))
    version = f'python{sys.version_info.major}.{sys.version_info.minor}'
    roots = [root for root in ref['python_environment']['roots'] if SITE.fullmatch(root) and
             any(part in (version, 'python3') for part in PurePosixPath(root).parts)]
    require(engine_root in roots, 'interpreter does not match pinned package directory')
    return [engine_root, *sorted(set(roots) - {engine_root}), *ref['python_environment']['package_paths']]


def require_no_preload(path='/etc/ld.so.preload'):
    require(not os.path.lexists(path), 'native runtime requires /etc/ld.so.preload to be absent')


def check_interpreter(ref):
    runtime = ref['python_runtime']
    require_no_preload()
    entry = Path(runtime['entrypoint'])
    binary = Path(runtime['executable'])
    for name, target in runtime['links'].items():
        require(Path(name).is_symlink() and os.readlink(name) == target, 'interpreter link mismatch')
    require(entry.resolve(strict=True) == binary and binary.resolve(strict=True) == binary,
            'resolved interpreter path mismatch')
    require(hashed(binary) == runtime['sha256'], 'interpreter SHA-256 mismatch')
    archive = Path(runtime['isolated_sys_path'][0])
    if runtime['zip_sha256'] is None:
        require(not os.path.lexists(archive), 'unexpected Python standard-library zip')
    else:
        require(hashed(archive) == runtime['zip_sha256'], 'Python standard-library zip hash mismatch')
    return str(binary)


def runtime_paths(ref):
    return [*ref['python_runtime']['isolated_sys_path'], *import_paths(ref)]


def check_discovered_plugins(ref, world):
    plugins = sorted([entry.group, entry.name, entry.value] for dist in md.distributions()
                     for entry in dist.entry_points if entry.group == 'vllm' or entry.group.startswith('vllm.'))
    expected = [*world['vllm_plugins'], *ref['python_runtime']['zip_plugins']]
    require(plugins == sorted(row[1:] for row in expected),
            'discovered vLLM entry points differ from the frozen plugin inventory')


def verify_files(ref, *, install_import_paths=False):
    check_packages(ref)
    observed_platform = 'linux/' + {'x86_64': 'amd64', 'aarch64': 'arm64'}.get(platform.machine(), platform.machine())
    require(ref['platform'] == observed_platform, 'runtime platform differs from OCI reference')
    binary = check_interpreter(ref)
    if install_import_paths:
        require(Path('/proc/self/exe').resolve(strict=True) == Path(binary)
                and Path(sys.executable).resolve(strict=True) == Path(binary), 'verifier interpreter mismatch')
        require(sys.path == ref['python_runtime']['isolated_sys_path'], 'verifier base import path mismatch')
    world = scan_environment(ref)
    if install_import_paths:
        # The standard-library-only verifier finishes hashing before package
        # roots become importable. Appending them does not execute startup hooks.
        sys.path.extend(import_paths(ref))
    check_discovered_plugins(ref, world)
    total, digests, verified = 0, {}, {}
    for package, expected in ref['distributions'].items():
        record = Path(expected['record'])
        distribution = md.distribution(package)
        records = [distribution.locate_file(f) for f in distribution.files or ()
                   if f.name == 'RECORD' and f.parent.name.endswith('.dist-info')]
        require(records == [record] and record.resolve(strict=True) == record, 'active distribution RECORD path mismatch')
        data = record.read_bytes()
        require(hashlib.sha256(data).hexdigest() == expected['record_sha256'], 'installed engine RECORD mismatch')
        roots, entries = package_paths(str(record), data, package)
        module = importlib.util.find_spec(package.replace('-', '_'))
        require(module and module.origin == roots[0] + '/__init__.py'
                and list(module.submodule_search_locations or ()) == [roots[0]], 'engine import path mismatch')
        require(distribution.version == expected['version'], 'engine version differs from OCI reference')
        paths = set(entries)
        for root in roots:
            for directory, subdirs, files in os.walk(root, followlinks=False, onerror=raise_walk_error):
                require(not any((Path(directory) / sub).is_symlink() for sub in subdirs), 'engine directory symlink')
                paths.update(str(Path(directory) / name) for name in files)
        actual = {}
        for path in sorted(paths):
            if is_bytecode(path):
                continue
            item = Path(path)
            require(item.resolve(strict=True) == item and item.is_file(), 'engine file path mismatch')
            actual[path] = hashed(item)
        digest = fingerprint(actual)
        require(len(actual) == expected['files'] and digest == expected['files_sha256'], 'installed engine file hash mismatch')
        total += len(actual)
        digests[package] = digest
        verified[package] = {'version': distribution.version, 'verified_files': len(actual),
                             'record_sha256': hashlib.sha256(data).hexdigest(), 'files_sha256': digest}
    return {'verification_method': 'oci_engine_files', 'reference_image': ref['image'],
            'reference_manifest_digest': ref['manifest_digest'], 'verified_files': total,
            'verified_python_runtime': ref['python_runtime'], 'verified_python_environment': world, 'allowed_hooks': world['allowed_hooks'],
            'engine_files_sha256': fingerprint(digests), 'verified_distributions': verified,
            'source_revision': ref['source_revision']}


def raise_walk_error(error):
    raise error


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--layout', required=True, type=Path)
    parser.add_argument('--image', required=True)
    parser.add_argument('--platform', required=True)
    parser.add_argument('--engine', required=True)
    parser.add_argument('--first-layer', required=True)
    parser.add_argument('--python-executable', help='absolute interpreter entry point inside the image')
    parser.add_argument('--bootstrap-out', type=Path, help='write the companion descriptor for pre-Python verification')
    parser.add_argument('--out', required=True, type=Path)
    args = parser.parse_args()
    ref = freeze_reference(args.layout, args.image, args.platform, args.engine, args.first_layer, args.python_executable)
    with args.out.open('xb') as stream:
        stream.write(encoded(ref))
    if args.bootstrap_out is not None:
        with args.bootstrap_out.open('xb') as stream:
            stream.write(bootstrap_descriptor(ref))
    print(hashed(args.out))


if __name__ == '__main__':
    if sys.argv[1:] == ['--verify-installed']:
        require(sys.flags.isolated and sys.flags.no_site, 'verification requires python -I -S')
        require(not {'LD_PRELOAD', 'LD_AUDIT', 'LD_LIBRARY_PATH', 'PYTHONPATH', 'PYTHONHOME', 'VLLM_PLUGINS'} &
                os.environ.keys(), 'unexpected verifier process environment')
        reference = json.load(sys.stdin)
        print(json.dumps(verify_files(reference, install_import_paths=True)))
    else:
        main()
