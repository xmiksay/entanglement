# 0277. `skutter`'s conversation store: a directory per conversation, a file per session, a journal
- Status: Proposed
- Date: 2026-12-31

Amends [ADR-0253](0253-session-lifecycle-and-persistence.md) (§2 and
Consequences: where `skutter` keeps a session tree) and
[ADR-0263](0263-skutter-host-tools-containment-hooks-undo.md) (§7: where
undo backups live and how a change finds its turn) (#1106, #1107, #1108,
#1109, epic #1105). Only `skutter` changes: the engine, `RecordSink`,
`SessionLoader` and the tap's root routing stay as they are for embedders.

## Context

Up to 0.8, `skutter` wrote one JSONL file per root session
(`<store>/<root>.jsonl`) and folded every sub-agent into it. Compaction
broke that shape. Every compaction forks a successor (ADR-0205), so one
conversation became a chain of root files. A live sub-agent moved under the
successor kept logging into the predecessor's file (ADR-0234 §8). The tap
wrote an `Adopted` pointer into the successor's file, and resume
(`read_tree`) followed pointers across files. A pointer still held in
memory at a crash was covered by a one-hop predecessor fallback. Retention
had to `touch` the pointed-to file to keep it. Undo had to merge
per-root manifests by wall clock and place a change by file position in
one file and by clock across files (ADR-0236 §4–6). Listing, deletion,
pruning and `ReplayFrom` stayed per file and saw neither pointers nor
moved sub-agents.

Other defects came with it. A torn last line was followed by the next
append and became interior corruption that refused the whole log. A
`--session ../x` id escaped the store directory. Two `skutter` processes
could append to one file at the same time.

## Decision

1. **A conversation is a root lineage and everything that ever lived under
   it.** It starts at a fresh root, a `/fork` (`ForkSession`) or a resume
   copy. Every compaction successor of its main session continues it, and so
   do all sub-agents, their successors and moved sub-agents. Its id
   (`conv_id`) is the id of its first root.

2. **Layout.** Under `<data_dir>/entanglement/sessions/<safe-cwd>/`:

   ```text
   conv/<conv_id>/journal.jsonl
                 /sessions/<session_id>.jsonl   one file per session
                 /backups/manifest.jsonl, backups/blobs/<sha256>
                 /.lock                         flock target
                 /.dirty                        a writer has it open
   ```

   Session files sit in their own `sessions/` directory, so no session id
   can collide with the conversation's own files. Every id is checked
   before it becomes a path component: `/`, `\`, NUL, `.` and `..` are
   refused.

3. **A line is a `LogRecord` with a conversation sequence.** Each line is
   the runtime's `LogRecord` JSON with a leading `c`:
   `{"c":42,"ts":…,"session":"…","payload":{…}}`. A line without `c` is
   corrupt. `c` is allocated by the sink, contiguous from 1 per conversation,
   over every line written to any of its files, `Gap` lines included. It is
   taken only by a successful write: a failed or short write is truncated
   back and its `c` reused. Within a file `c` rises line by line. Across
   files it is the tap's write order, so merging files by `c` gives the
   stream the tap wrote. A line's `session` is always its file's session.

4. **The journal is an index, never the source of truth.** Its first line
   is a header `{"kind":"conversation","version":1,"id":C,"ts":…}`. A newer
   version is refused (open it with a newer `skutter`) and is never cut or
   rebuilt over. Each later entry carries the `c` of the line it indexes:
   `started` (session, parent, predecessor, root; again on every resume),
   `moved` (a `ParentChanged`), `gap`, `named` (a root's display name) and
   `forked_from`. A clean writer close appends `closed` with the last `c`
   (the high-water mark). The next open then reads only each file's last
   line to catch up. The structure is a fold by `c`, so the order of
   arrival does not matter: each session's latest parent edge, the root
   lineage and its **head** (the root no `started.predecessor` names), the
   children, the gaps and the name. A failed journal append makes the
   writer rebuild the journal from the files in-process. If that also
   fails, `.dirty` holds `stale`, readers fold the files in memory and the
   next writer rebuilds. Only the holder of the lock rebuilds.

5. **The sink places each session by its own start, not by the tap's
   root.** At a `SessionStarted` the rules are, in order: (1) the session's
   file already exists in some conversation (a resume): that one. (2) A
   sub-agent goes to its parent's conversation, else the tap root's.
   (3) A root with a predecessor (a compaction successor) goes to the
   predecessor's. (4) A root without one (fresh, fork, copy) starts a new
   conversation named after itself. (5) Anything unresolved starts a new
   conversation with a warning. Rows that arrive before their session's
   start and cannot be placed yet are held, capped like the tap's own hold
   (1024). They are written when the start arrives (taking their `c` then)
   and dropped with a warning at shutdown if it never does. A
   `ParentChanged` is written into the moved sub-agent's own file and
   journaled as `moved`. The tap's `Adopted` pointer is dropped. The tap's
   `Gap` is written into every session file this process appended to in
   the conversation — remembered across the writer's close and reopen —
   (each line has its own `c` and names its file's session), plus one
   journal `gap` entry. A fork starts a new
   conversation: `SessionForked` lands in the fork's file, and the source's
   inbound `ForkSession` stays in the source's file.

6. **Crash consistency.** One tap task writes serially: first the session
   file line, then its journal entry. So only the last write can be torn,
   and the journal can lag its files but never run ahead. The first time a
   process opens a file it truncates a torn tail back to the last newline,
   so the next append never turns a torn tail into interior corruption.
   Reads tolerate a torn tail and refuse interior corruption. A reader
   catches up past the journal's last `c` from the files' tails without
   writing. Nothing is fsynced, as before. One writer process per
   conversation holds an exclusive `flock` on `.lock` (advisory). It
   creates `.dirty` on open. Each conversation keeps at most 32 session
   files open (least recently written closed first). A clean close writes
   `closed`, removes `.dirty` and releases the lock. The writer closes
   after any append that leaves its conversation with no live session and
   no compaction waiting for its successor's start, so an idle conversation
   holds no lock. The next record reopens it, and a late one (a frame for
   an ended session, a retried gap) closes it again. A compaction (a root's
   or a sub-agent's) keeps it open from its `Compacted` until the
   successor's start, so no
   other process can take the lineage between the source's end and the
   successor's start. A conversation deleted or pruned in the meantime is
   never re-created. A writer waiting for the lock retries for up to
   ≈200 ms, stepping aside with `block_in_place` on a multi-thread runtime. If
   `.dirty` is present and no process holds the lock, the writer died
   uncleanly. The next writer cuts every session file at the first missing
   `c` (the prefix every write completed) and logs it loudly. A resume read
   in that state reads the same prefix.

7. **Resume reads the head's set, merged by `c`.** `--resume` and the TUI
   take the conversation id or the head id. Both resume the head. A
   compacted-away root is refused naming the head (ADR-0243 §8; read from
   the journal). A sub-agent id is refused naming its conversation (it
   comes back with the head). A conversation another process holds is
   refused ("open in another skutter"). The resume set is the head's
   sub-tree by each session's latest edge, plus the compacted-away
   predecessors and what never moved off them; ended sub-agents are
   included. Each file is read with the torn-tail rule. A file with a `Gap`
   refuses the resume, and the error names the file. The merged stream goes
   to the unchanged `check_for_resume`/`Holly::resume` path. `ReplayFrom`
   reads one session's own file.

8. **Listing, deletion and retention are per conversation.** `skutter
   sessions` and the TUI resume modal list one row per conversation
   directory: head id, agent/model, created, last active (newest mtime),
   name, first prompt, fork source and the session and compaction counts.
   The structure comes from the journal, caught up past its last entry by
   reading each file backwards down to it and decoding only the lines that
   can be structural (a start, move, name, fork or gap; the rest give only
   their `c`). A closed conversation's catch-up reads each file's last
   line; an open or crashed one's reads what was written since its last
   structural entry. Only the head's file (up to its start) and the first
   root's (up to its first prompt) are opened in full. Deleting removes the
   whole directory with its backups. Deletion is refused while a session is
   live in the TUI or another process holds the lock. Holding the lock, the
   directory is renamed into `<store>/trash/` and only then removed, so a
   writer waiting on the lock finds the conversation gone. Startup pruning
   is stat-only per directory, skips locked ones and clears leftover
   tombstones.

9. **The pre-0.9 layout is detected, never modified.** Any `*.jsonl` or
   `backups/` directly under the store is the old layout. It is not read,
   pruned, deleted or migrated. `skutter sessions` prints one notice, the
   resume modal shows a status line and startup pruning logs it at debug.
   `run --resume` or `inspect session` of such an id fails, naming the
   file.

10. **Backups are per conversation; a change finds its turn by `c`.** One
    manifest and blob set per conversation (`conv/<C>/backups/`), placed by
    the store's locator. Before a session's start reaches the disk, the
    live ancestry is used instead. The stored budget is per conversation
    (`undo.max_conversation_bytes`). Selection by recorded `ancestry` is
    unchanged (ADR-0236 §1–3). A change's turn in target `T` is found
    through its call: `(writer, exec_seq)` names the `ToolExec` in the
    writer's file, else the latest `(writer, request_id)` call no later
    than the change. The turn is the number of `T`'s prompts with a lower
    `c`; a change with a recorded ancestry is in turn 1 at least (a legacy
    change without one may be turn 0). The wall clock is used only when no
    call is found, for an `adopted` change (ADR-0243), and when the call
    was logged before the writer joined `T`'s tree (the `c` of the newest
    edge on its chain up to `T`; an edge is the start or move that gave a
    session its parent, and a resume's start under the same parent is not
    a new one). A revert reads `T`'s file and the files of the writers of
    `T`'s changes, never the whole conversation.

## Consequences

- One conversation is one directory. Resume, listing, deletion, retention
  and undo each read it directly, with no pointers, `touch` or cross-file
  wall-clock merge.
- `ReplayFrom` answers per session (its own file), for a root or a
  sub-agent. It no longer returns a root's interleaved sub-agents.
- The undo budget is per conversation. `undo.max_root_bytes` is renamed
  `undo.max_conversation_bytes`, and the old key is an unknown-field
  error, with no shim.
- A broadcast lag marks every file this process wrote in the
  conversation, so it refuses resuming the whole active conversation, not
  just one root.
- The runtime's `LogPayload::Adopted`, the tap's pointer writes and
  `RecordSink::touch` stay for embedders but are dead code for `skutter`,
  as is `resumable_prefix`. The tap's root routing is only `skutter`'s
  fallback.
- No migration: logs in the pre-0.9 layout stay on disk, unread
  (ADR-0275 already stops them from resuming).
- Two `skutter` processes no longer interleave one log. The second one's
  resume or delete of a held conversation is refused, and its prune skips
  it.
- A crash loses at most what was not on disk at the time (no fsync). After
  an unclean death, the cut can also drop later lines that sit behind a
  lost one in other files.

## Alternatives considered

- **A journal row per record** (the journal as the ordered stream). It
  doubles every write and makes the cache the source of truth. Rejected:
  `c` on each line already orders the files, so the journal holds only
  structure.
- **Order by `ts` instead of a sequence.** Two records can share a
  millisecond, and the clock can step. Rejected: a merge must give exactly
  the tap's write order.
- **Keep root files and record move history** (pointers, or copying a
  moved sub-agent's history). That is today's design and its defects.
  `RecordSink` is append-only, so moving history means re-reading the
  sink.
- **SQLite.** It gives transactions and one file, but adds a native
  dependency and a schema. Rejected: the logs would no longer be plain
  JSONL that a user can read or `grep`, and `skutter` would use a second
  storage model beside the one embedders see.
- **Migrate old logs.** Rejected by the maintainer: pre-0.9 logs no longer
  resume anyway (ADR-0275), and a converter would have to be tested
  forever.
