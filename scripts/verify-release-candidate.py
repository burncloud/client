#!/usr/bin/env python3
"""Validate exact BurnCloud Node CPU release bytes without running a binary."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import tarfile


def file_sha(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def verify(archive, checksum, source, version, expected_archive):
    require(re.fullmatch(r'[0-9a-f]{40}', source), 'expected exact source commit')
    require(re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+', version), 'expected a version')
    require(re.fullmatch(r'[0-9a-f]{64}', expected_archive), 'expected independently recorded archive SHA-256')
    root = f'burncloud-node-{version}-linux-x86_64'
    require(archive.name == root + '.tar.gz', 'archive filename and version differ')
    require(checksum.is_file() and archive.is_file(), 'missing archive or checksum')
    actual = file_sha(archive)
    require(actual == expected_archive, 'archive digest mismatch')
    require(checksum.read_text(encoding='utf-8').split() == [actual, archive.name], 'packaged checksum mismatch')
    with tarfile.open(archive, 'r:gz') as tar:
        names = {}
        total = 0
        for item in tar:
            name = item.name.rstrip('/')
            require(name == root or name.startswith(root + '/'), 'unexpected archive root')
            parts = name.split('/')
            require(all(x and x not in ('.', '..') for x in parts), 'unsafe archive path')
            require(name not in names and (item.isdir() or item.isreg()), 'duplicate or non-regular archive member')
            require(len(names) < 300 and 0 <= item.size <= 128 * 1024 * 1024, 'unexpected archive size/member count')
            total += item.size
            require(total <= 256 * 1024 * 1024, 'expanded package too large')
            names[name] = item
        def read(name, limit):
            member = names.get(root + '/' + name)
            require(member is not None and member.isreg() and member.size <= limit, 'missing or oversized ' + name)
            with tar.extractfile(member) as f:
                return f.read()
        metadata_raw = read('BUILD-INFO', 4096).decode('utf-8')
        pairs = [line.split('=',1) for line in metadata_raw.splitlines()]
        require(all(len(p)==2 for p in pairs) and len(pairs)==4 and len(dict(pairs))==4, 'invalid BUILD-INFO')
        info = dict(pairs)
        require(info.get('package_version') == version and info.get('packaging_checkout_sha') == source and info.get('packaging_tree') == 'clean', 'not the approved clean checkout/version')
        executable = names.get(root + '/burncloud')
        require(executable is not None and executable.isreg() and executable.mode & 0o111, 'missing or nonexecutable binary')
        with tar.extractfile(executable) as f:
            binary = hashlib.file_digest(f,'sha256').hexdigest()
        require(info.get('binary_sha256') == binary, 'binary BUILD-INFO digest mismatch')
        require(read('SHA256SUMS',4096).decode('utf-8').split()==[binary,'burncloud'], 'binary SHA256SUMS mismatch')
        require(json.loads(read('docs/measurements-0.2.0.json',1024*1024))['version']=='0.2.0', 'historical measurements not labeled')
        require(root+'/scripts/benchmark-peer-receiver.py' in names, 'missing benchmark receiver')
    return {'version':version,'source_sha':source,'archive_sha256':actual,'binary_sha256':binary,'archive_bytes':archive.stat().st_size,'packaging_tree':'clean','result':'bytes-verified','note':'Verifies package identity and integrity, not runtime, GPU, WAN, or launch approval.'}


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--archive',type=Path,required=True)
    p.add_argument('--checksum',type=Path,required=True)
    p.add_argument('--source-sha',required=True)
    p.add_argument('--version',required=True)
    p.add_argument('--archive-sha256',required=True)
    p.add_argument('--run-id', help='optional GitHub Actions run number; this is a reference, not a signature')
    args=p.parse_args()
    record=verify(args.archive,args.checksum,args.source_sha,args.version,args.archive_sha256)
    if args.run_id is not None:
        require(re.fullmatch(r'\d+', args.run_id), 'invalid workflow run ID')
        record['ci_run_id']=args.run_id
    print(json.dumps(record,indent=2))


if __name__=='__main__':
    main()
