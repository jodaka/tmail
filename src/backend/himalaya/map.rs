//! Mapping from Himalaya DTOs to domain types (ADR 0001 decision 3).
//!
//! Pure functions only, so every rule is unit-testable against real probe
//! fixtures. Mailbox roles are resolved *here* — from the account's
//! `mailbox.alias` table first, then by well-known names — so the UI never
//! guesses folder names (ADR 0001).

use std::collections::HashMap;

use chrono::DateTime;

use super::dto;
use crate::domain::time;
use crate::domain::{
    Address, Attachment, Mailbox, MailboxId, MailboxRole, Message, MessageHeaders, MessageId,
    MessageLocator, MessageSummary, Page,
};

/// Map a mailbox listing into domain mailboxes. Alias-derived roles win
/// over name heuristics.
///
/// The result is a stable partition: system folders first, user labels
/// last, each group in the backend's own order. Gmail IMAP interleaves the
/// two (a label can sit between `INBOX` and `[Gmail]/Drafts`), and the
/// sidebar renders the split as folders followed by a `LABELS` caption, so
/// the ordering must be settled here, at the one place every consumer
/// shares.
pub(crate) fn mailboxes(dto: dto::MailboxesDto, aliases: &HashMap<String, String>) -> Vec<Mailbox> {
    let mut folders = Vec::new();
    let mut labels = Vec::new();
    for dto in dto.mailboxes {
        let role = role_of(&dto.name, &dto.id, aliases);
        let mailbox = Mailbox {
            id: MailboxId(dto.id),
            name: dto.name,
            role,
            unread_count: dto.unread,
            total_count: dto.total,
        };
        if mailbox.is_label() {
            labels.push(mailbox);
        } else {
            folders.push(mailbox);
        }
    }
    folders.extend(labels);
    folders
}

/// Map one envelope page into a domain page. The total comes from the v3
/// listing (`null` for search and for backends that do not answer it), and
/// `offset` is the page-aligned base the adapter actually requested.
pub(crate) fn envelopes(
    dto: dto::EnvelopesDto,
    mailbox_id: MailboxId,
    offset: usize,
    limit: usize,
) -> Page<MessageSummary> {
    Page {
        items: dto
            .envelopes
            .into_iter()
            .map(|dto| map_envelope(dto, &mailbox_id))
            .collect(),
        offset,
        limit,
        total: dto.total.and_then(|total| usize::try_from(total).ok()),
    }
}

fn map_envelope(dto: dto::EnvelopeDto, mailbox_id: &MailboxId) -> MessageSummary {
    MessageSummary {
        id: MessageId(dto.id),
        mailbox_id: mailbox_id.clone(),
        message_id: dto.message_id,
        from: dto.from.iter().map(address).collect(),
        to: dto.to.iter().map(address).collect(),
        // Decoded encoded-words can carry CR/LF (ticket 9anh): a list row's
        // subject is display text and reply-seed input, never raw header
        // text. An absent Subject is `null` on the v3 wire and renders as
        // the empty string, as before.
        subject: dto
            .subject
            .as_deref()
            .map(crate::domain::header_safe_text)
            .unwrap_or_default(),
        // `envelope list` carries no snippet (ADR 0001 finding 2); Tmail
        // fills it only once full messages are fetched (Phase 4+).
        snippet: None,
        // Missing/absent Date header: the Unix epoch renders as a stable,
        // obviously-old date instead of inventing "now" (ADR 0001
        // finding 2).
        timestamp: dto
            .date
            .as_deref()
            .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            .unwrap_or_else(time::epoch),
        is_read: has_flag(&dto.flags, "\\Seen", "seen"),
        is_starred: has_flag(&dto.flags, "\\Flagged", "flagged"),
        has_attachments: dto.has_attachment.unwrap_or(false),
    }
}

fn address(dto: &dto::AddressDto) -> Address {
    Address {
        name: dto.name.as_deref().map(crate::domain::header_safe_text),
        email: dto.email.clone(),
    }
}

/// `\Seen`/`flagged`-style flag detection: IANA tag when set, otherwise the
/// raw wire spelling compared case-insensitively.
fn has_flag(flags: &[dto::FlagDto], raw: &str, iana: &str) -> bool {
    flags
        .iter()
        .any(|flag| flag.iana.as_deref() == Some(iana) || flag.raw.eq_ignore_ascii_case(raw))
}

/// Map a `message read` view into one domain message (plan §7). Missing
/// headers, bodies, and attachments all map to safe defaults: the reader
/// must render what exists and tolerate what does not (plan §19 Phase 4).
///
/// Himalaya 3 decodes the headers, the text and HTML bodies, and the part
/// list itself, so this is straight field mapping: no MIME interpretation
/// happens here any more.
pub(crate) fn message(dto: dto::MessageReadDto, locator: MessageLocator) -> Message {
    let headers = dto.headers;
    Message {
        id: locator.id,
        mailbox_id: locator.mailbox,
        headers: MessageHeaders {
            // Decoded encoded-words can carry CR/LF (ticket 9anh): a decoded
            // value must never ride back into outgoing MIME as raw header
            // text.
            subject: headers
                .subject
                .as_deref()
                .map(crate::domain::header_safe_text)
                .unwrap_or_default(),
            from: headers.from.iter().map(address).collect(),
            to: headers.to.iter().map(address).collect(),
            cc: headers.cc.iter().map(address).collect(),
            // Draft copies stored in the Drafts mailbox keep their Bcc
            // header so reopening recovers the hidden recipients.
            bcc: headers.bcc.iter().map(address).collect(),
            date: headers
                .date
                .as_deref()
                .and_then(|date| DateTime::parse_from_rfc3339(date).ok()),
            // Decoded header bytes must never carry CR/LF into reply
            // seeding, which writes them back as `In-Reply-To:`.
            message_id: headers
                .message_id
                .as_deref()
                .map(crate::domain::header_safe_text)
                .map(|id| crate::domain::message::bare_message_id(&id).to_owned())
                .filter(|id| !id.is_empty()),
            in_reply_to: join_ids(headers.in_reply_to),
            references: join_ids(headers.references),
        },
        // Both bodies arrive decoded to UTF-8, `null` when the message has
        // none.
        plain_body: dto.text,
        html_body: dto.html,
        attachments: dto.parts.iter().filter_map(part_attachment).collect(),
    }
}

/// Normalize a `Message-ID`-shaped header to bare ids: angle brackets
/// stripped, runs of whitespace collapsed to single spaces. Bare form is
/// the identity Tmail matches on everywhere (ADR 0001 finding 4) and what
/// reply seeding preserves (plan §14, Phase 7.4).
fn bare_ids(raw: String) -> String {
    raw.split_whitespace()
        .map(crate::domain::message::bare_message_id)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Join the v3 id list into the domain's single bare-id string, keeping the
/// old normalization: angle brackets stripped, whitespace collapsed, and
/// CR/LF made harmless (`header_safe_text`) because the ids feed reply
/// headers.
fn join_ids(ids: Vec<String>) -> Option<String> {
    let joined = crate::domain::header_safe_text(&ids.join(" "));
    let bare = bare_ids(joined);
    (!bare.is_empty()).then_some(bare)
}

/// Attachment metadata for one leaf part. Only `attachment` parts become
/// attachment chips, matching the previous mail-parser attachment set;
/// inline parts (CID images an HTML body shows) stay out. A part whose id
/// is not the numeric position Himalaya documents is skipped rather than
/// guessed.
fn part_attachment(part: &dto::MessagePartDto) -> Option<Attachment> {
    if part.role != "attachment" {
        return None;
    }
    // Ids are 1-based positions; a zero or non-numeric id names no part.
    let part_id = part.id.parse::<usize>().ok().filter(|id| *id > 0)?;
    Some(Attachment {
        name: part.filename.clone(),
        mime_type: part.mime.clone(),
        size: part.size.and_then(|size| u64::try_from(size).ok()),
        part_id,
    })
}

/// Resolve a mailbox's role: exact `mailbox.alias` value match first,
/// then exact well-known-name heuristics.
///
/// The alias map is a `HashMap`, so consulting it directly made a config
/// that points two roles at one mailbox resolve differently on every run
/// (review 45): the candidates are instead examined in alias-key order,
/// preferring a display-name match over the backend-id match — the same
/// rule for every run, and identical semantics where roles don't clash.
fn role_of(name: &str, id: &str, aliases: &HashMap<String, String>) -> Option<MailboxRole> {
    let mut candidates: Vec<(&str, &str)> = aliases
        .iter()
        .filter(|(key, _)| alias_role(key).is_some())
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    candidates.sort_unstable();
    for (key, value) in &candidates {
        if *value == name
            && let Some(role) = alias_role(key)
        {
            return Some(role);
        }
    }
    for (key, value) in &candidates {
        if *value == id
            && let Some(role) = alias_role(key)
        {
            return Some(role);
        }
    }
    name_role(name).or_else(|| name_role(id))
}

/// Himalaya's predefined `mailbox.alias` keys (config.example.toml shape).
fn alias_role(key: &str) -> Option<MailboxRole> {
    match key {
        "inbox" => Some(MailboxRole::Inbox),
        "sent" => Some(MailboxRole::Sent),
        "drafts" => Some(MailboxRole::Drafts),
        "archive" => Some(MailboxRole::Archive),
        "trash" => Some(MailboxRole::Trash),
        "junk" | "spam" => Some(MailboxRole::Spam),
        _ => None,
    }
}

/// The reverse of [`alias_role`]: the canonical `mailbox.alias` key for
/// each semantic role. One table here keeps the role↔key mapping in a
/// single place — adding a role or key only edits this file. (`junk` is
/// Himalaya's config key for `Spam`, so it is the canonical direction.)
pub(crate) fn alias_key_for_role(role: MailboxRole) -> &'static str {
    match role {
        MailboxRole::Archive => "archive",
        MailboxRole::Trash => "trash",
        MailboxRole::Inbox => "inbox",
        MailboxRole::Sent => "sent",
        MailboxRole::Drafts => "drafts",
        MailboxRole::Spam => "junk",
    }
}

/// Well-known folder names, matched exactly (case-insensitive) so lookalike
/// names never silently inherit a role.
fn name_role(name: &str) -> Option<MailboxRole> {
    match name.trim().to_ascii_lowercase().as_str() {
        "inbox" => Some(MailboxRole::Inbox),
        "sent" => Some(MailboxRole::Sent),
        "drafts" | "draft" => Some(MailboxRole::Drafts),
        "archive" | "all" => Some(MailboxRole::Archive),
        "trash" | "deleted" => Some(MailboxRole::Trash),
        "spam" | "junk" => Some(MailboxRole::Spam),
        _ => None,
    }
}

/// Resolve a role from an IMAP LIST row's name attributes (ADR 0003
/// §3.4, issue m0wh): the server's own RFC 6154 `SPECIAL-USE` word,
/// spelled `"\Trash"`, `"\Sent"`, …. One leading backslash is stripped
/// (himalaya serialises the escape) and the match is case-insensitive,
/// mirroring himalaya's own `MailboxRole::parse`. Non-special attributes
/// (`\HasNoChildren`, `\Noselect`, a server's `\XExtension`) resolve to
/// nothing, and the first attributed row in the listing wins — a
/// contradiction between two rows claiming one role is a server bug
/// Tmail cannot arbitrate beyond first-wins.
pub(crate) fn attribute_role(attributes: &[String]) -> Option<MailboxRole> {
    attributes.iter().find_map(|raw| {
        match raw.trim_start_matches('\\').to_ascii_lowercase().as_str() {
            "inbox" => Some(MailboxRole::Inbox),
            "sent" => Some(MailboxRole::Sent),
            "drafts" => Some(MailboxRole::Drafts),
            "archive" => Some(MailboxRole::Archive),
            "trash" => Some(MailboxRole::Trash),
            "junk" | "spam" => Some(MailboxRole::Spam),
            _ => None,
        }
    })
}

/// Tag the shared listing's mailboxes with the roles their SPECIAL-USE
/// attributes claim: the wizard's alias derivation (issue m0wh). One
/// role is claimed at most once per listing (first attributed row
/// wins), so a server echoing `\Sent` on two folders still yields one
/// alias. Rows of the attribute listing the shared listing does not
/// carry (unsubscribed or `\Noselect` mailboxes) are skipped: an alias
/// must point at an addressable mailbox.
pub(crate) fn tested_mailboxes(
    names: Vec<String>,
    special: dto::ImapMailboxesDto,
) -> Vec<crate::domain::TestedMailbox> {
    let mut claimed: Vec<MailboxRole> = Vec::new();
    let mut roles: HashMap<String, MailboxRole> = HashMap::new();
    for row in special.mailboxes {
        if let Some(role) = attribute_role(&row.attributes).filter(|role| {
            if claimed.contains(role) {
                false
            } else {
                claimed.push(*role);
                true
            }
        }) {
            roles.insert(row.name, role);
        }
    }
    names
        .into_iter()
        .map(|name| {
            // The two listings spell names alike for IMAP (both route
            // through `Mailbox::Inbox → "Inbox"` normalization); the
            // case-insensitive fallback covers a server that spells the
            // reserved INBOX differently between the two commands.
            let role = roles.remove(&name).or_else(|| {
                roles
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(&name))
                    .map(|(_, role)| *role)
            });
            crate::domain::TestedMailbox { name, role }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Real probe output captured in Phase 0 (ADR 0001 finding 2 shape).
    const ENVELOPE_LIST: &str = include_str!("../../../fixtures/himalaya/envelope-list.json");

    fn aliases(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (String::from(*k), String::from(*v)))
            .collect()
    }

    #[test]
    fn maps_real_envelope_fixture() {
        let dto: dto::EnvelopesDto = serde_json::from_str(ENVELOPE_LIST).expect("fixture parses");
        let mailbox_id = MailboxId(String::from("INBOX"));
        let page = envelopes(dto, mailbox_id.clone(), 0, 20);
        assert_eq!(page.offset, 0);
        assert_eq!(page.limit, 20);
        assert_eq!(page.total, Some(5));
        assert_eq!(page.items.len(), 5);

        let first = &page.items[0];
        assert_eq!(first.id.0, "1788343420.M446833P1967Q1.RFT-R993YF");
        assert_eq!(
            first.message_id.as_deref(),
            Some("2717992022958107501@tmail.local")
        );
        assert_eq!(first.mailbox_id, mailbox_id);
        assert_eq!(first.from.len(), 1);
        assert_eq!(first.from[0].display(), "Ada Lovelace");
        assert_eq!(first.subject, "Welcome to Tmail");
        assert_eq!(first.snippet, None);
        assert!(first.is_starred, "\\Flagged maps to starred");
        assert!(!first.is_read, "no \\Seen flag");
        assert!(!first.has_attachments);
        // A null Subject on the v3 wire renders as the empty string, never
        // as the literal "None" or a failed page.
        assert_eq!(page.items[1].subject, "");

        let seen = &page.items[2];
        assert!(seen.is_read);
        assert!(!seen.is_starred);

        let unicode = &page.items[3];
        assert_eq!(unicode.subject, "Grüße mit emoji 🎉");
        assert_eq!(unicode.from[0].display(), "Dave");
    }

    #[test]
    fn camel_case_keys_and_null_subject_map() {
        // The v3 wire shape, verbatim (captured from Himalaya 3.0.0):
        // camelCase keys, null subject, Z date, hasAttachment, and an
        // unknown future key that must not break the page.
        let dto: dto::EnvelopesDto = serde_json::from_str(
            r#"{"envelopes":[{
                "id":"1.m1.host",
                "messageId":null,
                "inReplyTo":[],
                "flags":[],
                "subject":null,
                "from":[],
                "to":[],
                "date":"2026-09-02T10:00:00Z",
                "size":239,
                "hasAttachment":true,
                "futureKey":{"ignored":true}
            }],"nextPage":"2","total":1,"errors":[]}"#,
        )
        .expect("v3 shape parses");
        let page = envelopes(dto, MailboxId(String::from("INBOX")), 0, 20);
        assert_eq!(page.total, Some(1));
        let message = &page.items[0];
        assert_eq!(message.subject, "");
        assert!(message.has_attachments, "hasAttachment maps");
        assert_eq!(message.timestamp.to_rfc3339(), "2026-09-02T10:00:00+00:00");
        assert_eq!(message.message_id, None);
    }

    #[test]
    fn an_unparseable_envelope_date_degrades_to_the_epoch() {
        let dto: dto::EnvelopesDto =
            serde_json::from_str(r#"{"envelopes":[{"id":"x","subject":"S","date":"not a date"}]}"#)
                .expect("the page still parses");
        let page = envelopes(dto, MailboxId(String::from("INBOX")), 0, 20);
        assert_eq!(
            page.items[0].timestamp.to_rfc3339(),
            "1970-01-01T00:00:00+00:00"
        );
    }

    #[test]
    fn missing_optional_envelope_fields_map_to_safe_defaults() {
        let dto: dto::EnvelopesDto =
            serde_json::from_str(r#"{"envelopes":[{"id":"only-id"}]}"#).expect("partial parses");
        let page = envelopes(dto, MailboxId(String::from("INBOX")), 40, 20);
        let message = &page.items[0];
        assert_eq!(message.subject, "");
        assert!(message.from.is_empty());
        assert_eq!(message.message_id, None);
        assert!(!message.is_read);
        assert!(!message.is_starred);
        assert!(!message.has_attachments);
        assert_eq!(message.timestamp.to_rfc3339(), "1970-01-01T00:00:00+00:00");
    }

    #[test]
    fn role_from_alias_table() {
        let map = aliases(&[("inbox", "INBOX"), ("trash", "Archive")]);
        assert_eq!(
            role_of("INBOX", "/root/maildir/INBOX", &map),
            Some(MailboxRole::Inbox)
        );
        // The probe's trash alias points at a folder literally named
        // "Archive"; the alias must win over the name heuristic.
        assert_eq!(
            role_of("Archive", "/root/maildir/Archive", &map),
            Some(MailboxRole::Trash)
        );
    }

    /// Two roles pointing at one mailbox must resolve identically on
    /// every run (review 45): the alias table is a `HashMap`, and direct
    /// iteration attributed whichever role came out first — a sidebar
    /// classification that flapped between launches. The fixed rule: a
    /// display-name match wins over a backend-id match, and each class
    /// consults the alias keys in sorted order.
    #[test]
    fn role_conflicts_resolve_deterministically() {
        let map = aliases(&[
            ("archive", "Mail"),
            ("drafts", "Mail"),
            ("sent", "Mail"),
            ("inbox", "INBOX"),
        ]);
        // Same NAME for three roles: the sorted-key winner is "archive".
        assert_eq!(
            role_of("Mail", "/root/maildir/Mail", &map),
            Some(MailboxRole::Archive)
        );
        // Same id but a DIFFERENT name: the id pass picks the sorted-key
        // winner among the roles carrying that id — decisive and stable.
        let map = aliases(&[("trash", "M-dump"), ("junk", "M-dump"), ("inbox", "INBOX")]);
        // "junk" sorts before "trash": the junk role wins the shared id.
        assert_eq!(role_of("Nobody", "M-dump", &map), Some(MailboxRole::Spam));
        // Reversed insertion order produces the same winner.
        let map = aliases(&[("junk", "M-dump"), ("trash", "M-dump"), ("inbox", "INBOX")]);
        assert_eq!(role_of("Nobody", "M-dump", &map), Some(MailboxRole::Spam));
        // Non-conflicting configs resolve exactly as before.
        let map = aliases(&[("inbox", "INBOX"), ("sent", "Sent")]);
        assert_eq!(role_of("INBOX", "id-a", &map), Some(MailboxRole::Inbox));
        assert_eq!(role_of("Sent", "id-b", &map), Some(MailboxRole::Sent));
    }

    #[test]
    fn imap_attributes_resolve_the_special_use_roles() {
        // Real wire spellings (captured live on a localized server,
        // issue m0wh): the JSON escape means the string carries one
        // leading backslash, mixed-case attributes included.
        let special: dto::ImapMailboxesDto = serde_json::from_str(
            r#"{"mailboxes":[
                {"name":"Inbox","delimiter":"/","attributes":["\\Marked","\\HasNoChildren"]},
                {"name":"Удаленные","delimiter":"/","attributes":["\\Marked","\\HasNoChildren","\\Trash"]},
                {"name":"Черновики","delimiter":"/","attributes":["\\Marked","\\HasNoChildren","\\Drafts"]},
                {"name":"Отправленные","delimiter":"/","attributes":["\\HasNoChildren","\\Sent"]},
                {"name":"Нежелательная почта","delimiter":"/","attributes":["\\HasNoChildren","\\Junk"]}
            ]}"#,
        )
        .expect("special listing parses");
        let names: Vec<String> = vec![
            "Inbox".into(),
            "Удаленные".into(),
            "Черновики".into(),
            "Отправленные".into(),
            "Нежелательная почта".into(),
        ];

        let tested = tested_mailboxes(names, special);

        assert_eq!(tested[0].role, None, "no attribute claims Inbox");
        assert_eq!(tested[1].role, Some(MailboxRole::Trash));
        assert_eq!(tested[2].role, Some(MailboxRole::Drafts));
        assert_eq!(tested[3].role, Some(MailboxRole::Sent));
        assert_eq!(tested[4].role, Some(MailboxRole::Spam));
    }

    #[test]
    fn special_use_rows_missing_from_the_shared_listing_are_dropped() {
        // An alias must point at an addressable mailbox, so an
        // attribute row the shared listing does not carry is skipped.
        let special: dto::ImapMailboxesDto = serde_json::from_str(
            r#"{"mailboxes":[
                {"name":"Одиночка","delimiter":"/","attributes":["\\Trash"]}
            ]}"#,
        )
        .expect("special listing parses");

        let tested = tested_mailboxes(vec!["INBOX".into()], special);

        assert_eq!(tested.len(), 1);
        assert_eq!(tested[0].name, "INBOX");
        assert_eq!(tested[0].role, None);
    }

    #[test]
    fn doubly_attributed_roles_claim_once() {
        let special: dto::ImapMailboxesDto = serde_json::from_str(
            r#"{"mailboxes":[
                {"name":"Trash A","delimiter":"/","attributes":["\\Trash"]},
                {"name":"Trash B","delimiter":"/","attributes":["\\Trash"]}
            ]}"#,
        )
        .expect("special listing parses");

        let tested = tested_mailboxes(vec!["Trash A".into(), "Trash B".into()], special);

        assert_eq!(tested[0].role, Some(MailboxRole::Trash));
        assert_eq!(tested[1].role, None, "one role per listing");
    }

    #[test]
    fn role_from_wellknown_name_without_aliases() {
        let empty = HashMap::new();
        assert_eq!(role_of("INBOX", "INBOX", &empty), Some(MailboxRole::Inbox));
        assert_eq!(role_of("Sent", "Sent", &empty), Some(MailboxRole::Sent));
        assert_eq!(
            role_of("drafts", "drafts", &empty),
            Some(MailboxRole::Drafts)
        );
        assert_eq!(role_of("Junk", "Junk", &empty), Some(MailboxRole::Spam));
        assert_eq!(role_of("Projects", "Projects", &empty), None);
    }

    #[test]
    fn alias_matches_by_name_independently_of_id() {
        let map = aliases(&[("inbox", "INBOX")]);
        assert_eq!(role_of("nope", "nope", &map), None);
        assert_eq!(
            role_of("INBOX", "different-id", &map),
            Some(MailboxRole::Inbox)
        );
    }

    #[test]
    fn imap_list_status_wrapper_parses() {
        // Himalaya 3 wraps every protocol listing in its tagged
        // completion: `{"status":"OK", ...}`. The wizard only needs the
        // mailbox rows and must ignore the wrapper.
        let dto: dto::ImapMailboxesDto = serde_json::from_str(
            r#"{"status":"OK","mailboxes":[
                {"name":"INBOX","delimiter":"/","attributes":["\\HasNoChildren"]},
                {"name":"Отправленные","delimiter":"/","attributes":["\\Sent"]}
            ]}"#,
        )
        .expect("status-wrapped listing parses");
        let tested = tested_mailboxes(vec!["INBOX".into(), "Отправленные".into()], dto);
        assert_eq!(tested[1].role, Some(MailboxRole::Sent));
    }

    #[test]
    fn map_fixture_mailbox_list() {
        let dto: dto::MailboxesDto = serde_json::from_str(
            r#"{"mailboxes":[
                {"id":"/root/Archive","name":"Archive","total":null,"unread":null},
                {"id":"INBOX","name":"INBOX"}
            ]}"#,
        )
        .expect("parses");
        let mailboxes = mailboxes(dto, &aliases(&[("inbox", "INBOX"), ("trash", "Archive")]));
        assert_eq!(mailboxes.len(), 2);
        assert_eq!(mailboxes[0].role, Some(MailboxRole::Trash));
        assert_eq!(mailboxes[0].total_count, None);
        assert_eq!(mailboxes[1].role, Some(MailboxRole::Inbox));
        assert_eq!(mailboxes[1].unread_count, None);
    }

    #[test]
    fn mailbox_list_orders_folders_before_labels() {
        // Real Gmail IMAP listing shape (probed on himalaya 2.1.0): user
        // labels interleave with system folders — `Notes` sits between
        // Inbox and the [Gmail] set — and `[Gmail]/Starred` carries no
        // role on accounts without a `junk` alias, yet must stay a folder
        // (Gmail reserves the `[Gmail]/` prefix for its own folders).
        let dto: dto::MailboxesDto = serde_json::from_str(
            r#"{"mailboxes":[
                {"id":"Inbox","name":"Inbox","total":11669,"unread":6},
                {"id":"Notes","name":"Notes"},
                {"id":"[Gmail]/Drafts","name":"[Gmail]/Drafts"},
                {"id":"[Gmail]/Starred","name":"[Gmail]/Starred"},
                {"id":"social","name":"social"}
            ]}"#,
        )
        .expect("parses");
        let mailboxes = mailboxes(dto, &aliases(&[("drafts", "[Gmail]/Drafts")]));
        let ids: Vec<&str> = mailboxes.iter().map(|m| m.id.0.as_str()).collect();
        assert_eq!(
            ids,
            [
                "Inbox",
                "[Gmail]/Drafts",
                "[Gmail]/Starred",
                "Notes",
                "social"
            ]
        );
        let labels = mailboxes.iter().position(Mailbox::is_label).unwrap();
        assert_eq!(labels, 3, "folders first, labels last");
    }

    /// Real `message read --json` captures from himalaya 3.0.0 over the
    /// maildir probe: the flattened envelope row plus the normalised view.
    const MESSAGE_READ_PLAIN: &str =
        include_str!("../../../fixtures/himalaya/message-read-plain.json");
    const MESSAGE_READ_MULTIPART: &str =
        include_str!("../../../fixtures/himalaya/message-read-multipart.json");

    fn locator() -> MessageLocator {
        MessageLocator {
            mailbox: MailboxId(String::from("INBOX")),
            id: MessageId(String::from("env-9")),
            message_id: None,
        }
    }

    fn read(json: &str) -> Message {
        let dto: dto::MessageReadDto = serde_json::from_str(json).expect("fixture parses");
        message(dto, locator())
    }

    #[test]
    fn maps_real_plain_message_fixture() {
        let message = read(MESSAGE_READ_PLAIN);
        assert_eq!(message.id.0, "env-9");
        assert_eq!(message.mailbox_id.0, "INBOX");
        assert_eq!(message.headers.subject, "Integration hello");
        assert_eq!(message.headers.from.len(), 1);
        assert_eq!(message.headers.from[0].display(), "Ada Lovelace");
        assert_eq!(message.headers.to.len(), 1);
        assert_eq!(message.headers.to[0].email, "probe@tmail.local");
        assert!(message.headers.cc.is_empty());
        assert!(message.headers.bcc.is_empty());
        let date = message.headers.date.expect("date parses");
        assert_eq!(date.to_rfc3339(), "2026-09-02T10:00:00+00:00");
        assert_eq!(
            message.headers.message_id.as_deref(),
            Some("integration-1@tmail.local")
        );
        assert_eq!(
            message.plain_body.as_deref(),
            Some("Hello from the integration suite.\n")
        );
        assert_eq!(message.html_body, None);
        assert!(message.attachments.is_empty());
    }

    #[test]
    fn maps_real_multipart_message_fixture() {
        let message = read(MESSAGE_READ_MULTIPART);
        assert_eq!(message.headers.subject, "HTML alternative");
        assert_eq!(message.headers.from[0].display(), "Carol");
        assert_eq!(message.headers.cc.len(), 1);
        assert_eq!(message.headers.cc[0].display(), "Dave");
        let date = message.headers.date.expect("date parses");
        assert_eq!(
            date.to_rfc3339(),
            "2026-09-03T00:26:02-07:00",
            "the header's own offset is preserved"
        );
        // Both decoded bodies arrive from Himalaya; the text body comes
        // from the alternative's plain part.
        assert_eq!(
            message.plain_body.as_deref(),
            Some("This message prefers HTML.\n"),
            "plain body comes from the view's text"
        );
        assert!(
            message
                .html_body
                .as_deref()
                .is_some_and(|html| html.contains("<b>prefers</b>")),
            "html body comes from the view's html"
        );
        assert_eq!(message.attachments.len(), 1);
        let pdf = &message.attachments[0];
        assert_eq!(pdf.name.as_deref(), Some("report.pdf"));
        assert_eq!(pdf.mime_type.as_deref(), Some("application/pdf"));
        assert_eq!(pdf.size, Some(9), "decoded size, not the base64 length");
        // The nested multipart tree puts the PDF at leaf position 5, the
        // id `attachment download` takes (captured from the real binary).
        assert_eq!(pdf.part_id, 5);
    }

    /// Acceptance (plan §19 Phase 7): the forward representation is
    /// fixture-tested. The real `message read --json` probe output flows
    /// through the production mapping, then the forward seed.
    #[test]
    fn forward_seed_from_real_plain_fixture_carries_a_clear_block() {
        let message = read(MESSAGE_READ_PLAIN);
        let seed = crate::domain::reply::seed_forward(&message);
        assert_eq!(seed.subject, "Fwd: Integration hello");
        assert_eq!(seed.in_reply_to, None, "forwards start a new thread");
        let body = seed.body;
        assert!(body.contains("---------- Forwarded message ---------"));
        assert!(body.contains("From: Ada Lovelace <ada@example.org>"));
        assert!(body.contains("Date: 2026-09-02 10:00"));
        assert!(body.contains("Subject: Integration hello"));
        assert!(body.contains("To: probe@tmail.local"));
        assert!(
            body.ends_with("\nHello from the integration suite.\n"),
            "original body follows the block:\n{body}"
        );
    }

    #[test]
    fn empty_view_maps_to_renderable_defaults() {
        let message = read("{}");
        assert_eq!(message.headers.subject, "");
        assert!(message.headers.from.is_empty());
        assert_eq!(message.headers.date, None);
        assert_eq!(message.headers.in_reply_to, None);
        assert_eq!(message.headers.references, None);
        assert_eq!(message.plain_body, None);
        assert_eq!(message.html_body, None);
        assert!(message.attachments.is_empty());
    }

    #[test]
    fn draft_bcc_header_maps_to_the_hidden_recipients() {
        // Draft copies stored in the Drafts mailbox keep their Bcc header
        // (`message add` writes it); reopening the draft needs it back.
        let message = read(
            r#"{"headers":{"subject":"Draft","bcc":[
                {"name":null,"email":"hidden@example.com"}
            ]},"text":"body"}"#,
        );
        assert_eq!(message.headers.bcc.len(), 1);
        assert_eq!(message.headers.bcc[0].display(), "hidden@example.com");
        assert_eq!(message.plain_body.as_deref(), Some("body"));
    }

    #[test]
    fn decoded_header_text_cannot_carry_crlf_injection() {
        // Ticket 9anh: a crafted encoded-word decodes to real CR/LF, and a
        // decoded subject feeds back into outgoing MIME. The mapping must
        // never hand on header-boundary bytes, and display names ride the
        // same defense.
        let message = read(
            r#"{"headers":{
                "subject":"Hi\r\nBcc: victim@evil.example",
                "from":[{"name":"Evil\r\nBcc: victim@evil.example","email":"a@evil.example"}],
                "messageId":"id@tmail.local\r\nBcc: victim@evil.example"
            }}"#,
        );
        assert_eq!(
            message.headers.subject, "Hi Bcc: victim@evil.example",
            "CR/LF became spaces, never a header boundary"
        );
        assert!(!message.headers.subject.contains(['\r', '\n']));
        assert_eq!(
            message.headers.from[0].display(),
            "Evil Bcc: victim@evil.example"
        );
        assert_eq!(
            message.headers.message_id.as_deref(),
            Some("id@tmail.local Bcc: victim@evil.example"),
            "the Message-ID is sanitized too: reply seeding writes it back"
        );
    }

    #[test]
    fn html_only_mail_keeps_its_markup_and_no_plain_body() {
        // Marketing mail ships HTML-only: `text` is null and the HTML body
        // is what the reader converts for display.
        let message = read(
            r#"{"headers":{"subject":"Your order has shipped"},
                "text":null,
                "html":"<html><body><p>Shipped</p></body></html>"}"#,
        );
        assert_eq!(message.plain_body, None);
        assert!(
            message
                .html_body
                .as_deref()
                .is_some_and(|html| html.contains("<p>Shipped</p>"))
        );
    }

    #[test]
    fn reply_thread_headers_map_to_bare_ids() {
        // The v3 wire already strips brackets; a value that still carries
        // them (or runs of whitespace) is normalized anyway, because bare
        // ids are the identity Tmail matches on (ADR 0001 finding 4).
        let message = read(
            r#"{"headers":{
                "messageId":"3180034027954358661@tmail.local",
                "inReplyTo":["<6053432595490343824@tmail.local>"],
                "references":["0@tmail.local","6053432595490343824@tmail.local"]
            }}"#,
        );
        assert_eq!(
            message.headers.in_reply_to.as_deref(),
            Some("6053432595490343824@tmail.local")
        );
        assert_eq!(
            message.headers.references.as_deref(),
            Some("0@tmail.local 6053432595490343824@tmail.local")
        );
    }

    #[test]
    fn attachment_metadata_maps_from_parts() {
        let message = read(
            r#"{"parts":[
                {"id":"1","role":"body","mime":"multipart/mixed","size":0},
                {"id":"2","role":"body","mime":"text/plain","size":4},
                {"id":"3","role":"inline","mime":"image/png","filename":null,"size":2},
                {"id":"4","role":"attachment","mime":"image/jpeg","filename":"photo 1.jpg","size":2},
                {"id":"5","role":"attachment","mime":"application/pdf","filename":"report.pdf","size":5}
            ]}"#,
        );
        assert_eq!(
            message.attachments.len(),
            2,
            "inline parts stay out, as with the old attachment list"
        );
        let jpg = &message.attachments[0];
        assert_eq!(jpg.name.as_deref(), Some("photo 1.jpg"));
        assert_eq!(jpg.mime_type.as_deref(), Some("image/jpeg"));
        assert_eq!(jpg.size, Some(2));
        assert_eq!(jpg.part_id, 4);
        let pdf = &message.attachments[1];
        assert_eq!(pdf.part_id, 5, "the wire id is used verbatim");
    }

    #[test]
    fn a_non_numeric_part_id_is_skipped_not_guessed() {
        let message = read(
            r#"{"parts":[
                {"id":"1","role":"attachment","mime":"application/pdf","size":1},
                {"id":"1.2","role":"attachment","mime":"application/pdf","size":1},
                {"id":"0","role":"attachment","mime":"application/pdf","size":1},
                {"id":"3","role":"attachment","mime":"application/pdf","size":-1}
            ]}"#,
        );
        assert_eq!(message.attachments.len(), 2);
        assert_eq!(message.attachments[0].part_id, 1);
        assert_eq!(
            message.attachments[1].size, None,
            "a negative size degrades to unknown, never wraps"
        );
    }

    #[test]
    fn unknown_keys_at_every_level_are_ignored() {
        let message = read(
            r#"{"id":"x","etag":null,"future":1,
                "headers":{"subject":"S","replyTo":[],"sender":[],"listId":null,"invalid":{}},
                "parts":[{"id":"1","role":"body","mime":"text/plain","contentId":null,
                          "charset":"utf-8","method":null,"future":true}],
                "text":"body"}"#,
        );
        assert_eq!(message.headers.subject, "S");
        assert_eq!(message.plain_body.as_deref(), Some("body"));
        assert_eq!(message.attachments.len(), 0, "a body part is no attachment");
    }
}
