#!/usr/bin/env python3
"""Native CPU pilot: exact executable, fixed GGUFs, no registry, P2P or Worker."""
import argparse
import json
import math
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile

base = runpy.run_path(str(Path(__file__).with_name('test-runtime-resilience.py')))


def windows_ram_reference():
    # Independent standard-library binding for the read-only host RAM API.
    # https://learn.microsoft.com/windows/win32/api/sysinfoapi/ns-sysinfoapi-memorystatusex
    import ctypes
    from ctypes import wintypes

    class MemoryStatusEx(ctypes.Structure):
        _fields_ = [
            ('length', wintypes.DWORD), ('load', wintypes.DWORD),
            ('total_phys', ctypes.c_uint64), ('avail_phys', ctypes.c_uint64),
            ('total_pagefile', ctypes.c_uint64), ('avail_pagefile', ctypes.c_uint64),
            ('total_virtual', ctypes.c_uint64), ('avail_virtual', ctypes.c_uint64),
            ('avail_extended_virtual', ctypes.c_uint64),
        ]

    status = MemoryStatusEx()
    status.length = ctypes.sizeof(status)
    kernel = ctypes.WinDLL('kernel32.dll', use_last_error=True, winmode=0x800)
    probe = kernel.GlobalMemoryStatusEx
    probe.argtypes = [ctypes.POINTER(MemoryStatusEx)]
    probe.restype = wintypes.BOOL
    if not probe(ctypes.byref(status)):
        raise ctypes.WinError(ctypes.get_last_error())
    assert 0 <= status.avail_phys <= status.total_phys and status.total_phys > 0
    return {'total_bytes': status.total_phys, 'available_bytes': status.avail_phys}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('binary', 'chat', 'embed', 'report'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--source-sha', required=True)
    parser.add_argument('--sha256', required=True)
    parser.add_argument('--expected-os', choices=('windows', 'linux'), required=True)
    args = parser.parse_args()
    actual_os = {'win32': 'windows', 'linux': 'linux'}.get(sys.platform)
    assert actual_os == args.expected_os, 'wrong acceptance host'
    for name in ('binary', 'chat', 'embed'):
        setattr(args, name, getattr(args, name).resolve(strict=True))
    assert re.fullmatch('[0-9a-f]{40}', args.source_sha)
    assert re.fullmatch('[0-9a-f]{64}', args.sha256)
    assert base['file_sha'](args.binary) == args.sha256
    assert base['file_sha'](args.chat) == base['CHAT_SHA']
    assert base['file_sha'](args.embed) == base['EMBED_SHA']
    memory_reference = None
    with tempfile.TemporaryDirectory(prefix='burncloud-native-cpu-') as root:
        server = base['Server'](args.binary, Path(root), 8)
        try:
            runtime = server.start()
            assert runtime['inference'] is True and runtime['gpu_offload_supported'] is False
            observed = server.checked('/api/recommendations')
            h = observed['hardware']
            assert h['os'] == actual_os and h['architecture'] == 'x86_64'
            assert h['cpu_preflight'] is True, 'native CPU preflight failed'
            total, available = h['memory_total_bytes'], h['memory_available_bytes']
            assert type(total) is int and total > 0, 'native RAM total unavailable'
            assert type(available) is int and 0 <= available <= total, 'native RAM availability invalid'
            if actual_os == 'windows':
                memory_reference = windows_ram_reference()
                # Available memory changes between calls; total on this fixed VM must agree.
                assert total == memory_reference['total_bytes'], 'native RAM total differs from reference'
            assert all(not profile['gpu_eligible'] for profile in observed['profiles'])
            with server.open('/ui') as page:
                assert page.status == 200 and b'<title>BurnCloud Node</title>' in page.read(2_000_000)
            server.install('resilience-chat', args.chat, base['CHAT_SHA'])
            server.install('resilience-embed', args.embed, base['EMBED_SHA'])
            text = server.checked('/api/generate', base['native_payload'](12))
            base['require_real_text'](text)
            response = server.checked('/api/embed', {'model': 'resilience-embed', 'input': 'hello world'})
            vector = response['embeddings'][0]
            assert len(vector) == 384 and all(math.isfinite(value) for value in vector)
            status, error = server.request('/api/embed', {'model': 'resilience-embed', 'input': 'hello', 'options': {'num_gpu': 1}})
            assert status == 400 and 'GPU offload is unavailable' in error.get('error', '')
            for model, pin in (('resilience-chat', base['CHAT_SHA']), ('resilience-embed', base['EMBED_SHA'])):
                status, response = server.request('/api/p2p/share', {'model': model})
                assert status == 400 and response.get('error') == 'P2P is disabled by BURNCLOUD_P2P'
                server.verify(model, pin)
        finally:
            server.stop()
        if actual_os == 'windows':
            for changes in ({'BURNCLOUD_P2P':'direct'}, {'BURNCLOUD_P2P':'relay'}, {'BURNCLOUD_WORKER_PORT':'0'}):
                result = subprocess.run([str(args.binary), 'serve'], env={**server.env, **changes},
                                        cwd=root, stdin=subprocess.DEVNULL, capture_output=True,
                                        text=True, timeout=20)
                assert result.returncode != 0 and 'native Windows pilot is local-only' in result.stderr
    assert base['file_sha'](args.binary) == args.sha256
    result = {'result':'pass', 'source_sha':args.source_sha, 'binary_sha256':args.sha256,
              'version':runtime['version'], 'os':actual_os, 'hardware':h,
              'chat_tokens':text['eval_count'], 'embedding_dimensions':len(vector),
              'weights_verified':True, 'cpu_placement':True, 'explicit_gpu_rejected':True,
              'ui_http':True, 'disabled_share_refused':True, 'windows_sharing_refused':actual_os=='windows',
              'scope':'native isolated CPU pilot; no GPU inference, installer, WAN, 24-hour or production claim'}
    if memory_reference is not None:
        result['windows_memory_reference'] = memory_reference
    with args.report.open('x', encoding='utf-8') as f:
        json.dump(result, f, indent=2)
        f.write('\n')
    print(json.dumps(result, indent=2))


if __name__ == '__main__':
    main()
