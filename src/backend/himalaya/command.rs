//! Himalaya argv construction (ADR 0001 findings table).
//!
//! Global flags come first (`-c <config>`, `-a <account>`), then the
//! subcommand. All operations pass the mailbox explicitly with `-m` (ADR
//! 0001 finding 7) and request JSON with `--json`. Pagination is 1-based on
//! the wire: `p = offset/limit + 1`, `s = limit` (ADR 0001 finding 8).

use std::path::{Path, PathBuf};

/// Pushes every element onto `argv` as one `String`. Mixed literals and
/// computed values (`&str`, `&String`, numbers) become argv entries without
/// the ten copies of `extend([...].into_iter().map(String::from))`.
macro_rules! args {
    ($argv:expr, $($arg:expr),+ $(,)?) => {
        $($argv.push($arg.to_string());)+
    };
}

/// `mailbox list --json` with the per-mailbox counters when `counts` is
/// set (`--counts` populates total and unread; maildir does not implement
/// counts yet, in which case the fields stay `None` and the sidebar
/// degrades gracefully). The wizard credential test omits it.
pub(crate) fn mailbox_list_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    counts: bool,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "mailbox", "list", "--json");
    if counts {
        args!(argv, "--counts");
    }
    argv
}

/// `imap list -A --json` (ADR 0003 §3.4, wizard credential test): the
/// IMAP-specific listing whose rows carry every name attribute the
/// server reported — the RFC 6154 SPECIAL-USE attributes the shared
/// `mailbox list` output intentionally omits. `--all` reads LIST rather
/// than LSUB so unsubscribed special folders (a fresh Drafts the user
/// never subscribed to is common) still resolve their roles.
pub(crate) fn imap_list_argv(configs: &[PathBuf], account: Option<&str>) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "imap", "list", "--all", "--json");
    argv
}

/// `imap create <mailbox>` (issue txps): provisions a missing special
/// folder so the alias table can point at a mailbox that exists.
/// Success is the exit status; the output is human text.
pub(crate) fn imap_create_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox: &str,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "imap", "create", mailbox);
    argv
}

/// Shared shape of `envelope {list,search} -m <mailbox> -p <page>
/// -s <size> --json`: the two calls differ only in the subcommand word and
/// (for search) the trailing query.
fn envelope_page_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    subcommand: &str,
    mailbox_id: &str,
    page_number: usize,
    page_size: usize,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(
        argv,
        "envelope",
        subcommand,
        "-m",
        mailbox_id,
        "-p",
        page_number,
        "-s",
        page_size,
        "--json"
    );
    argv
}

/// `envelope list -m <mailbox> -p <page> -s <size> --json`
pub(crate) fn envelope_list_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox_id: &str,
    page_number: usize,
    page_size: usize,
) -> Vec<String> {
    envelope_page_argv(configs, account, "list", mailbox_id, page_number, page_size)
}

/// A normalized search: the v3 (pimdir SEARCH §8) query text, plus the
/// order the legacy `order by ...` clause translates to (v3 takes it as a
/// flag, not as query text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchQuery {
    /// The query to send; empty means "match everything" (v3 treats an
    /// empty positional as no query).
    pub text: String,
    /// `--sort` value, `None` to keep the backend's own order.
    pub sort: Option<&'static str>,
}

/// The legacy (Himalaya 2.x) search keywords Tmail still translates, so a
/// hand-written filter keeps working after the v3 grammar change.
const LEGACY_KEYWORDS: [&str; 16] = [
    "from",
    "to",
    "cc",
    "bcc",
    "address",
    "subject",
    "body",
    "flag",
    "not",
    "date",
    "after",
    "before",
    "attachment",
    "message-id",
    "message_id",
    "order",
];

/// Gmail-style search (plan §16, user feedback): a query with no predicate
/// is full text — the user types `plati` and Tmail matches sender,
/// subject, or body. Himalaya 3's bare word already searches the whole
/// message, but the explicit any-field chain keeps the old, predictable
/// field set. Queries in the v3 grammar (`field:value`, quoted phrases,
/// `-term`) pass through unchanged; legacy v2 filters are translated (see
/// [`translate_legacy`]). An empty query stays empty (it matches
/// everything).
pub(crate) fn normalize_search_query(query: &str) -> SearchQuery {
    let query = query.trim();
    if query.is_empty() {
        return SearchQuery {
            text: String::new(),
            sort: None,
        };
    }

    let mut tokens = tokenize(query);
    let (had_order, sort) = take_order_by(&mut tokens);
    // With a trailing order-by lifted out, the remaining words come from
    // the tokens; otherwise the input is kept byte for byte for a v3
    // query (spacing, parentheses and all).
    let source = if had_order {
        tokens.join(" ")
    } else {
        query.to_owned()
    };
    let text = if source.trim().is_empty() {
        String::new()
    } else if has_v3_field(&source) {
        source
    } else if looks_like_legacy_dsl(&tokens) {
        translate_legacy(&tokens)
    } else {
        any_field_chain(&source)
    };
    SearchQuery { text, sort }
}

/// Split a query into tokens, keeping quoted phrases whole (escapes
/// preserved) and parentheses separate so the legacy translator can see
/// grouping.
fn tokenize(query: &str) -> Vec<String> {
    fn flush(tokens: &mut Vec<String>, current: &mut String) {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
        }
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for token in query.chars() {
        if escaped {
            current.push(token);
            escaped = false;
            continue;
        }
        match token {
            '\\' if quoted => {
                current.push(token);
                escaped = true;
            }
            '"' => {
                current.push(token);
                quoted = !quoted;
            }
            '(' | ')' if !quoted => {
                flush(&mut tokens, &mut current);
                tokens.push(token.to_string());
            }
            c if c.is_whitespace() && !quoted => flush(&mut tokens, &mut current),
            c => current.push(c),
        }
    }
    flush(&mut tokens, &mut current);
    tokens
}

/// The v3 grammar's field names. A token carrying one of these before a
/// colon is a hand-written v3 filter and passes through; any other colon
/// (`Re: invoice`, a URL) is ordinary search text, because treating every
/// colon as grammar would break the Gmail-style plain-word search.
const V3_FIELDS: [&str; 12] = [
    "from", "to", "cc", "bcc", "with", "subject", "body", "is", "tag", "has", "mid", "date",
];

/// Whether a known v3 `field:value` term appears outside quotes.
fn has_v3_field(query: &str) -> bool {
    tokenize(query).iter().any(|token| {
        token.split_once(':').is_some_and(|(field, _)| {
            let field = field.trim_start_matches('-');
            V3_FIELDS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(field))
        })
    })
}

/// Whether a legacy predicate appears ahead of a value. A keyword in final
/// position is just a word being searched (`hello from`), so it stays a
/// full-text query. Matched case-insensitively (issue 5ab7) so `From bob`
/// still reads as the filter the user intended.
fn looks_like_legacy_dsl(tokens: &[String]) -> bool {
    tokens.iter().enumerate().any(|(index, token)| {
        is_legacy_keyword(token)
            && (index + 1 < tokens.len() || token.eq_ignore_ascii_case("attachment"))
    })
}

fn is_legacy_keyword(token: &str) -> bool {
    LEGACY_KEYWORDS
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(token))
}

/// Lift a trailing `order by <field> [asc|desc]` out of the tokens and
/// translate it to the v3 `--sort` vocabulary. `order by to` and a
/// descending subject/sender have no v3 equivalent: the clause is dropped
/// (the backend's order applies), as the migration guide states.
fn take_order_by(tokens: &mut Vec<String>) -> (bool, Option<&'static str>) {
    let Some(position) = tokens
        .iter()
        .position(|token| token.eq_ignore_ascii_case("order"))
    else {
        return (false, None);
    };
    if !tokens
        .get(position + 1)
        .is_some_and(|token| token.eq_ignore_ascii_case("by"))
    {
        return (false, None);
    }
    let tail: Vec<String> = tokens[position + 2..]
        .iter()
        .map(|token| token.to_ascii_lowercase())
        .collect();
    let sort = match tail.as_slice() {
        [field] if field == "date" => Some("oldest-first"),
        [field] if field == "subject" => Some("title"),
        [field] if field == "from" => Some("sender"),
        [field, direction] if field == "date" => match direction.as_str() {
            "desc" => Some("newest-first"),
            "asc" => Some("oldest-first"),
            _ => None,
        },
        _ => None,
    };
    tokens.truncate(position);
    (true, sort)
}

/// Translate the v2 predicates to the pimdir grammar. Connectors keep
/// their meaning (`and` becomes the implicit conjunction), grouping
/// parentheses survive, and a keyword with no value stays a searched
/// word.
fn translate_legacy(tokens: &[String]) -> String {
    fn value_at(tokens: &[String], index: usize) -> Option<String> {
        tokens
            .get(index)
            .filter(|token| !is_legacy_keyword(token) && !matches!(token.as_str(), "(" | ")"))
            .cloned()
    }

    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "and" => index += 1,
            "or" => {
                out.push(String::from("or"));
                index += 1;
            }
            "(" | ")" => {
                out.push(token.to_owned());
                index += 1;
            }
            "not" => {
                let next = tokens
                    .get(index + 1)
                    .map(|token| token.to_ascii_lowercase());
                match next.as_deref() {
                    Some("flag") => {
                        match tokens.get(index + 2).and_then(|flag| flag_term(flag, true)) {
                            Some(term) => {
                                out.push(term);
                                index += 3;
                            }
                            None => {
                                out.push(String::from("not"));
                                index += 1;
                            }
                        }
                    }
                    Some(field) if is_field(field) => match value_at(tokens, index + 2) {
                        Some(value) => {
                            out.push(format!("not {field}:{value}"));
                            index += 3;
                        }
                        None => {
                            out.push(String::from("not"));
                            index += 1;
                        }
                    },
                    _ => {
                        out.push(String::from("not"));
                        index += 1;
                    }
                }
            }
            "flag" => match tokens
                .get(index + 1)
                .and_then(|flag| flag_term(flag, false))
            {
                Some(term) => {
                    out.push(term);
                    index += 2;
                }
                None => {
                    out.push(String::from("flag"));
                    index += 1;
                }
            },
            "from" | "to" | "cc" | "bcc" | "subject" | "body" => {
                match value_at(tokens, index + 1) {
                    Some(value) => {
                        out.push(format!("{lower}:{value}"));
                        index += 2;
                    }
                    None => {
                        out.push(lower);
                        index += 1;
                    }
                }
            }
            "address" => match value_at(tokens, index + 1) {
                Some(value) => {
                    out.push(format!("with:{value}"));
                    index += 2;
                }
                None => {
                    out.push(String::from("address"));
                    index += 1;
                }
            },
            "attachment" => {
                out.push(String::from("has:attachment"));
                index += 1;
            }
            "message-id" | "message_id" => match value_at(tokens, index + 1) {
                Some(value) => {
                    out.push(format!("mid:{value}"));
                    index += 2;
                }
                None => {
                    out.push(lower);
                    index += 1;
                }
            },
            "date" => match value_at(tokens, index + 1) {
                Some(value) => {
                    out.push(format!("date:{value}"));
                    index += 2;
                }
                None => {
                    out.push(String::from("date"));
                    index += 1;
                }
            },
            "after" => match relative_instant(&tokens[index + 1..]) {
                Some((instant, used)) => {
                    // The v2 `after` was strict; the v3 relative instant
                    // reads as "within the last N", the closest form.
                    out.push(format!("date:{instant}"));
                    index += 1 + used;
                }
                None => match value_at(tokens, index + 1) {
                    Some(value) => {
                        // `after` was strict: start at the next day.
                        out.push(format!(
                            "date:{}..",
                            shifted_date(&value, 1).unwrap_or(value)
                        ));
                        index += 2;
                    }
                    None => {
                        out.push(String::from("after"));
                        index += 1;
                    }
                },
            },
            "before" => match relative_instant(&tokens[index + 1..]) {
                Some((instant, used)) => {
                    // Strictly before an instant has no closed range form;
                    // its complement is the closest exact expression.
                    out.push(format!("not date:{instant}"));
                    index += 1 + used;
                }
                None => match value_at(tokens, index + 1) {
                    Some(value) => {
                        // `before` was strict: end at the previous day.
                        out.push(format!(
                            "date:..{}",
                            shifted_date(&value, -1).unwrap_or(value)
                        ));
                        index += 2;
                    }
                    None => {
                        out.push(String::from("before"));
                        index += 1;
                    }
                },
            },
            _ => {
                out.push(token.to_owned());
                index += 1;
            }
        }
    }
    out.join(" ")
}

fn is_field(token: &str) -> bool {
    matches!(
        token,
        "from" | "to" | "cc" | "bcc" | "subject" | "body" | "date"
    )
}

/// The v3 form of a `flag` predicate: `seen` becomes `is:read`, the IANA
/// flags keep their name, and a custom keyword becomes `tag:<keyword>`.
fn flag_term(flag: &str, negated: bool) -> Option<String> {
    let flag = flag.trim().to_ascii_lowercase();
    let term = match flag.as_str() {
        "seen" if negated => String::from("is:unread"),
        "seen" => String::from("is:read"),
        "flagged" | "answered" | "draft" if negated => format!("not is:{flag}"),
        "flagged" | "answered" | "draft" => format!("is:{flag}"),
        "" => return None,
        other if negated => format!("not tag:{other}"),
        other => format!("tag:{other}"),
    };
    Some(term)
}

/// Translate `<N> <unit> ago` into a v3 relative instant (`date:2d`), also
/// returning how many tokens it consumed.
fn relative_instant(tokens: &[String]) -> Option<(String, usize)> {
    let number = tokens.first()?.parse::<u32>().ok()?;
    let unit = tokens.get(1)?.to_ascii_lowercase();
    if !tokens
        .get(2)
        .is_some_and(|ago| ago.eq_ignore_ascii_case("ago"))
    {
        return None;
    }
    let suffix = match unit.as_str() {
        "minute" | "minutes" | "min" => "min",
        "hour" | "hours" | "h" => "h",
        "day" | "days" => "d",
        "week" | "weeks" => "w",
        "month" | "months" => "mo",
        "year" | "years" | "y" => "y",
        _ => return None,
    };
    Some((format!("{number}{suffix}"), 3))
}

/// Shift a `YYYY-MM-DD` date by whole days, `None` for any other value
/// (a month, an instant, a relative amount): the caller then keeps the
/// value as written.
fn shifted_date(value: &str, days: i64) -> Option<String> {
    let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    date.checked_add_signed(chrono::Duration::days(days))
        .map(|date| date.format("%Y-%m-%d").to_string())
}

/// The Gmail-style full-text query: the whole input as one quoted value
/// matched against every field Tmail has always covered.
fn any_field_chain(query: &str) -> String {
    let quoted = format!("\"{}\"", query.replace('"', "\\\""));
    format!("from:{quoted} or subject:{quoted} or body:{quoted}")
}

/// `envelope search -m <mailbox> -p <page> -s <size> [--sort <order>]
/// --json -- <query>` (Phase 9). The query is the single final argv entry
/// after `--` (never through a shell), so a leading `-` stays a query word
/// instead of a clap option. An empty query is valid backend behavior and
/// matches everything. Bare text is normalized into an any-field match —
/// see [`normalize_search_query`].
pub(crate) fn envelope_search_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox_id: &str,
    query: &SearchQuery,
    page_number: usize,
    page_size: usize,
) -> Vec<String> {
    let mut argv = envelope_page_argv(
        configs,
        account,
        "search",
        mailbox_id,
        page_number,
        page_size,
    );
    if let Some(sort) = query.sort {
        argv.push(String::from("--sort"));
        argv.push(String::from(sort));
    }
    argv.push(String::from("--"));
    argv.push(query.text.clone());
    argv
}

/// `message read -m <mailbox> <id> --json` (ADR 0001 finding 10).
pub(crate) fn message_read_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox_id: &str,
    id: &str,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "message", "read", "-m", mailbox_id, id, "--json");
    argv
}

/// `flag {add,remove} -m <mailbox> --flag <flag> <id>... --json`. Without
/// `--json` the flag commands print human text; with it they emit
/// `{"flags":[…]}` (ADR 0001 finding 6, corrected in the Phase 4 probe:
/// plain text on stdout otherwise). Output shape is validated, not
/// interpreted — success is the exit status. The ids travel as one argv
/// run: himalaya applies them in a single IMAP session, so a bulk flag
/// change never fans out into one login per message (ticket aavy).
pub(crate) fn flag_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    add: bool,
    mailbox_id: &str,
    flag: &str,
    ids: &[&str],
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(
        argv,
        "flag",
        if add { "add" } else { "remove" },
        "-m",
        mailbox_id,
        "--flag",
        flag
    );
    argv.extend(ids.iter().map(|id| String::from(*id)));
    argv.push(String::from("--json"));
    argv
}

/// `message move --from <source> --to <target> <ids>... --json` (one
/// invocation for the whole batch, ticket j9bq). `--to` accepts the
/// resolved target mailbox name/id; archive resolution happens in the
/// adapter (ADR 0001: semantic operations map inside the backend).
pub(crate) fn message_move_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    source: &str,
    target: &str,
    ids: &[&str],
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "message", "move", "--from", source, "--to", target);
    argv.extend(ids.iter().map(|id| String::from(*id)));
    argv.push(String::from("--json"));
    argv
}

/// `message delete -m <mailbox> <ids>... --json`, trash-first (ADR 0001
/// finding 5); one invocation for the whole batch (ticket j9bq). Without
/// `--json` the output is human text.
pub(crate) fn message_delete_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox_id: &str,
    ids: &[&str],
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "message", "delete", "-m", mailbox_id);
    argv.extend(ids.iter().map(|id| String::from(*id)));
    argv.push(String::from("--json"));
    argv
}

/// `message add -m <mailbox> --flag draft --json` with the raw RFC 5322
/// message piped on stdin (ADR 0002 findings: create returns
/// `{"id":"…","sent":false}`; there is no in-place update, replacement is
/// add-then-delete).
pub(crate) fn message_add_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox_id: &str,
    flag: &str,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(
        argv, "message", "add", "-m", mailbox_id, "--flag", flag, "--json"
    );
    argv
}

/// `message add -m <mailbox> --json` with a delivered message piped on
/// stdin (review.md finding 1): the Bcc route delivers through
/// `smtp send`, which has no save-copy support, so Tmail stores the Sent
/// copy itself by appending the same bytes after a definite success.
/// No flag: a sent copy is not a draft.
pub(crate) fn message_add_copy_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox_id: &str,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "message", "add", "-m", mailbox_id, "--json");
    argv
}

/// `message send --json` with the raw RFC 5322 message piped on stdin
/// (ADR 0001 findings table; fixtures/himalaya/send-outcomes.md: success
/// prints the `{id, saved, sent, queued, errors}` receipt, failures are
/// JSON error objects with exit 1/2/3 — including errors that may mean the
/// message was already delivered, which Tmail classifies in the adapter).
///
/// Envelope-wise this command derives everything from the message
/// headers, so it is only safe for messages without Bcc (ticket kws6):
/// the envelope then needs no blind recipient, and the transmitted bytes
/// carry none.
pub(crate) fn message_send_argv(configs: &[PathBuf], account: Option<&str>) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "message", "send", "--json");
    argv
}

/// `smtp send` with an explicit RFC 5321 envelope (ticket kws6): the
/// reverse path and every forward path are argv, and the raw message
/// piped on stdin becomes the DATA payload byte-for-byte (Himalaya 3 pins
/// Keep-Bcc on this command, but the payload carries no `Bcc` header in
/// the first place). Used for sends that carry Bcc recipients: all
/// To/Cc/Bcc recipients receive the mail through the envelope, so blind
/// recipients get nothing to read. Recipients are one `--rcpt-to` each in
/// To/Cc/Bcc order. Success prints `{mailFrom, rcptTo}`; a refusal prints
/// `{"refusals":[...]}` with exit 3.
pub(crate) fn smtp_send_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mail_from: &str,
    recipients: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(argv, "smtp", "send", "-f", mail_from);
    // The send gate refuses empty recipient lists before any process
    // exists, and this call is only reachable with Bcc recipients
    // present, so the `-t` list is never empty on a real invocation.
    for recipient in recipients {
        args!(argv, "-t", recipient.as_ref());
    }
    args!(argv, "--json");
    argv
}

/// `attachment download -m <mailbox> -d <dir> <message-id> <part-id>
/// --json` (Phase 8.4, ADR 0001). The destination directory is passed as
/// one argv entry — paths with spaces never see a shell — and Tmail points
/// it at a private tempdir so collision handling stays in Tmail's hands.
pub(crate) fn attachment_download_argv(
    configs: &[PathBuf],
    account: Option<&str>,
    mailbox_id: &str,
    message_id: &str,
    part_id: usize,
    dir: &Path,
) -> Vec<String> {
    let mut argv = global_flags(configs, account);
    args!(
        argv,
        "attachment",
        "download",
        "-m",
        mailbox_id,
        "-d",
        dir.display(),
        message_id,
        part_id,
        "--json"
    );
    argv
}

fn global_flags(configs: &[PathBuf], account: Option<&str>) -> Vec<String> {
    let mut argv = Vec::new();
    for config in configs {
        argv.push(String::from("-c"));
        argv.push(config.display().to_string());
    }
    if let Some(account) = account {
        argv.push(String::from("-a"));
        argv.push(account.to_owned());
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn mailbox_list_with_config_and_account() {
        let argv = mailbox_list_argv(&[PathBuf::from("/tmp/cfg.toml")], Some("probe"), true);
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "mailbox",
                "list",
                "--json",
                "--counts"
            ]
        );
    }

    #[test]
    fn imap_list_argv_is_exact() {
        let argv = imap_list_argv(&[PathBuf::from("/tmp/cfg.toml")], Some("probe"));
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "imap",
                "list",
                "--all",
                "--json"
            ]
        );
    }

    #[test]
    fn imap_create_argv_is_exact() {
        let argv = imap_create_argv(&[PathBuf::from("/tmp/cfg.toml")], Some("probe"), "Trash");
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "imap",
                "create",
                "Trash"
            ]
        );
    }

    #[test]
    fn envelope_list_maps_offset_and_limit_to_1based_page() {
        let argv = envelope_list_argv(
            &[PathBuf::from("/tmp/cfg.toml")],
            Some("probe"),
            "INBOX",
            3,
            20,
        );
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "envelope",
                "list",
                "-m",
                "INBOX",
                "-p",
                "3",
                "-s",
                "20",
                "--json",
            ]
        );
    }

    #[test]
    fn every_config_layer_is_forwarded_in_order() {
        // Himalaya 3 deep-merges repeated `-c` flags, lowest precedence
        // first.
        let argv = mailbox_list_argv(
            &[
                PathBuf::from("/cfg/base.toml"),
                PathBuf::from("/cfg/overlay.toml"),
            ],
            Some("probe"),
            false,
        );
        assert_eq!(
            argv,
            vec![
                "-c",
                "/cfg/base.toml",
                "-c",
                "/cfg/overlay.toml",
                "-a",
                "probe",
                "mailbox",
                "list",
                "--json",
            ]
        );
    }

    #[test]
    fn flags_omitted_when_unset() {
        let argv = mailbox_list_argv(&[], None, true);
        assert_eq!(argv, vec!["mailbox", "list", "--json", "--counts"]);
        let argv = envelope_list_argv(&[], None, "My Folder", 1, 20);
        assert_eq!(argv[0], "envelope");
        assert_eq!(argv[3], "My Folder");
    }

    #[test]
    fn config_paths_with_spaces_stay_single_argv_entries() {
        let path = PathBuf::from("/tmp/some dir/my config.toml");
        let mailbox_list_argv = mailbox_list_argv(std::slice::from_ref(&path), None, true);
        assert_eq!(mailbox_list_argv[1], "/tmp/some dir/my config.toml");
    }

    #[test]
    fn nonascii_queries_travel_unchanged_through_normalization() {
        // Ticket fjhg: cyrillic (and any non-ASCII) text must reach
        // himalaya byte-for-byte. The any-field chain wraps the term three
        // times, and a translated legacy filter keeps the value as typed.
        let normalized = normalize_search_query("Аэрофлот").text;
        assert!(normalized.contains("Аэрофлот"), "{normalized}");
        assert_eq!(normalized.matches("Аэрофлот").count(), 3);
        assert_eq!(
            normalize_search_query("subject Аэрофлот").text,
            "subject:Аэрофлот"
        );
    }

    #[test]
    fn envelope_search_argv_is_exact_and_query_comes_last() {
        // All flags precede the query, and `--` keeps a leading hyphen a
        // query word instead of a clap option.
        let argv = envelope_search_argv(
            &[PathBuf::from("/tmp/cfg.toml")],
            Some("gmail"),
            "Inbox",
            &normalize_search_query("from example and subject quote"),
            2,
            20,
        );
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "gmail",
                "envelope",
                "search",
                "-m",
                "Inbox",
                "-p",
                "2",
                "-s",
                "20",
                "--json",
                "--",
                "from:example subject:quote",
            ]
        );
        // Special characters travel as one argv entry, never a shell line.
        let argv = envelope_search_argv(
            &[],
            None,
            "Inbox",
            &normalize_search_query("subject \"quoted (x)\""),
            1,
            20,
        );
        assert_eq!(
            argv.last().map(String::as_str),
            Some("subject:\"quoted (x)\"")
        );
        // Bare text becomes the any-field OR chain (Gmail-style search).
        let argv =
            envelope_search_argv(&[], None, "Inbox", &normalize_search_query("plati"), 1, 20);
        assert_eq!(
            argv.last().map(String::as_str),
            Some("from:\"plati\" or subject:\"plati\" or body:\"plati\"")
        );
        // A v3 query starting with `-` is safe behind `--`.
        let argv = envelope_search_argv(
            &[],
            None,
            "Inbox",
            &normalize_search_query("-from:carol"),
            1,
            20,
        );
        assert_eq!(argv[argv.len() - 2], "--");
        assert_eq!(argv.last().map(String::as_str), Some("-from:carol"));
    }

    #[test]
    fn bare_text_becomes_an_any_field_or_chain() {
        let text = |query| normalize_search_query(query).text;
        assert_eq!(
            text("plati"),
            "from:\"plati\" or subject:\"plati\" or body:\"plati\""
        );
        // Multi-word input stays one quoted value (a phrase).
        assert_eq!(
            text("hello world"),
            "from:\"hello world\" or subject:\"hello world\" or body:\"hello world\""
        );
        // A colon in plain text is not grammar: "Re:" and URLs stay text.
        assert_eq!(
            text("Re: invoice"),
            "from:\"Re: invoice\" or subject:\"Re: invoice\" or body:\"Re: invoice\""
        );
        assert_eq!(
            text("https://example.org/x"),
            "from:\"https://example.org/x\" or subject:\"https://example.org/x\" or body:\"https://example.org/x\""
        );
        // Whitespace is trimmed; an empty query stays empty (it matches
        // everything — wrapping it would match nothing).
        assert_eq!(text("  plati  "), text("plati"));
        assert_eq!(text(""), "");
        assert_eq!(text("   "), "");
    }

    #[test]
    fn legacy_dsl_translates_to_the_v3_grammar() {
        let text = |query| normalize_search_query(query).text;
        for (legacy, v3) in [
            ("from bob", "from:bob"),
            ("to bob", "to:bob"),
            ("cc carol", "cc:carol"),
            ("bcc dave", "bcc:dave"),
            ("address eve", "with:eve"),
            ("subject \"weekly report\"", "subject:\"weekly report\""),
            ("body invoice", "body:invoice"),
            ("flag seen", "is:read"),
            ("not flag seen", "is:unread"),
            ("flag flagged", "is:flagged"),
            ("flag answered", "is:answered"),
            ("flag draft", "is:draft"),
            ("not flag flagged", "not is:flagged"),
            ("flag custom", "tag:custom"),
            ("not flag custom", "not tag:custom"),
            ("attachment", "has:attachment"),
            ("message-id <a@b>", "mid:<a@b>"),
            ("date 2026-11-14", "date:2026-11-14"),
            ("after 2026-11-14", "date:2026-11-15.."),
            ("before 2026-11-14", "date:..2026-11-13"),
            ("after 2 days ago", "date:2d"),
            ("before 5 hours ago", "not date:5h"),
            ("from bob and subject report", "from:bob subject:report"),
            (
                "(from bob) or (subject report)",
                "( from:bob ) or ( subject:report )",
            ),
            ("not from bob", "not from:bob"),
        ] {
            assert_eq!(text(legacy), v3, "legacy query {legacy:?}");
        }
    }

    #[test]
    fn capitalized_keywords_still_read_as_legacy_dsl() {
        // Issue 5ab7: detection was case-sensitive, so `From bob` became
        // an any-field phrase search — never what a user with a
        // hand-written filter meant.
        assert_eq!(normalize_search_query("From bob").text, "from:bob");
        assert_eq!(normalize_search_query("FROM bob").text, "from:bob");
        assert_eq!(normalize_search_query("Not from bob").text, "not from:bob");
        assert_eq!(
            normalize_search_query("from bob AND subject x").text,
            "from:bob subject:x"
        );
        // A capitalized keyword in final position is still just a word
        // being searched.
        assert_eq!(
            normalize_search_query("hello From").text,
            "from:\"hello From\" or subject:\"hello From\" or body:\"hello From\""
        );
    }

    #[test]
    fn empty_query_still_travels_as_the_final_argv_entry() {
        let argv = envelope_search_argv(&[], None, "INBOX", &normalize_search_query("   "), 1, 20);
        assert_eq!(argv[argv.len() - 2], "--");
        assert_eq!(argv.last().map(String::as_str), Some(""));
    }

    #[test]
    fn keywords_in_value_position_are_searched_not_parsed() {
        let text = |query| normalize_search_query(query).text;
        assert_eq!(
            text("hello from"),
            "from:\"hello from\" or subject:\"hello from\" or body:\"hello from\""
        );
        assert_eq!(
            text("from"),
            "from:\"from\" or subject:\"from\" or body:\"from\""
        );
    }

    #[test]
    fn embedded_quotes_are_escaped_for_the_dsl() {
        assert_eq!(
            normalize_search_query("say \"hi\"").text,
            "from:\"say \\\"hi\\\"\" or subject:\"say \\\"hi\\\"\" or body:\"say \\\"hi\\\"\""
        );
    }

    #[test]
    fn already_v3_queries_pass_through_unchanged() {
        for query in [
            "from:alice",
            "subject:\"weekly report\"",
            "is:unread or is:flagged",
            "(from:alice or to:bob) has:attachment",
            "from:alice date:2026-11..",
            "-from:carol",
        ] {
            assert_eq!(normalize_search_query(query).text, query);
        }
        assert_eq!(normalize_search_query("-from:carol").sort, None);
    }

    #[test]
    fn order_by_translates_to_the_sort_flag() {
        for (legacy, sort) in [
            ("order by date desc", Some("newest-first")),
            ("order by date asc", Some("oldest-first")),
            ("order by date", Some("oldest-first")),
            ("order by subject", Some("title")),
            ("order by from", Some("sender")),
            ("order by to", None),
        ] {
            let query = normalize_search_query(legacy);
            assert_eq!(query.text, "", "the clause itself is lifted out");
            assert_eq!(query.sort, sort, "legacy query {legacy:?}");
        }
        // The clause combines with a filter.
        let query = normalize_search_query("from bob order by date desc");
        assert_eq!(query.text, "from:bob");
        assert_eq!(query.sort, Some("newest-first"));
        // And the argv carries it before `--`.
        let argv = envelope_search_argv(&[], None, "INBOX", &query, 1, 20);
        assert_eq!(
            &argv[argv.len() - 4..],
            ["--sort", "newest-first", "--", "from:bob"]
        );
    }

    #[test]
    fn message_read_argv_is_exact() {
        let argv = message_read_argv(
            &[PathBuf::from("/tmp/cfg.toml")],
            Some("probe"),
            "INBOX",
            "1788343420.M446833P1967Q1.RFT-R993YF",
        );
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "message",
                "read",
                "-m",
                "INBOX",
                "1788343420.M446833P1967Q1.RFT-R993YF",
                "--json",
            ]
        );
    }

    #[test]
    fn flag_argv_switches_add_and_remove() {
        let add = flag_argv(&[], None, true, "INBOX", "seen", &["env-1"]);
        assert_eq!(
            add,
            vec![
                "flag", "add", "-m", "INBOX", "--flag", "seen", "env-1", "--json"
            ]
        );
        let remove = flag_argv(&[], None, false, "INBOX", "flagged", &["env-1"]);
        assert_eq!(
            remove,
            vec![
                "flag", "remove", "-m", "INBOX", "--flag", "flagged", "env-1", "--json"
            ]
        );
    }

    #[test]
    fn flag_argv_carries_every_id_in_one_invocation() {
        // The batch is the point (ticket aavy): one argv run, one IMAP
        // session, no per-message fanout.
        let argv = flag_argv(
            &[],
            None,
            true,
            "INBOX",
            "seen",
            &["env-1", "env-2", "env-3"],
        );
        assert_eq!(
            argv,
            vec![
                "flag", "add", "-m", "INBOX", "--flag", "seen", "env-1", "env-2", "env-3", "--json"
            ]
        );
    }

    #[test]
    fn message_move_argv_uses_from_and_to() {
        let argv = message_move_argv(
            &[],
            None,
            "INBOX",
            "/root/maildir/Archive",
            ["env-1"].as_slice(),
        );
        assert_eq!(
            argv,
            vec![
                "message",
                "move",
                "--from",
                "INBOX",
                "--to",
                "/root/maildir/Archive",
                "env-1",
                "--json",
            ]
        );
    }

    #[test]
    fn message_move_argv_carries_every_id_in_one_invocation() {
        // The batch is the point (ticket j9bq): one argv run, one IMAP
        // session, no per-message fanout.
        let argv = message_move_argv(
            &[],
            None,
            "INBOX",
            "/root/maildir/Archive",
            ["env-1", "env-2", "env-3"].as_slice(),
        );
        assert_eq!(
            argv,
            vec![
                "message",
                "move",
                "--from",
                "INBOX",
                "--to",
                "/root/maildir/Archive",
                "env-1",
                "env-2",
                "env-3",
                "--json"
            ]
        );
    }

    #[test]
    fn message_delete_argv_is_exact() {
        let argv = message_delete_argv(&[], None, "INBOX", ["env-1"].as_slice());
        assert_eq!(
            argv,
            vec!["message", "delete", "-m", "INBOX", "env-1", "--json"]
        );
    }

    #[test]
    fn message_delete_argv_carries_every_id_in_one_invocation() {
        // The batch is the point (ticket j9bq): one argv run, one IMAP
        // session, no per-message fanout.
        let argv = message_delete_argv(&[], None, "INBOX", ["env-1", "env-2", "env-3"].as_slice());
        assert_eq!(
            argv,
            vec![
                "message", "delete", "-m", "INBOX", "env-1", "env-2", "env-3", "--json"
            ]
        );
    }

    #[test]
    fn message_add_copy_argv_is_exact() {
        let argv = message_add_copy_argv(&[PathBuf::from("/tmp/cfg.toml")], Some("probe"), "Sent");
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "message",
                "add",
                "-m",
                "Sent",
                "--json",
            ]
        );
    }

    #[test]
    fn message_send_argv_is_exact() {
        let argv = message_send_argv(&[PathBuf::from("/tmp/cfg.toml")], Some("probe"));
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "message",
                "send",
                "--json",
            ]
        );
    }

    #[test]
    fn attachment_download_argv_is_exact_and_keeps_dirs_whole() {
        let argv = attachment_download_argv(
            &[PathBuf::from("/tmp/cfg.toml")],
            Some("probe"),
            "INBOX",
            "env-1",
            3,
            Path::new("/tmp/My Downloads/tmail-dl"),
        );
        assert_eq!(
            argv,
            vec![
                "-c",
                "/tmp/cfg.toml",
                "-a",
                "probe",
                "attachment",
                "download",
                "-m",
                "INBOX",
                "-d",
                "/tmp/My Downloads/tmail-dl",
                "env-1",
                "3",
                "--json",
            ]
        );
    }
}
