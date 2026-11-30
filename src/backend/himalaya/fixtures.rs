//! Test-support fixture pipeline (`test-fixtures` feature, plan §13/§19
//! Phase 5.7): parses raw `.eml` bytes with `mail-parser` — the maintained
//! library Himalaya used before 3.0 — and builds the Himalaya 3
//! `message read --json` view the production mapper consumes.
//!
//! Compiled only with the `test-fixtures` feature so production builds
//! never link raw-MIME parsing: Himalaya owns MIME at runtime (ADR 0001).
//! The integration corpus in `tests/rich_render.rs` drives this from
//! `fixtures/mail/`.

use std::collections::HashSet;

use mail_parser::{Address, MimeHeaders, PartType};

use crate::backend::himalaya::{dto, map};
use crate::domain::{MailboxId, Message, MessageId, MessageLocator};

/// Parse raw RFC 5322 bytes into one domain message through the same
/// view the `himalaya message read --json` wire carries (ADR 0001
/// finding 10).
pub fn parse_raw_message(raw: &[u8], mailbox: &str, id: &str) -> Message {
    let parsed = mail_parser::MessageParser::default()
        .parse(raw)
        .expect("fixture must be parseable MIME");
    map::message(
        view(&parsed),
        MessageLocator {
            mailbox: MailboxId(String::from(mailbox)),
            id: MessageId(String::from(id)),
            message_id: None,
        },
    )
}

/// Build the Himalaya 3 read view from a parsed message.
fn view(parsed: &mail_parser::Message<'_>) -> dto::MessageReadDto {
    let texts: Vec<String> = parsed
        .text_body
        .iter()
        .filter_map(|index| parsed.parts.get(*index as usize))
        .filter_map(|part| match &part.body {
            PartType::Text(text) => Some(text.to_string()),
            _ => None,
        })
        .collect();
    let html = parsed
        .html_body
        .iter()
        .filter_map(|index| parsed.parts.get(*index as usize))
        .find_map(|part| match &part.body {
            PartType::Html(html) => Some(html.to_string()),
            _ => None,
        });
    let attachments: HashSet<usize> = parsed
        .attachments
        .iter()
        .map(|index| *index as usize)
        .collect();

    // Leaf parts only, numbered by their position in the whole tree
    // (containers included): the numbering `attachment list` and
    // `attachment download` use.
    let parts = parsed
        .parts
        .iter()
        .enumerate()
        .filter_map(|(index, part)| {
            let body = &part.body;
            if matches!(body, PartType::Multipart(_)) {
                return None;
            }
            // Inline first: mail-parser lists inline CID parts in
            // `attachments`, while Himalaya 3 gives them `role: inline`
            // and the reader keeps them out of the attachment chips.
            let inline = matches!(body, PartType::InlineBinary(_))
                || part.content_id().is_some()
                || part
                    .content_disposition()
                    .is_some_and(|disposition| disposition.c_type.eq_ignore_ascii_case("inline"));
            let role = if inline {
                "inline"
            } else if attachments.contains(&index) {
                "attachment"
            } else {
                "body"
            };
            let mime = part.content_type().map(|content_type| {
                match content_type
                    .c_subtype
                    .as_deref()
                    .filter(|sub| !sub.is_empty())
                {
                    Some(subtype) => format!("{}/{}", content_type.c_type, subtype),
                    None => content_type.c_type.to_string(),
                }
            });
            let size = match body {
                PartType::Text(text) => text.len() as u64,
                PartType::Html(html) => html.len() as u64,
                PartType::Binary(bytes) | PartType::InlineBinary(bytes) => bytes.len() as u64,
                PartType::Message(message) => message.raw_message.len() as u64,
                PartType::Multipart(_) => 0,
            };
            Some(dto::MessagePartDto {
                id: (index + 1).to_string(),
                role: role.to_string(),
                mime,
                filename: part.attachment_name().map(str::to_owned),
                size: i64::try_from(size).ok(),
            })
        })
        .collect();

    dto::MessageReadDto {
        headers: dto::MessageHeadersDto {
            from: addresses(parsed.from()),
            to: addresses(parsed.to()),
            cc: addresses(parsed.cc()),
            bcc: addresses(parsed.bcc()),
            subject: parsed.subject().map(str::to_owned),
            date: parsed.date().and_then(rfc3339),
            message_id: parsed.message_id().map(strip_brackets),
            in_reply_to: ids(parsed.in_reply_to()),
            references: ids(parsed.references()),
        },
        text: (!texts.is_empty()).then(|| texts.join("\n\n")),
        html,
        parts,
    }
}

/// Flatten a mail-parser address header into the view's `{name, email}`
/// rows, dropping entries without an address (the same choice Himalaya
/// makes).
fn addresses(address: Option<&Address<'_>>) -> Vec<dto::AddressDto> {
    let rows = match address {
        Some(Address::List(list)) => list.iter().collect(),
        Some(Address::Group(groups)) => groups.iter().flat_map(|group| &group.addresses).collect(),
        None => Vec::new(),
    };
    rows.into_iter()
        .filter_map(|addr| {
            let email = addr.address.as_deref()?.to_owned();
            Some(dto::AddressDto {
                name: addr.name.as_deref().map(str::to_owned),
                email,
            })
        })
        .collect()
}

/// One `Message-ID`-shaped value without its surrounding angle brackets.
fn strip_brackets(raw: &str) -> String {
    raw.trim()
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(raw)
        .trim()
        .to_owned()
}

/// The ids of an `In-Reply-To`/`References` value, in order, bare.
fn ids(value: &mail_parser::HeaderValue<'_>) -> Vec<String> {
    let texts: Vec<&str> = match value {
        mail_parser::HeaderValue::Text(text) => vec![text.as_ref()],
        mail_parser::HeaderValue::TextList(list) => list.iter().map(AsRef::as_ref).collect(),
        _ => Vec::new(),
    };
    texts
        .into_iter()
        .flat_map(str::split_whitespace)
        .map(strip_brackets)
        .filter(|id| !id.is_empty())
        .collect()
}

/// A mail-parser date as the RFC 3339 string the view carries (`Z` for
/// UTC), `None` for an unrepresentable wall clock.
fn rfc3339(date: &mail_parser::DateTime) -> Option<String> {
    use chrono::{FixedOffset, SecondsFormat, TimeZone};

    let minutes = i32::from(date.tz_hour) * 60 + i32::from(date.tz_minute);
    let seconds = if date.tz_before_gmt {
        -minutes * 60
    } else {
        minutes * 60
    };
    let offset = FixedOffset::east_opt(seconds)?;
    offset
        .with_ymd_and_hms(
            i32::from(date.year),
            u32::from(date.month),
            u32::from(date.day),
            u32::from(date.hour),
            u32::from(date.minute),
            u32::from(date.second),
        )
        .single()
        .map(|date| date.to_rfc3339_opts(SecondsFormat::Secs, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INLINE: &[u8] = b"From: Ada <ada@example.org>\n\
        To: probe@tmail.local\n\
        Subject: Inline image\n\
        MIME-Version: 1.0\n\
        Content-Type: multipart/related; boundary=\"b\"\n\
        \n\
        --b\n\
        Content-Type: text/html; charset=utf-8\n\
        \n\
        <p><img src=\"cid:img1\"></p>\n\
        --b\n\
        Content-Type: image/png\n\
        Content-ID: <img1>\n\
        Content-Disposition: inline\n\
        Content-Transfer-Encoding: base64\n\
        \n\
        aGVsbG8=\n\
        --b--\n";

    /// A CID image is `role: inline` on the v3 wire and must not become an
    /// attachment chip, even though mail-parser lists it among attachments.
    #[test]
    fn a_cid_image_is_inline_not_an_attachment() {
        let message = parse_raw_message(INLINE, "INBOX", "inline-1");
        assert!(message.attachments.is_empty(), "inline images are no chips");
        assert!(
            message
                .html_body
                .as_deref()
                .is_some_and(|html| html.contains("cid:img1"))
        );
    }
}
