#!/usr/bin/env python3
"""Checks how Windows will find the DLLs a release executable imports.

    python3 scripts/check-pe-loading.py <md-viewer.exe>
    python3 scripts/check-pe-loading.py --self-test

Fails unless DependentLoadFlags is 0x800 (imported DLLs come from System32 only, not the folder the
executable is in) and the C runtime is linked in, so that no VCRUNTIME, MSVCP or api-ms-win-crt DLL
is imported. Called by check-release-binary.sh. Standard library only.
"""
import struct
import sys

SEARCH_SYSTEM32 = 0x800
C_RUNTIME = ("vcruntime", "msvcp", "api-ms-win-crt-")

# Data directory numbers, and the layout of the 64-bit load configuration.
IMPORT, LOAD_CONFIG, DELAY_IMPORT = 1, 10, 13
DEPENDENT_LOAD_FLAGS_AT = 78


class BadFile(Exception):
    pass


class Pe:
    """The few parts of a 64-bit PE file needed here."""

    def __init__(self, data):
        self.data = data
        if data[:2] != b"MZ":
            raise BadFile("not a Windows executable")
        pe = self.u32(0x3C)
        if data[pe:pe + 4] != b"PE\0\0":
            raise BadFile("no PE header")
        optional = pe + 24
        if self.u16(optional) != 0x20B:
            raise BadFile("not a 64-bit executable")
        self.directories = optional + 112
        self.directory_count = self.u32(optional + 108)
        self.sections = []
        table = optional + self.u16(pe + 20)
        for at in range(table, table + 40 * self.u16(pe + 6), 40):
            _, address, raw_size, raw_at = struct.unpack("<4I", self.take(at + 8, 16))
            self.sections.append((address, raw_size, raw_at))

    def take(self, at, size):
        part = self.data[at:at + size]
        if len(part) != size:
            raise BadFile("truncated")
        return part

    def u16(self, at):
        return struct.unpack("<H", self.take(at, 2))[0]

    def u32(self, at):
        return struct.unpack("<I", self.take(at, 4))[0]

    def offset(self, address):
        """The place in the file of an address in the loaded image."""
        for start, size, raw_at in self.sections:
            if start <= address < start + size:
                return raw_at + address - start
        raise BadFile(f"address {address:#x} is in no section")

    def directory(self, number):
        """The file offset of a data directory, or None if the file has none."""
        if number >= self.directory_count:
            return None
        address = self.u32(self.directories + 8 * number)
        return self.offset(address) if address else None

    def dependent_load_flags(self):
        at = self.directory(LOAD_CONFIG)
        # The structure starts with its own size; an old, short one has no such field.
        if at is None or self.u32(at) < DEPENDENT_LOAD_FLAGS_AT + 2:
            return 0
        return self.u16(at + DEPENDENT_LOAD_FLAGS_AT)

    def imports(self):
        """Names of the DLLs in the import table and the delay-load import table."""
        names = []
        for number, entry_size, name_at in ((IMPORT, 20, 12), (DELAY_IMPORT, 32, 4)):
            at = self.directory(number)
            while at is not None and (name := self.u32(at + name_at)):
                start = self.offset(name)
                end = self.data.index(b"\0", start)
                names.append(self.data[start:end].decode("ascii", "replace"))
                at += entry_size
        return names


def problems(data):
    pe = Pe(data)
    found = []
    flags = pe.dependent_load_flags()
    if flags != SEARCH_SYSTEM32:
        found.append(f"DependentLoadFlags is {flags:#x}, expected {SEARCH_SYSTEM32:#x} (link with /DEPENDENTLOADFLAG:0x800)")
    names = pe.imports()
    if not names:
        found.append("no imports found, so the import table was not read correctly")
    runtime = [n for n in names if n.lower().startswith(C_RUNTIME)]
    if runtime:
        found.append(f"imports the C runtime: {', '.join(runtime)} (build with -C target-feature=+crt-static)")
    return found


def sample(flags, names, delayed=(), config_size=320):
    """A minimal executable: headers, then one section holding the three tables."""
    base, raw_at = 0x1000, 0x400
    tables = {IMPORT: 0, DELAY_IMPORT: 0x200, LOAD_CONFIG: 0x400}
    section = bytearray(0x1000)
    struct.pack_into("<I", section, tables[LOAD_CONFIG], config_size)
    struct.pack_into("<H", section, tables[LOAD_CONFIG] + DEPENDENT_LOAD_FLAGS_AT, flags)
    text_at = 0x800
    for number, size, name_at, dlls in ((IMPORT, 20, 12, names), (DELAY_IMPORT, 32, 4, delayed)):
        for i, name in enumerate(dlls):
            struct.pack_into("<I", section, tables[number] + size * i + name_at, base + text_at)
            section[text_at:text_at + len(name)] = name.encode()
            text_at += len(name) + 1
    data = bytearray(raw_at)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 0x80)
    data[0x80:0x84] = b"PE\0\0"
    struct.pack_into("<H", data, 0x86, 1)        # one section
    struct.pack_into("<H", data, 0x94, 240)      # size of the optional header
    optional = 0x98
    struct.pack_into("<H", data, optional, 0x20B)
    struct.pack_into("<I", data, optional + 108, 16)
    for number, at in tables.items():
        if number != DELAY_IMPORT or delayed:
            struct.pack_into("<I", data, optional + 112 + 8 * number, base + at)
    struct.pack_into("<4I", data, optional + 240 + 8, len(section), base, len(section), raw_at)
    return bytes(data + section)


def self_test():
    system = ["KERNEL32.dll", "dxgi.dll", "api-ms-win-core-synch-l1-2-0.dll"]
    cases = [
        ("good file", sample(0x800, system), 0),
        ("no flags", sample(0, system), 1),
        ("other flags", sample(0x1000, system), 1),
        ("short load configuration", sample(0x800, system, config_size=64), 1),
        ("vcruntime", sample(0x800, system + ["VCRUNTIME140.dll"]), 1),
        ("msvcp", sample(0x800, system + ["msvcp140.dll"]), 1),
        ("universal runtime", sample(0x800, system + ["api-ms-win-crt-heap-l1-1-0.dll"]), 1),
        ("delay-loaded runtime", sample(0x800, system, ["VCRUNTIME140_1.dll"]), 1),
        ("both", sample(0, system + ["VCRUNTIME140.dll"]), 2),
        ("no imports", sample(0x800, []), 1),
    ]
    for name, data, expected in cases:
        found = problems(data)
        if len(found) != expected:
            sys.exit(f"self-test failed: {name}: expected {expected} problem(s), got {found}")
    for name, data in (("not a PE file", b"\x7fELF"), ("cut short", sample(0x800, system)[:0x410])):
        try:
            problems(data)
        except BadFile:
            continue
        sys.exit(f"self-test failed: {name} was accepted")
    print(f"self-test: {len(cases) + 2} cases ok")


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: check-pe-loading.py FILE | --self-test")
    if sys.argv[1] == "--self-test":
        return self_test()
    with open(sys.argv[1], "rb") as f:
        data = f.read()
    try:
        found = problems(data)
    except (BadFile, ValueError) as e:
        sys.exit(f"cannot read {sys.argv[1]}: {e}")
    if found:
        sys.exit("\n".join(found))
    print("DLL loading: System32 only, C runtime linked in")


if __name__ == "__main__":
    main()
