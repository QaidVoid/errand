# Sandboxing

Every session runs confined, and there is no way to turn that off. The agent is
the untrusted party here. It runs commands a model wrote, following
instructions from whoever can post in the channel.

## Backends

| Backend | How it confines | Use it when |
| --- | --- | --- |
| **bailey** (default) | A host process under Landlock, seccomp, and user, PID and UTS namespaces. | You want sessions to use the host's own tools, with no image to build. |
| **podman** | A rootless container from an image you provide. | You want sessions to see a filesystem you assembled. |
| **incus** | An unprivileged system container with its own init. | Sessions need Docker, podman, a database, FUSE, or systemd inside. |

```json
{ "sandbox": { "backend": "podman", "image": "localhost/errand-agent" } }
```

Incus shares the host kernel, so a kernel bug reachable from the guest is a
host problem, and the startup report says so. It also needs host setup, covered
in [the Incus backend](/operations/incus).

Under every backend, a session sees one project directory and one state
directory. What it can reach on the network depends on `sandbox.egress.mode`,
covered in [network egress](/operations/egress).

### How kage is configured

At startup errand asks the kage that sessions will run which providers it
knows: the host's kage under bailey, or the image's under podman and Incus. A
provider kage knows is written into its configuration as an override, keeping
kage's own models. Any other is written as a custom provider. A provider id
kage reserves, such as `acp`, is refused at startup and on every reload, and a
kage too old to answer stops the daemon.

The agent's own path guard is turned off in the configuration errand writes,
because the backend is already the boundary.

## The startup report

Before connecting to the chat service, the daemon probes the backend and
reports what it can and cannot enforce on this host:

```
sandbox backend: bailey
  sessions run as confined host processes using the host's own tools
  no single file may exceed 1g, enforced as an rlimit
  1 guarantee(s) cannot be enforced on this host:
    - per-session memory, cpu, and process limits are not applied: this host
      reports no cgroup delegation
```

**Any gap stops the daemon by default** (exit code 3). After reading what is
missing, you can set `sandbox.requireFullEnforcement` to `false` to run anyway.
Extra grants from `policyExtra` are listed in the report too, with writable
grants called out separately.

## Per-session limits

Memory, CPU, and process limits apply to each session only when the sandbox has
a cgroup it may create children in, named by `BAILEY_CGROUP_ROOT`. Without one,
the limits in your service definition still hold, but over the daemon and every
session together, and the report lists that as a gap.
[Running as a service](/operations/service#resource-limits) shows how to set
one up.

Disk use is measured rather than enforced. A session that goes over its budget
is stopped, and the check runs more often the faster the session is writing.

## Granting more access

The policy is generated per session and written to
`<stateDir>/<session>/policy.toml`, outside the project so the agent cannot
change it. Read it to see exactly what a session was given.

To let sessions reach more of the host, add paths under `policyExtra`:

```json
{
  "sandbox": {
    "policyExtra": {
      "read": ["/opt/toolchains", "/var/cache/shared"],
      "execute": ["/opt/toolchains/bin"],
      "write": []
    }
  }
}
```

Grants only add to the default. Paths must be absolute. There is no way to
supply a whole policy file, so the report always describes the policy in force.
To change the floor itself, edit `src/sandbox/policy.rs`.

`policyExtra` and `pathExtra` do not apply under Incus, where the guest image
carries its own tools.

### Environment variables

A session's environment is built from scratch, so a variable the daemon does not
set does not exist inside it. Use `sandbox.env` to add some. A shared cache is a
common reason:

```json
{
  "sandbox": {
    "env": { "CARGO_HOME": "/var/cache/errand/cargo" },
    "policyExtra": {
      "read": ["/var/cache/errand/cargo"],
      "write": ["/var/cache/errand/cargo"],
      "execute": []
    }
  }
}
```

Setting a variable grants nothing, so the path needs its own grant.

- `PATH`, `HOME`, and the variable carrying the provider credential are refused.
- A variable the daemon sets itself keeps the daemon's value.
- Names are listed at startup, values are not, and every value is blanked in
  the log. The values do reach the agent, though, so do not put secrets here.

### Extra directories on PATH

A granted directory is not on the session's PATH. `sandbox.pathExtra` adds it,
after the agent's own wrappers and before `/usr/bin`:

```json
{
  "sandbox": {
    "pathExtra": ["/opt/toolchains/bin"],
    "policyExtra": {
      "read": ["/opt/toolchains"],
      "execute": ["/opt/toolchains/bin"],
      "write": []
    }
  }
}
```

A directory on `pathExtra` that is not also granted is unreachable.

## What the agent holds

| Credential | Held by the session? |
| --- | --- |
| Chat token | Never. |
| Provider key | A per-session stand-in when brokered (the default). The real key under `egress.mode = open`. |
| Forge token | The daemon's token, or a short-lived installation token with a [GitHub App](/guide/forges#scoped-tokens-with-a-github-app). |

Under podman, the provider key and the daemon's forge token are passed in the
container's environment. They are named on the `podman run` command line, but
their values are never written there. An App token is kept in the state
directory instead, so a renewed one reaches the session.

### Scrubbing

Text a session reports is scrubbed of every configured secret of 8 bytes or
more, and of every stand-in its broker minted, before it reaches the channel,
the web interface, or the transcript on disk. Uploads are bytes rather than
text, so they are not scrubbed. An upload containing a secret is refused whole,
and whoever asked is told why. House rules count as a secret here, and so does
a placeholder provider credential such as `not-needed`.

A secret shorter than 8 bytes is neither scrubbed nor checked, because
replacing a string that short would mangle ordinary text. Chat and forge tokens
that short are refused at load. A provider credential is not, because a short
one may be a deliberate placeholder for a local server, so it has no
protection here.

::: warning Damage control, not a boundary
An agent that re-encodes or splits a key defeats scrubbing. The broker keeping
the real key out of the sandbox is what protects it.
:::

## The same-uid threat model

The provider key lives in the configuration file. There is no separate
credential file for it. Keep that file at mode 0600, readable only by the
account that runs the daemon. Keep it outside every path the sandbox grants to
a session. A grant that reaches the directory holding the config file lets the
agent read the key, even with the mode set correctly for the daemon account,
because the session runs as the same uid.

Before the daemon reads the configuration, it clears its dumpable flag with
`PR_SET_DUMPABLE=0`. That is what stops another process running as the same
uid from reading the daemon's environ or its memory: the kernel refuses those
reads once the flag is clear. The flag does not make the config file private
on its own, which is why the file mode and the sandbox grants still matter.

Root on the host defeats both measures. Root can read any file regardless of
its mode and can attach to a process even when the dumpable flag is clear, so
neither the 0600 mode nor the cleared flag protects the key from a privileged
host user. Treat the host root account as trusted.

## What is not confined

- **The daemon.** It holds the chat token and starts the sandboxes.
- **The web interface.** Without a login, anyone who can reach it acts as the
  operator, which is why its bind address is checked.

## Restarts, ownership and adoption

Every sandbox this daemon starts carries a deployment label. Podman uses
`errand.deployment`, and Incus uses `user.errand.deployment` beside its other
labels. Bailey reports no sandboxes left behind, so it carries no label. These
labels tell the daemon which sandboxes it owns.

The id in the label is drawn once and kept in `deployment.json` in the state
directory. If that file is present but cannot be read or parsed, the daemon
refuses to start and leaves the file alone, since a new id would turn every
sandbox it owns into a foreign one. `errand node retire` reads the id and never
draws one, so it refuses when no id is kept yet.

A sweep at startup removes sandboxes this deployment owns. A sandbox carrying
another deployment's label is left alone. If one is present, the daemon refuses
to start and names it rather than removing a sandbox another deployment may
still be using. An operator can also retire an owned sandbox by name with
`errand node retire`, which asks for confirmation and refuses to remove one
that still holds a live session.

Stdio reattachment is not implemented. Bailey, podman and Incus keep the
launch shapes they have today, and no backend reconnects to a sandbox whose
process has gone. A daemon restart still ends every session: the shipped unit
uses `KillMode=control-group`, which kills the daemon and the sandboxes it
started together. Session history survives in the state directory, so a thread
can be resumed afterwards, but the running sandbox does not.

Adoption of an already running sandbox is a separate future change. Nothing
here takes over a sandbox this daemon did not start, and none of the backends
can attach to one whose stdio is no longer held.

## Live checks

The test suite checks the flags each backend is given, not what the kernel then
does. On a host where `bailey doctor` passes, a set of live checks starts a real
bailey session the way the daemon does, and confirms it can reach its broker
and nothing else:

```sh
cargo test sandbox::bailey::live_tests -- --ignored --test-threads=1
```

On a host that cannot run bailey, each check fails and says why.
