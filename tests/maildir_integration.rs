//! Integration suite against the real `himalaya` CLI over a temporary
//! Maildir (plan §20 "Integration" row, §19 Phase 12 task "temporary
//! Maildir/Himalaya integration suite where supported").
//!
//! Unlike the contract tests (which fake the executable), this suite runs
//! the actual `himalaya` binary discovered from `TMAIL_HIMALAYA` or `PATH`
//! against a disposable Maildir tree with the config shape verified during
//! Phase 0 (docs/phase-0-checklist.md). It covers listing, reading, flags,
//! drafts, and search where supported:
//!
//! - `himalaya` (or `TMAIL_HIMALAYA`) not on the machine → the test prints
//!   a skip notice and returns, so the suite stays portable (plan's
//!   "where supported" wording);
//! - Himalaya 3 searches maildir locally (whole-word text, `is:` flags),
//!   so text and flag filters both match over the temporary Maildir.
//!
//! Every test builds its own hermetic environment; nothing outside the
//! temporary directory is touched.

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use tempfile::TempDir;

use tmail::app::operation::OperationId;
use tmail::backend::himalaya::HimalayaCliBackend;
use tmail::backend::journal::DraftJournal;
use tmail::backend::{MailBackend, RequestContext};
use tmail::domain::{
    AttachmentRequest, DraftAttachment, DraftId, DraftSnapshot, MailboxId, MessageLocator,
    PageRequest, SearchRequest,
};

use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

/// The seeded message's stable identity.
const MESSAGE_ID: &str = "integration-1@tmail.local";

fn ctx() -> RequestContext {
    RequestContext {
        operation: OperationId(1),
        cancellation: CancellationToken::new(),
    }
}

fn block<T>(future: impl std::future::Future<Output = T>) -> T {
    Runtime::new().expect("runtime").block_on(future)
}

/// Run `future`, then yield so the adapter's detached cleanup tasks (draft
/// sweeps) get their turn before the runtime shuts down.
fn block_quiet<T>(future: impl std::future::Future<Output = T>, quiet_ms: u64) -> T {
    Runtime::new().expect("runtime").block_on(async move {
        let result = future.await;
        tokio::time::sleep(Duration::from_millis(quiet_ms)).await;
        result
    })
}

/// Locate the real himalaya executable: `TMAIL_HIMALAYA` wins, else a PATH
/// scan (no shell involved).
fn discover_himalaya() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("TMAIL_HIMALAYA") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("himalaya");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// One hermetic himalaya-over-maildir environment.
struct MaildirEnv {
    backend: HimalayaCliBackend,
    inbox_id: MailboxId,
    drafts_id: MailboxId,
    /// The Maildir root, for tests that seed an extra message.
    root: PathBuf,
    _dir: TempDir,
}

impl MaildirEnv {
    /// Build the environment, or `None` (with a skip notice) when no
    /// himalaya binary is available.
    fn spawn() -> Option<Self> {
        let program = match discover_himalaya() {
            Some(program) => program,
            None => {
                eprintln!("skipping maildir integration: no himalaya binary on PATH");
                return None;
            }
        };
        let dir = TempDir::new().expect("temp dir");

        // Maildir tree: every mailbox himalaya may touch must exist, or
        // `message add`/trash moves fail with "path … is not a directory".
        let root = dir.path().join("root");
        for name in ["INBOX", "Archive", "Sent", "Drafts"] {
            for part in ["cur", "new", "tmp"] {
                fs::create_dir_all(root.join(name).join(part)).expect("maildir dirs");
            }
        }

        // Config shape verified on himalaya 2.1.0 (Phase 0 probe):
        // `accounts.<name>.maildir.root`, mailbox aliases, and a smtp
        // stanza (never contacted here — send is covered by the fake).
        let config_path = dir.path().join("config.toml");
        let config = format!(
            "[accounts.probe]\n\
             email = \"probe@tmail.local\"\n\
             display-name = \"Tmail Probe\"\n\
             \n\
             [accounts.probe.maildir]\n\
             root = \"{}\"\n\
             \n\
             [accounts.probe.mailbox.alias]\n\
             inbox = \"INBOX\"\n\
             trash = \"Archive\"\n\
             drafts = \"Drafts\"\n\
             \n\
             [accounts.probe.smtp]\n\
             server = \"smtp://127.0.0.1:3425\"\n",
            root.display()
        );
        fs::write(&config_path, config).expect("write config");

        // Seed one unread, unstarred message into INBOX/cur (maildir
        // convention: files in cur carry the `:2,` flag suffix).
        let eml = format!(
            "From: Ada Lovelace <ada@example.org>\n\
             To: probe@tmail.local\n\
             Subject: Integration hello\n\
             Date: Wed, 02 Sep 2026 10:00:00 +0000\n\
             Message-ID: <{MESSAGE_ID}>\n\
             \n\
             Hello from the integration suite.\n"
        );
        let seeded = root.join("INBOX/cur/1699999999.m1.integration:2,");
        fs::write(seeded, eml).expect("seed message");

        let backend = HimalayaCliBackend::new(
            program.display().to_string(),
            Some(config_path),
            Some(String::from("probe")),
            [
                (String::from("inbox"), String::from("INBOX")),
                (String::from("trash"), String::from("Archive")),
                (String::from("drafts"), String::from("Drafts")),
                (String::from("sent"), String::from("Sent")),
            ]
            .into_iter()
            .collect(),
        )
        .with_journal(DraftJournal::open(dir.path().join("journal")))
        .with_account_identity(
            Some(String::from("probe@tmail.local")),
            Some(String::from("Tmail Probe")),
        );

        // Mailbox ids on maildir are absolute directory paths (probe
        // finding, ADR 0001), so resolve them from the listing rather
        // than guessing.
        let mailboxes = block(backend.list_mailboxes(ctx())).expect("mailbox list");
        let find = |name: &str| {
            mailboxes
                .iter()
                .find(|mailbox| mailbox.name == name)
                .map(|mailbox| mailbox.id.clone())
                .unwrap_or_else(|| panic!("mailbox {name} missing"))
        };
        Some(Self {
            inbox_id: find("INBOX"),
            drafts_id: find("Drafts"),
            backend,
            root,
            _dir: dir,
        })
    }

    fn locator(&self) -> MessageLocator {
        // The backend id is maildir-internal; resolve it through the
        // listing so the locator matches what the UI would hold.
        let page = block(self.backend.list_messages(
            ctx(),
            PageRequest {
                mailbox_id: self.inbox_id.clone(),
                offset: 0,
                limit: 20,
            },
        ))
        .expect("envelope list");
        let summary = &page.items[0];
        MessageLocator {
            mailbox: self.inbox_id.clone(),
            id: summary.id.clone(),
            message_id: Some(String::from(MESSAGE_ID)),
        }
    }
}

/// Fresh environment or skip.
fn env() -> Option<MaildirEnv> {
    MaildirEnv::spawn()
}

#[test]
fn listing_maps_the_seeded_maildir() {
    let Some(env) = env() else { return };
    let mailboxes = block(env.backend.list_mailboxes(ctx())).expect("list");
    let names: Vec<&str> = mailboxes.iter().map(|m| m.name.as_str()).collect();
    for name in ["INBOX", "Archive", "Sent", "Drafts"] {
        assert!(names.contains(&name), "missing {name} in {names:?}");
    }
    let inbox = mailboxes.iter().find(|m| m.name == "INBOX").unwrap();
    assert_eq!(
        inbox.role,
        Some(tmail::domain::MailboxRole::Inbox),
        "alias must resolve the role"
    );
    // Maildir totals are unknown (ADR 0001 finding 7): the UI degrades.
    assert_eq!(inbox.unread_count, None);
    assert_eq!(inbox.total_count, None);

    let page = block(env.backend.list_messages(
        ctx(),
        PageRequest {
            mailbox_id: env.inbox_id.clone(),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("envelope list");
    assert_eq!(page.items.len(), 1);
    let message = &page.items[0];
    assert_eq!(message.subject, "Integration hello");
    assert_eq!(message.from[0].email, "ada@example.org");
    assert_eq!(message.message_id.as_deref(), Some(MESSAGE_ID));
    assert!(!message.is_read);
    assert!(!message.is_starred);
}

#[test]
fn reading_returns_the_seeded_body_and_headers() {
    let Some(env) = env() else { return };
    let locator = env.locator();
    let message = block(env.backend.get_message(ctx(), locator)).expect("read");
    assert_eq!(message.headers.subject, "Integration hello");
    assert_eq!(message.headers.from[0].display(), "Ada Lovelace");
    assert_eq!(
        message.plain_body.as_deref(),
        Some("Hello from the integration suite.\n")
    );
}

#[test]
fn attachment_part_ids_match_the_download() {
    let Some(env) = env() else { return };

    // Seed a nested message whose PDF is leaf position 5 in the whole
    // tree (root 1, alternative 2, text 3, html 4, PDF 5), the exact
    // container-gap numbering the real view reports.
    let raw = "From: Carol <carol@example.org>\n\
               To: probe@tmail.local\n\
               Subject: With attachment\n\
               Date: Thu, 03 Sep 2026 00:26:02 +0000\n\
               Message-ID: <attachment-1@tmail.local>\n\
               MIME-Version: 1.0\n\
               Content-Type: multipart/mixed; boundary=\"b\"\n\
               \n\
               --b\n\
               Content-Type: multipart/alternative; boundary=\"a\"\n\
               \n\
               --a\n\
               Content-Type: text/plain; charset=utf-8\n\
               \n\
               See attached.\n\
               --a\n\
               Content-Type: text/html; charset=utf-8\n\
               \n\
               <p>See attached.</p>\n\
               --a--\n\
               --b\n\
               Content-Type: application/pdf; name=\"report.pdf\"\n\
               Content-Disposition: attachment; filename=\"report.pdf\"\n\
               Content-Transfer-Encoding: base64\n\
               \n\
               JVBERi0xLjQK\n\
               --b--\n";
    fs::write(env.root.join("INBOX/cur/1700000002.m4.integration:2,"), raw)
        .expect("seed attachment message");

    let page = block(env.backend.list_messages(
        ctx(),
        PageRequest {
            mailbox_id: env.inbox_id.clone(),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("envelope list");
    let summary = page
        .items
        .iter()
        .find(|item| item.subject == "With attachment")
        .expect("seeded attachment message listed");
    let locator = MessageLocator {
        mailbox: env.inbox_id.clone(),
        id: summary.id.clone(),
        message_id: Some(String::from("attachment-1@tmail.local")),
    };

    let message = block(env.backend.get_message(ctx(), locator.clone())).expect("read");
    assert_eq!(message.attachments.len(), 1);
    let attachment = &message.attachments[0];
    assert_eq!(attachment.name.as_deref(), Some("report.pdf"));
    assert_eq!(attachment.mime_type.as_deref(), Some("application/pdf"));
    assert_eq!(attachment.size, Some(9));
    assert_eq!(
        attachment.part_id, 5,
        "leaf ids count the two multipart containers"
    );

    let dir = TempDir::new().expect("download dir");
    let saved = block(env.backend.save_attachment(
        ctx(),
        AttachmentRequest {
            locator,
            part_id: attachment.part_id,
            filename: None,
            dir: Some(dir.path().to_path_buf()),
        },
    ))
    .expect("attachment download");
    assert_eq!(fs::read(saved).expect("saved bytes"), b"%PDF-1.4\n");
}

#[test]
fn flags_round_trip_through_maildir() {
    let Some(env) = env() else { return };
    let locator = env.locator();

    block(env.backend.set_read(ctx(), locator.clone(), true)).expect("set read");
    block(env.backend.set_starred(ctx(), locator.clone(), true)).expect("set starred");

    let page = block(env.backend.list_messages(
        ctx(),
        PageRequest {
            mailbox_id: env.inbox_id.clone(),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("envelope list");
    assert!(page.items[0].is_read, "seen flag must round-trip");
    assert!(page.items[0].is_starred, "flagged flag must round-trip");

    block(env.backend.set_read(ctx(), locator.clone(), false)).expect("unset read");
    block(env.backend.set_starred(ctx(), locator.clone(), false)).expect("unset starred");

    let page = block(env.backend.list_messages(
        ctx(),
        PageRequest {
            mailbox_id: env.inbox_id.clone(),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("envelope list");
    assert!(!page.items[0].is_read);
    assert!(!page.items[0].is_starred);
}

fn draft_snapshot() -> DraftSnapshot {
    DraftSnapshot {
        local_id: DraftId(String::from("local-integration")),
        message_id: Some(String::from("<integration-draft@tmail.local>")),
        in_reply_to: None,
        references: None,
        remote_id: None,
        to: String::from("Ada <ada@example.org>"),
        cc: String::new(),
        bcc: String::new(),
        subject: String::from("Integration draft"),
        body: String::from("Draft body.\n"),
        attachments: Vec::<DraftAttachment>::new(),
        revision: 1,
    }
}

#[test]
fn drafts_save_journal_and_discard_round_trip() {
    let Some(env) = env() else { return };
    let draft = draft_snapshot();

    // Save: journal first, then `message add` into the real Drafts dir.
    let remote_id =
        block_quiet(env.backend.save_draft(ctx(), draft.clone()), 200).expect("draft save");

    let page = block(env.backend.list_messages(
        ctx(),
        PageRequest {
            mailbox_id: env.drafts_id.clone(),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("drafts listing");
    assert_eq!(page.items.len(), 1, "exactly one remote draft copy");
    assert_eq!(
        page.items[0].message_id.as_deref(),
        Some("integration-draft@tmail.local"),
        "Message-ID identifies the draft"
    );

    // The journal holds the confirmed revision for crash recovery.
    let restored = block(env.backend.load_drafts(ctx())).expect("journal load");
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].draft.local_id, draft.local_id);

    // Discard: journal entry removed, remote copy swept (trash-first move
    // takes it out of Drafts; detached tasks need the quiet window).
    let mut discarded = draft;
    discarded.remote_id = Some(remote_id.clone());
    block_quiet(env.backend.delete_draft(ctx(), discarded), 500).expect("draft delete");

    let page = block(env.backend.list_messages(
        ctx(),
        PageRequest {
            mailbox_id: env.drafts_id.clone(),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("drafts listing after delete");
    assert!(page.items.is_empty(), "draft copy must leave Drafts");
    let restored = block(env.backend.load_drafts(ctx())).expect("journal load");
    assert!(restored.is_empty(), "journal entry must be removed");
}

#[test]
fn search_behavior_matches_maildir_capabilities() {
    let Some(env) = env() else { return };

    // Full-text search (himalaya 2.2.x runs the query DSL locally, maildir
    // included): the normalized any-field query finds the seeded message
    // by every one of the fields the normalizer covers.
    let page = block(env.backend.search_messages(
        ctx(),
        SearchRequest {
            mailbox_id: env.inbox_id.clone(),
            query: String::from("Integration"),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("search must not error");
    assert_eq!(page.items.len(), 1, "full-text search matches");
    assert_eq!(page.items[0].message_id.as_deref(), Some(MESSAGE_ID));

    // A text query matching nothing stays a valid empty page.
    let page = block(env.backend.search_messages(
        ctx(),
        SearchRequest {
            mailbox_id: env.inbox_id.clone(),
            query: String::from("NopeNowhere"),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("empty search must not error");
    assert!(page.items.is_empty(), "no match, no error");

    // Legacy filters are translated to the v3 grammar ("flag flagged" →
    // "is:flagged") and v3 filters pass through; both match locally.
    let locator = env.locator();
    block(env.backend.set_starred(ctx(), locator, true)).expect("star");

    let page = block(env.backend.search_messages(
        ctx(),
        SearchRequest {
            mailbox_id: env.inbox_id.clone(),
            query: String::from("flag flagged"),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("flag search");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].message_id.as_deref(), Some(MESSAGE_ID));
    assert!(page.items[0].is_starred, "the flag itself is carried");

    for query in ["is:flagged", "from:ada", "subject:\"Integration hello\""] {
        let page = block(env.backend.search_messages(
            ctx(),
            SearchRequest {
                mailbox_id: env.inbox_id.clone(),
                query: String::from(query),
                offset: 0,
                limit: 20,
            },
        ))
        .expect("v3 search");
        assert_eq!(page.items.len(), 1, "v3 query {query:?}");
    }

    // A bare multi-word phrase is matched as one quoted value per field.
    let page = block(env.backend.search_messages(
        ctx(),
        SearchRequest {
            mailbox_id: env.inbox_id.clone(),
            query: String::from("Integration hello"),
            offset: 0,
            limit: 20,
        },
    ))
    .expect("phrase search");
    assert_eq!(page.items.len(), 1);
}
