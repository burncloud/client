#!/usr/bin/env python3
"""Offline extraction and manifest guard regression tests."""
from pathlib import Path
import runpy
import stat
import tempfile
import unittest
import warnings
import zipfile

M = runpy.run_path(str(Path(__file__).with_name("fetch-cuda-redist-windows.py")))

class ExtractTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.toolkit = self.root / "toolkit"
        self.toolkit.mkdir()
        self.layout = {}
        self.budget = [100, 10000]

    def extract(self, entries, component="cuda_crt", budget=None):
        archive = self.root / f"{component}.zip"
        with warnings.catch_warnings(), zipfile.ZipFile(archive, "w") as package:
            warnings.simplefilter("ignore", UserWarning)
            package.writestr("root/LICENSE", "license")
            for name, data in entries:
                package.writestr(name, data)
        M["extract"](component, archive, "root", self.toolkit,
                     self.budget if budget is None else budget, self.layout)

    def test_valid_merge(self):
        self.extract([("root/include/cuda.h", "test")])
        self.extract([("root/include/cuda.h", "test"),
                      ("root/bin/x64/cudart64_13.dll", "dll")], "cuda_cudart")
        self.assertEqual((self.toolkit / "include/cuda.h").read_text(), "test")
        self.assertTrue((self.toolkit / "licenses/cuda_crt/LICENSE").is_file())

    def test_conflict(self):
        self.extract([("root/include/cuda.h", "test")])
        with self.assertRaises(ValueError):
            self.extract([("root/include/cuda.h", "different")], "cuda_cudart")

    def test_cross_component_case(self):
        self.extract([("root/include/cuda.h", "test")])
        with self.assertRaises(ValueError):
            self.extract([("root/include/CUDA.H", "case")], "cuda_cudart")

    def test_cross_component_file_directory(self):
        self.extract([("root/include/cuda.h", "test")])
        with self.assertRaises(ValueError):
            self.extract([("root/include/cuda.h/test.h", "case")], "cuda_cudart")

    def test_invalid_paths(self):
        for invalid in ("/root/include/f", "root/include/../f", "root/include/C:foo",
                        "root/include/aux.txt", "root/include/f.", "root/include/f ",
                        "root/include//f", "other/include/test"):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                self.extract([(invalid, "test")])

    def test_raw_invalid_filename_even_on_windows(self):
        # ZipInfo normalizes backslashes on Windows when WRITING a ZIP.
        # Patch both raw filename records, not the host-normalized fixture.
        for raw in (b"root/include/a\\b", b"root/include/a\x00b"):
            with self.subTest(raw=raw):
                archive = self.root / "raw.zip"
                placeholder = b"root/include/a_b"
                with zipfile.ZipFile(archive, "w") as package:
                    package.writestr("root/LICENSE", "license")
                    package.writestr(placeholder.decode("ascii"), "test")
                data = archive.read_bytes()
                self.assertEqual(data.count(placeholder), 2)
                self.assertEqual(len(raw), len(placeholder))
                archive.write_bytes(data.replace(placeholder, raw))
                with zipfile.ZipFile(archive) as package:
                    self.assertEqual(package.infolist()[1].orig_filename.encode("ascii"), raw)
                with self.assertRaises(ValueError):
                    M["extract"]("cuda_crt", archive, "root", self.toolkit,
                                 self.budget, self.layout)
                self.assertEqual(list(self.toolkit.iterdir()), [])

    def test_case_or_duplicate_or_directory(self):
        for names in (("root/include/f", "root/include/F"),
                      ("root/include/f", "root/include/f"),
                      ("root/include/f", "root/include/f/test"),
                      ("root/include/F/a", "root/include/f/b")):
            with self.subTest(names=names), self.assertRaises(ValueError):
                self.extract([(name, "data") for name in names])

    def test_symlink_and_reparse(self):
        for attribute in (stat.S_IFLNK << 16, 0x400):
            member = zipfile.ZipInfo("root/include/f")
            member.create_system = 3
            member.external_attr = attribute
            with self.subTest(attribute=attribute), self.assertRaises(ValueError):
                self.extract([(member, "outside")])

    def test_size_and_count_budget(self):
        for budget in ([1, 100], [100, 1]):
            with self.assertRaises(ValueError):
                self.extract([("root/include/f", "test")], budget=budget)

    def test_manifest_rejects_unknown(self):
        record = {"relative_path": "cuda_crt/windows-x86_64/crt-archive.zip",
                  "sha256": "a" * 64, "size": "1"}
        self.assertEqual(M["valid_entry"]("cuda_crt", record)[1], 1)
        for key, value in (("relative_path", "https://example.org/foo.zip"),
                           ("relative_path", "cuda_crt/linux-x86_64/crt-archive.zip"),
                           ("sha256", "bad"), ("size", 0)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                M["valid_entry"]("cuda_crt", dict(record, **{key: value}))

if __name__ == "__main__":
    unittest.main()
