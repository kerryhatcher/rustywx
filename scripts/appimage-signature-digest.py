#!/usr/bin/env python3
"""Reconstruct the SHA-256 text signed by appimagetool 1.9.1."""
import hashlib
import struct
import sys

# appimagetool signs the complete file before embedding these two sections.
with open(sys.argv[1], 'rb') as image:
    data = bytearray(image.read())
if data[:5] != b'\x7fELF\x02' or data[5] not in (1, 2):
    raise SystemExit('expected an ELF64 AppImage')
endian = '<' if data[5] == 1 else '>'
shoff = struct.unpack_from(endian + 'Q', data, 40)[0]
entsize, count, names_index = struct.unpack_from(endian + 'HHH', data, 58)
if entsize < 64 or not count or names_index >= count or shoff + entsize * count > len(data):
    raise SystemExit('invalid ELF section table')
def section(index):
    return struct.unpack_from(endian + 'IIQQQQIIQQ', data, shoff + index * entsize)
names_section = section(names_index)
start, size = names_section[4:6]
if start + size > len(data):
    raise SystemExit('invalid ELF names table')
names = data[start:start + size]
sections = {}
for index in range(count):
    entry = section(index)
    name_start = entry[0]
    name_end = names.find(b'\0', name_start)
    if name_end < 0:
        raise SystemExit('invalid section name')
    name = bytes(names[name_start:name_end])
    if name in (b'.sha256_sig', b'.sig_key'):
        offset, length = entry[4:6]
        if name in sections or not length or offset + length > len(data):
            raise SystemExit('invalid signature section')
        sections[name] = (offset, length)
if len(sections) != 2:
    raise SystemExit('missing signature sections')
for offset, length in sections.values():
    data[offset:offset + length] = b'\0' * length
sys.stdout.write(hashlib.sha256(data).hexdigest())
