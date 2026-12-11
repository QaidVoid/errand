# Head and node deployment

A deployment splits into two roles. A head speaks to the chat service and
places work. A node runs the session runtime and holds provider keys. They
talk over one framed link per configured node. Nothing about a chat token
crosses to a node, and no provider key reaches a head.

## The two roles

`config.role` is `combined`, `head` or `node`. A combined daemon runs the
session runtime and, when chat is configured, the gateway, which is the shape
every existing configuration has. It is the default, so a file that names no
role keeps working. Setting `head` or `node` makes the split explicit.

A head holds chat, the gateway, the thread index, a node registry and, when
`forge.trigger` is set, the forge poller. Work asked for on a forge opens a
chat thread on the head and is placed on a node like any other start, and
the thread answers the issue as it does on a combined daemon. A head does not
serve the web interface. It logs a warning when `web` is set, and a
deployment that needs the web interface runs a combined daemon. A head
constructs no session runtime and starts no sandbox. Each session is placed on
a node. The head keeps one link to each node and carries every thread on that
node over it, handing each frame to the thread the frame names.

A node is the same `errand run` service with a node configuration. The node
holds the provider keys and runs the sessions, together with the sandboxes.
It has no chat connection and never speaks to the chat service.

## The credential boundary

Role validation enforces the boundary when the configuration is read. A head
requires chat and refuses every `agent.providers.<name>.credential`. A node
refuses chat and requires at least one provider credential. A head also checks
its environment at startup and refuses if a variable carries a provider key,
under a configured provider's name or one that merely looks like a credential.
The check reads the configuration and the environment before anything is
built, so a head cannot keep a provider key in memory.

The head holds the chat token. The node holds the provider keys and runs the
sessions. A node keeps its own routes and egress rules, so it decides locally
whether a start may run. No frame carries a chat token, a provider key, a base
URL, a header or an egress setting.

## The node process model

A node serves one head at a time over a unix socket at
`<stateDir>/node.sock`. The socket is created with mode `0600` in a directory
only the daemon user can enter. On each connection the node checks the peer
uid with `SO_PEERCRED` and refuses any uid other than its own. A new
connection replaces the current one: the old link is closed, logged once, and
the new link is told what the head has already applied so the node can replay
the rest.

A stale socket left by a crash is removed only after a connect to it fails. A
socket with a live listener is another node daemon, so a second node process
refuses to start rather than take its place.

A connection from the head runs the forced command `errand node stdio`, which is a byte relay: it
connects to `<stateDir>/node.sock` and copies bytes in both directions until
either side closes. It parses nothing and holds no session state, so a
session keeps running when the ssh channel, or the head, goes away. If the
socket is missing the relay writes one line naming the path and saying the
node daemon is not running, then exits non-zero.

The node handles each thread's frames in order and apart from other threads,
so a start that takes a while to build its sandbox does not hold up messages
to the node's other sessions.

Restarting a node daemon ends that node's sessions, as restarting a combined
daemon does today. Sessions survive a lost link or a stopped head, not a
restarted node process. A head that stops closes its links and ends nothing.

## The forced-command link

Each node gets one `ssh` process, started as `ssh -T`. The node's
`~/.ssh/authorized_keys` holds the head's public key with a forced command:

```text
restrict,command="errand node stdio" ssh-ed25519 AAAA... head
```

`restrict` turns off forwarding, a pty and every other facility for that key.
sshd refuses a key that is not listed, so a host without the head's private
key never reaches a frame. There is no in-band identity check: sshd is the
authentication.

The head reaches the node with the private key named by
`fleet.nodes[].identityFile`. At startup the head checks that the file exists,
is a file, and is not readable by group or others. It refuses with the node
name and the path otherwise. The field is the head's private key, passed to
`ssh -i`.

The head keeps host keys in an errand-owned `known_hosts` file in the state
directory and sets `StrictHostKeyChecking=yes`. Add the node's host key there out of band, for
example:

```sh
ssh-keyscan -p 22 node-one.example >> /var/lib/errand/known_hosts
```

Run that on the head, not on the node, and check what it prints before you
trust it. When ssh refuses an unknown host, the head logs an error naming the
`known_hosts` path and saying to add the node's host key there.

An address is written as an ssh URI, such as `ssh://operator@node-one.example:2222`,
and is passed to ssh intact. `host:port` is a hostname to ssh, not a port.

The node's standard output carries one JSON frame per line and nothing else.
Every node log line goes to stderr through the service manager, and
`errand node stdio` logs only to stderr. The head drains the ssh child's
stderr into its own log, never into the frame stream, and reaps the child
when it exits.

Each link opens with a `Hello` from the head naming what it has applied for
each thread on the node, and the node answers with its own. The head's `Hello`
also gives the name the node is configured under, and the node's sessions show
it: `!status` in a thread and the card that opens a session both name the
node the session runs on. A side that sees another frame version closes the
link and logs both versions.

## Hardened link settings

The ssh runner opens no control socket and forwards nothing. Every process is
started with these options: `BatchMode=yes`, `ForwardAgent=no`,
`PermitLocalCommand=no`, `ClearAllForwardings=yes` and
`StrictHostKeyChecking=yes`. Host keys are read from the errand-owned
`known_hosts` file in the state directory, not the user's default file.
`ServerAliveInterval=15` and `ServerAliveCountMax=3` detect a dead link
without holding a session hostage to it, and `ConnectTimeout=15` bounds the
connection itself. Once connected, the node must answer the head's `Hello`
within 30 seconds, and each frame the head writes must finish within the same
time. A link that misses either is stopped and redialled. Dials to one node
wait for each other, so two starts share one link, but a node that hangs holds
up no other node. A head retries a failed start at most
three times with a one-second wait, and reports the last failure when the
attempts run out.

## Static placement

The configured node list is the whole candidate set. A head walks it in
order, asks each node to admit the start and waits for the answer that names
the start's thread. The node is the final admitter, so a route or capacity
decision the head knows nothing about still decides the placement. `Started`
admits the session. A `Rejected` answer records that node's reason and moves
to the next, as does a node that cannot be reached. A node that has not answered
within three minutes is told to end the thread, and the next node is asked.
If no node takes the session, the head replies in the channel with the last
node's reason. A node gives it in the words it would have said in chat, such
as a usage window that is spent or a disk that is full. Only the node a start
was sent to can answer it, so a late answer from a node that was given up on
is ignored.

A start from a chat message is admitted before its thread is made, because
Discord gives a thread started from a message that message's id. A start no
node takes therefore leaves no thread behind. Whatever the session says before
its thread exists waits for the thread. Once it exists, the thread is first
told about any node that kept it waiting. If the thread cannot be made, the
node is told to end the session it admitted. A start from a forge issue
opens its thread first, since that thread hangs off an opener message that is
not posted yet.

A start whose opening message names a model with `-m` or `-sm` that no node
serves is refused in the channel without asking a node. The head reads the
name the way a node does, with aliases and thinking levels, against the
models each node reported in its last heartbeat. Until every configured node
has reported, the head does not judge, and the nodes decide.

A start whose answer may have been lost is not sent anywhere else. That covers
a link that drops after the start went out, and an end that could not be
delivered to a node that did not answer. The node may be running the session,
and a second node would run the same thread twice. The thread stays on that
node and says so, and the head redials it. If the session started there, its
events follow once the link is back. If it did not, the next message in the
thread is refused by the node, which names the reason. A start that is still
waiting is kept in `placements.json` as well, so a head that restarts
meanwhile still knows where it may be running.

Before a node is dialled, the head checks the node's advertised caps for
`maxConcurrentTurns`, `maxLiveSessions` and `maxQueueLength`, and the fleet's
summed cap. The fleet cap is the sum at enrolment and stays fixed even if a
node later advertises more. A node or fleet with no room is skipped as if it
had refused, so no link opens for a start that cannot be admitted. An admitted
session holds one slot on its node and on the fleet until it ends. A session
that ends on its own, by idling out or failing, gives its slot back but keeps
its node, since the next message in its thread resumes it there, and its first
event after that takes a slot again.

When a node's link drops, the head logs it, marks the node lost, and dials it
again. The first redial waits one second and each failure doubles the wait,
up to one minute. The new link names what the head has already shown, so the
node replays only the rest. Nothing is posted to the node's threads, since
most of them are idle and a post would reopen them. A message sent to one of
them while the node is away is answered that it did not reach the node. The
sessions keep their slots meanwhile, because they are still running on the
node.

A head keeps which node runs each thread, and the last event it showed
there, in `placements.json` in its state directory, written owner-only under
a temporary name and renamed into place. A restarted head reads it and
dials each node naming what it showed, so the threads carry on and nothing
is shown twice. It holds no slot for a kept thread until that thread's
session says something, since most of them have idled out. It looks a
thread up in chat only when that thread has something to show, because
looking up an archived thread reopens it. The
head asks every linked node for a heartbeat every 15 seconds, which keeps
fleet status current and writes the file again. A head that dies without
stopping may repeat up to that much in each thread. A thread whose node is
no longer configured is logged and forgotten.

A session that ends and is resumed in the same thread is shown in a fresh
view of that thread, since the view it ended in no longer posts.

## Commands in the channel

A command typed in the channel, outside any thread, is answered by the head
from what its nodes last reported, without asking a node and waiting. Each
heartbeat carries the models the node serves and each provider's usage window
as the node last read it. `!model` lists every model some node serves,
`!usage` shows one window per provider, `!status` shows each configured node's
state and load, and `!help` answers as it does anywhere. A command that acts
on a node's host names the node, as `!gc forge`, `!drain anvil`, `!undrain
anvil`, `!restart anvil now` or `!shutdown anvil`. The head checks the person
against its own configuration, `chat.operatorUserIds` for the first four and
`shutdown.allowedUserIds` for `!shutdown`, and relays the command to that node
without the name. A node keeps no chat configuration, so it trusts the head
that reached it over the authenticated link and answers; the head posts the
answer under the node's name. Typed in a session's thread, the same command
needs no name and goes to the node running that session. `!facts` and
`!forget` are answered by the head from the fleet's memory, described below.

`!gen-image` and `!gen-speech` in the channel need a provider, which the head
does not hold, so the head relays each to the first configured node it can
reach. That node draws the picture or reads the text aloud and sends the file
back, and the head posts it in the channel, or posts why there is none. Every
node is expected to configure the same `agent.imageGen` and
`agent.speechGen`. In a session's thread the session makes them itself.

## Memory

The fleet keeps one memory, on the head, in `memory.db` under the head's
`stateDir`. A node keeps none of its own: every read and write a session makes,
from the facts given to the agent at launch to a `recall` and a `!facts` in a
thread, is asked of the head over the node's link, so a fact learned on one
node is known on every other. A node with no link to the head cannot reach
memory. A session then starts without the remembered block, a `recall` says
the memory could not be searched, and notes the agent wrote stay in its notes
files to be stored after a later turn. Each of these is logged on the node.

## Fleet status

`errand fleet status` reports from the head's local registry only. It reads
`nodes.json` and the deployment id from the state directory, both written
under a temporary name and renamed into place with owner-only permissions. No
node is contacted, so the report still answers with every node down. A node
whose link dropped is shown as `lost` until it reports again. A node
that has never sent a heartbeat is shown as down with an age of `never` rather
than left out.

Each row names the node and its state, heartbeat age, sessions, queue, event
log events not yet sent to the head, unshown events, and provider 429 count.
Unshown events are the ones the head received from that node and has not yet
delivered to their threads, counted by the head when the node's heartbeat
arrives. The count stays near zero on a healthy link and keeps climbing while
a thread is stuck. A line after the nodes shows what the head itself counts:
chat 429s, gateway identifies, and the forge poll's last time, last answer,
polls and unchanged answers. The head writes these at every heartbeat round. A
closing line names the authoritative epoch from the fleet
configuration and this deployment's id. The epoch is taken from the
configuration unchanged, never from a file a previous process wrote.

## Setting one up

The steps below put chat on the head and the provider key on one node. They
assume the same errand binary on both hosts and a node user that can run it.

1. On the node, write a node configuration. It has no `chat` section, one or
   more provider credentials, and the state directory the node owns:

```json
{
  "role": "node",
  "agent": {
    "provider": "acme",
    "model": "muse-lite",
    "providers": {
      "acme": {
        "baseUrl": "https://api.acme.example/v1",
        "credential": "PUT THE PROVIDER KEY HERE",
        "models": [{ "id": "muse-lite" }]
      }
    }
  },
  "projectRoot": "/srv/errand/projects",
  "stateDir": "/var/lib/errand"
}
```

   Place it at `/etc/errand/config.json`, or wherever `ERRAND_CONFIG` points
   for the service. The forced command loads the same file, so a path only
   the service manager knows about is not enough.

2. On the node, start the daemon under its service manager. It creates
   `/var/lib/errand/node.sock` once it is serving.

3. On the head, make a key for this node and put the public half on the node:

```sh
ssh-keygen -t ed25519 -f /var/lib/errand/id_ed25519 -N ''
```

   Append to `/home/node-user/.ssh/authorized_keys` on the node:

```text
restrict,command="errand node stdio" ssh-ed25519 AAAA... head
```

   Use the public key file `/var/lib/errand/id_ed25519.pub` that the head just
   made.

4. On the head, add the node's host key to the errand `known_hosts`:

```sh
ssh-keyscan -p 22 node-one.example >> /var/lib/errand/known_hosts
```

5. On the head, write a head configuration. It has chat, no provider
   credential, and the same provider name the node defines:

```json
{
  "role": "head",
  "fleet": {
    "epoch": 1,
    "nodes": [
      {
        "name": "node-one",
        "address": "ssh://node-user@node-one.example:22",
        "identityFile": "/var/lib/errand/id_ed25519",
        "limits": {
          "maxConcurrentTurns": 4,
          "maxLiveSessions": 8,
          "maxQueueLength": 32
        }
      }
    ]
  },
  "chat": {
    "token": "PUT THE BOT TOKEN HERE",
    "channelId": "PUT THE CHANNEL ID HERE",
    "allowedUserIds": ["PUT THE ACCOUNT ID HERE"]
  },
  "agent": {
    "provider": "acme",
    "model": "muse-lite",
    "providers": {
      "acme": {
        "baseUrl": "https://api.acme.example/v1",
        "models": [{ "id": "muse-lite" }]
      }
    }
  },
  "projectRoot": "/srv/errand/projects",
  "stateDir": "/var/lib/errand"
}
```

6. Start the head. A message in the served channel opens a chat thread, the
   head places the session on `node-one`, and the node runs it. A message in
   that thread is delivered to the same link. Archiving the thread ends the
   session.

`errand fleet status` shows the node and its heartbeat age. If the node is
down, the head still answers, and the row says how long ago it was last
heard from.

## Troubleshooting

- `the node daemon is not running: no socket at ...` means the relay reached
  the node host but the node daemon is not serving. Start it and check
  `stateDir` matches on both the service and the forced command.
- `ssh does not know this node's host key` means the head's `known_hosts`
  does not hold the node's host key. Add it with `ssh-keyscan` as above.
- `fleet.nodes.<name>.identityFile cannot be used` means the head's private
  key is missing, is not a file, or is readable by group or others. Create it
  with `ssh-keygen` and `chmod 600`.
- A message that starts no session and logs `no node took a session` names
  the last node's reason. A provider the node does not serve or an egress
  that is not `proxy` points at the node's `agent.providers` names and its
  `sandbox.egress`.
