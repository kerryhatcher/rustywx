#!/usr/bin/env python3
"""Write one named ELF64 section of an AppImage to a file.

Usage: appimage-section.py IMAGE SECTION OUTPUT

Architecture-neutral on purpose: binutils objcopy on an x86-64 host cannot read
an aarch64 image, and the release gate authenticates both on one runner.
"""
import struct
import sys

image, wanted, output = sys.argv[1], sys.argv[2].encode(), sys.argv[3]
with open(image, 'rb') as f:
    data = f.read()
if data[:5] != b'\x7fELF\x02' or data[5] not in (1, 2):
    raise SystemExit('expected an ELF64 AppImage')
endian = '<' if data[5] == 1 else '>'
shoff = struct.unpack_from(endian + 'Q', data, 40)[0]
entsize, count, names_index = struct.unpack_from(endian + 'HHH', data, 58)
if entsize < 64 or not count or names_index >= count or shoff + entsize * count > len(data):
    raise SystemExit('invalid ELF section table')
def section(index):
    return struct.unpack_from(endian + 'IIQQQQIIQQ', data, shoff + index * entsize)
start, size = section(names_index)[4:6]
if start + size > len(data):
    raise SystemExit('invalid ELF names table')
names = data[start:start + size]
found = []
for index in range(count):
    entry = section(index)
    end = names.find(b'\0', entry[0])
    if end < 0:
        raise SystemExit('invalid section name')
    if bytes(names[entry[0]:end]) == wanted:
        found.append(entry)
if len(found) != 1:
    raise SystemExit('section %s: expected exactly one, found %d' % (wanted.decode(), len(found)))
offset, length = found[0][4:6]
if not length or offset + length > len(data):
    raise SystemExit('invalid section bounds')
with open(output, 'wb') as out:
    out.write(data[offset:offset + length])
