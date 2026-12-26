#!/usr/bin/env python3
"""Generate/check the additional notices for the locked Windows CPU target."""
import argparse
import difflib
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tarfile
import tomllib

ROOT = Path(__file__).resolve().parent.parent
TARGET = 'x86_64-pc-windows-msvc'
OUTPUT = ROOT / 'WINDOWS-THIRD-PARTY-NOTICES.txt'
# Cargo tree evaluates build dependencies on the *host*, not just TARGET.
# Native Windows 1.92.0 includes winapi-util via the locked llama.cpp build
# walkdir/same-file dependencies; a Linux-host cross-target tree omits it.
# This set was observed in native CI, not inferred from the entire lockfile.
WINDOWS_HOST_ONLY = {('winapi-util', '0.1.11')}
NAME = re.compile(r'^([\w.-]+) v([\w.+-]+)')
NOTICE = re.compile(r'^(license|licence|copying|notice|copyright)([._-].*|$)', re.I)


def cargo(*args):
    return subprocess.check_output(['cargo', *args], cwd=ROOT, text=True, encoding='utf-8')


def locked_notice_files(package, lock):
    """Read the publisher's exact lock-pinned crate, not a host-specific unpack."""
    name, version = package['name'], package['version']
    pin = lock[(name, version)]
    if not package['source'].startswith('registry+') or pin['source'] != package['source']:
        raise ValueError(f'unsupported notice package source: {name} {version}')
    folder = Path(package['manifest_path']).parent
    registry = folder.parent.parent
    if registry.name != 'src' or folder.name != f'{name}-{version}':
        raise ValueError(f'unexpected registry source layout: {name} {version}')
    archive = registry.parent / 'cache' / folder.parent.name / f'{name}-{version}.crate'
    if hashlib.sha256(archive.read_bytes()).hexdigest() != pin['checksum']:
        raise ValueError(f'locked crate checksum mismatch: {name} {version}')
    explicit = PurePosixPath(package['license_file']) if package.get('license_file') else None
    notices = {}
    with tarfile.open(archive, 'r:gz') as tar:
        for member in tar:
            path = PurePosixPath(member.name)
            if path.is_absolute() or '..' in path.parts or path.parts[:1] != (folder.name,):
                raise ValueError(f'invalid locked crate path: {name} {member.name}')
            if len(path.parts) < 2:
                continue
            relative = PurePosixPath(*path.parts[1:])
            if not (NOTICE.fullmatch(relative.name) or relative == explicit) or member.isdir():
                continue
            if not member.isfile() or relative in notices or not 0 < member.size <= 500_000:
                raise ValueError(f'invalid notice file: {name} {relative}')
            with tar.extractfile(member) as stream:
                raw = stream.read()
            if len(raw) != member.size:
                raise ValueError(f'incomplete notice file: {name} {relative}')
            notices[relative] = raw
    if explicit is not None and explicit not in notices:
        raise ValueError(f'missing declared license file: {name} {explicit}')
    if not notices or not package.get('license'):
        raise ValueError(f'missing license metadata or files: {name} {version}')
    return sorted(notices.items(), key=lambda entry: entry[0].as_posix())


def notice_text(raw):
    # SHA-256 always binds the original publisher bytes. Normalize only
    # display line endings and trailing ASCII space/tab, preserving words.
    text = raw.decode('utf-8').replace('\r\n', '\n').replace('\r', '\n')
    return '\n'.join(line.rstrip(' \t') for line in text.split('\n'))


def native_graph(target, native_windows):
    if native_windows and not WINDOWS_HOST_ONLY <= target:
        raise ValueError('native Windows host dependency graph changed; review locked notices')
    # Preserve every dependency reported by Cargo. The reviewed native-only
    # entries make a Linux-host reproduction produce the same complete list.
    return target | WINDOWS_HOST_ONLY


def render():
    existing = set(re.findall(r'^([\w.-]+) v([\w.+-]+) \|',
                              (ROOT / 'THIRD-PARTY-NOTICES.txt').read_text(encoding='utf-8'), re.M))
    target = {match.groups() for line in cargo('tree', '--locked', '--target', TARGET,
              '-e', 'normal,build', '--prefix', 'none', '--format', '{p}').splitlines()
              if (match := NAME.match(line)) and match[1] != 'burncloud-node'}
    assert target, 'empty Windows dependency graph'
    target = native_graph(target, sys.platform == 'win32')
    metadata = json.loads(cargo('metadata', '--locked', '--format-version', '1', '--filter-platform', TARGET))
    packages = {(p['name'], p['version']):p for p in metadata['packages']}
    missing = sorted(target - existing)
    lock = {(p['name'], p['version']):p for p in tomllib.loads(
        (ROOT / 'Cargo.lock').read_text(encoding='utf-8'))['package']}
    sections = {}
    lines = ['BurnCloud Node | Windows x64 CPU pilot supplementary third-party notices', '',
             'Read alongside THIRD-PARTY-NOTICES.txt (includes Rust 1.92 standard library and llama.cpp).',
             'Generated from exact locked Windows-normal/build Cargo graph and package-supplied license files.',
             'Notice display normalizes line endings and trailing spaces; SHA-256 identifies original bytes.',
             'This supplemental list does not cover Windows system libraries or CUDA GPU redistribution.',
             f'Windows graph: {len(target)} packages; {len(missing)} additional versions.', '',
             'Package | Declared license | Exact package notice file(s)', '']
    for name, version in missing:
        p = packages[(name, version)]
        references = []
        for relative, raw in locked_notice_files(p, lock):
            sha = hashlib.sha256(raw).hexdigest()
            text = notice_text(raw)
            if sha not in sections:
                sections[sha] = (f'W{len(sections)+1:03d}', text)
            references.append(f"{sections[sha][0]} ({relative.as_posix()})")
        lines.append(f"{name} v{version} | {p['license']} | {', '.join(references)}")
    for sha, (label, text) in sections.items():
        lines.extend(('', f'===== {label} | Original SHA-256 {sha} =====', '', text.rstrip('\n')))
    return ('\n'.join(lines) + '\n').encode('utf-8')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args()
    generated = render()
    if args.check:
        expected = OUTPUT.read_bytes().replace(b'\r\n', b'\n') if OUTPUT.is_file() else b''
        if expected != generated:
            print('Committed notice SHA-256:', hashlib.sha256(expected).hexdigest())
            print('Computed notice SHA-256:', hashlib.sha256(generated).hexdigest())
            # Give CI a bounded, useful diagnostic without exposing machine paths.
            for line in list(difflib.unified_diff(
                    expected.decode('utf-8').splitlines(), generated.decode('utf-8').splitlines(),
                    fromfile='committed', tofile='computed', n=1))[:100]:
                print(line.encode('ascii', 'backslashreplace').decode('ascii'))
            raise SystemExit('Windows notice inventory mismatch; regenerate and review before shipping')
        print('Locked Windows supplemental notice inventory verified')
    else:
        OUTPUT.write_bytes(generated)
        print(f'Wrote {OUTPUT.name} ({len(generated)} bytes)')
