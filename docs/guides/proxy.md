# Proxy And CA Policy Guide

[AW Gateway](../../README.md) · [Documentation](../README.md)

This guide describes a generic pattern for running a container-local or
host-reachable egress proxy with `aw-gateway`. It covers where to mount proxy
assets, how to install trust, how to start the proxy as a supervised service,
and how to pair it with firewall redirects.

It does not prescribe one proxy implementation. At the end of the guide,
`acl-proxy` is listed as one option.

## Common Models

| Model | How Clients Use It | Best For |
|---|---|---|
| Explicit proxy env | `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY` | Simple local policy where tools respect proxy env vars. |
| Transparent proxy | Firewall redirects TCP 80/443 to the proxy | Enforcing policy for tools that do not honor proxy env vars. |
| Host or VM proxy | Container traffic exits to a host/VM proxy endpoint | Centralized policy shared by many containers. |
| Container-local proxy | Proxy runs inside each managed container | Per-container policy and per-container logs. |

Transparent TLS interception requires a trusted CA certificate inside the
container and often app-specific trust settings for runtimes such as Node.js.

## Stage Proxy Assets

Keep proxy binaries, config, and CA material outside the user-writable
workspace. Mount them read-only into the container:

```toml
[[target_defaults.container_mounts]]
source = "/opt/site-policy/proxy/bin/site-proxy"
target = "/opt/site-policy/bin/site-proxy"
mode = "ro"

[[target_defaults.container_mounts]]
source = "/opt/site-policy/proxy/etc"
target = "/etc/site-proxy"
mode = "ro"

[[target_defaults.container_mounts]]
source = "/opt/site-policy/proxy/certs/site-proxy-ca.crt"
target = "/etc/site-proxy/certs/site-proxy-ca.crt"
mode = "ro"
```

Use the same idea for Docker or Colima, but choose host paths that exist on the
machine running `aw-gateway`.

## Install CA Trust

If the proxy intercepts TLS, install the CA during container bootstrap. Examples
for common image families:

Debian or Ubuntu:

```toml
[[target_defaults.container_bootstrap_steps]]
name = "install-proxy-ca"
required = true
user = "root"
command = [
  "/bin/sh", "-lc",
  "cp /etc/site-proxy/certs/site-proxy-ca.crt /usr/local/share/ca-certificates/site-proxy-ca.crt && update-ca-certificates"
]
```

RHEL, Rocky, or Fedora:

```toml
[[target_defaults.container_bootstrap_steps]]
name = "install-proxy-ca"
required = true
user = "root"
command = [
  "/bin/sh", "-lc",
  "cp /etc/site-proxy/certs/site-proxy-ca.crt /etc/pki/ca-trust/source/anchors/site-proxy-ca.crt && update-ca-trust"
]
```

Alpine:

```toml
[[target_defaults.container_bootstrap_steps]]
name = "install-proxy-ca"
required = true
user = "root"
command = [
  "/bin/sh", "-lc",
  "cp /etc/site-proxy/certs/site-proxy-ca.crt /usr/local/share/ca-certificates/site-proxy-ca.crt && update-ca-certificates"
]
```

Prefer system trust when possible. Some tools still need explicit environment
variables; use target `session_env` for user sessions. The bundle paths below
are common examples; adjust them for the image family. `aw-gateway` does not set
proxy CA environment variables by default because incorrect CA paths produce
client warnings or failures in non-proxy deployments.

```toml
[targets.default.session_env]
NODE_EXTRA_CA_CERTS = "/etc/site-proxy/certs/site-proxy-ca.crt"
REQUESTS_CA_BUNDLE = "/etc/ssl/certs/ca-certificates.crt"
GIT_SSL_CAINFO = "/etc/ssl/certs/ca-certificates.crt"
```

Use only the variables your image and tools need. Incorrect CA paths can break
otherwise-working clients.

## Supervise A Container-Local Proxy

Run the proxy as an `aw-container-agent` service when it should live inside the
managed container:

```toml
[[target_defaults.container_agent.services]]
name = "egress-proxy"
required = true
user = "root"
command = [
  "/opt/site-policy/bin/site-proxy",
  "--config",
  "/etc/site-proxy/proxy.toml"
]
restart = "always"

[target_defaults.container_agent.services.health_check]
type = "tcp"
host = "127.0.0.1"
port = 8080
interval = "2s"
timeout = "1s"
```

If SSH requires the proxy, edit the existing `container-sshd` service
in the same layer. Add `"egress-proxy"` to its `depends_on` list.
Keep the command, other prerequisites and health check. See
[service layering](../services.md#define-a-service).

## Explicit Proxy Environment

For tools that honor proxy variables, set session env:

```toml
[targets.default.session_env]
HTTP_PROXY = "http://127.0.0.1:8080"
HTTPS_PROXY = "http://127.0.0.1:8080"
NO_PROXY = "127.0.0.1,localhost"
```

If the long-lived bootstrap or agent process also needs these variables, put
them in `container_env` instead or in addition:

```toml
[targets.default.container_env]
HTTP_PROXY = "http://127.0.0.1:8080"
HTTPS_PROXY = "http://127.0.0.1:8080"
NO_PROXY = "127.0.0.1,localhost"
```

Keep the distinction clear: `container_env` is for container startup;
`session_env` is for gateway exec paths and generated SSHD session environment.

## Transparent Proxy Firewall

Transparent proxying needs firewall rules in the container network namespace,
the host, or the Colima VM. The firewall should redirect client traffic to the
proxy and allow the proxy process itself to reach upstream destinations without
being redirected back into itself.

Wire the firewall with a host step:

```toml
[[target_defaults.host_steps]]
name = "transparent-proxy-firewall"
required = true
timeout = "30s"
command = ["/opt/site-policy/bin/proxy-firewall", "add", "{container_pid}"]

[target_defaults.host_steps.health_check]
type = "command"
command = ["/opt/site-policy/bin/proxy-firewall", "check", "{container_pid}"]
```

See [Firewall Policy](firewall.md) for namespace and Colima placement details.

## Host-Local Proxy Over Unix Sockets

`examples/apple-container/gateway-host-proxy.toml` is an additive deployment
profile for keeping the policy proxy, MITM private key, and credential material
on the trusted host. It exposes only the host proxy's HTTP and HTTPS Unix
listeners, embeds the shared Access Flow relay in `aw-container-agent`, and
makes SSH depend on the synthetic `@access-flow-relay` readiness node. No relay
child executable or relay JSON file is mounted into the container.

This profile and `examples/docker/gateway-access-flow-tls.toml` use bearer
presentation. Before creating a container, supply a credential registered with
the receiving proxy through the Gateway's `[identity_token].helper`, a valid
`AW_IDENTITY_TOKEN` environment value, or a private per-user `identity-token`
file. The Gateway never generates that credential. A file must contain the
exact bearer without a newline, be owned by the Gateway user with mode 0600
(or stricter), and reside in a user-owned private directory, normally 0700.
The directory and file must not be symlinks; ancestor symlinks are permitted.
With no helper, reading a static file needs no directory write access.
See the [Gateway credential helper contract](../access-flow.md#credential-helper)
for output limits, fallback, and file update rules.

The profile installs the repository asset
`assets/aw-transparent-uds-firewall` in a required container bootstrap step
before the agent starts. Its root-owned watcher then maintains the rules as an
ordinary required service; relay activation follows that watcher, and SSH
depends on relay readiness. Gateway probes both exposed sockets before
reporting the target ready. The policy
redirects TCP ports 80 and 443 to the relay, allows only loopback, established
IPv4 traffic, and DNS to one explicit resolver, drops UDP/443, and denies all
other IPv4 and non-loopback IPv6 egress. It has no proxy-UID or direct parent
proxy exception. Replace the example DNS address and staging paths for the
deployment; do not add a direct bypass covering protected web traffic.

## Validation

Check the supervised proxy's health in `status ubuntu --json`, substituting
your target name. For a container-local proxy, `ss -ltn` inside the guest
also lists listeners if you install `iproute2`. Use the
[firewall verification steps](firewall.md#verification) for permitted and
denied requests. Confirm HTTPS trust without disabling certificate checks.

For VS Code or other Node-based tools, also validate from an SSH session so
`session_env` and SSHD `SetEnv` handling are exercised.

## Implementation Option

The typed host-socket exposure is application-neutral. The embedded relay
connects to any host Unix listener that accepts AW Access Flow version 2, the
version it emits. The optional host-local profile uses ACL Proxy, which you
must supply separately. It provides the Access Flow listeners, transparent
HTTP/HTTPS policy and TLS interception. A replacement must implement the same
protocol and deployment requirements.

The repository includes `assets/acl-proxy.example.toml` as a small starter
policy for common coding-agent egress: broad GitHub access, optional GitHub
sentinel Authorization replacement, and common LLM provider endpoints. Treat it
as an example, not a production allowlist. Review domains, certificate paths,
log paths, capture settings, and credential handling before deploying. The
sentinel rule must appear before the broad GitHub allow rule so the rewrite
happens before the terminal allow match.
