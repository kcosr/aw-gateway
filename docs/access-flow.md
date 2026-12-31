# Access Flow relay and identity tokens

[AW Gateway](../README.md) · [Documentation](README.md)

The optional Access Flow relay runs inside `aw-container-agent`. Use the
[firewall guide](guides/firewall.md) for traffic redirection and the
[proxy guide](guides/proxy.md) for trust and service setup.

[Remote TLS](#remote-tls) · [Rotation](#rotate-certificates-and-credentials) ·
[Transport changes](#switch-from-unix-to-remote-tls) ·
[Credential helper](#credential-helper)

## Routes

This excerpt assumes an enabled agent with a required `transparent-firewall`
service and an exposed proxy socket. Every route listens on IPv4 loopback, recovers the
original redirected destination, publishes an AW Access Flow preface, and
connects through one configured Access Flow transport. Presentation is a strict tagged choice of
`disabled`, `anonymous`, or `bearer_environment`:

```toml
[target_defaults.container_agent]
access_flow_execution_context = "external"

[target_defaults.container_agent.access_flow_relay]
setup_timeout = "2s"
drain_timeout = "10s"
max_connections = 1024
copy_buffer_bytes_per_direction = 16384
start_after_services = ["transparent-firewall"]

[target_defaults.container_agent.access_flow_relay.presentation]
kind = "bearer_environment"
variable = "AW_IDENTITY_TOKEN"

[[target_defaults.container_agent.access_flow_relay.routes]]
name = "http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[target_defaults.container_agent.access_flow_relay.routes.transport]
kind = "unix"
path = "/run/acl-proxy/transparent-http.sock"
```

`allowed_destination_ports` accepts an explicit nonempty port list or `"any"`.
For opaque TCP forwarding, add a separate route to the proxy's TCP Access Flow
listener and opt into the firewall's `--tcp-port` catch-all redirect. Existing
HTTP(S) interception stays on its own routes; `--http-destination-ports` and
`--https-destination-ports` select additional inspected ports. Proxy TCP policy
still defaults to deny: relay admission does not grant destination access.
See [opaque TCP and nonstandard HTTP ports](guides/firewall.md#opaque-tcp-and-nonstandard-http-ports)
for the Unix/TLS configuration, ordered exceptions, and offline firewall preview.

`access_flow_execution_context` is an optional operator-authored label shared by
every route in the relay plan. Values must match `[a-z][a-z0-9_-]{0,63}` and are
literal: they are not rendered from target templates, runtime context, or the
container environment. A present value requires an Access Flow relay; an absent
value remains valid. Updated container agents always write AW Access Flow v2,
using a zero-length context when the field is absent. Server-side v1 acceptance
supports older agent binaries and does not synthesize a context.

## Remote TLS

Compare the [Gateway profile](../examples/docker/gateway-access-flow-tls.toml)
and its [standalone agent equivalent](../examples/docker/container-agent-access-flow-tls.toml).
A route may use TLS/TCP. `system` uses the container process's platform
store and needs no CA mount. For `custom` or `system_plus_custom`, provision the
explicit trust bundle through a read-only mount. Mount the containing directory
rather than the individual file so an atomic host-side replacement remains
visible to a later `SIGHUP`:

```toml
[[target_defaults.container_mounts]]
source = "/opt/aw-gateway/trust/acl-proxy"
target = "/etc/aw-gateway/acl-proxy-trust"
mode = "ro"
```

The dedicated
[`examples/docker/gateway-access-flow-tls.toml`](../examples/docker/gateway-access-flow-tls.toml)
profile shows the mount and relay configuration together. It is a configuration
shape, not a complete transparent-network policy: the deployment must also
redirect workload TCP ports 80 and 443 to the loopback relay listeners and
permit only the relay's narrowly scoped network path to the configured remote
proxy addresses and ports. See
[Remote Access Flow TLS/TCP](guides/firewall.md#remote-access-flow-tlstcp)
for the required firewall boundary.

The Docker TLS examples assume one relay source per Proxy and cap the relay
at 64 active flows, matching each corresponding Proxy listener's global
`max_connections`. Check the receiving Proxy's global, handshake and per-source limits
when sizing the relay. Deployments with multiple independent relay source
addresses may enable and size the Proxy's per-source policy explicitly.

Before starting the profile's root-run container agent, provision the host
source as root-owned, single-link material:

```bash
sudo install -d -o root -g root -m 0755 /opt/aw-gateway/trust/acl-proxy
sudo install -o root -g root -m 0644 ./acl-proxy-roots.pem \
  /opt/aw-gateway/trust/acl-proxy/roots.pem
```

The secure loader evaluates metadata in the container's filesystem view.
`/`, every directory component, and the PEM leaf must be owned by root or the
agent's effective UID and must not be group- or world-writable. No component
may be a symlink. The leaf must be a nonempty regular file with exactly one
hard link, at most 2,113,536 bytes of PEM, at most 128 certificates, and at
most 1 MiB of aggregate DER. For the shipped root-run profile, use root
ownership as shown above. A read-only mount prevents container writes but does
not make unsafe source ownership, modes, links, or host-side mutation trusted.

The corresponding TLS route is:

```toml
[[target_defaults.container_agent.access_flow_relay.routes]]
name = "http"
listen = "127.0.0.1:3128"
allowed_destination_ports = [80]

[target_defaults.container_agent.access_flow_relay.routes.transport]
kind = "tls_tcp"
address = "proxy.example.com:7443"
server_name = "proxy.example.com"
trust = "custom"
ca_certificate = "/etc/aw-gateway/acl-proxy-trust/roots.pem"
```

TLS routes accept the same `disabled`, `anonymous`, and `bearer_environment`
presentations as Unix routes. Presentation is independent of transport: a
remote Proxy may derive identity from the observed TLS/TCP peer when its
listener policy permits it, while bearer-authenticated deployments continue to
send the configured token. Unix and TLS routes may coexist in one relay and use
its single configured presentation. Every TLS route requires an explicit
`trust` mode: `system`, `custom`, `system_plus_custom`, or `insecure`. The
`ca_certificate` field is required only for `custom` and
`system_plus_custom`. TLS uses version 1.3, verifies the independently
configured name in every verified mode, requires the exact Access
Flow ALPN, and opens one outer connection for each workload connection. It
does not use client certificates, ambient proxy settings, cleartext fallback,
endpoint fallback, pooling, or multiplexing. Address, server name, and trust
source are literal and are not rendered from target variables.

When `bearer_environment` is selected, every verified trust mode grants its
complete authority set permission to authenticate a server that can receive
the reusable AWAF bearer. For custom
trust, use a dedicated, minimally scoped CA and name rather than a broad
organizational bundle. `system` deliberately grants the complete platform
store that authority. The server private key remains only on the remote ACL
Proxy host; do not mount it into the container, install it in AW Gateway, or
expose it to workloads. Access Flow TLS performs no online OCSP or CRL
retrieval. Revocation therefore requires short-lived server certificates and
explicit trust-generation replacement.

The agent prepares system roots, stable custom PEM sources, or their union
through the shared Access Runtime trust component before reporting relay
readiness. `insecure` still performs encrypted TLS and exact ALPN negotiation
but deliberately skips certificate and server-name authentication. No remote
reachability probe is required. `SIGHUP` atomically reloads the complete trust
generation without reloading route configuration or the bearer. Existing flows
retain their established generation and drain. Candidate construction leaves
the current valid generation ready. Material, custody, or internal failures
then close new admission; transient system-store failures, cancellation, and
generation-budget rejection preserve the ready generation. `SIGTERM` and
Ctrl-C retain their ordered shutdown behavior whether or not the agent control
socket is enabled. Foreground `aw-gateway` signal behavior is unchanged.

## Observability

Agent relay logs expose fixed event kinds (`Prepared`, `Ready`,
`ConnectionOpened`, `ConnectionRejected`, `AdmissionClosed`,
`ConnectionClosed`, `Drained`, `Forced`, and `Failed`), a validated route name
when present, the active-flow count, and the validated original destination when
known. Flow completion observations also include `duration_ms`,
`bytes_to_channel`, and `bytes_from_channel`. A stable, snake-case `category`
and `failure_stage` identify the reason and phase of a failed flow without
requiring operators to parse message text. Categories are `complete`,
`saturated`, `original_destination`, `destination_port`, `channel`, `dns`,
`tcp_connect`, `tls_handshake`, `authentication`, `alpn`, `preface`,
`resource_exhausted`, `setup_deadline`, `cancelled`, `copy`, and `truncation`.

Clean completion, cancellation, stream-copy failure, and TLS truncation are
debug events because ordinary client abandonment can produce them. Admission,
destination, channel-setup, preface, resource, and setup-deadline failures are
warnings. Forced drain is a warning and a fatal relay failure is an error.
Remote transport observations never contain the bearer, raw source addresses,
DNS answers, certificate subjects, SANs, DER bytes or fingerprints, trust or
key paths, key material, arbitrary TLS errors, or untrusted bytes. The
destination is an IP address and port; the relay carries opaque application
bytes and therefore cannot report an inner TLS server name or HTTP URL. TLS key
logging is disabled.

## Rotate certificates and credentials

Server identity and relay trust are independent atomic generations. When the
issuing CA changes, rotate them in this order:

1. Issue a currently valid server-authentication certificate whose SAN matches
   the configured `server_name`. Keep its private key on the Proxy host.
2. Atomically replace the relay PEM bundle with one bounded bundle containing
   both the old and new trust anchors. Send `SIGHUP` to `aw-container-agent`,
   not the foreground `aw-gateway`, and verify aggregate agent readiness.
3. Atomically replace the Proxy certificate chain and matching private key,
   send `SIGHUP` to ACL Proxy, and verify Proxy readiness plus a real HTTP and
   HTTPS Access Flow through every relay population.
4. After every relay has loaded the overlap bundle and old flows have drained,
   atomically replace the relay bundle with the new anchor only, send
   `SIGHUP` to each agent, and repeat readiness and flow verification.

If the server certificate remains under the same trust anchor, skip the overlap
steps and rotate only the complete Proxy identity generation. Never publish a
partial chain/key pair or mutate a mounted PEM file in place.

A failed agent trust reload keeps established flows alive but makes the relay
unready and closes all new Access Flow admission in that agent, including Unix
routes. Restore the last valid complete PEM file and send another `SIGHUP`; do
not add a fallback endpoint or weaken verification. A failed Proxy
certificate/key reload has the corresponding fail-closed effect on Proxy
Access Flow admission. Restore a complete valid identity at the same configured
paths and reload again.

To rotate a bearer, close workload admission, save any data you need,
drain the agent and stop the container. Update the credential source and
Proxy resolver together. For a Gateway-managed target, **remove and
recreate the container** so Gateway fetches the new credential. Restarting
a retained container reuses its original environment. Verify readiness and
authenticated flows before admitting work. Trust reload leaves the bearer,
route configuration, address and server name unchanged.

## Switch from Unix to remote TLS

Unix and TLS/TCP are strict transport alternatives, not availability fallbacks.
To move an existing route:

1. Start and validate the remote Proxy TLS listener, server identity, workload
   bearer resolver, and deny-by-default policy before changing the relay.
2. Install the dedicated relay trust bundle and the exact firewall rules for
   the remote Proxy address and listener ports. Verify that direct web egress
   remains blocked.
3. Build and validate one complete agent configuration that replaces each
   selected route's `unix` transport with `tls_tcp`. Preserve its loopback
   listener and allowed destination ports; do not author alternate endpoints.
4. Drain and stop the target agent, deploy the complete configuration and
   sensitive bearer together, restart, then test transparent HTTP, nested
   HTTPS, policy denial, and fail-closed Proxy loss.

Recreate managed containers when the mount set, socket exposures or injected
credentials change. Save files before removal. Route changes require an
agent restart. Rollback is the same explicit transaction in
reverse: drain and stop the agent, restore the complete prior Unix
configuration and its required socket exposure, restore the matching firewall,
and restart. The relay never attempts Unix after TLS failure or TLS after Unix
failure. Remote TLS still requires a constrained network path from the
container to the Proxy; it does not provide a network-disabled or no-NAT
container mode.

## Identity tokens

`bearer_environment` makes the gateway provision its existing host identity
token under the configured agent variable. On Linux, bootstrap and the
agent each disable dumpability and set the soft core limit to zero on
entry. They retain the hard limit only to pass it to [selected services](services.md#core-limits-for-development).
Bootstrap steps always get cleared environments and zero soft and hard
limits. Services that inherit the deployment token must keep both limits
at zero. The agent consumes and removes the variable before
starting runtime threads, and does not expose the source or bearer through
status, logs or workload sessions. [Explicit service inheritance](services.md#service-environment)
is a separate opt-in. A missing or invalid
bearer fails agent startup. The source name must match
`[A-Za-z_][A-Za-z0-9_]*` and be at most 256 bytes. AW Gateway accepts only
`AW_IDENTITY_TOKEN` or a nonempty application-owned name beginning
`AW_ACCESS_FLOW_`; all other names are rejected.

### Credential helper

The host Gateway resolves an identity token only when creating a container
that needs one, including the first SSH connection to a missing container.
Status, reuse of a running container, and restart of an existing container do
not retrieve credentials. A set `AW_IDENTITY_TOKEN` takes precedence, even if
invalid: it bypasses the helper and file and must itself pass bearer validation.

Configure a generic credential helper in the Gateway's root configuration:

```toml
[identity_token]
helper = ["/usr/local/bin/workspace-identity-helper", "--current-user"]
```

The array is a nonempty executable argument list, run directly without a shell
or variable expansion. Use an absolute executable path for predictable lookup;
a program name is resolved through the Gateway process's `PATH`, and a relative
path containing a slash is resolved against its working directory. The helper
inherits the Gateway process's environment. It receives no input (`/dev/null`
stdin) and has ten seconds to exit. Successful output is exactly one
32–4096-byte RFC 9110 `tchar` bearer followed by one LF. Missing LF, carriage
returns, extra lines, invalid bearer bytes, nonzero exit, and excess output fail
retrieval. Stdout is capped at 4097 bytes and stderr at 4096 bytes. The Gateway
kills the helper at the time limit and on excess output. Helpers should put
plain failure messages on stderr, never credentials.

The per-user `identity-token` file in the user configuration directory
(normally `~/.config/aw-gateway/`) is the helper's cache and fallback. The
Gateway reads the existing file, runs the helper, and atomically replaces the
file with mode 0600 when the returned bearer differs, creating the directory
with mode 0700 if it is missing. An unchanged bearer writes nothing. Concurrent
creations each run the helper, and the atomic replacement keeps every reader on
a complete file. If a changed bearer cannot be written, creation stops.

The credential file contains the exact bearer bytes **without a newline**. It
must be a regular file owned by the current user, with no group or other
permission bits and no hard links. Its directory must also be owned by the user
with no group or other bits (normally 0700). The credential directory and file
must not be symlinks; symlinked ancestors, such as a relocated home directory,
are permitted. These checks use the opened descriptors. An unsafe or invalid
existing file stops creation before the helper runs; the Gateway never silently
repairs it.

On helper failure, the Gateway writes a one-line warning to stderr and uses the
existing file if there is one; otherwise creation stops with the same cause.
The warning carries the helper's stderr message with control characters
removed, a failed helper start includes the OS reason, and file errors identify
the affected path. Warnings reach ForceCommand SSH clients and do not enter SSH
data or `up --json` stdout. A closed stderr pipe does not prevent fallback. HTTP
API responses report only the generic `internal operation failed` error; the
cause appears on the Gateway's stderr and in its log.

Canceling an operation, such as a foreground command receiving `SIGINT`,
`SIGTERM`, or `SIGHUP`, stops a running helper or prevents it from starting.
The Gateway then neither uses the fallback nor creates the container.

With no helper configured, only the environment or a safe existing file can
supply the credential. Reading that file creates nothing and needs no write
access, so a private read-only directory is supported. Without either source,
creation stops. The Gateway never generates an identity token; static
deployments must provision a registered bearer themselves.

## Service dependencies

Services may depend on the reserved `@access-flow-relay` node. Relay activation
waits until every required service named by `start_after_services` is healthy.
The relay joins the same cycle validation, aggregate readiness, status, idle
activity, fatal shutdown, and reverse dependency ordering as managed services.
On shutdown the agent closes relay admission, stops relay-dependent services,
drains established flows for the configured bound, then stops prerequisites.
