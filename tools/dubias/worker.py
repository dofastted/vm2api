"""Offline Dubias scoring. The gateway alone performs model requests.

The process runs once to preflight the scorer and generate a round, then exits.
A second invocation receives only the three synthetic final answers on stdin.
No request context, credentials, user traffic, saved samples or model API client.
"""
import ctypes
import errno
import gzip
import hashlib
import json
import math
import os
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
DETECTOR_SHA = '3910a6041914fdcee18b55bbd7e210a1d59164087365d81e934023549a8b0a82'
COMPRESSED_SHA = 'b593a6d57843c72a9a84932f25e2911ad6881a747a95732dbe5f9ef552b9b924'
BANK_SHA = '589eeeedca7dd141f8b9f5eac23224ff4663f789f86eb104fb6c6f4c3a2831d0'
REVISION = '567fb2bf'
COUNT = 89


def require(ok):
    if not ok:
        raise ValueError('invalid local scorer state')


def isolate():
    import resource
    os.closerange(3, min(2**31-1, os.sysconf('SC_OPEN_MAX')))
    os.environ.clear()
    os.environ.update(OPENBLAS_NUM_THREADS='1', OMP_NUM_THREADS='1', MKL_NUM_THREADS='1',
                      LC_ALL='C.UTF-8', HOME='/nonexistent')
    os.chdir('/')
    if os.geteuid() == 0:
        os.setgroups([])
        os.setgid(65534)
        os.setuid(65534)
    require(os.geteuid() != 0 and os.getegid() != 0)
    for key, value in [(resource.RLIMIT_CORE, 0), (resource.RLIMIT_FSIZE, 0),
                       (resource.RLIMIT_NOFILE, 64), (resource.RLIMIT_CPU, 6),
                       (resource.RLIMIT_AS, 512 * 1024 * 1024)]:
        resource.setrlimit(key, (value, value))
    # Deny networking and subprocesses at the kernel boundary before loading
    # any model code. The pinned Linux image includes libseccomp.so.2.
    try:
        sec = ctypes.CDLL('libseccomp.so.2')
    except OSError:
        return
    sec.seccomp_init.restype = ctypes.c_void_p
    ctx = ctypes.c_void_p(sec.seccomp_init(0x7fff0000))  # SCMP_ACT_ALLOW
    require(ctx.value)
    for name in ('socket', 'socketpair', 'connect', 'bind', 'sendmsg', 'sendto',
                 'execve', 'execveat', 'fork', 'vfork', 'clone', 'clone3', 'ptrace',
                 'io_uring_setup', 'process_vm_readv', 'process_vm_writev'):
        number = sec.seccomp_syscall_resolve_name(name.encode('ascii'))
        if number < 0 and name in ('fork', 'vfork'):
            continue  # aarch64 has neither; clone and clone3 are denied as well
        require(number >= 0 and sec.seccomp_rule_add(ctx, 0x50000 | errno.EPERM, number, 0) == 0)
    require(sec.seccomp_load(ctx) == 0)
    sec.seccomp_release(ctx)
    import socket
    try:
        socket.socket().close()
    except PermissionError:
        return
    raise ValueError('network isolation unavailable')


def digest(data):
    return hashlib.sha256(data).hexdigest()


def scorer_for(bank_path, detector_path):
    from lmfpd._analysis import Scorer
    from lmfpd._codec import decode_detector
    raw = bank_path.read_bytes()
    require(digest(raw) == BANK_SHA)
    bank = json.loads(raw)
    models = {m['id'] for m in bank['models']}
    require(len(models) == len(bank['models']) == COUNT)
    packed = detector_path.read_bytes()
    require(digest(packed) == COMPRESSED_SHA)
    binary = gzip.decompress(packed)
    require(digest(binary) == DETECTOR_SHA)
    scorer = Scorer(bank, decode_detector(binary))
    require(scorer.calibration and math.isfinite(scorer.ranker.tau) and scorer.ranker.tau > 0)
    return scorer, models


def score(scorer, models, target, samples):
    from lmfpd._features import parse_numbers
    require(target in models and target.startswith('gpt-'))
    require(type(samples) is list and len(samples) == 3)
    for row in samples:
        require(set(row) == {'text', 'expected_count'} and type(row['text']) is str
                and 0 < len(row['text']) <= 16384 and type(row['expected_count']) is int
                and 292 <= row['expected_count'] <= 332)
    require(len({x['expected_count'] for x in samples}) == 3)
    # Different formatting, repeated replies or one truncated copy of another
    # must not count as independent answers. Compare only the scored prefix.
    numbers = [parse_numbers(x['text'])[:x['expected_count']] for x in samples]
    accepted = sum(len(seq) >= math.ceil(x['expected_count'] * .55)
                   for x, seq in zip(samples, numbers))
    result = dict(valid=accepted, bank=REVISION, candidates=COUNT)
    if accepted != 3:
        return dict(result, code='too_short')
    for i in range(3):
        for j in range(i):
            n = min(len(numbers[i]), len(numbers[j]))
            if numbers[i][:n] == numbers[j][:n]:
                return dict(result, code='duplicate', valid=2)
    answer = scorer.analyze(samples, strict=False)
    if answer['decision'] != 'scored' or answer['used_outputs'] != 3:
        return dict(result, code='no_ranking')
    if answer['probability_status'] != 'reference_calibrated' or not answer['calibration']:
        return dict(result, code='uncalibrated')
    ranked = answer['results']
    require(len(ranked) == COUNT and {m['model'] for m in ranked} == models)
    require(all(math.isfinite(m['score']) and 0 <= m['probability'] <= 1 for m in ranked))
    require(abs(sum(m['probability'] for m in ranked) - 1) < 1e-6)
    rank = next(i for i, item in enumerate(ranked, 1) if item['model'] == target)
    return dict(result, code='ranked', prediction=ranked[0]['model'],
                confidence=ranked[0]['probability'], target_rank=rank,
                target_probability=ranked[rank - 1]['probability'])


def main():
    isolate()
    sys.path.insert(0, str(HERE))
    from lmfpd._challenge import generate_challenges
    require(len(sys.argv) == 1)
    env_dir = os.environ.get('KIN_DUBIAS_ASSETS_DIR')
    candidates = []
    if env_dir:
        candidates.append(Path(env_dir))
    candidates.extend([HERE, HERE.parents[1] / 'web' / 'vendor' / 'dubias'])
    bank_path = detector_path = None
    for base in candidates:
        b = base / 'bank.json'
        d = base / 'detector.bin'
        if not d.is_file() and (base.parent / 'web/dist/assets').is_dir():
            found = list((base.parent / 'web/dist/assets').glob('detector-*.bin'))
            if len(found) == 1:
                d = found[0]
        if b.is_file() and d.is_file():
            bank_path, detector_path = b, d
            break
    require(bank_path is not None and detector_path is not None)
    scorer, models = scorer_for(bank_path, detector_path)
    raw = sys.stdin.buffer.read(320001)
    require(0 < len(raw) <= 320000)
    task = json.loads(raw)
    model = task['model']
    if model not in models or not model.startswith('gpt-'):
        return {'code': 'unsupported'}
    if set(task) == {'model'}:
        # Run all scoring stages on the SDK reference before spending a request.
        selftest = HERE / 'selftest.json'
        if selftest.is_file():
            sample = json.loads(selftest.read_bytes())
        else:
            sample = json.loads((HERE / 'reference.json').read_bytes())['samples']
        known = score(scorer, models, 'gpt-6.3-astra', sample)
        require(known['code'] == 'ranked' and known['target_rank'] == 1
                and known['confidence'] > .95 and known['valid'] == 3)
        return dict(code='ready', bank=REVISION, candidates=COUNT,
                    challenges=[dict(prompt=x['prompt'], expected_count=x['expected_count'])
                                for x in generate_challenges(3)])
    require(set(task) == {'model', 'samples'})
    return score(scorer, models, model, task['samples'])


if __name__ == '__main__':
    try:
        reply = main()
        print(json.dumps(reply, ensure_ascii=False, allow_nan=False, separators=(',', ':')))
    except Exception:
        # Never log questions, raw replies, or tracebacks with caller context.
        print('{"code":"unavailable"}')
        raise SystemExit(1)
