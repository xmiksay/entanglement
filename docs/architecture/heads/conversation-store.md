# Heads & persistence §6b — `skutter`'s conversation store

> Part of the [heads & persistence module](../heads-and-persistence.md) of the [architecture overview](../../architecture.md).

## 6b. The conversation store — [ADR-0277](../../adr/0277-skutter-conversation-store.md) (`session_store`)

What `skutter` does with the records the library's persistence tap hands
its `FileSink` ([§6b — Session persistence & resume](persistence.md)). The
code is `skutter/src/session_store/`; each module's doc comment carries
the detail.

**A conversation** is a root lineage and everything that ever lived under
it. It starts at a fresh root, a `/fork` or a resume copy. Compaction
successors of its main session continue it, and so do every sub-agent,
their successors and every sub-agent moved under a successor. Its id
(`conv_id`) is its first root's id. Its **head** is its current main
session: the root no later root names as `predecessor`.

### Layout (`layout.rs`, `id.rs`)

```text
<data_dir>/entanglement/sessions/<safe-cwd>/     a SessionStore (#747)
  tmp/                                            scratch
  conv/<conv_id>/journal.jsonl                    the index
                /sessions/<session_id>.jsonl      one file per session
                /backups/manifest.jsonl, blobs/   undo backups
                /.lock                            the writer's flock
                /.dirty                           a writer has it open
  trash/<conv_id>-<pid>-<n>/                      a conversation being removed
```

`skutter` builds one `SessionStore::for_cwd(..)` at boot
(`user_dirs::session_store`) and clones it into the sink, the backups, the
`ReplayFrom` answerer, the TUI and every reader. The clones share one
locator cache. A test pins `SessionStore::at(dir)`. Under `cfg(test)`, the
data-dir resolution panics, so a unit test never touches real logs. Every
id is checked before it becomes a path component: `/`, `\`, NUL, `.` and
`..` are refused. Session files have their own directory, so a session
named `journal` cannot collide.

### Lines and the conversation sequence (`line.rs`, `tail.rs`)

A line is the runtime's `LogRecord` JSON with a leading `c`:
`{"c":42,"ts":…,"session":"…","payload":{…}}`. A line without `c` is
corrupt. `LogRecord` itself ignores the extra field (a test pins
that). The writer allocates `c`. It is
contiguous from 1 per conversation, across all of the conversation's
files, `Gap` lines included. A write that fails is rolled back, and its
`c` is used again. Within a file `c` rises line by line. Across files it
is the tap's write order. So merging the files by `c` rebuilds the stream
the tap wrote. A line's `session` is always its file's session.

The first time a process opens a file, it truncates a torn last line back
to the previous newline. Without this, the next append would turn a
tolerated torn *tail* into *interior* corruption. Reads accept a torn tail
with a warning and refuse interior corruption, naming the file.

### The journal (`journal.rs`, `index.rs`)

The journal is a cache, never the source of truth. It starts with the
header `{"kind":"conversation","version":1,"id":C,"ts":…}`. A newer
`version` is refused with "open it with a newer skutter", and that
journal is never cut or rebuilt over. Each entry carries the `c` of the
line it indexes:

| entry | from |
| --- | --- |
| `started {session, parent, predecessor, root}` | every `SessionStarted`, including each resume |
| `moved {session, parent}` | `ParentChanged` |
| `gap {dropped, sessions}` | one `Gap` fan-out |
| `named {session, name}` | a root's `SessionMetaChanged` name |
| `forked_from {session, from}` | `SessionForked` |
| `closed {c}` | a clean writer close: the high-water mark |

`Index` folds the entries by `c`, so arrival order does not matter. It
gives each session's latest parent (and the `c` it got it at: a resume's
start under the same parent does not move it), the root lineage and its
head, the children, the sub-trees, the gaps and the name. `Index::load` is
the lock-free read path, used by resume, listing, history, inspect and
undo. It reads the journal and catches up past its last `c` without
writing: each file is read backwards down to that `c`, and only a line
that can be structural (a start, move, name, fork or gap, found by its
tag) is decoded — the rest give only their leading `c`. After a `closed`
mark it reads only each file's last line; while a writer has the
conversation open (or after a crash) it reads what was written since the
last structural entry. When the journal is stale or unreadable, it folds
the files in memory instead.

### Writing (`sink.rs`, `locate.rs`, `writer.rs`, `lock.rs`)

The sink places a session by its own `SessionStarted`. The tap's `root`
argument is only a fallback, because the tap routes a moved sub-agent to
its spawn-time root. The rules, in order:

1. The session's file already exists in some conversation (a resume):
   that conversation.
2. A sub-agent: its parent's conversation, else the tap root's.
3. A root with a predecessor (a compaction successor): the predecessor's.
4. A root without one (fresh, fork, copy): a new conversation, `conv_id`
   = its id.
5. Unresolved: a new conversation named after it, with a warning.

Rows that arrive before their session's start and cannot be placed yet
are held (at most 1024 across sessions; past that the oldest is dropped
and later marked by a `Gap`). They are written when the start arrives and
take their `c` at that point. Rows whose session never starts are
discarded with a warning at shutdown. A `ParentChanged` goes into the
moved sub-agent's own file and is journaled as `moved`. The tap's
`LogPayload::Adopted` pointer is dropped, and `RecordSink::touch` is not
overridden. A fork's `SessionForked` goes into the fork's new
conversation. The source's inbound `ForkSession` stays in the source's
file.

A `ConvWriter` exists per conversation per process. The single tap task
drives it, so writes are serial: first the session-file line, then its
journal entry. It holds an exclusive advisory `flock` on `.lock`, and a
registry refuses a second writer in the same process (even over NFS). It
creates `.dirty` once it is open. It keeps at most 32 session files open,
closing the least recently written one first. A session's file is also
closed when the session ends or hibernates. The writer closes cleanly
after any append that leaves the conversation with no live session and no
compaction waiting for its successor (`life.rs`): it appends `closed`,
removes `.dirty` and releases the lock. An idle conversation therefore
holds nothing. The next record reopens it, and a late one (a frame for an
ended session, a retried gap) closes it again. The live set and the files
this process wrote survive the close in the shared `Conversations` state.
A `Compacted` (a root's or a sub-agent's) keeps the writer open until its successor's start
(the engine ends the source first), so another `skutter` cannot resume or
delete the lineage mid-fork. A conversation deleted or pruned in between
is refused rather than re-created. A writer refused the lock retries for
up to ≈200 ms, inside `block_in_place` on a multi-thread runtime. If a journal append fails, the writer rebuilds the journal
from the files in place. If that also fails, `.dirty` reads `stale` and
outlives the writer, readers fold the files, and the next writer
rebuilds. Nothing is fsynced, matching the old store.

**After an unclean death**, `.dirty` is present and nobody holds the lock.
The next writer cuts every session file at the first missing `c` (the
prefix every write completed; `repair.rs`), logs it loudly and rebuilds
the journal. A resume read in that state reads the same prefix.

**A lag gap.** The tap's `Gap` for a root is written into every session
file this process appended to in that conversation, across the writer's
closes and reopens (before any, into the routed session's). Each copy gets its
own `c` and names its file's session, and one journal `gap` entry lists
them all. A `Gap` right after a fan-out, with nothing written in between,
is folded into that fan-out. A lag therefore makes the whole active
conversation unresumable, not one root.

### Resume (`resume.rs`, `succession.rs`)

`run --resume <id>` and the TUI `/resume` take the conversation id or the
head id and resume the **head**. Refused, each with an error naming what
to do:

- a compacted-away root: "compacted into `<head>`; resume `<head>` (fork
  `<head>` to branch)" ([ADR-0243](../../adr/archive/0243-running-script-reads-mode-and-overlay-epochs.md)
  §8, read from the journal);
- a sub-agent id: names its conversation, which brings it back with the
  head;
- a conversation another process holds: "open in another skutter";
- a pre-0.9 id (below).

The resume set is the head's sub-tree by each session's latest edge, plus
the compacted-away predecessors and whatever never moved off them.
Sub-agents that ended are included. Each file of the set is read. A file
with a `Gap` refuses the resume, and the error names it. The lines are
merged by `c` into one `Vec<LogRecord>`, which goes through the unchanged
`check_for_resume` → `resume_with_mode` path, the same one
`paired_for_resume`, `revived_with`, `restore_from_records` and the `serve`
wake use. `ReplayFrom` (`history.rs`) reads one session's own file: a root
or a sub-agent, its events only. `inspect session <id>` works for any
session and shows its conversation. `run --session <existing id>` appends
into that session's conversation.

### Listing (`listing.rs`, `sessions_cmd.rs`)

`SessionStore::list_conversations` returns one `ConversationMeta` row per
`conv/<C>/`. A row holds the head id (the resume key), the head's
agent/model, created (the first root's start), last active (the newest
mtime in the directory), the name (the latest one set on a root), the
first root's **first-prompt snippet** (#327, about 60 chars cut on a word
boundary, with `…`), "forked from", and the session and compaction counts.
The structure comes from the index (its catch-up decodes only structural
lines, above). Only the head's file (up to its `SessionStarted`) and the
first root's (up to its first prompt) are read from the top. `skutter sessions` prints `ID AGENT MODEL CREATED ACTIVE SESS COMP
DESCRIPTION`, most recent first, where DESCRIPTION is name — first prompt
(forked from X). The `/resume` rows show the same. The in-memory
`ListSessions`/`SessionList` supervisor query is separate from this.

### Deletion and retention (`retention.rs`)

A conversation is deleted whole, its backups included, with `d`/`Delete`
on the TUI resume modal (by head id). The sessions modal refuses its live
rows. A deletion is **refused**, as a status line, while any of the
conversation's sessions is in the TUI's live set ("open in this skutter")
or another process holds its lock ("open in another skutter"). Holding
the lock, the directory is renamed into `<store>/trash/` and then removed:
a writer waiting on the lock finds the conversation gone, never a fresh
`.lock` beside files not yet removed. A delete also drops the process's
cached placements into it. There is no CLI delete.
`SessionStore::prune(retention_days)` runs best-effort at startup
(`main.rs`, before any head). It removes every conversation of **the
current project's store** whose newest file is older than the window. It
only stats files, skips (debug line) a conversation another `skutter`
holds, and first clears tombstones a cut-short removal left in `trash/`. The window is `config.yml`'s `session_retention_days`, else the
embedded default `30`
([ADR-0213](../../adr/archive/0213-prune-env-vars-and-catalog-knobs.md)).
An unreadable entry is warned about and skipped, never fatal.

### The pre-0.9 layout (`legacy.rs`)

Root logs (`<store>/*.jsonl`) and the old `backups/` directly under the
store are never read, modified, pruned, deleted or migrated.
`skutter sessions` prints one stderr notice ("N logs at <dir> use the
pre-0.9 layout this release cannot read; left untouched, delete them by
hand"). The TUI resume modal shows it as a status line, and the startup
prune logs it at debug. `run --resume <id>` and `inspect session <id>` of
such an id fail with "session `<id>` is a pre-0.9 log at <path> …".

### Backups

Undo backups live in `conv/<C>/backups/` with a per-conversation budget,
and a change is placed in a turn by `c`:
[gates §undo](../gates/web-fetch-and-undo.md#undo--rewind--per-write-file-backups--adr-0212-731).

---

Previous: [§6b — Session persistence & resume](persistence.md)
