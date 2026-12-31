# Optional Modal helper

Install this package only on the controller running [AW Gateway](../README.md)
for Modal build sessions. The helper runs once per Gateway operation.
The Gateway owns session records, authorization, deadlines and cleanup.
The helper owns SDK access and binary transport. It has no user CLI.

The helper sends up to 16 MiB of stdin per SDK round trip. It flushes
on EOF, after 10 ms without input or after 250 ms of collecting a partial
batch. When the guest exits, the helper allows up to 10 seconds within the
Gateway command deadline for an outstanding write to be acknowledged.

## Choose an installation

For a [Modal deployment package](../README.md#deployment-packages),
keep the entire installation together and omit `[modal].helper`.
Gateway resolves the real path of `bin/aw-gateway` through any symlink
and runs `lib/aw-gateway/modal/python/install/bin/python3.12` with
`-IBS` and the bundled `bin/main.py`. It never searches the working
directory, `PATH` or installed Python packages. A missing bundle fails
on the first operation that needs a helper. Config validation is offline.

Keep the tree owned by root or by the Gateway account. Prevent group and
world writes to the tree and its parents. Use separate writable locations
for the [private profile](#credentials-and-network) and Gateway state.
Switch versions by pointing the Gateway symlink at a complete new prefix.
An explicitly configured helper always takes precedence, including when
its path is broken. Remove that setting when switching to the bundle.
Restore it if rolling back to a version that requires a standalone helper.

## Build a Modal package

Use Python 3.14+ with zstd support on the build host. On Linux, install
GNU binutils for `strip` to remove debug information. Select the full
[CPython 3.12.16 archive](https://github.com/astral-sh/python-build-standalone/releases/tag/20261215)
for your build platform. Use `x86_64-unknown-linux-gnu` or
`aarch64-unknown-linux-gnu` on glibc Linux, or `aarch64-apple-darwin`
on Apple silicon. For example, on Linux x86-64 run

```sh
triple=x86_64-unknown-linux-gnu
archive="$HOME/cpython-$triple.tar.zst"
curl -fL -o "$archive" \
  "https://github.com/astral-sh/python-build-standalone/releases/download/20261215/cpython-3.12.16%2B20261215-$triple-pgo%2Blto-full.tar.zst"
python3.14 -IB scripts/package.py "$HOME/aw-gateway-modal" --modal-runtime "$archive"
```

The builder checks the platform-specific SHA-256 before extraction,
installs only hash-locked wheels, precompiles hash-checked bytecode for
faster startup and tests the moved helper and SDK without credentials or
a sandbox. To build with cached wheels, add
`--wheelhouse /path/to/wheels` using the download command below.
From the matching source checkout, repeat the offline checks with
`python3 -IB scripts/test-package.py "$HOME/aw-gateway-modal" --modal`.

## Install a standalone helper

Use the version 3 helper from the same revision as Gateway. An incompatible
helper or SDK stops the command during the handshake. If upgrading a
preview controller, [drain it before switching](../docs/guides/modal.md#upgrade-or-roll-back-a-preview-controller).

Use a trusted CPython 3.12 with `venv` and `ensurepip`. The
[lock](requirements.lock) includes wheels for glibc Linux on x86-64 and
arm64, and macOS arm64. The selected wheels and their notices are listed in
the [dependency inventory](DEPENDENCIES.md). A wheel must be available for
the controller's platform. Source builds are disabled.

Choose a new directory under a trusted, existing parent. Use the same
account that will run Gateway. From the repository root run

```sh
prefix="$HOME/aw-modal-3"
python3.12 -I -B modal-helper/install.py --prefix "$prefix"
python3.12 -I -B modal-helper/test_installed.py --prefix "$prefix"
```

The installer requires a canonical absolute prefix. It uses a temporary
virtual environment to install the hash-locked SDK and proxy dependencies.
The resulting executable is `$prefix/bin/aw-modal-helper`. Put its literal
absolute path in `[modal].helper`. The installed program runs the same fixed
CPython interpreter in isolated mode without site initialization. Keep that
interpreter and the entire prefix in place. Use a whitespace-free interpreter
path short enough for the host's shebang limit. The installer rejects lines
longer than 255 bytes.

Use absolute paths without symlinks for the helper executable, profile and
optional CA file. Every directory in each path must be owned by root or
the account running Gateway. Group or world write access is allowed only
on sticky directories above the file's immediate parent. The files must
also be regular files owned by root or the Gateway account, without group
or world write access. The profile and its parent have stricter requirements
described below.

For an offline installation, prepare a wheelhouse on a machine with the same
platform and interpreter. Transfer the directory to the controller and pass
its path to the installer.

```sh
python3.12 -m pip download --only-binary=:all: --require-hashes \
  -r modal-helper/requirements.lock --dest /path/to/wheels
python3.12 -I -B modal-helper/install.py --prefix "$prefix" \
  --wheelhouse /path/to/wheels
```

## Credentials and network

Provision the selected profile in a separate private file. The profile name
must match `[modal].profile`. For example, the profile named `builder` has this
shape with synthetic values.

```toml
[builder]
token_id = "REPLACE_WITH_SERVICE_USER_TOKEN_ID"
token_secret = "REPLACE_WITH_SERVICE_USER_TOKEN_SECRET"
```

Use a regular file owned by the controller account, mode `0600`, with one
link, at most 64 KiB, inside an owner-only `0700` directory. All profiles in
that file must have both token fields. The only additional field allowed is
a boolean `active` marker. Keep the deployment environment and network
settings in Gateway's configuration. Never add this file to project inputs,
an image, a guest environment or a source archive.

The controller supplies either the configured HTTP CONNECT proxy or an
explicit instruction to bypass ambient proxy discovery. A configured CA
file must be readable and load successfully. Both the API and the worker
command router need working TLS and HTTP/2 gRPC. These controller
connections are independent of the guest's `network_enabled` setting.
The version 3 create request requires a boolean `block_network`. Gateway
sends `true` unless the target explicitly enables networking.

## Maintenance

Run `python3.12 -I -B modal-helper/test_helper.py -v` to exercise lifecycle
gates, process recovery and binary pipes against a fake SDK. The installed
checks above launch the real isolated helper with a synthetic profile,
verify its version handshake and check the pinned SDK's conversion of
every supported CPU value to millicores, including equal request and limit
pairs. These checks make no provider requests. Keep the SDK pinned at 1.7.1 until the private
protocol, proxy behavior, transfers and cancellation are qualified again.
Install upgrades into a new prefix and keep the old one available until all
sessions using that deployment have been reconciled.
