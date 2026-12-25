#!/usr/bin/env python3
"""Exercise the real candidate artifact verifier, including negative ZIP cases."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import warnings
import zipfile


def sha(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def main():
    archive, checksum, manifest = map(Path, sys.argv[1:])
    record = json.loads(manifest.read_text())
    base = [sys.executable, str(Path(__file__).with_name('verify-release-candidate.py')),
            '--source-sha', subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip(),
            '--version', record['version'], '--archive-sha256', sha(archive),
            '--run-id', record['ci_run_id']]
    # In CI the approved run ID comes from the task environment, not the manifest.
    assert record['ci_run_id'] == os.environ.get('GITHUB_RUN_ID', record['ci_run_id'])
    subprocess.run(base + ['--archive', str(archive), '--checksum', str(checksum),
                           '--manifest', str(manifest)], check=True)
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'artifact.zip'
        def build(members, identity=None, extra=None):
            with zipfile.ZipFile(path, 'w', compression=zipfile.ZIP_STORED) as z:
                for member in members:
                    if member == manifest and identity is not None:
                        z.writestr(member.name, identity)
                    else:
                        z.write(member, member.name)
                if extra is not None:
                    z.writestr(extra, 'unexpected')

        def check(label, success, digest=None, override=None):
            args=base + ['--artifact-zip', str(path), '--artifact-sha256', digest or sha(path)]
            if override:
                setting, value = override
                args[args.index(setting) + 1] = value
            result=subprocess.run(args, capture_output=True, text=True)
            if (result.returncode == 0) != success:
                raise AssertionError(f'{label}: {result.stdout} {result.stderr}')
            print(f'{label}: PASS')

        members=[archive, checksum, manifest]
        build(members)
        check('three-file original artifact layout', True)
        check('outer SHA mismatch', False, digest='0'*64)
        check('inner SHA mismatch', False, override=('--archive-sha256','0'*64))
        check('wrong workflow run', False, override=('--run-id','999999999999999'))
        build(members[:2])
        check('missing manifest', False)
        with warnings.catch_warnings():
            warnings.simplefilter('ignore', UserWarning)
            build([archive, checksum, manifest, manifest])
        check('duplicate ZIP member', False)
        build(members, extra='unrelated')
        check('extra member', False)
        build(members, extra='../escape')
        check('unsafe extra member', False)
        check('invalid version path', False, override=('--version','../../evil'))
        for field, value in [('source_sha','0'*40),('binary_sha256','0'*64),('archive_bytes',False),
                             ('ci_run_id','999999999999999')]:
            build(members, json.dumps({**record,field:value}))
            check(f'tampered {field}', False)
        build(members, manifest.read_text().rstrip()[:-1] + ', "version": "0.3.2"}')
        check('duplicate manifest key', False)


if __name__ == '__main__':
    main()
