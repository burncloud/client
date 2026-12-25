#!/usr/bin/env python3
"""Exercise actual embedding and failure paths under QEMU, not physical CPUs.

Text inference remains in native CPU acceptance; full text emulation can be
orders of magnitude slower and is not a launch-throughput measurement.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
import tempfile

EMBED_SHA = '797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662'


def file_sha(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def run(args, root, cpu, command):
    env = {k: v for k, v in os.environ.items()
           if not k.lower().startswith(('burncloud_', 'olama_', 'ollama_'))}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root / 'config'),
               XDG_DATA_HOME=str(root / 'data'), XDG_CACHE_HOME=str(root / 'cache'),
               BURNCLOUD_MODELS=str(root / 'models'), BURNCLOUD_HOST='127.0.0.1:0',
               BURNCLOUD_REGISTRY='off', BURNCLOUD_P2P='off',
               BURNCLOUD_NUM_THREAD='1', TOKIO_WORKER_THREADS='2')
    return subprocess.run([str(args.qemu), '-cpu', cpu, str(args.binary), *command],
                          env=env, text=True, capture_output=True, timeout=120, check=False)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    for path in ('qemu', 'binary', 'embed'):
        ap.add_argument('--' + path, type=Path, required=True)
    args = ap.parse_args()
    for name in ('qemu', 'binary', 'embed'):
        setattr(args, name, getattr(args, name).resolve(strict=True))
    assert file_sha(args.embed) == EMBED_SHA
    negative = [('Nehalem', 'AVX'), ('SandyBridge', 'FMA')]
    negative += [('Haswell-noTSX,-' + flag, label) for flag, label in (
        ('sse4.2', 'SSE4.2'), ('avx', 'AVX'), ('avx2', 'AVX2'),
        ('fma', 'FMA'), ('f16c', 'F16C'), ('bmi2', 'BMI2'))]
    with tempfile.TemporaryDirectory(prefix='burncloud-cpu-isa-') as temp:
        root = Path(temp)
        for cpu, label in negative:
            version = run(args, root, cpu, ['--version'])
            assert version.returncode == 0 and 'burncloud ' in version.stdout, (cpu, version)
            for cmd in (['check-cpu'], ['serve'], ['infer', str(args.embed), 'hello', '--embed',
                                     '--sha256', EMBED_SHA, '--json']):
                result = run(args, root, cpu, cmd)
                assert result.returncode == 1, (cpu, cmd[0], result)
                assert 'unsupported x86-64 inference CPU: missing ' in result.stderr, (cpu, result)
                missing = result.stderr.split('unsupported x86-64 inference CPU: missing ', 1)[1]
                assert label in missing.split(' (requires ', 1)[0].split(', '), (cpu, result)
                assert not (root / 'models').exists(), (cpu, 'unexpected model state')
            print(f'{cpu}: version and safe check-cpu/infer/serve failure PASS', flush=True)
        cpu = 'Haswell-noTSX'
        preflight = run(args, root, cpu, ['check-cpu'])
        assert preflight.returncode == 0 and 'inference=true' in preflight.stdout, preflight
        embed = run(args, root, cpu, ['infer', str(args.embed), 'hello', '--embed',
                                      '--sha256', EMBED_SHA, '--json'])
        assert embed.returncode == 0, embed
        vectors = json.loads(embed.stdout)['embeddings']
        assert len(vectors) == 1 and len(vectors[0]) == 384 and all(map(math.isfinite, vectors[0]))
        print(f'{cpu}: real 384 finite embedding dimensions PASS; candidate SHA256={file_sha(args.binary)}')


if __name__ == '__main__':
    main()
