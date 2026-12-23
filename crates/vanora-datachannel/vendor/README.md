# Vendored sources

Unmodified files from these releases, without their tests, examples and build
systems. `../build.rs` compiles them directly.

| Directory | Upstream | Version | License |
| --- | --- | --- | --- |
| `libdatachannel` | <https://github.com/paullouisageneau/libdatachannel> | 0.25.0 (`af4d275e6a61ba3da7ed83dec8d2edb63f51a2bc`) | MPL-2.0 |
| `libjuice` | <https://github.com/paullouisageneau/libjuice> | 1.7.6 (`9924b454794e00237192c799b7d07d9c7b00af2e`) | MPL-2.0 |
| `usrsctp` | <https://github.com/sctplab/usrsctp> | `6a768c4618ca2442cfda21064075f84ff94c1863` | BSD-3-Clause |
| `plog` | <https://github.com/SergiusTheBest/plog> | `94899e0b926ac1b0f4750bfbd495167b4a6ae9ef` | MIT |
| `mbedtls` | <https://github.com/Mbed-TLS/mbedtls> | 3.6.8 (`82e69999f91126589a28b70dd75b69fbcabe2711`) | Apache-2.0 or GPL-2.0-or-later |

The middle three are the revisions that libdatachannel 0.25.0 pins as
submodules.

`cargo audit` does not see these libraries. Watch the releases of
libdatachannel and the security advisories of Mbed TLS.

## Updating

Replace each directory with the same paths from the new release, then update
the table and compare the defines in `../build.rs` with the CMake files of the
new release:

- `libdatachannel`: `LICENSE`, `include/`, `src/`
- `libjuice`: `LICENSE`, `include/`, `src/`
- `usrsctp`: `LICENSE.md`, and the `.c` and `.h` files of `usrsctplib/`
- `plog`: `LICENSE`, `include/`
- `mbedtls`: `LICENSE`, `include/`, and the `.c` and `.h` files of `library/`.
  Use a release tag, which contains the generated sources.
