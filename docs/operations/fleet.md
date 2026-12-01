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

A head holds chat, the gateway, the thread index, the forge poller and the
node registry. It constructs no session runtime and starts no sandbox. A node
holds the provider keys and the session runtime, and runs sessions in their
sandboxes. A node has no chat connection and never speaks to the chat service.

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

## The forced-command link

Each node gets one `ssh` process, started as `ssh -T`. The node's authorized
key admits only the forced command `errand node stdio`, so the channel cannot
be turned into a shell even by another caller holding the same key. A head
opens one channel per node and speaks the framed protocol on it.

On that pinned channel the head sends its public key fingerprint in the first
frame. The node pins the expected fingerprint and refuses a wrong one before
it accepts any frame that starts a session. A process that can open the
channel but cannot present that key gets no session.

The node's standard output carries one JSON frame per line and nothing else.
Every node log line goes to stderr, so a diagnostic can never be read as a
frame. The bridge checks before it starts that its logger writes to stderr,
and a head drains the child's stderr into its own log, never into the frame
stream.

## Hardened link settings

The ssh runner opens no control socket and forwards nothing. Every process is
started with these options: `BatchMode=yes`, `ForwardAgent=no`,
`PermitLocalCommand=no` and `ClearAllForwardings=yes`. The host keys are read
from an errand-owned `known_hosts` file in the state directory, not the user's
default file. `ServerAliveInterval=15` and `ServerAliveCountMax=3` detect a
dead link without holding a session hostage to it. A head retries a failed
start at most three times with a one-second wait, and reports the last failure
when the attempts run out.

## Static placement

The configured node list is the whole candidate set. A head walks it in
order, asks each node to admit the start and reads the node's first answer.
The node is the final admitter, so a route or capacity decision the head knows
nothing about still decides the placement. A `Rejected` answer records that
node's reason and moves to the next. The first other answer admits the
session, and the link stays open on that node for the rest of the
conversation. If every node refuses, the head reports the last node's reason.

Before a node is dialled, the head checks the node's advertised caps for
`maxConcurrentTurns`, `maxLiveSessions` and `maxQueueLength`, and the fleet's
summed cap. The fleet cap is the sum at enrolment and stays fixed even if a
node later advertises more. A node or fleet with no room is skipped as if it
had refused, so no link opens for a start that cannot be admitted. An admitted
session holds one slot on its node and on the fleet until it ends.

## Fleet status

`errand fleet status` reports from the head's local registry only. It reads
`nodes.json` and the deployment id from the state directory, both written
under a temporary name and renamed into place with owner-only permissions. No
node is contacted, so the report still answers with every node down. A node
that has never sent a heartbeat is shown as down with an age of `never` rather
than left out.

Each row names the node and its state, heartbeat age, sessions, queue, event
log bytes behind, chat 429 count, provider 429 count, identify count and forge
poll counters. A closing line names the authoritative epoch from the fleet
configuration and this deployment's id. The epoch is taken from the
configuration unchanged, never from a file a previous process wrote.
