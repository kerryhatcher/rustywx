#!/usr/bin/env python3
"""Local, platform-independent fixture for the unsigned bundle stager."""
from pathlib import Path
import os
import plistlib
import subprocess
import sys
import tempfile
import unittest

STAGER = Path(__file__).with_name('stage-app.py')


class StageAppTest(unittest.TestCase):
    def test_bundle_and_rejections(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'input binary'
            binary.write_bytes(b'fixture binary\x00\xff')
            def run(output, version='0.11.0', source=binary):
                return subprocess.run([sys.executable, str(STAGER), '--binary', str(source),
                                       '--version', version, '--output', str(output)],
                                      capture_output=True)
            first, second = root / 'first.app', root / 'second.app'
            self.assertEqual(run(first).returncode, 0)
            self.assertEqual(run(second).returncode, 0)
            expected = {'Contents', 'Contents/MacOS', 'Contents/MacOS/rustywx', 'Contents/Info.plist'}
            self.assertEqual({p.relative_to(first).as_posix() for p in first.rglob('*')}, expected)
            exe = first / 'Contents/MacOS/rustywx'
            self.assertEqual(exe.read_bytes(), binary.read_bytes())
            if os.name == "posix":
                self.assertEqual(exe.stat().st_mode & 0o777, 0o755)
            plist = (first / 'Contents/Info.plist').read_bytes()
            self.assertEqual(plist, (second / 'Contents/Info.plist').read_bytes())
            info = plistlib.loads(plist)
            self.assertEqual(info['CFBundleExecutable'], 'rustywx')
            self.assertEqual(info['CFBundleIdentifier'], 'com.github.kerryhatcher.rustywx')
            self.assertEqual(info['CFBundlePackageType'], 'APPL')
            self.assertEqual(info['CFBundleShortVersionString'], '0.11.0')
            self.assertEqual(info['CFBundleVersion'], '0.11.0')
            self.assertEqual(info['NSLocationUsageDescription'],
                             'rustywx uses your location to show local weather conditions.')
            self.assertNotIn('NSLocationWhenInUseUsageDescription', info)
            self.assertNotEqual(run(first).returncode, 0)
            self.assertEqual(exe.read_bytes(), binary.read_bytes())
            for version in ('', '1', '1.2', '1.2.3.4', '1.2&bad', '../1.2'):
                self.assertNotEqual(run(root / 'bad.app', version).returncode, 0)
                self.assertFalse((root / 'bad.app').exists())
            self.assertNotEqual(run(root / 'missing.app', source=root / 'missing').returncode, 0)
            self.assertNotEqual(run(root / 'not-a-bundle').returncode, 0)


if __name__ == '__main__':
    unittest.main()
