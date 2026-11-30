//! Himalaya-private DTOs (ADR 0001 decision 3: these types never escape
//! `backend/himalaya/`).
//!
//! Shapes mirror `himalaya json-schema` output (fixtures/himalaya/schemas/):
//! fields required by the schema are required here, everything optional
//! carries `#[serde(default)]` so partial output maps to safe defaults
//! instead of failing. `iana` flags are deliberately read as plain strings:
//! a future himalaya adding a new IANA flag must not break parsing.

use serde::Deserialize;

/// `mailbox list --json` (schema: himalaya-mailbox-list.json).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MailboxesDto {
    #[serde(default)]
    pub mailboxes: Vec<MailboxDto>,
}

/// One mailbox row. `id` and `name` are schema-required; on maildir `id` is
/// the absolute directory path (verified on himalaya 3.0.0) and both are
/// used verbatim for follow-up `-m` arguments.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MailboxDto {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub unread: Option<u64>,
}

/// `imap list --json` (schema: himalaya-imap-list.json), the
/// protocol-specific listing the shared `mailbox list` deliberately
/// keeps out: it carries the RFC 3501 `delimiter` plus every name
/// attribute the server reported, RFC 6154 `SPECIAL-USE` included
/// (`"\Trash"`, `"\Drafts"`, `"\HasNoChildren"`, …). The wizard reads
/// it to resolve the special-folder roles authoritatively, so aliases
/// work on servers with localized or lookalike folder names.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ImapMailboxesDto {
    #[serde(default)]
    pub mailboxes: Vec<ImapMailboxDto>,
}

/// One IMAP listing row. Attributes are the server's own spellings;
/// unknown or unparsable entries are simply left unparsed upstream.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ImapMailboxDto {
    pub name: String,
    #[serde(default)]
    pub attributes: Vec<String>,
}

/// `envelope list --json` (schema: himalaya-envelope-list.json).
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct EnvelopesDto {
    #[serde(default)]
    pub envelopes: Vec<EnvelopeDto>,
    /// How many messages the mailbox holds, `null` when the backend does
    /// not answer it (and always for `envelope search`).
    #[serde(default)]
    pub total: Option<u64>,
}

/// One envelope row (Himalaya 3 shape: camelCase, nullable subject).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct EnvelopeDto {
    pub id: String,
    /// `Message-ID:` header value, without angle brackets; `None` when
    /// missing.
    #[serde(rename = "messageId", default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub flags: Vec<FlagDto>,
    #[serde(default)]
    pub from: Vec<AddressDto>,
    /// The `Subject:` header, `null` when the message has none.
    #[serde(default)]
    pub subject: Option<String>,
    /// Recipients, mapped into the reader's meta block (Phase 4).
    #[serde(default)]
    pub to: Vec<AddressDto>,
    /// RFC 3339 with offset (`Z` for UTC); `None` when missing. Kept as
    /// text and parsed leniently, so one odd date cannot fail the page.
    #[serde(default)]
    pub date: Option<String>,
    /// Only populated when the caller opted in (`--has-attachment`); Tmail
    /// does not opt in for list rows.
    #[serde(rename = "hasAttachment", default)]
    pub has_attachment: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct FlagDto {
    /// Wire spelling, e.g. `\Seen` (schema-required).
    pub raw: String,
    /// IANA tag, read leniently as a plain string.
    #[serde(default)]
    pub iana: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AddressDto {
    #[serde(default)]
    pub name: Option<String>,
    pub email: String,
}

// ── `message add --json` (ADR 0002 draft spike) ──────────────────────────

/// `message add` returns the created message's backend id. It is parsed
/// for shape fidelity but not interpreted: a draft add never sends, so
/// the wire's `sent` flag is not modeled (serde ignores unknown keys).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MessageAddDto {
    pub id: String,
}

// ── `message read --json` (Himalaya 3 view) ──────────────────────────────
//
// Himalaya 3 prints the envelope row flattened beside a normalised,
// backend-independent view: decoded headers, the plain-text and HTML bodies
// already decoded to UTF-8, and one row per leaf MIME part. Everything
// optional carries `#[serde(default)]`, and unknown keys (listId, invalid,
// contentId, charset, ...) are ignored, so a future Himalaya minor cannot
// crash the reader.

/// The `message read --json` payload: the view is what Tmail renders; the
/// flattened envelope keys beside it are ignored here (the reader takes
/// every header from `headers`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageReadDto {
    #[serde(default)]
    pub headers: MessageHeadersDto,
    /// Every `text/plain` body part, decoded and joined by a blank line.
    #[serde(default)]
    pub text: Option<String>,
    /// The first `text/html` body part, decoded.
    #[serde(default)]
    pub html: Option<String>,
    /// Every leaf part, depth first.
    #[serde(default)]
    pub parts: Vec<MessagePartDto>,
}

/// The headers a reader acts on, decoded by Himalaya.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageHeadersDto {
    #[serde(default)]
    pub from: Vec<AddressDto>,
    #[serde(default)]
    pub to: Vec<AddressDto>,
    #[serde(default)]
    pub cc: Vec<AddressDto>,
    #[serde(default)]
    pub bcc: Vec<AddressDto>,
    /// `null` when the message has no Subject.
    #[serde(default)]
    pub subject: Option<String>,
    /// RFC 3339 with the header's offset, `Z` for UTC.
    #[serde(default)]
    pub date: Option<String>,
    /// Without angle brackets.
    #[serde(default)]
    pub message_id: Option<String>,
    /// Without angle brackets, in order.
    #[serde(default)]
    pub in_reply_to: Vec<String>,
    /// Without angle brackets, in order.
    #[serde(default)]
    pub references: Vec<String>,
}

/// One leaf MIME part of the read view. `id` is the same id
/// `attachment list` reports and `attachment download` takes (the 1-based
/// position in the whole message, so ids gap over multipart containers).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessagePartDto {
    pub id: String,
    /// `body`, `inline`, or `attachment`.
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    /// Decoded size in bytes; negative values (never sent) become `None`.
    #[serde(default)]
    pub size: Option<i64>,
}

// ── `attachment list/download --json` (plan §15, Phase 8) ────────────────
//
// Schema: himalaya-attachment-download.json. `id` is the 1-based MIME part
// position (as a string on the wire); `size` and `inline` are required;
// `filename`, `mime`, and `path` are optional (`path` is set only by
// `attachment download`).

/// The table of attachment rows.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AttachmentsDto {
    #[serde(default)]
    pub attachments: Vec<AttachmentRowDto>,
}

/// One attachment row: the fields the saver reads. The wire rows also
/// carry `mime`, `size`, and `inline`; Tmail never interprets them, so
/// they are not modeled and serde ignores them.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AttachmentRowDto {
    /// 1-based MIME part position, as a string.
    pub id: String,
    #[serde(default)]
    pub filename: Option<String>,
    /// Where `attachment download` wrote the bytes.
    #[serde(default)]
    pub path: Option<String>,
}

/// One per-item failure in the v3 `errors` array (a partial listing or
/// write). The stable `code` is the actionable part; `error` is prose.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ItemErrorDto {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub error: String,
}

impl ItemErrorDto {
    /// A one-line diagnostic for logs and summaries.
    pub(crate) fn summary(&self) -> String {
        match (&self.id, &self.code) {
            (Some(id), Some(code)) => format!("{id}: {code}: {}", self.error),
            (None, Some(code)) => format!("{code}: {}", self.error),
            (Some(id), None) => format!("{id}: {}", self.error),
            (None, None) => self.error.clone(),
        }
    }
}
