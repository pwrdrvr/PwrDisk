"""Exercise glibc floors independently of the build machine's libraries."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


@unittest.skipUnless(sys.platform == "linux", "Linux release tools")
class GlibcTests(unittest.TestCase):
    def requirement(self, *symbols):
        script = Path(__file__).with_name("linux-glibc.sh")
        with tempfile.TemporaryDirectory() as temp:
            readelf = Path(temp) / "readelf"
            readelf.write_text("#!/bin/sh\ncat\n")
            readelf.chmod(0o755)
            return subprocess.run(
                [script, "pwrdisk"],
                input="".join(
                    f"  0x0010: Name: {s}  Flags: none  Version: 2\n"
                    for s in symbols
                ),
                env={**os.environ, "PATH": temp + ":" + os.environ["PATH"]},
                capture_output=True,
                text=True,
            )

    def test_highest_numeric_version(self):
        result = self.requirement("GLIBC_2.43", "GLIBC_2.9", "GCC_3.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "2.43")

    def test_packed_relative_relocations(self):
        result = self.requirement("GLIBC_ABI_DT_RELR", "GLIBC_2.34")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "2.36")

    def test_missing_glibc_fails_packaging(self):
        result = self.requirement("GCC_3.0")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no glibc requirement", result.stderr)
