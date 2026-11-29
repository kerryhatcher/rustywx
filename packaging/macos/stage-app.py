#!/usr/bin/env python3
"""Stage an unsigned macOS application bundle from an existing binary."""
import argparse
import os
from pathlib import Path
import plistlib
import re
import shutil
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path, help='existing macOS executable')
    parser.add_argument('--version', required=True, help='numeric bundle version, e.g. 0.11.0')
    parser.add_argument('--output', required=True, type=Path, help='new .app directory')
    args = parser.parse_args()
    if not re.fullmatch(r'[0-9]+(?:\.[0-9]+){1,2}', args.version):
        parser.error('version must contain two or three numeric components')
    if not args.binary.is_file():
        parser.error('binary must be an existing regular file')
    if args.output.suffix != '.app':
        parser.error('output must end in .app')
    try:
        args.output.mkdir(parents=False, exist_ok=False)
    except OSError as error:
        parser.error(f'cannot create output: {error}')
    try:
        contents = args.output / 'Contents'
        macos = contents / 'MacOS'
        macos.mkdir(parents=True)
        executable = macos / 'rustywx'
        shutil.copyfile(args.binary, executable)
        os.chmod(executable, 0o755)
        info = {
            'CFBundleDevelopmentRegion': 'en',
            'CFBundleExecutable': 'rustywx',
            'CFBundleIdentifier': 'com.github.kerryhatcher.rustywx',
            'CFBundleInfoDictionaryVersion': '6.0',
            'CFBundleName': 'rustywx',
            'CFBundlePackageType': 'APPL',
            'CFBundleShortVersionString': args.version,
            'CFBundleVersion': args.version,
            'LSApplicationCategoryType': 'public.app-category.weather',
            'NSHighResolutionCapable': True,
            'NSLocationWhenInUseUsageDescription': 'rustywx uses your location to show local weather conditions.',
        }
        with (contents / 'Info.plist').open('wb') as output:
            plistlib.dump(info, output, sort_keys=True)
    except BaseException:
        shutil.rmtree(args.output)
        raise
    return 0


if __name__ == '__main__':
    sys.exit(main())
