# Multiple disks

Without `storage`, a new session's project and state live in the primary pair:
the `projectRoot` and `stateDir` at the top of the configuration.
`storage.roots` adds extra pairs, each a project root and a state directory on
another local filesystem. A session is placed on one pair and stays there for
its life.

## Pairs

A pair is two directories that belong together:

- the project root, under which the session's own project directory is
  created;
- the state directory, which holds the session's state directory and record,
  and, under Incus with brokered egress, a broker directory beside the session
  state directory.

An unnamed session's project directory is created under the project root of
the pair that holds its state, so its project and state share one pair. On an
extra pair both directories must be on the same mounted filesystem. The primary
pair is exempt from that check, because an existing install may already split
it across devices, and then one session's project and state are on different
filesystems.

A remembered session can name an existing project instead. `errand threads
revive` rebuilds a record from the workspace grant in the session's
`policy.toml`, with the thread and owner supplied on the command line. Only
Bailey writes that file, so a session started under Podman or Incus cannot be
revived this way. The project can be any existing directory outside the state
roots, including one outside the configured project roots or under another
pair's project root. Such a session can span two filesystems. Collection does
not delete a named project, so back it up separately.

`storage.roots` is a list. Each entry names `projectRoot` and `stateDir`, and
may set `draining`. `storage.primaryDraining` drains the primary pair. When
`storage` is present, `roots` is required. It may be empty only when
`primaryDraining` is true; an empty `storage` with no roots and no
`primaryDraining` is refused as a no-op.

## Why not RAID or a pooling layer

Each extra pair is two ordinary directories on one mounted filesystem. Errand
does not use RAID, LVM, btrfs multi-device, ZFS multi-vdev, mergerfs, FUSE, or
any other spanning layer.

Those layers each add a failure mode, a recovery procedure, or a kernel layer
the operator did not ask for. A pool or a striped volume can lose more than the
sessions that were on the failed member, and errand cannot tell which session
was on which disk. A FUSE or mergerfs layer can split one session's files
across disks, and unmounting a branch changes what is visible.

Nothing here copies data between disks. A disk failure loses the sessions that
were on it. Backups are separate, and there is no redundancy to fall back on.

## Before you start

### Create the roots

Create the primary project root and both roots of every extra pair before the
daemon starts. The daemon never creates an extra root. It creates the primary
state directory at startup if it is missing. With `storage` present, placement
probes every pair, including the primary, and treats a pair whose project or
state root is missing as unavailable. The primary state root is also checked
for the shared reserve, so it must have room even when the primary pair is
draining. With `storage` present, the daemon creates each session's own
directory under the project root, not the root itself. Without `storage`, the
daemon uses the primary pair without probing it and creates the primary project
root on first use.

Mount the primary pair before starting the daemon. The primary pair is exempt
from the root filesystem check, so an unmounted primary root is used on the
filesystem below it if the directory still exists there, and the primary state
directory would be created there if it is missing.

### Own every root

Every root must be writable by the account the daemon runs as. Under Incus,
every project and state root the backend mounts must also have the same uid and
gid, because one `raw.idmap` maps them into the guest. The probe compares every
root that exists when it runs and reports a mismatch before any launch. A root
that is missing then is not compared until it is mounted; restart after
mounting it.

### Check the devices

An extra pair must satisfy three checks:

- its project and state directories are on the same device;
- that device is not the device of `/`;
- that device is not used by the primary pair or another extra pair.

The daemon refuses an extra pair that fails the first two checks whenever it
probes the pair, and it refuses to place a new session on one that shares a
device with an earlier pair. A pair that fails is unavailable for placement. A
new session is not put there.

The check against `/` catches an unmounted mount point whose parent is the root
filesystem. The directory still exists on the filesystem below it, so it looks
usable, and creating a session there would write to the wrong disk. A mount
point under another filesystem is not caught by that comparison, so mount it
before starting and verify it with `findmnt`. The primary pair is exempt from
all three checks, because an existing install may legitimately keep it on `/`
or split it across devices.

### Mount with `nofail`

Add `nofail` to every mount for a root. A disk that is missing at boot must not
stop the host from booting or leave it in an emergency shell. With `nofail` the
mount is skipped and the daemon starts. An extra pair whose mount is missing is
unavailable when its mount point is on `/`. A mount point under another
filesystem is not caught by that check, so mount it and verify it with
`findmnt` before starting. The primary pair is not protected: if its project
root exists on the filesystem below the mount point, the daemon uses it there
and creates the primary state directory if it is missing. Mount the primary
pair before starting the daemon. Add a device timeout so a dead disk does not
delay boot for the default wait:

```text
LABEL=errand1 /srv/errand       ext4 defaults,nofail,x-systemd.device-timeout=10s 0 2
LABEL=errand2 /srv/errand-disk2 ext4 defaults,nofail,x-systemd.device-timeout=10s 0 2
```

### Avoid `noexec` and network filesystems

Do not mount a project root `noexec`. Builds and tests run binaries from the
project. Do not mount a state root `noexec` either, because tools installed in
the session's home live there.

Keep both roots on local filesystems. A state root on NFS or another network
filesystem is unsafe for SQLite locking and, under Incus with brokered egress,
for the broker's Unix socket. A project root on a network filesystem can break
tools that rely on file locking.

## Space and placement

`sandbox.disk` is how much a session may add to its project and state together.
The daemon records their size when the session starts and measures the growth
since then, so content that was already there does not count against the
budget. It is measured, not enforced as a quota. The daemon measures it on the
`sandbox.diskCheckMs` schedule, and sooner when a session is writing fast, and
stops a session that goes over. A session can exceed the budget between checks,
and two sessions can overcommit a pair. A zero budget turns the per-session
check off, but admission still needs the reserves below.

Admission uses two reserves:

| Reserve | Size | Where |
| --- | --- | --- |
| Pair admission reserve | 256 MiB | On the pair that would take the session |
| Shared primary state reserve | 256 MiB | On the primary state root |

They are floors chosen for this implementation, not quotas and not
configuration keys. They are not measured for your host. Check free space with
`df` and leave more room if your sessions are large. A zero `sandbox.disk` still
needs both.

These admission checks run when `storage` is present. Without it, the daemon
places sessions on the primary pair as before, without a probe or free-space
admission.

A pair can take a session when it is not draining, both roots exist, it passes
the extra pair checks above when it is an extra pair, and it has `sandbox.disk`
plus the pair reserve free.
The daemon also requires the shared primary state reserve on the primary state
root, even when the session would go on an extra pair. If the primary state root
is below its reserve, no pair can take a session.

Among the pairs that pass, the one with the most free space wins, using the
smaller of the pair's two free-space figures. A tie goes to the primary pair,
then to the earlier pair in `storage.roots`.

The primary state root is shared by every session, including sessions on extra
pairs. It holds:

| Item | What it is |
| --- | --- |
| `threads.json` | The thread index |
| `memory.db` | The memory database |
| `daemon.lock` | The lock held by the running daemon |
| `receipts.db` | Provider call receipts |
| `issue-threads.json` | Links from forge issues to chat threads |
| `restart.json` | The note `!restart` leaves for the next start |
| `resolv.conf` | The resolver file bailey writes |
| `probe` | The bailey probe directory |

It also holds the state directories of sessions placed on the primary pair,
with a record directory beside each. Under Incus, when `sandbox.egress.mode`
is `proxy` and a broker is configured, every session state directory has a
`<session-state>.broker` directory beside it, on whichever pair holds the
session. Keep the primary state root on a reliable local filesystem with
headroom.

## Worked example

This example uses two ext4 partitions. The first holds the primary pair, the
second holds one extra pair.

### Prepare the disks

These commands erase the two disks. Use devices you can afford to wipe.

```sh
sudo mkfs.ext4 -L errand1 /dev/disk/by-id/ata-DISK1
sudo mkfs.ext4 -L errand2 /dev/disk/by-id/ata-DISK2

sudo mkdir -p /srv/errand /srv/errand-disk2
```

Put both in `/etc/fstab` with the lines above, then mount them and create the
four roots:

```sh
sudo mount -a

sudo install -d -o errand -g errand -m 0750 \
  /srv/errand/projects /srv/errand/state \
  /srv/errand-disk2/projects /srv/errand-disk2/state
```

Use the account the daemon runs as rather than `errand` if it differs.

### Check the mounts

```sh
findmnt -no SOURCE,FSTYPE,TARGET /srv/errand
findmnt -no SOURCE,FSTYPE,TARGET /srv/errand-disk2

stat -c '%d %n' / \
  /srv/errand/projects /srv/errand/state \
  /srv/errand-disk2/projects /srv/errand-disk2/state
```

The two `findmnt` lines must name two different ext4 devices. In this example
the two primary paths print the same device number, because both live on the
first ext4 filesystem. The two extra paths must print the same device number,
and that extra number must differ from the primary number and from the number
for `/`.

### Configure it

```json
{
  "projectRoot": "/srv/errand/projects",
  "stateDir": "/srv/errand/state",
  "storage": {
    "roots": [
      {
        "projectRoot": "/srv/errand-disk2/projects",
        "stateDir": "/srv/errand-disk2/state"
      }
    ]
  },
  "sandbox": { "disk": "20g" }
}
```

Under Incus, the project's disk allowlist must name every project and state
root, not just the primary pair. For this example:

```sh
incus project set errand restricted.devices.disk.paths=/srv/errand/projects,/srv/errand/state,/srv/errand-disk2/projects,/srv/errand-disk2/state
```

The startup probe reports a root the allowlist does not cover, and the daemon
refuses to start by default.

The new pair is used after a restart. New sessions go to whichever pair has the
most free space, so a fresh pair takes them until its free space is no longer
the largest.

### Drain and remove the extra pair

To stop placing new sessions on the extra pair, set `draining` on its entry:

```json
{
  "projectRoot": "/srv/errand-disk2/projects",
  "stateDir": "/srv/errand-disk2/state",
  "draining": true
}
```

The flag is live for a pair the startup plan knows. New sessions skip the pair;
sessions already on it keep running. `storage.primaryDraining` does the same for
the primary pair, but only when the startup configuration had a `storage`
section. Adding `storage` at runtime, including `primaryDraining` with empty
roots, waits for a restart before placement sees it. A root added to the file
after startup waits for a restart too. Removing the whole `storage` section at
runtime drains every pair until restart.

Wait for the pair's sessions to end, or stop them with `!stop`. Collection is
not immediate: the daemon's sweep only takes a session after it has gone unused
for `retention.olderThan`, 30 days by default, and only when
`retention.enabled` is true. To collect the pair sooner, lower
`retention.olderThan` and run `!gc`, which uses the new window and can empty
files owned by guest root. For sessions the daemon account can delete, stop the
daemon and run `errand threads gc --older-than <length>`. Record the ids of the
threads on the pair, using `errand threads show <thread>` to read each state
path, then confirm those ids are gone from `errand threads list` before
removing the pair from `storage.roots` and restarting the daemon.

A root removed from the file stops taking new sessions immediately, but the
startup plan keeps collecting its data until the restart. Removing it before
collection finishes and then restarting leaves that data unmanaged: the new
plan no longer knows the root, so no sweep can find it. The order is: set
`draining`, wait for the sessions to end and for collection to run, then remove
the root from the file and restart.

There is no `threads move`. A session stays on its pair for its life. Draining
means waiting for sessions to end or stopping them.

## What happens when a disk is missing

The pair-availability checks below run only when `storage` is present. Without
it, the daemon uses the primary pair without probing it: placement does not
skip a missing root, resume does not probe the pair, and collection does not
skip a record because its root is unavailable. Record path validation still
runs: the state directory must end in the session id and be under a configured
state root, and a named project outside the project roots must exist and be a
directory. Without `storage`, a missing primary state directory is treated as
nothing to delete, but the sweep can still delete an unnamed session's own
project if that directory exists, then forget the thread. With `storage`, a
record whose state pair is unavailable is skipped and kept. The running-session
check applies whenever `sandbox.disk` is set to a non-zero budget.

- **New placement.** A pair whose roots cannot be probed is skipped. If no pair
  can take the session, the start is refused with a message naming every pair
  and why it was skipped.
- **Resume.** A record holds absolute paths. Resume validates them against the
  startup plan and probes the pair that holds its state. If the record names a
  project under another pair's project root, resume probes that pair too. A
  named project outside the configured project roots is checked for existence
  and that it is a directory, so an unmounted mount point passes. If either
  pair is unavailable, resume is refused with a message naming the root, and
  nothing is deleted. Once the roots are mounted, resume works again.
- **Running session.** When a non-zero disk budget is set, the check stops the
  session with a resource limit reason when either its project path or its
  state path is missing or cannot be stat'ed. A directory that exists but
  cannot be listed is counted as zero, so it does not stop the session. A path
  that is itself a mount point is still present after unmount, so if the other
  path can still be measured the session is not stopped and can keep writing to
  the filesystem below. Verify the mount with `findmnt`. The daemon does not
  delete anything.
- **Collection.** A record whose state pair is unavailable is skipped, not
  forgotten. The sweep keeps it for a later run. This is why a missing state
  disk does not erase a thread from the index. A named project under a
  configured project root on a missing project disk is not deleted. Its state
  and record, and any broker directory, are collected from the available state
  pair when the session is cold, so the thread is forgotten and the project is
  left in place. A named project outside the configured project roots must still exist
  as a directory. If its path is missing, the record is skipped and the thread
  is kept. If the path is an unmounted mount point, it remains readable on the
  filesystem below, so the record is collected and the thread is forgotten
  while the project's data stays on the unmounted disk. Verify the mount with
  `findmnt` before collecting. Back up named projects separately.
- **After mounting.** Restart the daemon after mounting a root that was missing
  at startup. Under Incus, the probe then checks its owner. It checks the
  broker socket length when `sandbox.egress.mode` is `proxy` and a broker is
  configured.

## Other failure modes

- **A full disk.** With `storage` present, admission refuses a new session when
  a pair has less free space than the session's budget plus the pair reserve,
  and when the primary state root is below the shared reserve. A running session is stopped when its
  growth goes over its budget. Because the budget is measured rather than
  enforced, a disk can still fill between checks, and writes can fail before
  the next check.
- **A mixed-owner root.** Under Incus the probe reports a mismatch as a gap and
  refuses to start by default. Give every root the same uid and gid, the
  daemon account's. Under the other backends, a root the daemon account cannot
  write fails when a session is created there.
- **A root on `/`.** An extra pair on the root filesystem is refused, because an
  unmounted mount point looks like a directory there. The primary pair is
  exempt, so mount it before starting.

## Cleanup

The daemon's retention sweep collects cold sessions from every available root.
Under Incus, a session can leave files owned by guest root, through sudo or a
rootful container. The daemon account cannot delete those. The sweep retries
those paths from inside a cleanup guest that mounts every available root as
guest root, then collects them. A session it still cannot empty is kept for the
next sweep.

`errand threads remove` runs as the daemon account and has no guest. If it
cannot delete a file, it says so and leaves the thread in the index. The
daemon's sweep is the part that can empty files owned by guest root. `gc` and
`remove` refuse while the daemon is running, except `gc --dry-run`, which only
reads.

Do not unmount a root before its data is collected. The removal sequence above
keeps the root configured and mounted until collection has run.

## Storage outside the session budget

`sandbox.disk` measures growth in the session's project and state directories.
It does not count everything the backend uses:

- **Podman.** The daemon account's container storage, the graph root, is not
  part of a session's project or state. Size it on its own filesystem.
- **Incus.** The Incus storage pool holds each instance's root disk, sized by
  `sandbox.incus.rootSize`, plus images and any golden instance. It is outside
  the session's project and state. Size the pool separately.

Rootless podman inside an Incus session keeps its storage under the session's
state directory by default, so that part is counted by `sandbox.disk`.

## Backup

There is no single archive of a multi-disk install. Each pair is independent.
Back up each project root and each state root, and any named project outside
them.

The primary state root is a single point of failure for the index, the memory
database, and the receipts. Keep a copy of it somewhere else. Stop the daemon
before copying, so the whole copy is consistent. A SQLite-safe copy makes
`memory.db` and `receipts.db` consistent on their own, but not the other files
in the root. A backup is not redundancy: the running install still has one
copy.

## Related pages

- [The Incus backend](/operations/incus) for the allowlist and the idmap.
- [Configuration and data](/operations/configuration) for retention and the
  thread commands.
- [Configuration reference](/reference/configuration) for every field.
- [Running as a service](/operations/service) for the daemon account and the
  service definitions.
