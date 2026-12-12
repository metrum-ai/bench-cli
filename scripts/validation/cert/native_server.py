# Copyright (c) 2026 Metrum AI, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Launch and attest release certification servers directly in a Linux runtime."""
import argparse
import contextlib
import ctypes
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request



def require(ok, message):
    if not ok:
        raise ValueError(message)


def write_json(path, value):
    with tempfile.NamedTemporaryFile(mode='w', dir=path.parent, prefix='.' + path.name + '-', delete=False) as stream:
        temporary = Path(stream.name)
        try:
            json.dump(value, stream, indent=2)
            stream.write('\n')
            stream.flush()
            os.fsync(stream.fileno())
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def file_digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


class DirectRequest(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


ENTRY = ("import importlib.metadata as m,sys; "
         "ep,=[e for e in m.distribution('vllm').entry_points if e.group=='console_scripts' and e.name=='vllm']; "
         "sys.argv[0]='vllm'; sys.exit(ep.load()())")


def create_home(state, owner):
    require(re.fullmatch('[0-9a-f]{32}', owner), 'invalid native home owner')
    require(state.resolve() == state, 'redirected native home root')
    state.mkdir(mode=0o700, exist_ok=True)
    require(state.resolve(strict=True) == state, 'redirected native home root')
    home = state / ('home-' + owner)
    home.mkdir(mode=0o700)
    return home


def home_identity(home):
    require(home.resolve(strict=True) == home, 'redirected native home')
    info = home.stat()
    require(stat.S_ISDIR(info.st_mode), 'invalid native home')
    return [info.st_dev, info.st_ino]


def jit_hashes(home):
    """Retain file hashes from JIT caches; skip model weights and external links."""
    result = {}
    cache = home / '.cache'
    if cache.is_symlink():
        return result
    def walk_error(exc):
        raise exc

    for engine in ('flashinfer', 'triton', 'torchinductor', 'torch_extensions', 'vllm'):
        root = cache / engine
        if not root.exists() or root.is_symlink():
            continue
        for directory, _, files in os.walk(root, onerror=walk_error, followlinks=False):
            for name in files:
                path = Path(directory) / name
                if stat.S_ISREG(path.lstat().st_mode):
                    result[str(path.relative_to(home))] = file_digest(path)
    return dict(sorted(result.items()))


# The controller starts this script with an isolated interpreter. Child
# processes inherit only the following operational inputs. In particular the
# loader, Python import system and engine plugin selection use no ambient flags.
def server_environment(venv=None, home=None):
    names = ('CUDA_VISIBLE_DEVICES', 'HF_HOME', 'HF_HUB_CACHE',
             'HF_HUB_OFFLINE', 'HF_TOKEN', 'HF_HUB_DISABLE_XET',
             'OMP_NUM_THREADS', 'NVIDIA_VISIBLE_DEVICES', 'NVIDIA_DRIVER_CAPABILITIES')
    result = {name: os.environ[name] for name in names if name in os.environ}
    result.update(PATH='/usr/local/bin:/usr/bin:/bin',
                  LANG='C.UTF-8', PYTHONNOUSERSITE='1', PYTHONDONTWRITEBYTECODE='1',
                  TORCHINDUCTOR_WORKER_START='spawn')
    require(venv is None or home is not None, 'engine needs a private state directory')
    if home is not None:
        cache = home / '.cache'
        result.update(HOME=str(home), XDG_CACHE_HOME=str(cache),
                      TRITON_CACHE_DIR=str(cache / 'triton'),
                      TORCHINDUCTOR_CACHE_DIR=str(cache / 'torchinductor'),
                      VLLM_CACHE_ROOT=str(cache / 'vllm'),
                      VLLM_ASSETS_CACHE=str(cache / 'vllm/assets'),
                      VLLM_CONFIG_ROOT=str(home / '.config/vllm'))
    if venv is not None:
        toolkit = venv / 'lib/python3.12/site-packages/nvidia/cu13'
        compiler = toolkit / 'bin/nvcc'
        require(compiler.resolve(strict=True) == compiler and os.access(compiler, os.X_OK),
                'locked CUDA compiler missing or redirected')
        path = os.pathsep.join((str(venv / 'bin'), str(toolkit / 'bin'), result['PATH']))
        require(shutil.which('nvcc', path=path) == str(compiler), 'foreign nvcc in engine PATH')
        # FlashInfer links with -lcudart and -lcuda. Wheels and runtime-only
        # driver installations may ship only their versioned shared objects.
        lib = home / 'link'
        lib.mkdir()
        (lib / 'libcudart.so').symlink_to((toolkit / 'lib/libcudart.so.13').resolve(strict=True))
        (lib / 'libcuda.so').write_text('INPUT ( -l:libcuda.so.1 )\n')
        result.update(VIRTUAL_ENV=str(venv), PATH=path, CUDA_HOME=str(toolkit),
                      FLASHINFER_NVCC=str(compiler), LIBRARY_PATH=str(lib))
    return result


def runtime_module():
    # Isolated Python excludes the harness directory from module lookup.
    import importlib.util
    spec = importlib.util.spec_from_file_location('native_venv', Path(__file__).with_name('native_venv.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def build_runtime(state, config):
    """Build once for a lane, then verify its lock and inventory on every restart."""
    module = runtime_module()
    lane = os.environ.get('CERT_NATIVE_ROOT')
    if not lane:
        return module.build(state / 'runtime', config)
    lane = Path(lane).resolve(strict=True)
    require(state.name == 'server' and state.parent.parent == lane
            and re.fullmatch(r'(primary|second|vlm)-[0-9]{4}', state.parent.name),
            'server generation is outside its native lane')
    runtime = lane / 'runtime'
    marker = lane / 'runtime-install.json'
    with locked(lane):
        if marker.exists():
            previous = json.loads(marker.read_bytes())
            if previous != {'building': True}:
                current = module.inspect(runtime, config)
                require(current == previous, 'native lane runtime provenance changed')
                return current
            # This harness created the directory during an interrupted build.
            if runtime.exists():
                shutil.rmtree(runtime)
        else:
            require(not os.path.lexists(runtime), 'refusing an existing native lane runtime')
            write_json(marker, {'building': True})
        proof = module.build(runtime, config)
        write_json(marker, proof)
        return proof


def server_command(args):
    require(not os.path.lexists('/etc/ld.so.preload'), 'system loader preload is present')
    if args.modality == 'exporter':
        path = args.binary.resolve(strict=True)
        require(re.fullmatch('[0-9a-f]{64}', args.sha256 or '') and file_digest(path) == args.sha256,
                'exporter hash mismatch')
        return [str(path), *args.flags], {'binary_sha256': args.sha256}
    config = json.loads(args.config.read_text())
    engine = 'vllm-omni' if args.modality == 'imagegen' else 'vllm'
    require(config['engine'] == engine, 'native engine does not match modality')
    if engine == 'vllm-omni':
        require('--omni' in args.flags, 'catalog image-generation engine requires --omni')
    require(args.model and re.fullmatch(r'[a-f0-9]{40}', args.revision or ''), 'pinned model revision required')
    blocked = {'--host', '--port', '--revision', '--model', '--uds', '--config'}
    options = [flag.partition('=')[0] for flag in args.flags if flag.startswith('--')]
    require(not any(name.startswith(option) for option in options for name in blocked),
            'native flags override a pinned field')
    provenance = build_runtime(args.state_dir, config)
    command = [provenance['python'], '-I', '-B', '-c', ENTRY, 'serve', args.model, '--revision', args.revision,
               '--host', '127.0.0.1', '--port', str(args.port), *args.flags]
    return command, provenance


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


def signal_owned_worker(pid, sig, record):
    libc = ctypes.CDLL(None, use_errno=True)
    try:
        open_fd, send = libc.pidfd_open, libc.pidfd_send_signal
    except AttributeError as exc:
        raise ValueError('native cleanup requires libc pidfd_open and pidfd_send_signal') from exc
    fd = open_fd(pid, 0)
    if fd < 0:
        error = ctypes.get_errno()
        raise OSError(error, f'pidfd_open: {os.strerror(error)}')
    try:
        if pid not in processes(record):
            return None
        if send(fd, sig, None, 0) < 0:
            error = ctypes.get_errno()
            raise OSError(error, f'pidfd_send_signal: {os.strerror(error)}')
        return 'pidfd'
    finally:
        os.close(fd)


def terminate(record, abrupt=False):
    methods = set()
    for sig in ((signal.SIGKILL,) if abrupt else (signal.SIGTERM, signal.SIGKILL)):
        pids = processes(record)
        if not pids:
            break
        deadline = time.monotonic() + (30 if sig == signal.SIGTERM else 5)
        signaled = set()
        # Keep the subreaper alive until every worker (including detached
        # grandchildren) has exited. Recheck for forks during termination.
        while pids and time.monotonic() < deadline:
            for pid in pids - {record['pid']}:
                with contextlib.suppress(ProcessLookupError):
                    observed = proc(pid)
                    if observed and (pid, observed[3]) not in signaled:
                        method = signal_owned_worker(pid, sig, record)
                        if method:
                            methods.add(method)
                            signaled.add((pid, observed[3]))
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
    return {'owned_processes': remaining, 'listening': listening, 'signal_methods': sorted(methods),
            'process_tracking': 'cgroup-and-subreaper' if record['cgroup'] else 'session-and-subreaper-only'}


def ownership(args):
    record = json.loads((args.state_dir / 'native-ownership.json').read_text())
    require(record['owner'] == args.owner and record['port'] == args.port
            and record['boot_id'] == Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
            'native ownership or boot mismatch')
    return record


def check_cleanup_receipt(path, record):
    # Never promote or trust a redirected receipt, including a broken symlink.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'rb') as stream:
        require(stat.S_ISREG(os.fstat(stream.fileno()).st_mode), 'invalid native cleanup receipt file')
        saved = json.load(stream)
    require(all(saved.get(key) == record[key] for key in ('owner', 'pid', 'start_ticks', 'port')) and
            saved.get('cleanup') == 'verified' and saved.get('owned_processes') == [] and
            saved.get('listening') is False, 'native cleanup receipt mismatch')
    if 'home_identity' in record:
        tracking = 'cgroup-and-subreaper' if record['cgroup'] else 'session-and-subreaper-only'
        require(saved.get('home_identity') == record['home_identity'] and
                saved.get('signal_methods') in ([], ['pidfd']) and saved.get('process_tracking') == tracking,
                'native cleanup ownership mismatch')
        hashes = saved.get('jit_files')
        require(isinstance(hashes, dict) and all(Path(name).parts[:1] == ('.cache',) and
                '..' not in Path(name).parts and isinstance(digest, str) and re.fullmatch('[0-9a-f]{64}', digest)
                for name, digest in hashes.items()), 'invalid native JIT evidence')


def cleanup(args):
    record = ownership(args)
    observed = terminate(record, args.operation == 'kill')
    receipt = args.state_dir / 'native-cleanup.json'
    pending = args.state_dir / 'native-cleanup-pending.json'
    home = args.state_dir / 'native-state' / ('home-' + args.owner)
    bound_home = 'home_identity' in record
    # Retain the measured signal methods and JIT hashes across a partial
    # deletion or a repeat stop after the private home has already gone.
    if bound_home:
        require(home.parent.resolve(strict=True) == home.parent, 'redirected native home root')
    if os.path.lexists(receipt):
        check_cleanup_receipt(receipt, record)
        require(not os.path.lexists(pending), 'conflicting native cleanup receipts')
        require(not bound_home or not os.path.lexists(home), 'native home remains after cleanup')
        return
    if bound_home and os.path.lexists(home):
        require(home_identity(home) == record['home_identity'], 'native home identity changed')
    if os.path.lexists(pending):
        check_cleanup_receipt(pending, record)
    else:
        hashes = {}
        if bound_home:
            require(home.is_dir(), 'owned native home missing before hashing')
            hashes = jit_hashes(home)
        saved = {'cleanup': 'verified', 'owner': args.owner, 'pid': record['pid'],
                 'start_ticks': record['start_ticks'], 'port': args.port, 'jit_files': hashes, **observed}
        if bound_home:
            saved['home_identity'] = record['home_identity']
        write_json(pending, saved)
    if bound_home and os.path.lexists(home):
        shutil.rmtree(home)
    pending.replace(receipt)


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


def check_platform(state):
    root = os.environ.get('CERT_NATIVE_ROOT') or state
    subprocess.run(['/bin/bash', '-p', Path(__file__).with_name('native_integrity.sh'),
                    'platform', root, 'refresh'], check=True)


def start(args):
    state = args.state_dir
    check_platform(state)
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
        home = None
        try:
            with (state / 'native-server.log').open('xb') as log:
                venv = Path(provenance['python']).parent.parent if 'python' in provenance else None
                home = create_home(state / 'native-state', args.owner)
                identity = home_identity(home)
                environment = server_environment(venv, home)
                if venv:
                    log.write(f"native nvcc: {environment['FLASHINFER_NVCC']}\n".encode())
                    log.flush()
                supervisor = [sys.executable, '-I', '-S', '-B', __file__, '_supervise', *command]
                child = subprocess.Popen(supervisor, env=environment, stdin=subprocess.PIPE,
                                         stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
                if group:
                    (group / 'cgroup.procs').write_text(str(child.pid))
                record = {'pid': child.pid, 'start_ticks': proc(child.pid)[3],
                          'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
                          'port': args.port, 'owner': args.owner, 'home_identity': identity,
                          'cgroup': str(group) if group else None}
                write_json(state / 'native-ownership.json', record)
                child.stdin.write(b'1')
                child.stdin.close()
        except BaseException as primary:
            if (state / 'native-ownership.json').exists():
                try:
                    if child.stdin and not child.stdin.closed:
                        child.stdin.close()
                    cleanup(args)
                except Exception as exc:
                    primary.add_note(f'native cleanup after launch failure: {exc}')
                raise
            if child:
                try:
                    child.kill()
                    child.wait(timeout=5)
                except Exception as exc:
                    primary.add_note(f'native supervisor cleanup failed: {exc}')
            if home is not None and (child is None or child.poll() is not None):
                try:
                    require(home_identity(home) == identity, 'native home identity changed')
                    shutil.rmtree(home)
                except Exception as exc:
                    primary.add_note(f'native home cleanup failed: {exc}')
            if group:
                try:
                    group.rmdir()
                except Exception as exc:
                    primary.add_note(f'native cgroup cleanup failed: {exc}')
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
    except BaseException as primary:
        try:
            with locked(state):
                cleanup(args)
        except Exception as exc:
            primary.add_note(f'native cleanup after readiness failure: {exc}')
        try:
            child.wait(timeout=5)
        except Exception as exc:
            primary.add_note(f'waiting for native supervisor after cleanup failed: {exc}')
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('operation', choices=('start', 'stop', 'status', 'logs', 'verify', 'kill'))
    parser.add_argument('--state-dir', type=Path, required=True)
    parser.add_argument('--owner', required=True)
    parser.add_argument('--port', type=int, required=True)
    parser.add_argument('--config', type=Path)
    parser.add_argument('--revision')
    parser.add_argument('--model')
    parser.add_argument('--binary', type=Path)
    parser.add_argument('--sha256')
    parser.add_argument('--modality', choices=('llm', 'asr', 'vlm', 'imagegen', 'exporter'), default='llm')
    parser.add_argument('--timeout', type=int, default=1800)
    argv = sys.argv[1:]
    separator = argv.index('--') if '--' in argv else len(argv)
    args = parser.parse_args(argv[:separator])
    args.flags = argv[separator + 1:]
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
            require(os.path.lexists(receipt), 'missing native cleanup receipt')
            check_cleanup_receipt(receipt, record)
            if 'home_identity' in record:
                root = args.state_dir / 'native-state'
                require(root.resolve(strict=True) == root, 'redirected native home root')
                require(not os.path.lexists(root / ('home-' + args.owner)),
                        'native home remains after cleanup')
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
    except (AttributeError, OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        sys.exit('\n'.join([f'native server failed: {exc}', *getattr(exc, '__notes__', [])]))
