#!/usr/bin/env python3
"""Verify the exact ELF imports do not exceed the intended Jammy ABI.
This is a symbol-version ceiling, not a complete OS, kernel, CPU ISA or
GPU compatibility certificate. The same binary still needs real execution.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess


def versions(text, family):
    pattern = rf'\bName: {re.escape(family)}_(\d+(?:\.\d+)+)\b'
    return sorted({tuple(map(int, x.split('.'))) for x in re.findall(pattern, text)})


def dotted(value):
    return '.'.join(map(str, value))


def ceiling(text, family, maximum):
    values = versions(text, family)
    if not values:
        raise ValueError(f'missing {family} version requirements')
    if values[-1] > tuple(map(int, maximum.split('.'))):
        raise ValueError(f'{family}_{dotted(values[-1])} exceeds baseline {family}_{maximum}')
    return dotted(values[-1])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binary', type=Path, required=True)
    p.add_argument('--max-glibc', default='2.35')
    p.add_argument('--max-glibcxx', default='3.4.29')
    p.add_argument('--max-cxxabi', default='1.3.13')
    a = p.parse_args()
    for item in (a.max_glibc, a.max_glibcxx, a.max_cxxabi):
        if not re.fullmatch(r'\d+(?:\.\d+)+', item):
            p.error('expected a numeric dotted ABI version')
    b = a.binary.resolve(strict=True)
    env = {**os.environ, 'LC_ALL': 'C'}
    header = subprocess.check_output(['readelf', '-Wh', str(b)], text=True, env=env)
    if 'Advanced Micro Devices X86-64' not in header or 'ELF64' not in header:
        raise ValueError('not an ELF64 x86-64 candidate')
    version_info = subprocess.check_output(['readelf', '-W', '--version-info', str(b)], text=True, env=env)
    marker = 'Version needs section'
    if marker not in version_info:
        raise ValueError('missing ELF version needs section')
    symbols = version_info.split(marker, 1)[1]
    if 'Name: GLIBC_PRIVATE' in symbols:
        raise ValueError('private glibc ABI imports')
    if 'Name: GLIBC_ABI_DT_RELR' in symbols:
        raise ValueError('GLIBC_ABI_DT_RELR needs a newer loader than Jammy')
    dynamic = subprocess.check_output(['readelf', '-Wd', str(b)], text=True, env=env)
    if re.search(r'\((?:RELR|RELRSZ|RELRENT)\)', dynamic):
        raise ValueError('DT_RELR needs a newer loader than Jammy')
    dependencies = re.findall(r'Shared library: \[([^\]]+)\]', dynamic)
    if not dependencies:
        raise ValueError('missing dynamic library requirements')
    with b.open('rb') as f:
        sha = hashlib.file_digest(f, 'sha256').hexdigest()
    result = {'binary_sha256': sha, 'glibc_max_required': ceiling(symbols, 'GLIBC', a.max_glibc),
              'glibcxx_max_required': ceiling(symbols, 'GLIBCXX', a.max_glibcxx),
              'cxxabi_max_required': ceiling(symbols, 'CXXABI', a.max_cxxabi),
              'glibc_ceiling': a.max_glibc, 'glibcxx_ceiling': a.max_glibcxx,
              'cxxabi_ceiling': a.max_cxxabi,
              'needed': dependencies, 'result': 'abi-ceilings-pass',
              'scope': 'ELF symbol ceilings only; actual target runtime required'}
    print(json.dumps(result, indent=2))


if __name__ == '__main__':
    main()
