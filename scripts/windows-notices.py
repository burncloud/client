#!/usr/bin/env python3
"""Generate/check the additional notices for the locked Windows CPU target."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parent.parent
TARGET = 'x86_64-pc-windows-msvc'
OUTPUT = ROOT / 'WINDOWS-THIRD-PARTY-NOTICES.txt'
NAME = re.compile(r'^([\w.-]+) v([\w.+-]+)')
NOTICE = re.compile(r'^(license|licence|copying|notice|copyright)([._-].*|$)', re.I)


def cargo(*args):
    return subprocess.check_output(['cargo', *args], cwd=ROOT, text=True, encoding='utf-8')


def render():
    existing = set(re.findall(r'^([\w.-]+) v([\w.+-]+) \|',
                              (ROOT / 'THIRD-PARTY-NOTICES.txt').read_text(encoding='utf-8'), re.M))
    target = {match.groups() for line in cargo('tree', '--locked', '--target', TARGET,
              '-e', 'normal,build', '--prefix', 'none', '--format', '{p}').splitlines()
              if (match := NAME.match(line)) and match[1] != 'burncloud-node'}
    assert target, 'empty Windows dependency graph'
    metadata = json.loads(cargo('metadata', '--locked', '--format-version', '1', '--filter-platform', TARGET))
    packages = {(p['name'], p['version']):p for p in metadata['packages']}
    missing = sorted(target - existing)
    sections = {}
    lines = ['BurnCloud Node | Windows x64 CPU pilot supplementary third-party notices', '',
             'Read alongside THIRD-PARTY-NOTICES.txt (includes Rust 1.92 standard library and llama.cpp).',
             'Generated from exact locked Windows-normal/build Cargo graph and package-supplied license files.',
             'This supplemental list does not cover Windows system libraries or CUDA GPU redistribution.',
             f'Windows graph: {len(target)} packages; {len(missing)} additional versions.', '',
             'Package | Declared license | Exact package notice file(s)', '']
    for name, version in missing:
        p = packages[(name, version)]
        folder = Path(p['manifest_path']).parent
        files = {f for f in folder.rglob('*') if f.is_file() and NOTICE.fullmatch(f.name)}
        if p.get('license_file'):
            files.add(folder / p['license_file'])
        if not files or not p.get('license'):
            raise ValueError(f'missing license metadata or files: {name} {version}')
        references = []
        for f in sorted(files, key=lambda f: f.relative_to(folder).as_posix()):
            if f.is_symlink() or not f.resolve().is_relative_to(folder.resolve()):
                raise ValueError(f'notice escapes pinned package: {name} {f.name}')
            raw = f.read_bytes()
            if not raw or len(raw) > 500_000:
                raise ValueError(f'invalid notice file: {name} {f.name}')
            sha = hashlib.sha256(raw).hexdigest()
            text = raw.decode('utf-8').replace('\r\n','\n').replace('\r','\n')
            if sha not in sections:
                sections[sha] = (f'W{len(sections)+1:03d}', text)
            references.append(f"{sections[sha][0]} ({f.relative_to(folder).as_posix()})")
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
        if not OUTPUT.is_file() or OUTPUT.read_bytes().replace(b'\r\n', b'\n') != generated:
            raise SystemExit('Windows notice inventory mismatch; regenerate and review before shipping')
        print('Locked Windows supplemental notice inventory verified')
    else:
        OUTPUT.write_bytes(generated)
        print(f'Wrote {OUTPUT.name} ({len(generated)} bytes)')
