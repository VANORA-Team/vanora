"""Check the Linux archive contains one executable for the selected target."""

import struct
import sys
import tarfile


ELF_MACHINE = {"x86_64": 62, "aarch64": 183, "loongarch64": 258, "riscv64gc": 243}


def main(target, path):
    expected = ELF_MACHINE[target.split("-", 1)[0]]
    with tarfile.open(path, "r:gz") as archive:
        files = archive.getmembers()
        if (len(files) != 1 or files[0].name != "vanora"
                or not files[0].isfile() or not files[0].mode & 0o111):
            raise ValueError("expected a single executable named vanora in the release archive")
        header = archive.extractfile(files[0]).read(20)
        if (len(header) != 20 or header[:7] != b"\x7fELF\x02\x01\x01"
                or struct.unpack_from("<H", header, 18)[0] != expected):
            raise ValueError(f"expected a 64-bit little-endian ELF executable for {target}")


if __name__ == "__main__":
    main(*sys.argv[1:])
