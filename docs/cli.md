# Command line

[AW Gateway](../README.md) · [Documentation](README.md)

For the experimental peer build, see [remote build commands](guides/peer-builds.md#run-and-collect).

Use `aw-gateway --help` for the host CLI or `aw-gateway COMMAND --help` for
a command's options. `aw-gateway help` prints the [SSH dispatch](ssh.md)
summary. With no command, Gateway enters SSH dispatch.

- [Configuration and defaults](#configuration-and-defaults)
- [Targets and sessions](#targets-and-sessions)
- [Lifecycle commands](#lifecycle-commands)
- [Run commands and launches](#run-commands-and-launches)
- [SSH keys and client files](#ssh-keys-and-client-files)
- [Container helpers](#container-helpers)
- [Copy files and directories with `cp`](#copy-files-and-directories)

## Configuration and defaults

```text
aw-gateway [--config PATH] [--log-level LEVEL] [--context KEY=VALUE]... [--context-file PATH]... COMMAND
```

Put global options before the command, especially for named launches.
`--config` overrides `AW_GATEWAY_CONFIG` and `--log-level` overrides
`AW_GATEWAY_LOG_LEVEL`. Repeat `--context` or `--context-file` to supply
[delegated context](configuration.md#delegated-context) for runtime operations.
Use JSON objects with string values, up to 64 KiB per file and 64 distinct
keys in total. Repeating a key fails. Keep secrets out of context.
Use `-h` or `--help` for help and `-V` or `--version` for the version.

```text
config paths [--json]
config validate
targets [--json]
set-default <target-or-image>
show-default
reset-default
set-default --reset
http
help
```

- `config paths` shows the effective user, config and state directories,
  candidates and [selected config](configuration.md#choose-a-configuration).
  It can run without a valid config. `config validate` loads and checks the
  selected file and prints `ok` on success.
- `targets` lists configured targets without starting or inspecting guests.
  Use `targets --json` to see resource choices (`vars`), their bindings
  (`resource_vars`) and defaults (`resources`) where configured. For local
  [owner targets](owner.md), it also reports `owner_profiles_sha256` and
  the effective `owner_pty_slots`.
- `show-default` shows the effective default. `set-default` saves a per-user
  container selection. An exact target name wins, followed by a unique
  matching configured image. Image matching ignores a leading `localhost/`
  and trailing `:latest`. `reset-default` or `set-default --reset` clears the
  saved choice and restores the configured default. A saved choice also
  applies when you change config files.
- `http` starts the [HTTP API](http-api.md) using the selected config.
  It exits with `http listener is disabled in config` unless enabled.

## Targets and sessions

A container session tracks a gateway connection or invocation for idle
cleanup. A session ID on an ephemeral target identifies the container.
Several commands can use that ID.

| Target | How to select an instance |
| --- | --- |
| Fixed container | Use the target or its default. Omit `--session-id` on every command. |
| Ephemeral container | `up`, `run`, `shell`, `launch` and `connect` generate a fresh 12-character lowercase hexadecimal ID unless supplied. Targeted `status`, `cp`, `stop` and `remove` require an explicit ID. |
| [Modal VM](guides/modal.md) | Use the exact target or a launch bound to it. Start a build session with `up` or an exclusive worker session with `owner`. Pass its ID on subsequent operations. Both `stop` and `remove` permanently discard the VM and its files. |

Supply `--session-id ID` at creation for repeatable naming. IDs use 1–64
ASCII letters, digits, `-`, `_` or `.`, excluding `.` and `..`. Start a container
ID with a letter, digit or `_` for its control socket path. Container
workspace cleanup needs at least three characters. The rendered container
name must also be valid. For Modal, save a unique ID and the exact resource
choices before provisioning so you can retry after an interruption. Active
Modal `up --json` and `status --json` responses include the saved `target_vars`
and `resources`. To change size, start a new session.

## Lifecycle commands

```text
up [target] [--json] [--session-id ID] [--var name=value]...
status [target] [--json] [--session-id ID]
status --all [--json]
stop [target] [--session-id ID]
remove [target] [--session-id ID]
reconcile <target> [--dry-run] [--json]
reconcile --all [--dry-run] [--json]
```

- `up` starts or reuses the target and reports readiness. Only local
  `up --var` accepts target variables. Name the exact configured target
  and select an approved enum value for each choice. See [container
  resource limits](resources.md#container-resource-limits).
  Container readiness always prints as JSON. With `local_ssh.mode = "listen"`,
  keep `up` running even when the backend uses a published port. Other
  container modes return after readiness without holding a session.
- `status` reports a Modal session or a container's state. A stopped
  container still has a name. Only a successful targeted container response
  with `container: null` confirms absence. An inconclusive lookup exits nonzero.
- `status --all` lists tracked Modal sessions in the current context and
  existing managed containers for the current user from runtime labels.
  It omits uncreated targets and unrelated or unlabeled containers.
  Omit both the target and `--session-id` with `--all`.
- `stop` stops the selected container. `remove` stops it if needed and
  removes it so the next start uses the current config. Save needed files
  first. Removing an absent container succeeds. If inspection cannot
  establish absence or presence, removal fails and skips workspace cleanup.
- `reconcile` handles [interrupted container cleanup](lifecycle.md#recovering-interrupted-cleanup)
  or [interrupted Modal operations](guides/modal.md#recover-interruption)
  locally. Preview with `--dry-run`.

Explicit `remove` also attempts to delete a session workspace when
`workspace.cleanup` differs from `never`. If the container is absent,
context-scoped cleanup requires a matching session marker context. Gateway
logs workspace cleanup failures and skipped context checks. The command
result reports the container removal outcome.

## Run commands and launches

```text
run [--session-id ID] [target] [--cwd DIR] -- <command> [args...]
shell [--session-id ID] [target] [--cwd DIR] [-- <shell-args>...]
owner <target> --session-id ID
launches [--json]
launch show <name> [--json]
launch <name> [--session-id ID] [--var key=value]... [-- <args...>]
```

`owner` starts a dedicated ephemeral Podman or Docker container on Linux,
or an [offline Modal VM](guides/modal.md#run-a-live-worker). It prints a
single JSON line identifying its local endpoint. Use the [owner protocol](owner.md)
from a controller with piped stdin and stdout. Modal supports one pipe at a time.

`run` requires a command after `--`. `shell` opens the container's
`identity.session_shell` via runtime exec on the local CLI. `--cwd`
selects the guest working directory. `launches` lists named workflows.
`launch show NAME` displays the inputs, setup steps and final command.
`launch NAME` executes them. Launch variables are independent of target
resource choices. Arguments after `--` require `allow_args = true` and
replace the launch's `{args}` element.

Execution starts or reuses containers as needed. To move data between a
guest and the host, use [`cp`](#copy-files-and-directories).
Modal `run` and `launch` require a live VM. For a prepared fixed `ubuntu` container with
the [report launch](launches.md#try-a-launch) in `gateway.toml`, try

```sh
export AW_GATEWAY_CONFIG="$PWD/gateway.toml"
aw-gateway run ubuntu --cwd /tmp -- pwd
aw-gateway launch show report --json
aw-gateway launch report --var project=demo --var build=3 --var debug=true -- "Tests passed"
```

For foreground container execution, `SIGINT`, `SIGTERM` and `SIGHUP` cancel
the final command with in-container process cleanup and normal session
cleanup. See [cancellation during setup and workspace cleanup](lifecycle.md#workspace-cleanup-and-cancellation).

## SSH keys and client files

```text
connect [--session-id ID] [target]
add-key [target] [--public-key PATH|-]
add-host-key [--public-key PATH|-]
add-container-key [target] [--public-key PATH|-]
client-config [target] [--identity-file PATH]
client-bundle [target] [--identity-file PATH] [--rotate-key]
```

`connect` starts or reuses a container and proxies the current SSH stream
to its SSH endpoint. Key and client file commands that select a container
need a fixed SSH target. [SSH dispatch](ssh.md) accepts `--session-id` for
`connect`, `run`, `launch`, `stop` and `remove`. SSH `up` accepts only an
optional target and SSH `status` always prints JSON.

- `add-host-key` adds a public key to the host account's
  `~/.ssh/authorized_keys`. `add-container-key` adds it to the target
  container's authorized keys. `add-key` updates the host first and then
  the container. Check both if the second step fails.
- Use `--public-key PATH` for a file on the gateway host or `--public-key -`
  to read stdin. Omit it to prompt. Provide one public key up to 16 KiB
  with no surrounding whitespace and an optional trailing LF or CRLF.
  Installed keys use LF.
- `client-config` writes and prints SSH config using your own key material.
  `--identity-file PATH` sets `IdentityFile` and `IdentitiesOnly yes`.
- `client-bundle` creates or reuses a managed inner key pair and prints the
  gateway host directory containing both keys and `ssh_config`. Protect the
  private key. `--identity-file PATH` sets its path in the generated config.
  `--rotate-key` replaces the managed pair and authorizes the new public key.
  Remove the old authorized key separately if access must be revoked.

## Container helpers

```text
aw-container-agent [--config PATH] [--log-level LEVEL] config validate
aw-container-agent [--config PATH] [--log-level LEVEL] config init [path] [--force]
aw-container-agent [--preserve-core-for NAME[,NAME...]] [--config PATH] [--log-level LEVEL] run
aw-container-agent service [--catalog PATH] list
aw-container-agent service [--catalog PATH] status NAME
aw-container-agent service [--catalog PATH] enable NAME
aw-container-agent service [--catalog PATH] disable NAME
aw-container-bootstrap [--preserve-core-for NAME[,NAME...]] [--config PATH] [--bootstrap-config PATH] [--log-level LEVEL]
aw-ssh-command-filter --config PATH
```

`aw-container-agent config init` writes the embedded sample and refuses to
overwrite an existing file without `--force`. `config validate` checks the
selected file. `run` (also the default) starts configured services, control
socket, SSH bridge and cleanup. The [service commands](services.md)
read the public catalog and inspect or change saved preferences. For a
custom catalog, pass its path with `--catalog`. Use `-h` or `--help` for
agent help and `-V` or `--version` for its version.

`aw-container-bootstrap` prepares identity and runs configured bootstrap
steps before executing the agent. Both programs accept `AW_CONTAINER_AGENT_CONFIG`
and `AW_CONTAINER_AGENT_LOG_LEVEL`. Bootstrap also accepts
`AW_CONTAINER_BOOTSTRAP_CONFIG` for the rendered bootstrap file.

For standalone Linux startup, put `--preserve-core-for` first, followed
by a separate comma-separated list of unique service names in ASCII order.
For example, `aw-container-agent --preserve-core-for worker --config agent.toml run`.
Bootstrap forwards the option to the agent. The agent checks the names
against its configuration at startup. Use [the Gateway settings](services.md#core-limits-for-development)
on managed targets. Neither guest configuration file accepts those settings.

`aw-ssh-command-filter` is a container SSHD `ForceCommand` helper. Its
required `--config` selects the SSH transfer policy.

## Copy files and directories

`aw-gateway cp` uses the host CLI to copy one regular file or a whole
directory tree between the host and an exact target name. It runs a single
foreground command in the guest, which needs `python3` (3.9 or newer,
standard library only). The four `Containerfile.ubuntu` images include
Python. The plain Ubuntu image in the quickstart lacks it. Container
transfers need no Python on the host. Modal uses its existing controller
helper. No extra listener or file transfer service is required.

```text
aw-gateway cp [--session-id ID] [--compress] [--exclude PATTERN]... [--exclude-from FILE]... [--gitignore] SOURCE DESTINATION
```

Use the fixed `ubuntu` target from a runtime-exec example. Start with
`./reviewed-inputs` containing `src/` and `out/`, and a local `main.rs`.
Choose fresh destinations for both directories.

```sh
# Upload an entire source tree to a new directory. /tmp must already exist.
aw-gateway cp --compress ./reviewed-inputs ubuntu:/tmp/project
# Replace one file. Use a trailing slash to retain its basename.
aw-gateway cp ./main.rs ubuntu:/tmp/project/src/
# Retrieve the output directory into a new directory on the host.
aw-gateway cp ubuntu:/tmp/project/out ./build-output
```

- One operand must be `TARGET:/absolute/path`. Prefix a local name containing
  a colon with `./`. Quote paths with spaces. There is no guest shell
  expansion. `-`, target images, implicit targets and guest-to-guest
  transfers are unsupported.
- **The destination is exact.** A trailing `/` selects an existing directory
  and appends the source basename once. A file may replace a regular file.
  A directory needs a new name, even when the existing tree is empty.
  Parents must exist. A trailing `/` on the source requires a directory.
  Host `.` takes the name of the current directory. A guest source must
  have a basename. Guest paths cannot traverse symlinks, including in a
  parent directory.
- The copy includes dotfiles and empty directories. Review the tree and keep
  credentials, Gateway configuration and state, caches and unrelated files
  outside it. An included symlink or special file aborts the transfer.
  Regular hard links copy independently. Keep the input and destination
  parent stable during the operation. No concurrent filesystem snapshot is taken.
- Names use UTF-8 without control characters, backslashes, empty, `.`, `..`
  or `.aw-gateway` components. Paths inside the tree are limited to 128
  components and 4096 bytes with at most 255 bytes per component. Each copy
  permits 100,000 entries including the root and 16 GiB of uncompressed
  data including metadata. An individual guest operand must fit 4096 bytes.
- The receiving account owns the result. Directories and owner-executable
  files get mode `0700`, other files `0600`. File modification times are
  preserved to nanoseconds with pre-1970 times set to the epoch. A
  filesystem unable to represent a timestamp exactly may reject the copy.
  Keep the same user for upload, build and download.
- `--compress` uses one fast gzip stream for the tree. It helps most with
  source files. Already compressed artifacts can travel uncompressed.
  Completion requires an end-to-end SHA-256 check. Treat contents as
  untrusted and verify an independent build checksum before use.

### Exclude files and directories

Use `--exclude PATTERN` and `--exclude-from FILE` in either direction.
Repeat either option to skip more paths. Filters require a directory
source, even with an empty rule file. The sender prunes excluded directories
before reading their contents. The source root and empty directories stay.

The first two examples assume a live [Modal build session](guides/modal.md#run-a-build)
with its ID in `$session`. Build the project between the upload and
download. The last example is a separate container upload.

```sh
aw-gateway cp --session-id "$session" --exclude .git --exclude '/target/' \
  --exclude 'node_modules/' --exclude '.env*' ./project builder:/work/src
aw-gateway cp --session-id "$session" --exclude-from ./omit.txt \
  --exclude '/debug/' builder:/work/src/out ./artifacts
aw-gateway cp --gitignore --exclude '*.log' ./repo ubuntu:/tmp/repo
```

Quote shell globs. Rules use a subset of
[rsync patterns](https://download.samba.org/pub/rsync/rsync.1#PATTERN_MATCHING_RULES)
relative to the **contents** of the source. Any match excludes the entry.
Matching is case-sensitive, including on macOS. Dotfiles match normally.

| Pattern | What it excludes |
| --- | --- |
| `.git` | Files or directories named `.git` at any depth |
| `target/` | Real directories named `target` at any depth |
| `/target/` | Only that directory at the top level |
| `build/cache` | This component suffix at any depth |
| `*.log`, `test?.o` | A basename glob. `*` matches zero or more bytes, `?` one UTF-8 byte. Neither crosses `/`. |
| `src/**/tmp` | Zero or more intervening directories, including `src/tmp` |
| `cache/**` | All descendants. Keeps the cache directory. |
| `cache/***` | Same as `cache/`. A regular file named cache stays. |

Use `**` as a whole component. A leading `**/` can match zero directories.
Only a final `/***` after a non-globstar component is shorthand. Square
brackets, backslashes, control characters, `.` or `..` components, empty
components, leading `!` and rsync rule prefixes (`+ ` or `- `) are rejected.
Braces and commas are literal. Use `--exclude=-name` for a leading hyphen.

Each rule file must be a regular local UTF-8 file, one pattern per line
(LF or CRLF). An initial UTF-8 BOM, empty lines and lines starting with
`#` or `;` are ignored.
Spaces are significant. A rule file inside the source is still copied
unless excluded. **Download patterns are sent to the target.** Keep
secrets out of them. The host checks the returned entries before publishing.

On uploads, `--gitignore` skips `.git` and applies nested `.gitignore` files,
including negation. Use the worktree root when inside a repository. Outside
a worktree, rules start at the selected directory. Gateway uses the Rust
`ignore` library without Git, the index, global exclusions or Git settings.
Even a tracked file matching a rule is skipped. Deeper rules take precedence.
Negation cannot reopen a pruned directory or an explicit exclusion.
Filtering out `.gitignore` itself still applies its rules. Keep secrets
outside the source. Ignore files are no guarantee of privacy.

- Controller and workspace protections still apply to operands and rule
  files. An invalid or reserved name in a visited directory still fails.
  Exclude its parent to skip the subtree. A directory-only rule never
  matches a symlink.
- Filtered walks inspect up to one million child names. Only retained
  entries count toward the transfer limits. Up to 256 explicit patterns
  may use 32 KiB on upload or 4092 bytes on download including one LF
  between rules. Each allows 1024 bytes, 128 components, 16 stars and four
  globstars after collapsing consecutive globstar components.
- Up to 32 explicit rule files may total 64 KiB. Each visited `.gitignore`
  must be regular, readable UTF-8 up to 64 KiB. Together they may contain
  up to 1 MiB and 16,384 lines.

### Session and failure behavior

Use `--session-id` for ephemeral targets. Omit it for fixed containers.
Modal requires a live session from `up`. See the [Modal build example](guides/modal.md#run-a-build).
On Modal a copy replaces the last command result. Check the build exit before copying.
Use the exit code of `cp` to confirm local publication. Modal status reports
the guest command and its streams, which can complete before local publication.

Containers use the same user, automatic startup, session hold and cleanup
as `run`. An upload can fail with `not_retained` if it would lose the
workspace or the container under idle cleanup and no other session is
active. This check happens before start and again after publication. A
non-listening `up` does not hold a session. A successful download counts as
a successful session for `workspace.cleanup`. Retrieve everything needed
from a retained failed build in one directory. A failed transfer preserves
a success-only workspace. An `always` cleanup policy still applies.
Keep the local endpoint outside any workspace the selected target may
automatically delete. Gateway refuses overlapping paths in either direction.
Gateway also protects workspace state paths. If `workspace.state_dir` is
`.` or starts with a variable, that protection covers the whole workspace.

Receivers stage privately beside the destination. A new host destination
requires exclusive rename support. Gateway tests this on the destination
filesystem before starting a download. A new single file in the guest
requires hard-link support. A host download publishes
only after verification and a successful guest command. An interrupted
upload may have been published before the reply was lost. Inspect the
destination before retrying. If an upload source fails, Modal gets up to
15 seconds within the command deadline to finish an outstanding write and
deliver EOF. If the session remains busy, check `status` before continuing.
If forced termination leaves a `.aw-cp-`
directory, verify the transfer has ended and the directory belongs to
that operation before removing it. Guest status or a valid digest alone
cannot verify the origin of an artifact.

This command is restricted to trusted local CLI callers with `run` authority.
It has no Gateway SSH action or HTTP endpoint. SSH passthrough continues
to run guest programs under the configured policy. The container SSH
SCP/SFTP policy is independent of this local operation.
