# Stage a single session offline

Use `tau session stage` to copy one durable session to a **new, private state
root** using the same Tau build on Linux. Use a trusted local filesystem that
supports hard links. This procedure covers offline staging only, not live
cutover, general backups, or journal upgrades.

1. Stop the old service and prevent automatic restart. Quiesce all writers
   (including other sessions, blob and agent cleanup, and extension workers)
   or use a consistent immutable snapshot taken after a clean shutdown. Keep a
   complete backup and leave the old session stopped. Tau checks session and
   agent locks; you must ensure the snapshot is consistent.
2. Preview the copy using the state root containing `sessions/`, `agents/` and
   `blobs/`. If you need extra blob keys (see step 3), include them in the
   dry run too. Keep the report private: missing blob keys are sensitive.

   ```sh
   tau session stage --source /snapshot/state --session tau-assistant
   ```

   Review `shared_histories` and `unattributed_histories` before copying:
   Tau preserves whole journals for **every durable agent ever loaded by the
   selected session**.
   They may contain other sessions' data. The checks use writer attribution,
   not an exhaustive search of other sessions. Review `missing_unloaded`
   and `missing_blobs` too. Tau reports errors for missing loaded histories,
   missing legacy pinned objects, missing explicitly requested blobs, and
   corrupt selected objects.
   Missing ordinary typed media may already have expired; replay can show
   missing media markers.

3. Include extra bare keys for free-form references (including text, tool
   arguments, opaque provider payloads, extension files and nested references).
   Tau follows typed tool media, compaction windows, typed compaction recall
   archive locators, prompt audio, and legacy transcript roots automatically.
   Tau treats recall archive references as ordinary, unpinned blob references
   and reports missing archives in `missing_blobs`.
   Use one `--extra-blob` per key, or omit it
   if you have no extra keys. Use the same keys in both runs. The destination
   parent must exist outside the source; the destination itself must be new.

   ```sh
   tau session stage --source /snapshot/state --session tau-assistant \
     --extra-blob 0123456789abcdef01234567 --destination /private/new-state
   ```

   The command copies the session and selected agent directories, including
   journals, locks, local extension files and timer state. It verifies blobs
   by full digest, imports them as fresh puts (retention age starts over),
   rebuilds selected legacy protection, then reads back the staged histories
   and objects before publishing the root. Compare the report to the dry
   run. If staging is interrupted, discard incomplete `.tau-stage-*` directories.
   Keep the staged root private: local files and history can include secrets.

4. Provision configuration and user-scoped extension data separately. For
   `std-pim`, explicitly review and provision `ext/std-pim` (including OAuth
   state and policy) plus any referenced configured secrets. Ensure correct
   service ownership and private permissions throughout. Keep the original
   canonical startup project path, extension names, provider configuration
   and compatible storage limits. Review persisted routes, peer consents,
   sharing settings and retention before startup.
5. Point only the new service at the staged state root and give it separate
   runtime paths. Use strict resume with the **same** session ID, without
   incompatible-state reset. Verify history, loaded agents, media,
   reconstructed timers (list them via `std-utils`), and PIM access. Resuming
   may activate work and timers.
   Never run both copies. To roll back, stop the new service first. Preserve
   its state and reconcile any new activity and external effects before
   restoring the original service configuration and root.
