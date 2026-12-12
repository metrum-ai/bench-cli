# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Launch and attest release certification servers directly in a Linux runtime."""
import argparse
import contextlib
import ctypes
import errno
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import time
import urllib.request



def require(ok, message):
    if not ok:
        raise ValueError(message)


def write_json(path, value):
    temporary = path.with_suffix('.tmp')
    with temporary.open('x') as stream:
        json.dump(value, stream, indent=2)
        stream.write('\n')
    temporary.replace(path)


def file_digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def container_ids():
    """Obtain runtime IDs from kernel-maintained cgroups or runtime-owned mounts."""
    cgroups = Path('/proc/self/cgroup').read_text()
    ids = set(re.findall(r'(?:/|docker-|cri-containerd-|crio-)([0-9a-f]{64})(?:\.scope)?(?:/|$)',
                         cgroups, flags=re.MULTILINE))
    for line in Path('/proc/self/mountinfo').read_text().splitlines():
        fields = line.split()
        if fields[4] in ('/etc/hostname', '/etc/hosts', '/etc/resolv.conf'):
            match = re.search(r'/containers/([0-9a-f]{64})/[^/]+$', fields[3])
            if match:
                ids.add(match[1])
    return ids


class DirectRequest(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def docker_inspect(route):
    connection = http.client.HTTPConnection('localhost', timeout=5)
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(5)
        sock.connect('/var/run/docker.sock')
        connection.sock = sock
        connection.request('GET', route)
        response = connection.getresponse()
        require(response.status == 200, 'local runtime inspection failed')
        return json.load(response)


def runtime_image(image):
    digest = image.rpartition('@')[2]
    require(re.fullmatch(r'sha256:[a-f0-9]{64}', digest), 'native runtime requires a digest-pinned image')
    ids = container_ids()
    require(len(ids) == 1, 'cannot identify the current container through the kernel')
    container_id, = ids
    if Path('/var/run/docker.sock').is_socket():
        container = docker_inspect('/containers/' + container_id + '/json')
        require(container['Id'] == container_id and container['State']['Running'], 'runtime container mismatch')
        image_id = container['Image']
        require(re.fullmatch(r'sha256:[a-f0-9]{64}', image_id), 'invalid runtime image ID')
        info = docker_inspect('/images/' + image_id + '/json')
        require(info['Id'] == image_id and image in info['RepoDigests'], 'runtime image digest mismatch')
        return {'image': image, 'runtime_image_digest': digest, 'container_id': container_id,
                'runtime': 'docker', 'image_config_digest': image_id,
                'image_revision': (info['Config'].get('Labels') or {}).get('org.opencontainers.image.revision')}
    # Kubernetes authenticates this request with the pod's projected service account.
    # List permission is unnecessary: query only this namespace and pod.
    sa = Path('/var/run/secrets/kubernetes.io/serviceaccount')
    namespace = (sa / 'namespace').read_text().strip()
    pod = os.environ.get('POD_NAME', socket.gethostname())
    require(all(re.fullmatch(r'[a-z0-9][a-z0-9.-]*', item) for item in (namespace, pod)), 'invalid pod identity')
    request = urllib.request.Request(f'https://kubernetes.default.svc/api/v1/namespaces/{namespace}/pods/{pod}',
                                     headers={'Authorization': 'Bearer ' + (sa / 'token').read_text().strip()})
    context = ssl.create_default_context(cafile=str(sa / 'ca.crt'))
    with urllib.request.build_opener(DirectRequest(), urllib.request.ProxyHandler({}),
                                     urllib.request.HTTPSHandler(context=context)).open(request, timeout=5) as response:
        info = json.load(response)
    matches = [s for s in info['status']['containerStatuses']
               if s['containerID'].partition('://')[2] == container_id and 'running' in s['state']]
    require(len(matches) == 1, 'current container missing from pod status')
    observed = matches[0]['imageID'].removeprefix('docker-pullable://')
    # A bare config digest is not a manifest digest. Require the runtime's pullable reference.
    require(observed.rpartition('@')[2] == digest, 'pod runtime image digest mismatch')
    return {'image': image, 'runtime_image_digest': digest, 'container_id': container_id,
            'runtime': 'kubernetes', 'pod_uid': info['metadata']['uid'], 'runtime_image_id': observed}


# Run metadata discovery in the exact interpreter that will launch the engine.
# Resolve the installed distribution's entry point instead of a PATH executable.
IDENTITY = """
import ast, importlib.metadata as md, json, pathlib, re, sys, sysconfig
dist = md.distribution(sys.argv[1])
revisions = set()
direct = json.loads(dist.read_text('direct_url.json') or '{}')
revision = direct.get('vcs_info', {}).get('commit_id')
if revision:
    revisions.add(revision)
for url in dist.metadata.get_all('Project-URL') or []:
    revisions.update(re.findall(r'/(?:tree|commit)/([a-f0-9]{40})(?:$|[/?#])', url))
for file in dist.files or ():
    module = sys.argv[1].replace('-', '_')
    if str(file) not in (f'{module}/_version.py', f'{module}/version.py'):
        continue
    for node in ast.parse(pathlib.Path(dist.locate_file(file)).read_text()).body:
        if isinstance(node, (ast.Assign, ast.AnnAssign)) and isinstance(node.value, ast.Constant):
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            if any(isinstance(t, ast.Name) and t.id in ('__commit_id__', 'git_version', '__git_version__')
                   for t in targets):
                revisions.add(str(node.value.value).removeprefix('g'))
provider = md.distribution('vllm')
scripts = [pathlib.Path(provider.locate_file(p)).resolve() for p in provider.files or ()
           if p.name == 'vllm' and p.parent.name == 'bin']
if len(scripts) != 1 or not scripts[0].is_file():
    raise ValueError('installed vllm console executable missing')
print(json.dumps({'version':dist.version, 'revisions':sorted(revisions), 'executable':str(scripts[0])}))
"""
ENTRY = ("import importlib.metadata as m,sys; "
         "ep,=[e for e in m.distribution('vllm').entry_points if e.group=='console_scripts' and e.name=='vllm']; "
         "sys.argv[0]='vllm'; sys.exit(ep.load()())")


def wheel_python(wheels, state):
    require(isinstance(wheels, list) and wheels, 'native wheels must be a nonempty list')
    cache = state / 'wheelhouse'
    cache.mkdir()
    requirements = []
    hashes = {}
    for pin in wheels:
        source = Path(pin['path'])
        require(source.is_absolute() and source.suffix == '.whl' and re.fullmatch(r'[\w.+-]+\.whl', source.name)
                and source.name not in hashes and re.fullmatch(r'[0-9a-f]{64}', pin['sha256']),
                'invalid or duplicate native wheel pin')
        target = cache / source.name
        shutil.copyfile(source, target)
        require(file_digest(target) == pin['sha256'], 'native wheel hash mismatch')
        requirements.append(f'{target.as_uri()} --hash=sha256:{pin["sha256"]}')
        hashes[source.name] = pin['sha256']
    lock = state / 'wheel-requirements.txt'
    lock.write_text('\n'.join(requirements) + '\n')
    subprocess.run([sys.executable, '-I', '-m', 'venv', state / 'venv'], check=True, env=server_environment())
    python = state / 'venv/bin/python'
    subprocess.run([python, '-I', '-m', 'pip', '--isolated', '--disable-pip-version-check', 'install',
                    '--no-index', '--no-cache-dir', '--no-deps', '--only-binary=:all:', '--require-hashes',
                    '-r', lock], check=True, stdout=sys.stderr, env=server_environment())
    # Direct-reference dependencies cannot trigger downloads during installation.
    # Verify the installed closure from local package metadata afterwards.
    subprocess.run([python, '-I', '-m', 'pip', '--isolated', 'check'], check=True, stdout=sys.stderr, env=server_environment())
    return python, hashes


# The controller starts this script with an isolated interpreter. Child
# processes inherit only the following operational inputs. In particular the
# loader, Python import system and engine plugin selection use no ambient flags.
def server_environment(cache=None):
    names = ('HOME', 'CUDA_VISIBLE_DEVICES', 'HF_HOME', 'HF_HUB_CACHE',
             'HF_HUB_OFFLINE', 'HF_TOKEN', 'HF_HUB_DISABLE_XET',
             'OMP_NUM_THREADS', 'NVIDIA_VISIBLE_DEVICES', 'NVIDIA_DRIVER_CAPABILITIES')
    result = {name: os.environ[name] for name in names if name in os.environ}
    result.update(PATH='/usr/local/cuda/bin:/usr/local/bin:/usr/bin:/bin',
                  LANG='C.UTF-8', PYTHONNOUSERSITE='1', PYTHONDONTWRITEBYTECODE='1',
                  TORCHINDUCTOR_WORKER_START='spawn')
    if cache:
        result['PYTHONPYCACHEPREFIX'] = str(cache)
    return result


def reference_module():
    # The isolated interpreter omits the script directory. Select the exact
    # helper next to this frozen launcher without searching ambient packages.
    import importlib.util
    spec = importlib.util.spec_from_file_location('native_oci_reference', Path(__file__).with_name('native_oci_reference.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


OCI_VERIFY_TIMEOUT = 1800


def measure_installed(reference, cache):
    oci = reference_module()
    probe = oci.bootstrap_command(reference, cache, ['-X', 'pycache_prefix=' + str(cache),
                                                      oci.__file__, '--verify-installed'])
    checked = subprocess.run(probe, input=json.dumps(reference), capture_output=True, text=True,
                             timeout=OCI_VERIFY_TIMEOUT, env=server_environment(cache))
    require(checked.returncode == 0, 'installed OCI engine file verification failed: ' + checked.stderr.strip())
    proof = json.loads(checked.stdout)
    oci.check_receipt(reference, proof)
    return proof


def server_command(args):
    if args.modality == 'exporter':
        path = args.binary.resolve(strict=True)
        require(re.fullmatch('[0-9a-f]{64}', args.sha256 or '') and file_digest(path) == args.sha256,
                'exporter hash mismatch')
        return [str(path), *args.flags], {'binary_sha256': args.sha256}
    config = json.loads(args.config.read_text())
    engine = 'vllm-omni' if args.modality == 'imagegen' else 'vllm'
    require(config['engine'] == engine, 'native engine does not match modality')
    require(re.fullmatch(r'[a-f0-9]{40}', config['source_revision']), 'invalid engine source revision')
    if engine == 'vllm-omni':
        require('--omni' in args.flags, 'catalog image-generation engine requires --omni')
    require(args.model and re.fullmatch(r'[a-f0-9]{40}', args.revision or ''), 'pinned model revision required')
    python = Path(sys.executable)
    launch_options = ['-I']
    bootstrap = ''
    if 'oci_reference' in config:
        native_oci_reference = reference_module()
        require('wheels' not in config, 'native serving must select one provenance method')
        reference = native_oci_reference.trusted(args.image, config, args.oci_layout)
        bootstrap_sha = hashlib.sha256(native_oci_reference.bootstrap_descriptor(reference)).hexdigest()
        if getattr(args, 'require_controller_bootstrap', False):
            require(os.environ.get('CERT_NATIVE_BOOTSTRAP_VERIFIED') == bootstrap_sha,
                    'native OCI start requires the verified controller bootstrap')
        # Rehash using the same isolated interpreter and import path as the server.
        # Source and extensions are authenticated; old bytecode caches are ignored.
        cache = args.state_dir / 'native-bytecode'
        cache.mkdir(mode=0o700)
        launch_options.extend(['-S', '-B', '-X', 'pycache_prefix=' + str(cache)])
        python = Path(native_oci_reference.check_interpreter(reference))
        bootstrap = 'import sys; sys.path[:] = ' + repr(native_oci_reference.runtime_paths(reference)) + '; '
        provenance = measure_installed(reference, cache)
        provenance['start_measurement_sha256'] = hashlib.sha256(native_oci_reference.encoded(provenance)).hexdigest()
        pin = config['oci_reference']
        reference_bytes = Path(pin['path']).read_bytes()
        require(hashlib.sha256(reference_bytes).hexdigest() == pin['sha256'] and json.loads(reference_bytes) == reference,
                'verified OCI reference changed during launch')
        with (args.state_dir / 'native-verification-reference.json').open('xb') as stream:
            stream.write(reference_bytes)
        provenance['reference_sha256'] = pin['sha256']
        if args.verify_runtime_image:
            provenance.update(runtime_image(args.image))
    elif 'wheels' in config:
        python, hashes = wheel_python(config['wheels'], args.state_dir)
        provenance = {'wheel_sha256': hashes}
    else:
        provenance = runtime_image(args.image)
    identity_args = [*launch_options, '-c', bootstrap + IDENTITY, engine]
    if 'oci_reference' in config:
        identity_command = native_oci_reference.bootstrap_command(reference, cache, identity_args)
    else:
        identity_command = [str(python), *identity_args]
    identity = json.loads(subprocess.check_output(identity_command, timeout=120, env=server_environment()))
    require(identity['version'] == config['version'], 'installed engine version mismatch')
    require(config['source_revision'] in [*identity['revisions'], provenance.get('image_revision'), provenance.get('source_revision')],
            'engine source revision not corroborated by installed package or runtime image')
    provenance.update(engine=engine, python=str(python.absolute()), version=identity['version'], source_revision=config['source_revision'],
                      executable=identity['executable'])
    blocked = {'--host', '--port', '--revision', '--model', '--uds', '--config'}
    require(all(flag.split('=')[0] not in blocked for flag in args.flags), 'native flags override a pinned field')
    engine_args = [*launch_options, '-c', bootstrap + ENTRY, 'serve', args.model, '--revision', args.revision,
                   '--host', '127.0.0.1', '--port', str(args.port), *args.flags]
    if 'oci_reference' in config:
        return native_oci_reference.bootstrap_command(reference, cache, engine_args), provenance
    return [str(python), *engine_args], provenance


def proc(pid):
    try:
        raw = Path(f'/proc/{pid}/stat').read_text()
        fields = raw.rsplit(')', 1)[1].split()
        return fields[0], int(fields[1]), int(fields[3]), int(fields[19])
    except (FileNotFoundError, ProcessLookupError):
        return None


def processes(record):
    # The kernel can recycle a session leader's PID after its session ends.
    # Sample the leader identity across the scan before trusting a numeric SID.
    start = record['start_ticks']
    leader = proc(record['pid'])
    observations = [leader]
    members = {}
    children = {}
    for directory in Path('/proc').iterdir():
        if directory.name.isdigit():
            pid = int(directory.name)
            stat = proc(pid)
            if pid == record['pid']:
                observations.append(stat)
            if stat and stat[0] != 'Z':
                children.setdefault(stat[1], []).append(pid)
                if stat[2] == record['pid']:
                    members[pid] = stat[3]
    observations.append(proc(record['pid']))
    replacement = min((stat[3] for stat in observations if stat and stat[3] != start), default=None)
    result = {pid for pid, born in members.items() if born >= start and (replacement is None or born < replacement)}
    # The leader is a Linux child subreaper. A worker that starts its own
    # session remains its descendant even after intermediate parents exit.
    pending = list(result)
    while pending:
        for child in children.get(pending.pop(), ()):
            if child not in result:
                result.add(child)
                pending.append(child)
    if record['cgroup']:
        group = Path(record['cgroup'])
        if group.exists():
            for membership in group.rglob('cgroup.procs'):
                result.update(int(pid) for pid in membership.read_text().split())
    return result


def listen_inodes(port):
    result = set()
    for table in ('tcp', 'tcp6'):
        path = Path('/proc/net') / table
        if path.exists():
            for line in path.read_text().splitlines()[1:]:
                fields = line.split()
                if fields[3] == '0A' and int(fields[1].split(':')[1], 16) == port:
                    result.add(fields[9])
    return result


def owns_listener(record):
    wanted = {f'socket:[{inode}]' for inode in listen_inodes(record['port'])}
    for pid in processes(record):
        with contextlib.suppress(FileNotFoundError, ProcessLookupError):
            for fd in Path(f'/proc/{pid}/fd').iterdir():
                with contextlib.suppress(FileNotFoundError, ProcessLookupError):
                    if os.readlink(fd) in wanted:
                        return True
    return False


def allocate_cgroup(owner):
    entry = next((line[3:] for line in Path('/proc/self/cgroup').read_text().splitlines()
                  if line.startswith('0::')), None)
    if entry is None:
        return None
    group = Path('/sys/fs/cgroup') / entry.lstrip('/') / ('bench-cert-' + owner)
    try:
        group.mkdir()
        return group
    except OSError as exc:
        if exc.errno in (errno.EROFS, errno.EPERM, errno.EACCES, errno.ENOENT):
            return None
        raise


def terminate(record, abrupt=False):
    for sig in ((signal.SIGKILL,) if abrupt else (signal.SIGTERM, signal.SIGKILL)):
        pids = processes(record)
        if not pids:
            break
        deadline = time.monotonic() + 5
        # Keep the subreaper alive until every worker (including detached
        # grandchildren) has exited. Recheck for forks during termination.
        while pids and time.monotonic() < deadline:
            for pid in pids - {record['pid']}:
                with contextlib.suppress(ProcessLookupError):
                    descriptor = os.pidfd_open(pid)
                    try:
                        if pid in processes(record):
                            signal.pidfd_send_signal(descriptor, sig)
                    finally:
                        os.close(descriptor)
            time.sleep(.1)
            pids = processes(record)
    remaining = sorted(processes(record))
    require(not remaining, 'owned native processes remain')
    if record['cgroup']:
        group = Path(record['cgroup'])
        if group.exists():
            for directory in sorted((p for p in group.rglob('*') if p.is_dir()), reverse=True):
                directory.rmdir()
            group.rmdir()
    listening = bool(listen_inodes(record['port']))
    require(not listening, 'native server port still has a listener')
    return {'owned_processes': remaining, 'listening': listening}


def ownership(args):
    record = json.loads((args.state_dir / 'native-ownership.json').read_text())
    require(record['owner'] == args.owner and record['port'] == args.port
            and record['boot_id'] == Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
            'native ownership or boot mismatch')
    if 'oci_reference_sha256' in record and getattr(args, 'require_controller_bootstrap', False):
        require(record.get('bootstrap_sha256') and record['bootstrap_sha256'] == os.environ.get('CERT_NATIVE_BOOTSTRAP_VERIFIED'),
                'native OCI lifecycle requires the verified controller bootstrap')
    return record


def cleanup(args):
    record = ownership(args)
    observed = terminate(record, args.operation == 'kill')
    if 'oci_reference_sha256' in record:
        failure = args.state_dir / 'native-verification-error.json'
        require(not failure.exists(), 'previous stop-time OCI verification failed for this generation')
        try:
            source = json.loads((args.state_dir / 'native-provenance.json').read_bytes())
            reference = (args.state_dir / 'native-verification-reference.json').read_bytes()
            require(hashlib.sha256(reference).hexdigest() == record['oci_reference_sha256'] == source['reference_sha256'],
                    'retained native OCI reference changed')
            observed['stop_measurement'] = measure_installed(json.loads(reference), args.state_dir / 'native-bytecode')
            reference_module().check_measurements(source, observed)
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
            write_json(failure, {'error': str(exc)})
            raise
    write_json(args.state_dir / 'native-cleanup.json', {'cleanup': 'verified', 'owner': args.owner,
               'pid': record['pid'], 'start_ticks': record['start_ticks'], 'port': args.port, **observed})


@contextlib.contextmanager
def locked(state):
    with (state / '.native-lock').open('a') as stream:
        fcntl.flock(stream, fcntl.LOCK_EX)
        yield


def supervise(command):
    # Linux PR_SET_CHILD_SUBREAPER reparents orphaned descendants here. Keep
    # the leader present until the last descendant exits, including setsid workers.
    if sys.stdin.buffer.read(1) != b'1':
        return 1
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) == -1:
        raise OSError(ctypes.get_errno(), 'cannot become a child subreaper')
    engine = subprocess.Popen(command, stdin=subprocess.DEVNULL)
    exit_code = 1
    while True:
        try:
            pid, status = os.wait()
        except ChildProcessError:
            break
        if pid == engine.pid:
            exit_code = os.waitstatus_to_exitcode(status)
            engine.returncode = exit_code
    return exit_code


def start(args):
    state = args.state_dir
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    with locked(state):
        require(not (state / 'native-ownership.json').exists(), 'refusing to reuse native server ownership')
        require(not listen_inodes(args.port), 'native server port is occupied')
        command, provenance = server_command(args)
        write_json(state / 'native-provenance.json', provenance)
        group = allocate_cgroup(args.owner)
        # The child cannot exec the engine before durable ownership and placement.
        # EOF on an interrupted parent makes the child exit without starting it.
        child = None
        try:
            with (state / 'native-server.log').open('xb') as log:
                cache = state / 'native-bytecode' if provenance.get('verification_method') == 'oci_engine_files' else None
                environment = server_environment(cache)
                supervisor = [sys.executable, '-I', '-S', __file__, '_supervise', *command]
                if cache:
                    retained = (state / 'native-verification-reference.json').read_bytes()
                    require(hashlib.sha256(retained).hexdigest() == provenance['reference_sha256'],
                            'retained native OCI reference changed')
                    supervisor = reference_module().bootstrap_command(json.loads(retained), cache,
                                                                      [__file__, '_supervise', *command])
                child = subprocess.Popen(supervisor, env=environment, stdin=subprocess.PIPE,
                                         stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
                if group:
                    (group / 'cgroup.procs').write_text(str(child.pid))
                record = {'pid': child.pid, 'start_ticks': proc(child.pid)[3],
                          'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
                          'port': args.port, 'owner': args.owner, 'cgroup': str(group) if group else None}
                if provenance.get('verification_method') == 'oci_engine_files':
                    record['oci_reference_sha256'] = provenance['reference_sha256']
                    record['bootstrap_sha256'] = hashlib.sha256(reference_module().bootstrap_descriptor(
                        json.loads(retained))).hexdigest()
                write_json(state / 'native-ownership.json', record)
                child.stdin.write(b'1')
                child.stdin.close()
        except BaseException:
            if child:
                child.kill()
                child.wait()
            if group:
                group.rmdir()
            raise
    try:
        deadline = time.monotonic() + args.timeout
        endpoint = '/metrics' if args.modality == 'exporter' else '/v1/models'
        opener = urllib.request.build_opener(DirectRequest(), urllib.request.ProxyHandler({}))
        while time.monotonic() < deadline:
            require(child.poll() is None, 'native engine exited before readiness; inspect native-server.log')
            if owns_listener(record):
                try:
                    with opener.open(f'http://127.0.0.1:{args.port}{endpoint}', timeout=3) as response:
                        if response.status == 200:
                            return
                except OSError:
                    pass
            time.sleep(.25)
        raise TimeoutError('native server readiness timeout')
    except BaseException:
        with locked(state):
            cleanup(args)
        child.wait(timeout=5)
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('operation', choices=('start', 'stop', 'status', 'logs', 'verify', 'kill'))
    parser.add_argument('--state-dir', type=Path, required=True)
    parser.add_argument('--owner', required=True)
    parser.add_argument('--port', type=int, required=True)
    parser.add_argument('--config', type=Path)
    parser.add_argument('--oci-layout', type=Path, help='replay a custom engine reference against local OCI blobs')
    parser.add_argument('--verify-runtime-image', action='store_true',
                        help='also require independently observed runtime image identity for the file-reference route')
    parser.add_argument('--revision')
    parser.add_argument('--model')
    parser.add_argument('--image')
    parser.add_argument('--binary', type=Path)
    parser.add_argument('--sha256')
    parser.add_argument('--modality', choices=('llm', 'asr', 'vlm', 'imagegen', 'exporter'), default='llm')
    parser.add_argument('--timeout', type=int, default=1800)
    argv = sys.argv[1:]
    separator = argv.index('--') if '--' in argv else len(argv)
    args = parser.parse_args(argv[:separator])
    args.flags = argv[separator + 1:]
    args.require_controller_bootstrap = True
    args.state_dir = args.state_dir.resolve()
    require(re.fullmatch(r'[a-f0-9]{32}', args.owner) and 0 < args.port < 65536, 'invalid native owner or port')
    if args.operation == 'start':
        start(args)
        return
    with locked(args.state_dir):
        record = ownership(args)
        if args.operation in ('stop', 'kill'):
            cleanup(args)
        elif args.operation == 'verify':
            require(not processes(record) and not listen_inodes(args.port), 'native cleanup verification failed')
            receipt = args.state_dir / 'native-cleanup.json'
            require(receipt.is_file(), 'missing native cleanup receipt')
            if 'oci_reference_sha256' in record:
                require(not (args.state_dir / 'native-verification-error.json').exists(),
                        'previous stop-time OCI verification failed for this generation')
                source = json.loads((args.state_dir / 'native-provenance.json').read_bytes())
                reference_module().check_measurements(source, json.loads(receipt.read_bytes()))
        elif args.operation == 'status':
            require(owns_listener(record), 'native server is not listening')
        else:
            with (args.state_dir / 'native-server.log').open('rb') as stream:
                shutil.copyfileobj(stream, sys.stdout.buffer)


if __name__ == '__main__':
    try:
        if sys.argv[1:2] == ['_supervise']:
            sys.exit(supervise(sys.argv[2:]))
        main()
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        sys.exit(f'native server failed: {exc}')
