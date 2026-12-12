# Termux on Android

Vanora's CLI and TUI target 64-bit ARM Android devices running [Termux](https://termux.dev/).
Use the `aarch64-linux-android` build. The Linux ARM64 release expects glibc,
while Android uses Bionic.

**New sessions default to `full-access`.** Shell commands run with Termux's
permissions, including any shared storage you grant it. Android isolates apps
from each other but does not restrict a command to your project. For a
read-only session, run `vanora --permissions read-only`. A requested
`workspace-write` mode also resolves to read-only and refuses shell commands.
See [OS sandbox and default permissions](sandbox.md#default-permissions).

## Install the CI build

Download the `vanora-aarch64-linux-android` artifact from a successful
**Rust CI** run for a revision you trust. Unzip it and copy the enclosed
`vanora-aarch64-linux-android.tar.gz` to your Termux home directory.
In Termux, run

```sh
cd "$HOME"
pkg install bash ca-certificates
mkdir -p "$HOME/vanora-release"
tar -xzf vanora-aarch64-linux-android.tar.gz -C "$HOME/vanora-release"
install -m 755 "$HOME/vanora-release/vanora" "$PREFIX/bin/vanora"
vanora --version
vanora sandbox status
```

Run `vanora` in a project directory and use `/login` and `/model`. The CI build
omits the optional AWS Bedrock and Google Vertex SDKs. Managed browser control
and local Computer Use require desktop backends. Opening a sign-in link in the
Android browser works independently of managed browser control.

## Optional Android integration

Vanora detects Termux through `TERMUX_VERSION` or a `PREFIX` ending in
`com.termux/files/usr`. It uses `termux-open-url` for links and OAuth.

For clipboard and notification support, install the Termux:API app from the
same source as Termux, grant its requested permissions, and run

```sh
pkg install termux-api
termux-toast "Termux:API works"
```

- Copy and paste use `termux-clipboard-set` and `termux-clipboard-get` for text.
  Attach an image from a file with `/image <path>`.
- [Task notifications](json-mode.md) use `termux-notification`. If that command
  cannot start, Vanora tries `termux-toast` and then the TUI terminal fallback.

## Build from source

Initialize the pinned submodules in the Vanora checkout with
`git submodule update --init --recursive`.

### Cross-compile on Linux x86-64

Install stable Rust, Python 3, Clang, libclang development files and the
Android NDK. The same script runs in CI. It selects the NDK's API 24 compiler
and passes the Android headers to QuickJS bindgen.

```sh
rustup target add aarch64-linux-android
export ANDROID_NDK_HOME=/path/to/android-ndk
bash scripts/build-termux.sh
```

Copy `target/aarch64-linux-android/release/vanora` into Termux's home
directory and install it with `install -m 755 vanora "$PREFIX/bin/vanora"`.

### Build inside Termux

Keep both the checkout and Cargo output in private Termux storage. Install
the native tools and use a single build job on memory-constrained devices.

```sh
pkg install rust clang make pkg-config git python ca-certificates
export CC=clang CXX=clang++ AR=llvm-ar
export LIBCLANG_PATH="$PREFIX/lib"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=clang
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
  CARGO_BUILD_JOBS=1 python3 scripts/build-release.py --no-default-features
install -m 755 target/release/vanora "$PREFIX/bin/vanora"
```

## Storage and troubleshooting

- Run `termux-setup-storage` only if you want access to shared files through
  `~/storage`. Copy executables to private storage before running them.
- If certificate discovery fails, check that `ca-certificates` is installed
  and set `SSL_CERT_FILE="$PREFIX/etc/tls/cert.pem"` in the process environment.
- For long sessions, `termux-wake-lock` can help keep the device awake.
  Release it with `termux-wake-unlock`. Android can still stop background apps.
