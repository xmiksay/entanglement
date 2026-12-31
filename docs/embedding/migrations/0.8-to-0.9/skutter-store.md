# Migration notes — 0.8 → 0.9: `skutter`'s conversation store (#1106–#1109)

> Part of the [0.8 → 0.9 migration notes](../0.8-to-0.9.md) of the [embedding guide](../../../embedding.md).

These changes affect `skutter` users only. The library, `RecordSink`,
`SessionLoader` and the tap's root routing are unchanged, so an embedder's
own sink has nothing to migrate. What it is now:
[§6b — the conversation store](../../../architecture/heads/conversation-store.md),
[ADR-0277](../../../adr/0277-skutter-conversation-store.md).

| 0.8 | 0.9 |
| --- | --- |
| one log per root: `<store>/<root_id>.jsonl`, sub-agents folded in | a directory per conversation: `<store>/conv/<conv_id>/sessions/<session_id>.jsonl` (one file per session) + `journal.jsonl` |
| backups in `<store>/backups/<root_id>/` | `<store>/conv/<conv_id>/backups/` |
| `config.yml` `undo.max_root_bytes` (per root) | `undo.max_conversation_bytes` (per conversation); the old key is an unknown-field parse error, with no shim |
| `skutter sessions`: one row per root file | one row per conversation, keyed by its **head** id (the current main session); `SESS`/`COMP` columns count its sessions and compactions |
| `--resume <root id>`; a sub-agent id resumed its root's file | `--resume` takes the conversation id or the head id; a compacted-away root is refused naming the head; a sub-agent id is refused naming its conversation |
| `ReplayFrom` of a root returned the root file's events, sub-agents' included | `ReplayFrom` returns one session's own events, a root's or a sub-agent's |
| two `skutter` processes could append to one log | one writer process per conversation (`flock`); the other process's resume or delete of it is refused ("open in another skutter"), and its prune skips it |

- **Old session logs are not read.** Files from 0.8 and earlier
  (`<store>/*.jsonl`) and the old `<store>/backups/` are left where they
  are. They are never read, pruned, deleted or migrated. `skutter sessions`
  prints one notice naming the directory, the TUI resume modal shows it,
  and `run --resume`/`inspect session` of such an id fail naming the
  file. Delete them by hand when you no longer need them. (ADR-0275
  already stopped pre-0.9 logs from resuming.)
- **Rewind history from 0.8 is gone with the old backups.** A 0.9
  conversation starts with an empty undo history.
- **A `--session ../x` id is refused.** Ids with `/`, `\`, NUL, `.` or
  `..` never become a path.
