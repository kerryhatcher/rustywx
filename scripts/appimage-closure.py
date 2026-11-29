#!/usr/bin/env python3
"""Validate ELF architecture and the extracted AppImage dependency closure."""
import os
from pathlib import Path
import re
import struct
import subprocess
import sys


def elf(path, arch):
    with open(path, 'rb') as f:
        header = f.read(20)
    if len(header) < 20 or header[:5] != b'\x7fELF\x02' or header[5] != 1:
        raise ValueError(f'{path}: expected little-endian ELF64')
    if struct.unpack_from('<H', header, 18)[0] != {'x86_64': 62, 'aarch64': 183}[arch]:
        raise ValueError(f'{path}: incompatible ELF architecture')


def apprun(root):
    """AppRun must resolve, through any symlinks, to an executable regular file inside the image."""
    root = Path(root).resolve(strict=True)
    resolved = (root / 'AppRun').resolve(strict=True)
    if not resolved.is_relative_to(root) or not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise ValueError('AppRun is not an executable regular file inside the image')


def main():
    if sys.argv[1] == '--elf':
        elf(Path(sys.argv[2]), sys.argv[3])
        return
    if sys.argv[1] == '--apprun':
        apprun(sys.argv[2])
        return
    root, arch, exclusions = Path(sys.argv[1]).resolve(), sys.argv[2], Path(sys.argv[3])
    lib = root / 'usr/lib'
    binary = root / 'usr/bin/rustywx'
    loaders = {'x86_64': 'ld-linux-x86-64.so.2', 'aarch64': 'ld-linux-aarch64.so.1'}
    # Loader names in linuxdeploy's generic exclusions must not bypass the
    # architecture-specific check.
    excluded = {name for name in exclusions.read_text().splitlines() if not name.startswith('ld-linux')}
    candidates = {}
    if lib.exists():
        def error(exc):
            raise exc
        for directory, dirs, files in os.walk(lib, followlinks=False, onerror=error):
            for name in files + dirs:
                if '.so' in name:
                    candidates.setdefault(name, []).append(Path(directory) / name)
    def resolve(path):
        resolved = path.resolve(strict=True)
        if not resolved.is_relative_to(root) or not resolved.is_file():
            raise ValueError(f'{path}: library escapes image or is not a regular file')
        elf(resolved, arch)
        return resolved
    binary = resolve(binary)
    files = {binary}
    for paths in candidates.values():
        for path in paths:
            files.add(resolve(path))
    for path in files:
        dynamic = subprocess.run(['readelf', '-d', str(path)], check=True, capture_output=True, text=True).stdout
        for dep in re.findall(r'\(NEEDED\).*?\[([^]]+)\]', dynamic):
            if dep == loaders[arch] or dep in excluded or re.match(r'^(libGL|libEGL|libGLX|libvulkan|libdrm)\.so\.', dep):
                continue
            if dep not in candidates:
                raise ValueError(f'missing dependency: {dep} required by {path}')
            for candidate in candidates[dep]:
                resolve(candidate)


try:
    main()
except (OSError, ValueError, subprocess.CalledProcessError, KeyError) as exc:
    print(exc, file=sys.stderr)
    sys.exit(1)
