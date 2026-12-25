#!/usr/bin/env python3
"""Validate exact BurnCloud Node CPU release bytes without running a binary."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import tarfile
import tempfile
import zipfile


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


def verify_manifest(path, expected):
    require(path.is_file() and path.stat().st_size <= 8192, 'missing or oversized candidate manifest')
    def unique(pairs):
        require(len(dict(pairs)) == len(pairs), 'duplicate candidate manifest field')
        return dict(pairs)
    manifest = json.loads(path.read_text(encoding='utf-8'), object_pairs_hook=unique)
    require(json.dumps(manifest, sort_keys=True) == json.dumps(expected, sort_keys=True),
            'candidate manifest differs from independently verified bytes or run')


def verify_artifact(artifact, artifact_sha, source, version, archive_sha, run_id):
    require(re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+', version), 'expected a version')
    require(re.fullmatch(r'[0-9]+', run_id), 'invalid workflow run ID')
    require(re.fullmatch(r'[0-9a-f]{64}', artifact_sha), 'expected independently recorded artifact SHA-256')
    require(artifact.is_file() and artifact.stat().st_size <= 256 * 1024 * 1024, 'missing or oversized artifact ZIP')
    require(file_sha(artifact) == artifact_sha, 'artifact ZIP digest mismatch')
    root = f'burncloud-node-{version}-linux-x86_64.tar.gz'
    limits = {root: 256 * 1024 * 1024, root + '.sha256': 4096, 'release-candidate.json': 8192}
    with tempfile.TemporaryDirectory(prefix='burncloud-artifact-') as tmp, zipfile.ZipFile(artifact) as outer:
        entries = outer.infolist()
        require(len(entries) == len(limits) and {i.filename for i in entries} == set(limits),
                'artifact must contain exactly archive, checksum, candidate manifest')
        for entry in entries:
            require(not entry.is_dir() and entry.file_size <= limits[entry.filename],
                    'oversized or invalid artifact member')
            # Copy known names into new regular files; do not extract arbitrary ZIP paths.
            with outer.open(entry) as src, (Path(tmp) / entry.filename).open('xb') as dst:
                shutil.copyfileobj(src, dst)
        expected = verify(Path(tmp) / root, Path(tmp) / (root + '.sha256'), source, version, archive_sha)
        expected['ci_run_id'] = run_id
        verify_manifest(Path(tmp) / 'release-candidate.json', expected)
    return expected


def main():
    p=argparse.ArgumentParser(description=__doc__)
    mode=p.add_mutually_exclusive_group(required=True)
    mode.add_argument('--archive',type=Path)
    mode.add_argument('--artifact-zip',type=Path,help='verify the original downloaded CI artifact')
    p.add_argument('--checksum',type=Path)
    p.add_argument('--manifest',type=Path)
    p.add_argument('--artifact-sha256',help='independent outer ZIP digest from GitHub')
    p.add_argument('--source-sha',required=True)
    p.add_argument('--version',required=True)
    p.add_argument('--archive-sha256',required=True)
    p.add_argument('--run-id', help='optional GitHub Actions run number; this is a reference, not a signature')
    args=p.parse_args()
    if args.artifact_zip is not None:
        require(args.checksum is None and args.manifest is None, 'ZIP mode verifies its bundled checksum and manifest')
        require(args.artifact_sha256 is not None and args.run_id is not None, 'ZIP mode requires artifact SHA-256 and run ID')
        record=verify_artifact(args.artifact_zip,args.artifact_sha256,args.source_sha,args.version,args.archive_sha256,args.run_id)
    else:
        require(args.checksum is not None and args.artifact_sha256 is None, 'archive mode requires checksum, not ZIP digest')
        record=verify(args.archive,args.checksum,args.source_sha,args.version,args.archive_sha256)
        if args.run_id is not None:
            require(re.fullmatch(r'[0-9]+', args.run_id), 'invalid workflow run ID')
            record['ci_run_id']=args.run_id
        if args.manifest is not None:
            verify_manifest(args.manifest,record)
    print(json.dumps(record,indent=2))


if __name__=='__main__':
    main()
