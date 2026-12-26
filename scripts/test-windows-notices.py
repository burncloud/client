#!/usr/bin/env python3
"""Offline controls for the exact locked-crate Windows notice reader."""
import hashlib
import importlib.util
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    'windows_notices', Path(__file__).with_name('windows-notices.py'))
NOTICES = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(NOTICES)


class LockedNoticeTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.registry = Path(self.temporary.name) / 'registry'
        self.folder = self.registry / 'src' / 'pinned' / 'example-1.2.3'
        self.folder.mkdir(parents=True)
        self.archive = self.registry / 'cache' / 'pinned' / 'example-1.2.3.crate'
        self.archive.parent.mkdir(parents=True)
        self.package = {
            'name': 'example', 'version': '1.2.3',
            'source': 'registry+https://github.com/rust-lang/crates.io-index',
            'manifest_path': str(self.folder / 'Cargo.toml'),
            'license': 'MIT', 'license_file': None,
        }

    def write(self, entries):
        with tarfile.open(self.archive, 'w:gz') as tar:
            for name, raw in entries:
                member = tarfile.TarInfo(name)
                member.size = len(raw)
                tar.addfile(member, io.BytesIO(raw))
        self.lock = {('example', '1.2.3'): {
            'source': self.package['source'],
            'checksum': hashlib.sha256(self.archive.read_bytes()).hexdigest(),
        }}

    def read(self):
        return [(str(path), raw) for path, raw in
                NOTICES.locked_notice_files(self.package, self.lock)]

    def test_exact_bytes_and_case_distinct_names(self):
        self.write([('example-1.2.3/license', b'Other\r\n'),
                    ('example-1.2.3/LICENSE', b'MIT\r\n'),
                    ('example-1.2.3/ignored.rs', b'not a notice')])
        (self.folder / 'LICENSE').write_bytes(b'altered extracted license')
        self.assertEqual(self.read(), [('LICENSE', b'MIT\r\n'), ('license', b'Other\r\n')])

    def test_invalid_pin_rejected(self):
        self.write([('example-1.2.3/LICENSE', b'MIT')])
        self.lock[('example', '1.2.3')]['checksum'] = '0' * 64
        with self.assertRaisesRegex(ValueError, 'checksum mismatch'):
            self.read()

    def test_escape_rejected(self):
        self.write([('example-1.2.3/../LICENSE', b'MIT')])
        with self.assertRaisesRegex(ValueError, 'invalid locked crate path'):
            self.read()

    def test_duplicate_rejected(self):
        self.write([('example-1.2.3/LICENSE', b'MIT'),
                    ('example-1.2.3/LICENSE', b'other')])
        with self.assertRaisesRegex(ValueError, 'invalid notice file'):
            self.read()

    def test_declared_notice_required(self):
        self.package['license_file'] = 'extra/legal.txt'
        self.write([('example-1.2.3/LICENSE', b'MIT')])
        with self.assertRaisesRegex(ValueError, 'missing declared license file'):
            self.read()
        self.write([('example-1.2.3/extra/legal.txt', b'legal')])
        self.assertEqual(self.read(), [('extra/legal.txt', b'legal')])

    def test_empty_notice_rejected(self):
        self.write([('example-1.2.3/LICENSE', b'')])
        with self.assertRaisesRegex(ValueError, 'invalid notice file'):
            self.read()


class NoticeTextTests(unittest.TestCase):
    def test_display_normalization_preserves_text_and_internal_space(self):
        original = b'  Rights  reserved \r\n\tLicense\t\r\n'
        self.assertEqual(NOTICES.notice_text(original), '  Rights  reserved\n\tLicense\n')


class NativeGraphTests(unittest.TestCase):
    def test_host_specific_build_dependency_is_added_on_cross_check(self):
        base = {('walkdir', '2.5.1'), ('same-file', '1.0.6')}
        expected = base | {('winapi-util', '0.1.11')}
        self.assertEqual(NOTICES.native_graph(base, False), expected)
        self.assertEqual(NOTICES.native_graph(expected, True), expected)

    def test_native_graph_drift_fails_closed(self):
        with self.assertRaisesRegex(ValueError, 'native Windows host dependency graph changed'):
            NOTICES.native_graph({('walkdir', '2.5.1')}, True)

    def test_new_native_dependencies_are_not_filtered_out(self):
        extra = NOTICES.WINDOWS_HOST_ONLY | {('new-dependency', '1.0.0')}
        self.assertEqual(NOTICES.native_graph(extra, True), extra)


if __name__ == '__main__':
    unittest.main()
