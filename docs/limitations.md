# Known limitations

**v1 scope** (by design, per `TMAIL_IMPLEMENTATION_PLAN.md` §23): no conversation threads, no label management, no settings/help UI, and no offline sync. 

**Search:**

- On local Maildir accounts (himalaya `maildir` backend), text search is
  local and **whole-word**: `report` matches `report`, not `reporting`.
  Use the `repo*` prefix form where you need one. Flag filters work
  locally too (`is:flagged`, `is:unread`). Listing, reading, flags,
  attachments, and drafts all work on Maildir (covered by
  `tests/maildir_integration.rs`).
- On IMAP/JMAP, text matching follows the server (often a substring);
  Gmail refuses prefix searches with `search-unsupported`.
