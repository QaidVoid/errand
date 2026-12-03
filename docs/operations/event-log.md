# Session event log

A node keeps a sequenced record of everything a session reported. The chat
transcript holds only what a view needs to catch up and stops reading after a
bounded number of entries. The event log keeps the whole stream in order,
including turn boundaries, reactions, usage, and the moments when a session
was busy or waiting. A head uses it to replay a session from a chosen point
without losing history the transcript drops.

The file lives in the session's record directory. One writer owns the log, its
segments and the sequence counter, so an append and a withdrawal cannot race.
Nothing here changes the transcript byte format.

## Segments

Records go into append-only segment files named `events-<seq>.jsonl`, where
`<seq>` is the sequence the segment starts at. A segment is rotated when the
next record would take it past one MiB. Each line carries the record's
sequence, a timestamp, the event, a format version, a byte length and a
checksum. A torn line or one whose checksum fails is skipped when read; its
neighbours survive.

A `meta.json` file holds the first sequence still held, the last sequence
recorded, the byte total and the format version. It is written to a temporary
name and renamed into place. Frames, gaps and the meta file carry a version,
so a log written before the marker is still readable. Sequences rise from one
and continue when a log is reopened.

## Caps and gaps

One session keeps at most 16 MiB of segments. When the byte total passes that
cap, the oldest whole segments are removed, lowest sequence first, until the
log is back under the cap. The newest segment is never evicted. Only framed
event lines count toward the cap; a line left torn by a crash does not. The
cap is checked on append, so the log can sit slightly over it until the next
event arrives. A cap of zero turns the per-session cap off and keeps a whole
session.

Every eviction writes a `Gap` to `gaps.jsonl` before the segments go, covering
the sequences those segments held. The gap names the sequences it covers and
why they are gone, and it is never removed with the events it describes. A
gap is also recorded when an event cannot be written, or when a restart finds
the segment named by the first sequence missing. In the restart case the
earlier events were already lost, and the reader is told about the hole when
the log is opened again. A gap is never used in place of a withdrawn line.

## Withdrawal

Taking back a message is a log operation, not an edit to an existing record.
The owner writes a `withdraw` record naming the message id and patches the
transcript while it still holds the log. A view that attaches afterwards
reads the withdrawal in sequence order and applies it to the matching held
prompt or aside, so a blanked line never comes back on replay and a line
recorded later keeps its place. The withdrawn event itself keeps its sequence
where it was.

## Sequence-based replay

A reader asks for records from a sequence number rather than a byte offset.
Reading starts at the first held record when the requested sequence is before
the stream begins, returns nothing past the end, and reports gaps separately.
Replay is therefore not cut short by the transcript's entry or byte caps: a
session far past those bounds still replays in order from any sequence the
log still holds.

A head keeps an applied sequence per session and names it in the `Hello` that
opens each link. The node records a sequence as sent once its frame is
written. Live events travel with the sequence the log gave them, so the link and
the log number every event the same way. A session's unsent history goes out
before its live events, in log order, and takes turns with the other sessions
on the link so a long history cannot hold them back. The node skips any
sequence it has already sent, so history read from the log and the same
events still queued for the link are sent once. When the link is cut, replay
resumes from the head's applied sequence and reproduces the live stream with
no duplicate and no hole.

## Gaps and a head that crashes

When the node replays history and the log no longer holds part of it,
because the cap dropped it, a restart lost it, or it was never written, the
node sends a `Gap` frame for the missing range where those events would have
been. The head tells the thread which events could not be replayed, and moves
past the range rather than waiting for it.

A head that stops cleanly writes the last sequence it showed in each thread,
so the next head replays exactly the rest. A head that dies without stopping
has written it at most 15 seconds earlier, at its last heartbeat round. The
next head then shows the events after that point again. Events the dead head
had taken but not yet shown in chat are not lost, because the next head asks
from the sequence written before them. The node cannot tell what a chat
thread actually displayed, so no gap is reported for a head crash; the cost
is a short repeat, never a silent hole.
