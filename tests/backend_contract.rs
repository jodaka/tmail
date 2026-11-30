//! Backend contract tests (plan §20): the adapter must drive the fake
//! himalaya executable with exact argv, leave stdin untouched, map real
//! output shapes into domain types, and fail safely on empty, partial,
//! malformed, and non-UTF-8 output (plan §19 Phase 2 acceptance).

#![cfg(unix)]

#[path = "fake_himalaya.rs"]
mod fake_himalaya;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use fake_himalaya::FakeHimalaya;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use tmail::app::operation::OperationId;
use tmail::backend::himalaya::HimalayaCliBackend;
use tmail::backend::{BackendError, MailBackend, RequestContext};
use tmail::domain::{MailboxId, MailboxRole, MessageId, MessageLocator, PageRequest};

/// A live request context; tests that do not cancel share one token.
fn ctx() -> RequestContext {
    RequestContext {
        operation: OperationId(1),
        cancellation: CancellationToken::new(),
    }
}

fn locator(mailbox: &str, id: &str) -> MessageLocator {
    MessageLocator {
        mailbox: MailboxId(String::from(mailbox)),
        id: MessageId(String::from(id)),
        message_id: Some(String::from("1@tmail.local")),
    }
}

/// Backend pointed at a fake executable with a config path and account.
fn backend(fake: &FakeHimalaya, account: Option<&str>) -> HimalayaCliBackend {
    HimalayaCliBackend::new(
        fake.program().display().to_string(),
        Some(PathBuf::from(fake.config())),
        account.map(str::to_owned),
        aliases(&[("inbox", "INBOX"), ("trash", "Archive")]),
    )
}

fn aliases(entries: &[(&str, &str)]) -> HashMap<String, String> {
    entries
        .iter()
        .map(|(key, value)| (String::from(*key), String::from(*value)))
        .collect()
}

fn send_aliases() -> HashMap<String, String> {
    aliases(&[
        ("inbox", "INBOX"),
        ("trash", "Archive"),
        // The Bcc route stores its own Sent copy, so resolution needs the
        // role alias (review.md finding 1).
        ("sent", "Sent"),
    ])
}

fn block<T>(future: impl std::future::Future<Output = T>) -> T {
    Runtime::new().expect("runtime").block_on(future)
}

fn page_request(mailbox: &str, offset: usize) -> PageRequest {
    PageRequest {
        mailbox_id: MailboxId(String::from(mailbox)),
        offset,
        limit: 20,
    }
}

#[test]
fn mailbox_list_argv_is_exact() {
    let fake = FakeHimalaya::spawn_ok();
    let result = block(backend(&fake, Some("probe")).list_mailboxes(ctx()));
    let mailboxes = result.expect("list succeeds");
    assert_eq!(mailboxes.len(), 3);
    assert_eq!(
        fake.argv(),
        vec![vec![
            "-c".to_string(),
            fake.config().display().to_string(),
            "-a".to_string(),
            "probe".to_string(),
            "mailbox".to_string(),
            "list".to_string(),
            "--json".to_string(),
            "--counts".to_string(),
        ]]
    );
}

#[test]
fn mailbox_list_roles_resolve_through_aliases() {
    let fake = FakeHimalaya::spawn_ok();
    let mailboxes = block(backend(&fake, Some("probe")).list_mailboxes(ctx())).unwrap();
    // INBOX → Inbox via alias; Archive → Trash via the probe's trash alias
    // (not the name heuristic); Sent → Sent via the name fallback.
    assert_eq!(mailboxes[0].role, Some(MailboxRole::Inbox));
    assert_eq!(mailboxes[1].role, Some(MailboxRole::Trash));
    assert_eq!(mailboxes[2].role, Some(MailboxRole::Sent));
    // Counts may be unknown (maildir) and must stay optional.
    assert_eq!(mailboxes[0].unread_count, None);
    assert_eq!(mailboxes[0].total_count, None);
}

#[test]
fn envelope_list_argv_is_exact_and_maps_1based_pages() {
    let fake = FakeHimalaya::spawn_ok();
    let result =
        block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 40)));
    let page = result.expect("list succeeds");
    assert_eq!(
        fake.argv(),
        vec![vec![
            "-c".to_string(),
            fake.config().display().to_string(),
            "-a".to_string(),
            "probe".to_string(),
            "envelope".to_string(),
            "list".to_string(),
            "-m".to_string(),
            "INBOX".to_string(),
            "-p".to_string(),
            "3".to_string(),
            "-s".to_string(),
            "20".to_string(),
            "--json".to_string(),
        ]]
    );
    assert_eq!(page.offset, 40);
    assert_eq!(page.limit, 20);
    assert_eq!(page.total, Some(3), "the v3 listing carries a total");
}

#[test]
fn envelope_rows_map_to_domain_summaries() {
    let fake = FakeHimalaya::spawn_ok();
    let page = block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)))
        .unwrap();
    assert_eq!(page.items.len(), 3);

    let first = &page.items[0];
    assert_eq!(first.id.0, "env-1");
    assert_eq!(first.message_id.as_deref(), Some("1@tmail.local"));
    assert_eq!(first.from[0].display(), "Ada");
    assert_eq!(first.subject, "Welcome");
    assert!(first.is_starred);
    assert!(!first.is_read);
    assert_eq!(first.snippet, None);

    let second = &page.items[1];
    assert!(second.is_read);
    assert!(!second.is_starred);

    let third = &page.items[2];
    assert_eq!(third.subject, "Grüße 🎉");
    assert!(third.from.is_empty());
    assert_eq!(third.message_id, None);
    assert_eq!(third.timestamp.to_rfc3339(), "1970-01-01T00:00:00+00:00");
}

#[test]
fn read_only_commands_receive_no_stdin() {
    let fake = FakeHimalaya::spawn_ok();
    block(backend(&fake, Some("probe")).list_mailboxes(ctx())).unwrap();
    block(backend(&fake, None).list_messages(ctx(), page_request("INBOX", 0))).unwrap();
    assert_eq!(fake.argv().len(), 2);
    assert!(fake.stdin_bytes().is_empty(), "stdin must stay empty");
}

#[test]
fn argv_without_config_or_account_is_minimal() {
    let fake = FakeHimalaya::spawn_ok();
    let bare = HimalayaCliBackend::new(
        fake.program().display().to_string(),
        None,
        None,
        aliases(&[]),
    );
    block(bare.list_mailboxes(ctx())).unwrap();
    assert_eq!(
        fake.argv(),
        vec![vec![
            "mailbox".to_string(),
            "list".to_string(),
            "--json".to_string(),
            "--counts".to_string(),
        ]]
    );
}

#[test]
fn mailbox_ids_with_spaces_stay_single_argv_entries() {
    let fake = FakeHimalaya::spawn_ok();
    let request = page_request("My Folder", 0);
    block(backend(&fake, None).list_messages(ctx(), request)).unwrap();
    let argv = &fake.argv()[0];
    assert!(
        argv.windows(2)
            .any(|pair| pair[0] == "-m" && pair[1] == "My Folder"),
        "mailbox id must be one argv entry (no shell): {argv:?}"
    );
}

#[test]
fn zero_page_limit_is_rejected_without_spawning() {
    let fake = FakeHimalaya::spawn_ok();
    let request = PageRequest {
        mailbox_id: MailboxId(String::from("INBOX")),
        offset: 0,
        limit: 0,
    };
    let result = block(backend(&fake, None).list_messages(ctx(), request));
    assert!(matches!(result, Err(BackendError::InvalidRequest(_))));
    assert!(fake.argv().is_empty(), "no child process may be spawned");
}

#[test]
fn empty_and_out_of_range_pages_are_valid_empty_results() {
    // Mirrors the verified real behavior: `envelope list -p 99` exits 0
    // with `{"envelopes":[]}`.
    let fake = FakeHimalaya::spawn("ok", "empty");
    let page = block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 80)))
        .unwrap();
    assert!(page.items.is_empty());
    assert_eq!(page.offset, 80);
    assert!(!page.has_next(), "an empty page never has a successor");
    assert!(page.has_previous(), "paging back must stay available");
}

#[test]
fn partial_envelope_maps_to_safe_defaults() {
    let fake = FakeHimalaya::spawn("ok", "partial");
    let page = block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)))
        .unwrap();
    let message = &page.items[0];
    assert_eq!(message.id.0, "only-id");
    assert_eq!(message.subject, "");
    assert!(message.from.is_empty());
    assert_eq!(message.message_id, None);
    assert!(!message.is_read);
    assert!(!message.is_starred);
}

#[test]
fn malformed_output_fails_as_invalid_output() {
    let fake = FakeHimalaya::spawn("ok", "malformed");
    let result =
        block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)));
    match result {
        Err(BackendError::InvalidOutput(detail)) => {
            assert!(detail.contains("invalid JSON"), "detail: {detail}");
        }
        other => panic!("expected InvalidOutput, got {other:?}"),
    }
}

#[test]
fn non_utf8_output_fails_safely_without_panicking() {
    let fake = FakeHimalaya::spawn("ok", "non-utf8");
    let result =
        block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)));
    match result {
        Err(BackendError::InvalidOutput(_)) => {}
        other => panic!("expected InvalidOutput, got {other:?}"),
    }
}

#[test]
fn json_error_on_stdout_becomes_command_error() {
    let fake = FakeHimalaya::spawn("ok", "error-json");
    let result =
        block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)));
    match result {
        Err(BackendError::Command { code, detail, .. }) => {
            assert_eq!(code, Some(1));
            assert!(detail.contains("mailbox not found"), "detail: {detail}");
            assert!(detail.contains("maildir"), "sources included: {detail}");
        }
        other => panic!("expected Command, got {other:?}"),
    }
}

#[test]
fn stderr_only_error_becomes_command_error() {
    let fake = FakeHimalaya::spawn("ok", "error-stderr");
    let result =
        block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)));
    match result {
        Err(BackendError::Command { code, detail, .. }) => {
            assert_eq!(code, Some(4));
            assert_eq!(detail, "boom");
        }
        other => panic!("expected Command, got {other:?}"),
    }
}

#[test]
fn mailbox_list_error_is_typed_too() {
    let fake = FakeHimalaya::spawn("error-json", "ok");
    let result = block(backend(&fake, Some("probe")).list_mailboxes(ctx()));
    match result {
        Err(BackendError::Command { code, detail, .. }) => {
            assert_eq!(code, Some(1));
            assert!(detail.contains("account not found"));
        }
        other => panic!("expected Command, got {other:?}"),
    }
}

/// Phase 3.2 acceptance: cancelling an in-flight request terminates the
/// owned child quickly (the fake would hang for 30s otherwise) and the
/// adapter reports a distinct cancelled outcome (plan §11).
#[test]
fn cancel_terminates_the_child_and_reports_cancelled() {
    let fake = FakeHimalaya::spawn("ok", "slow");
    let rt = Runtime::new().expect("runtime");
    rt.block_on(async {
        let backend = backend(&fake, Some("probe"));
        let token = CancellationToken::new();
        let task_token = token.clone();
        let task = tokio::spawn(async move {
            backend
                .list_messages(
                    RequestContext {
                        operation: OperationId(9),
                        cancellation: task_token,
                    },
                    page_request("INBOX", 0),
                )
                .await
        });
        // Let the child start, then cancel while it hangs.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        token.cancel();
        let started = std::time::Instant::now();
        let result = task.await.expect("request task joins");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "cancellation took too long: {elapsed:?}"
        );
        assert!(
            matches!(result, Err(BackendError::Cancelled)),
            "expected Cancelled, got {result:?}"
        );
    });
}

/// The mailbox listing path cancels identically: the slow fake is killed
/// and the outcome is `Cancelled`, never a success payload (plan §11).
#[test]
fn cancel_during_mailbox_list_reports_cancelled_not_output() {
    let fake = FakeHimalaya::spawn("slow", "ok");
    let rt = Runtime::new().expect("runtime");
    rt.block_on(async {
        let backend = backend(&fake, Some("probe"));
        let token = CancellationToken::new();
        let task_token = token.clone();
        let task = tokio::spawn(async move {
            backend
                .list_mailboxes(RequestContext {
                    operation: OperationId(10),
                    cancellation: task_token,
                })
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        token.cancel();
        let result = task.await.expect("request task joins");
        assert!(matches!(result, Err(BackendError::Cancelled)));
    });
}

/// Phase 12.4: a nonexistent executable surfaces as a typed spawn error
/// naming the configured program (issue 5ab7), never a panic or a silent
/// success.
#[test]
fn missing_executable_is_a_typed_spawn_error() {
    let fake = FakeHimalaya::spawn_ok();
    let missing = fake
        .program()
        .parent()
        .expect("fake dir exists")
        .join("no-such-himalaya");
    let backend = HimalayaCliBackend::new(
        missing.display().to_string(),
        Some(PathBuf::from(fake.config())),
        Some(String::from("probe")),
        aliases(&[]),
    );
    match block(backend.list_mailboxes(ctx())) {
        Err(BackendError::Spawn { program, source }) => {
            assert_eq!(program, missing.display().to_string());
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected Spawn, got {other:?}"),
    }
}

/// Phase 12.4: a child killed by a signal (e.g. OOM killer, external
/// SIGKILL) leaves a wait status with no exit code; the adapter must
/// report a typed Command error instead of panicking or hanging.
#[test]
fn child_killed_by_a_signal_is_typed_not_a_panic() {
    let fake = FakeHimalaya::spawn("ok", "signal");
    let result =
        block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)));
    match result {
        Err(BackendError::Command { code, detail, .. }) => {
            assert_eq!(code, None, "signal death carries no exit code");
            assert_eq!(detail, "no diagnostic output");
        }
        other => panic!("expected Command, got {other:?}"),
    }
}

// ── Phase 4: reader and core actions ─────────────────────────────────────

/// `message read -m <mbox> <id> --json` with exact argv, mapped into the
/// domain message (plan §19 Phase 4).
#[test]
fn message_read_argv_is_exact_and_maps_domain_message() {
    let fake = FakeHimalaya::spawn("ok", "ok");
    let result = block(backend(&fake, Some("probe")).get_message(ctx(), locator("INBOX", "env-1")));
    let message = result.expect("read succeeds");
    assert_eq!(
        fake.argv(),
        vec![vec![
            "-c".to_string(),
            fake.config().display().to_string(),
            "-a".to_string(),
            "probe".to_string(),
            "message".to_string(),
            "read".to_string(),
            "-m".to_string(),
            "INBOX".to_string(),
            "env-1".to_string(),
            "--json".to_string(),
        ]]
    );
    // Locator identity is echoed back onto the domain message.
    assert_eq!(message.id.0, "env-1");
    assert_eq!(message.mailbox_id.0, "INBOX");
    assert_eq!(message.headers.subject, "Contract test");
    assert_eq!(message.headers.from[0].display(), "Ada");
    assert_eq!(message.headers.to[0].email, "probe@tmail.local");
    assert_eq!(message.headers.message_id.as_deref(), Some("1@tmail.local"));
    assert_eq!(
        message.headers.date.map(|d| d.to_rfc3339()),
        Some("2026-09-02T10:03:40+03:00".to_string())
    );
    assert_eq!(
        message.plain_body.as_deref(),
        Some("Hello from the fake.\n")
    );
    assert_eq!(message.html_body, None);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].name.as_deref(), Some("fake.pdf"));
    assert_eq!(
        message.attachments[0].mime_type.as_deref(),
        Some("application/pdf")
    );
    assert_eq!(message.attachments[0].size, Some(3));
    // The fixture lists part index 1; `attachment download` expects the
    // 1-based id (Himalaya's `part_index + 1`).
    assert_eq!(message.attachments[0].part_id, 2);
}

#[test]
fn message_read_failure_is_typed() {
    let fake = FakeHimalaya::spawn_full("ok", "ok", "error-json", "ok");
    let result =
        block(backend(&fake, Some("probe")).get_message(ctx(), locator("INBOX", "env-404")));
    match result {
        Err(BackendError::Command { code, detail, .. }) => {
            assert_eq!(code, Some(1));
            assert!(detail.contains("no such message"), "detail: {detail}");
        }
        other => panic!("expected Command, got {other:?}"),
    }
}

#[test]
fn set_read_and_set_starred_drive_flag_add_remove() {
    let fake = FakeHimalaya::spawn("ok", "ok");
    let backend = backend(&fake, Some("probe"));
    block(backend.set_read(ctx(), locator("INBOX", "env-1"), true)).expect("mark read");
    block(backend.set_read(ctx(), locator("INBOX", "env-1"), false)).expect("mark unread");
    block(backend.set_starred(ctx(), locator("INBOX", "env-1"), true)).expect("star");
    block(backend.set_starred(ctx(), locator("INBOX", "env-1"), false)).expect("unstar");
    let argv = fake.argv();
    let flags: Vec<Vec<String>> = argv
        .iter()
        .map(|inv| {
            inv.iter()
                .skip_while(|arg| arg.as_str() != "flag")
                .cloned()
                .collect()
        })
        .collect();
    assert_eq!(
        flags,
        vec![
            vec![
                "flag", "add", "-m", "INBOX", "--flag", "seen", "env-1", "--json"
            ],
            vec![
                "flag", "remove", "-m", "INBOX", "--flag", "seen", "env-1", "--json"
            ],
            vec![
                "flag", "add", "-m", "INBOX", "--flag", "flagged", "env-1", "--json"
            ],
            vec![
                "flag", "remove", "-m", "INBOX", "--flag", "flagged", "env-1", "--json"
            ],
        ]
    );
}

#[test]
fn flag_failure_is_typed() {
    let fake = FakeHimalaya::spawn_full("ok", "ok", "ok", "error-json");
    let result =
        block(backend(&fake, Some("probe")).set_read(ctx(), locator("INBOX", "env-1"), true));
    match result {
        Err(BackendError::Command { code, detail, .. }) => {
            assert_eq!(code, Some(1));
            assert!(detail.contains("mailbox not found"), "detail: {detail}");
        }
        other => panic!("expected Command, got {other:?}"),
    }
}

/// Archive resolves its target inside the adapter from the cached mailbox
/// listing (role match), never by guessing in the UI (ADR 0001).
#[test]
fn archive_resolves_target_from_cached_listing() {
    // Alias `archive` → "Archive" makes the fake's Archive mailbox carry
    // the Archive role (name heuristic; no trash alias overrides here).
    let fake = FakeHimalaya::spawn("ok", "ok");
    let backend = HimalayaCliBackend::new(
        fake.program().display().to_string(),
        Some(PathBuf::from(fake.config())),
        Some(String::from("probe")),
        aliases(&[("archive", "Archive")]),
    );
    // Populate the cache exactly like the app's startup listing does.
    block(backend.list_mailboxes(ctx())).expect("listing");
    block(backend.archive(ctx(), locator("INBOX", "env-1"))).expect("archive");
    assert_eq!(
        fake.argv(),
        vec![
            vec![
                "-c".to_string(),
                fake.config().display().to_string(),
                "-a".to_string(),
                "probe".to_string(),
                "mailbox".to_string(),
                "list".to_string(),
                "--json".to_string(),
                "--counts".to_string(),
            ],
            vec![
                "-c".to_string(),
                fake.config().display().to_string(),
                "-a".to_string(),
                "probe".to_string(),
                "message".to_string(),
                "move".to_string(),
                "--from".to_string(),
                "INBOX".to_string(),
                "--to".to_string(),
                "/root/maildir/Archive".to_string(),
                "env-1".to_string(),
                "--json".to_string(),
            ],
        ]
    );
}

/// Without a listing and without an `archive` alias, archiving is a typed
/// request error before any child process runs.
#[test]
fn archive_without_a_known_target_is_rejected_without_spawning() {
    let fake = FakeHimalaya::spawn_ok();
    let result = block(backend(&fake, Some("probe")).archive(ctx(), locator("INBOX", "env-1")));
    assert!(matches!(result, Err(BackendError::InvalidRequest(_))));
    assert!(fake.argv().is_empty(), "no child process may be spawned");
}

/// Trash delegates to `message delete` (trash-first on himalaya's side,
/// ADR 0001 finding 5) with exact argv.
#[test]
fn trash_argv_is_exact() {
    let fake = FakeHimalaya::spawn("ok", "ok");
    block(backend(&fake, Some("probe")).trash(ctx(), locator("INBOX", "env-1"))).expect("trash");
    assert_eq!(
        fake.argv(),
        vec![vec![
            "-c".to_string(),
            fake.config().display().to_string(),
            "-a".to_string(),
            "probe".to_string(),
            "message".to_string(),
            "delete".to_string(),
            "-m".to_string(),
            "INBOX".to_string(),
            "env-1".to_string(),
            "--json".to_string(),
        ]]
    );
    assert!(fake.stdin_bytes().is_empty(), "stdin must stay empty");
}

#[test]
fn app_and_ui_modules_never_reference_backend_or_dtos() {
    // Phase 2 acceptance: Himalaya DTOs are not referenced by app/UI
    // modules (plan §5 layering; ADR 0001 decision 3).
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_files(&manifest.join("src/app"), &mut files);
    collect_rust_files(&manifest.join("src/ui"), &mut files);
    assert!(
        files.len() > 10,
        "expected to scan the real app/ui sources, found {}",
        files.len()
    );
    let forbidden = [
        "crate::backend",
        "tmail::backend",
        "super::backend",
        "backend::himalaya",
        "himalaya::",
        "dto::",
    ];
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read source");
        for line in text.lines() {
            // Prose (doc comments and code comments) may discuss the
            // backend; only code references are forbidden.
            if line.trim_start().starts_with("//") {
                continue;
            }
            for needle in forbidden {
                assert!(
                    !line.contains(needle),
                    "{file:?} must not reference the backend layer (found {needle:?}): {line}"
                );
            }
        }
    }
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

// ── Draft saves (plan §14, ADR 0002) ─────────────────────────────────────

use tempfile::TempDir;
use tmail::backend::journal::DraftJournal;
use tmail::domain::{DraftId, DraftSnapshot};

/// A draft snapshot ready to save.
fn draft_snapshot(revision: u64, remote_id: Option<&str>) -> DraftSnapshot {
    DraftSnapshot {
        local_id: DraftId(String::from("local-123")),
        message_id: Some(String::from("<123.draft@tmail.local>")),
        in_reply_to: None,
        references: None,
        remote_id: remote_id.map(|id| MessageId(String::from(id))),
        to: String::from("Maksim Orlov <m.orlov@example.org>, broken-entry"),
        cc: String::from("cc@example.org"),
        bcc: String::new(),
        subject: String::from("Gyuto — progress"),
        body: String::from("first line\nsecond line"),
        attachments: Vec::new(),
        revision,
    }
}

/// Backend with a hermetic journal directory; the tempdir must outlive the
/// backend calls.
fn backend_with_journal(fake: &FakeHimalaya) -> (HimalayaCliBackend, TempDir) {
    let dir = TempDir::new().expect("journal tempdir");
    let backend = HimalayaCliBackend::new(
        fake.program().display().to_string(),
        Some(PathBuf::from(fake.config())),
        Some(String::from("probe")),
        aliases(&[
            ("inbox", "INBOX"),
            ("trash", "Archive"),
            ("drafts", "Drafts"),
        ]),
    )
    .with_journal(DraftJournal::open(dir.path().to_path_buf()))
    .with_account_identity(
        Some(String::from("probe@tmail.local")),
        Some(String::from("Tmail Probe")),
    );
    (backend, dir)
}

/// Run `future` to completion, then yield for `quiet` so the adapter's
/// detached cleanup tasks (spawned onto the same runtime) get their turn
/// before the runtime shuts down.
fn block_quiet<T>(future: impl Future<Output = T>, quiet_ms: u64) -> T {
    Runtime::new().expect("runtime").block_on(async move {
        let result = future.await;
        tokio::time::sleep(std::time::Duration::from_millis(quiet_ms)).await;
        result
    })
}

#[test]
fn save_draft_adds_with_draft_flag_and_pipes_the_message() {
    let fake = FakeHimalaya::spawn_ok();
    let (backend, dir) = backend_with_journal(&fake);
    let snapshot = draft_snapshot(3, None);
    let remote =
        block_quiet(backend.save_draft(ctx(), snapshot.clone()), 300).expect("save succeeds");
    assert_eq!(remote, MessageId(String::from("new-draft-1")));
    // Detached cleanup runs after the result: wait for add + stray sweep list.
    let argv = fake.wait_for_invocations(2).expect("cleanup recorded");
    assert_eq!(argv.len(), 2, "nothing else may spawn: {argv:?}");
    assert_eq!(
        argv[0][5..],
        ["add", "-m", "Drafts", "--flag", "draft", "--json"]
    );
    assert_eq!(
        &argv[1][5..],
        ["list", "-m", "Drafts", "-p", "1", "-s", "100", "--json"]
    );
    // The serialized RFC 5322 message travels on stdin: library-built
    // headers, the stable Message-ID, Tmail's draft metadata, and the body.
    let stdin = String::from_utf8_lossy(&fake.stdin_bytes()).into_owned();
    assert!(
        stdin.contains("To: \"Maksim Orlov\" <m.orlov@example.org>"),
        "{stdin}"
    );
    assert!(
        !stdin.contains("broken-entry"),
        "invalid entries must not reach the wire: {stdin}"
    );
    assert!(stdin.contains("Cc: <cc@example.org>"), "{stdin}");
    assert!(
        stdin.contains("Message-ID: <123.draft@tmail.local>"),
        "{stdin}"
    );
    assert!(stdin.contains("X-Tmail-Draft-Id: local-123"), "{stdin}");
    assert!(
        stdin.contains("From: \"Tmail Probe\" <probe@tmail.local>"),
        "{stdin}"
    );
    // Non-ASCII subjects are RFC 2047-encoded by the library.
    assert!(stdin.contains("Subject: =?utf-8?"), "{stdin}");
    assert!(stdin.contains("second line"), "{stdin}");
    // The revision is confirmed in the journal after the remote save.
    let entry = DraftJournal::open(dir.path().to_path_buf())
        .load_all()
        .expect("journal readable");
    assert_eq!(entry.len(), 1);
    assert_eq!(
        entry[0].saved_revision, 3,
        "journal confirms the pushed revision"
    );
    assert_eq!(entry[0].draft, snapshot);
}

#[test]
fn save_draft_runs_the_replacement_sweep_only_after_confirm() {
    let fake = FakeHimalaya::spawn_ok();
    let (backend, _dir) = backend_with_journal(&fake);
    block_quiet(
        backend.save_draft(ctx(), draft_snapshot(2, Some("old-1"))),
        300,
    )
    .expect("save succeeds");
    // `add` is awaited by the save; every cleanup runs detached as ONE
    // Message-ID sweep: list the Drafts mailbox, then delete every copy
    // carrying the draft's stable Message-ID except the new id (the
    // previous copy included — no explicit pre-delete on top).
    let argv = fake.wait_for_invocations(2).expect("cleanup recorded");
    assert_eq!(
        &argv[0][5..],
        ["add", "-m", "Drafts", "--flag", "draft", "--json"]
    );
    assert_eq!(
        &argv[1][5..],
        ["list", "-m", "Drafts", "-p", "1", "-s", "100", "--json"]
    );
}

#[test]
fn save_draft_sweeps_stray_copies_by_message_id_two_phase() {
    // The envelope listing reports a stale copy of this draft's Message-ID
    // ("123.draft@tmail.local"): the sweep must delete it from Drafts and
    // then purge it from trash (ADR 0002 §D.4/§D.5).
    let fake = FakeHimalaya::spawn_full("ok", "draft-stray", "ok", "ok");
    let (backend, _dir) = backend_with_journal(&fake);
    block_quiet(backend.save_draft(ctx(), draft_snapshot(1, None)), 300).expect("save succeeds");
    let argv = fake.wait_for_invocations(5).expect("sweep recorded");
    assert_eq!(
        &argv[0][5..],
        ["add", "-m", "Drafts", "--flag", "draft", "--json"]
    );
    assert_eq!(
        &argv[1][5..],
        ["list", "-m", "Drafts", "-p", "1", "-s", "100", "--json"]
    );
    assert_eq!(
        &argv[2][5..],
        ["delete", "-m", "Drafts", "stray-1", "--json"]
    );
    assert_eq!(
        &argv[3][5..],
        ["list", "-m", "Archive", "-p", "1", "-s", "100", "--json"]
    );
    assert_eq!(
        &argv[4][5..],
        ["delete", "-m", "Archive", "stray-1", "--json"]
    );
}

/// A bespoke fake for ticket jmxd: `message add` yields a fresh id per
/// call (d1, then d2), `envelope` parking on a barrier file before
/// reporting both copies of the draft's Message-ID, and `message
/// delete` that only records. The shared fake's unused template mode
/// slots smuggle the barrier, state, and record paths (the template is
/// whole-script, so its own placeholders reused here). No trash role on
/// the backend under test, so a stray is one direct delete.
const SWEEP_BARRIER_SCRIPT: &str = r#"#!/usr/bin/env bash
set -u
ARGV_LOG="@SEND_MODE@"
STDIN_RECORD="@FLAG_MODE@"
BARRIER="@ENVELOPE_MODE@"
ADD_STATE="@MESSAGE_MODE@"

while ! mkdir "$ARGV_LOG.lock" 2>/dev/null; do sleep 0.01; done
printf '%s\0' "$@" >> "$ARGV_LOG"
printf '\n' >> "$ARGV_LOG"
rmdir "$ARGV_LOG.lock"
while ! mkdir "$STDIN_RECORD.lock" 2>/dev/null; do sleep 0.01; done
cat >> "$STDIN_RECORD"
rmdir "$STDIN_RECORD.lock"

SUB=""
OP=""
prev=""
for a in "$@"; do
  case "$prev" in message) OP="$a" ;; esac
  case "$a" in
    message) SUB="message" ;;
    envelope) SUB="envelope" ;;
  esac
  prev="$a"
done

if [ "$SUB" = "message" ] && [ "$OP" = "add" ]; then
  N=$(cat "$ADD_STATE" 2>/dev/null || echo 0)
  N=$((N+1))
  printf '%s' "$N" > "$ADD_STATE"
  if [ "$N" = "1" ]; then
    printf '%s' '{"id":"d1","sent":false}'
  else
    printf '%s' '{"id":"d2","sent":false}'
  fi
  exit 0
fi

if [ "$SUB" = "envelope" ]; then
  # The sweeper parks here (with its spawned keep captured) while the
  # later save confirms and publishes the newer copy.
  while [ ! -f "$BARRIER" ]; do sleep 0.02; done
  printf '%s' '{"envelopes":[{"id":"d1","messageId":"123.draft@tmail.local","inReplyTo":[],"flags":[],"subject":"one","from":[],"to":[],"date":null,"size":null,"hasAttachment":false},{"id":"d2","messageId":"123.draft@tmail.local","inReplyTo":[],"flags":[],"subject":"two","from":[],"to":[],"date":null,"size":null,"hasAttachment":false}],"nextPage":null,"total":2,"errors":[]}'
  exit 0
fi

if [ "$SUB" = "message" ] && [ "$OP" = "delete" ]; then
  printf '%s' '{"action":"moved"}'
  exit 0
fi

exit 0
"#;

/// Ticket jmxd, the reported construction replayed at the process
/// contract: save #1's sweep spawns (keep = d1) and parks on its
/// listing while save #2 confirms d2 and publishes it — save #2's own
/// sweep is skipped (ticket 8s0g). On release, sweep #1 — stale keep in
/// hand — must delete d1 (a true stray) and keep d2 (the registry's
/// newest): the journal then matches the server.
#[test]
fn a_stale_sweep_keep_deletes_only_the_genuinely_older_copy() {
    let dir = TempDir::new().expect("journal tempdir");
    let journal_dir = TempDir::new().expect("journal tempdir");
    let barrier: &'static str = Box::leak(
        dir.path()
            .join("barrier")
            .into_os_string()
            .into_string()
            .expect("UTF-8")
            .into_boxed_str(),
    );
    let add_state: &'static str = Box::leak(
        dir.path()
            .join("add-state")
            .into_os_string()
            .into_string()
            .expect("UTF-8")
            .into_boxed_str(),
    );
    // The argv/stdin record slots ride the send and flag modes (the
    // built-in constructor does not accept paths directly).
    let argv_log: &'static str = Box::leak(
        dir.path()
            .join("argv.log")
            .into_os_string()
            .into_string()
            .expect("UTF-8")
            .into_boxed_str(),
    );
    let stdin_record: &'static str = Box::leak(
        dir.path()
            .join("stdin.record")
            .into_os_string()
            .into_string()
            .expect("UTF-8")
            .into_boxed_str(),
    );
    let fake = FakeHimalaya::spawn_script_send(
        "unused-mailbox",
        barrier,
        add_state,
        stdin_record,
        argv_log,
        SWEEP_BARRIER_SCRIPT,
    );
    let backend = HimalayaCliBackend::new(
        fake.program().display().to_string(),
        Some(PathBuf::from(fake.config())),
        Some(String::from("probe")),
        aliases(&[("inbox", "INBOX"), ("drafts", "Drafts")]),
    )
    .with_journal(DraftJournal::open(journal_dir.path().to_path_buf()));

    // The whole construction lives in ONE runtime: the detached sweep
    // must stay parked while the next save runs and its publication
    // lands (a per-save `block` runtime would reap the parked sweep
    // with its runtime — the sweep would never reach the barrier).
    Runtime::new().expect("runtime").block_on(async {
        // Save #1: add -> d1, registry <- d1, sweep spawns with
        // keep = d1 and parks on the barrier.
        backend
            .save_draft(ctx(), draft_snapshot(1, None))
            .await
            .expect("save #1 succeeds");
        // Give the detached sweep its turn (its listing parks).
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let records = wait_for_records(Path::new(argv_log), 2)
            .await
            .expect("sweep #1 parked");
        assert_eq!(records.len(), 2, "add #1 + parked listing #1");

        // Save #2: add -> d2, registry <- d2, and its sweep is skipped
        // — sweep #1 still holds the single-sweep permit.
        backend
            .save_draft(ctx(), draft_snapshot(2, Some("d1")))
            .await
            .expect("save #2 succeeds");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let records = recorded_argv(Path::new(argv_log));
        assert_eq!(
            records.len(),
            3,
            "add #2 ran; sweep #2 was skipped while #1 is parked: {records:?}"
        );
        let listings = records
            .iter()
            .filter(|invocation| invocation.iter().any(|arg| arg == "envelope"))
            .count();
        assert_eq!(listings, 1, "exactly one sweep listing: {records:?}");

        // Release the listing: sweep #1 reads the registry (newest =
        // d2) right before each deletion.
        std::fs::write(barrier, b"go").expect("release barrier");
        let records = wait_for_records(Path::new(argv_log), 4)
            .await
            .expect("sweep #1 deletion recorded");
        assert_eq!(
            &records[3][5..],
            ["delete", "-m", "Drafts", "d1", "--json"],
            "the stale keep's own copy is a stray under the registry-newest rule"
        );
        // Give the (single-delete) sweep a moment to end, then prove
        // d2 was never targeted.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let records = recorded_argv(Path::new(argv_log));
        let deletes_d2 = records
            .iter()
            .any(|invocation| invocation.iter().any(|arg| arg == "d2"));
        assert!(
            !deletes_d2,
            "the newest confirmed copy must survive the stale sweep: {records:?}"
        );
    });
}

/// The bespoke script's argv protocol (NUL-separated args, one newline
/// per invocation), read straight from its own record path.
fn recorded_argv(path: &std::path::Path) -> Vec<Vec<String>> {
    let bytes = std::fs::read(path).unwrap_or_default();
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|invocation| !invocation.is_empty())
        .map(|invocation| {
            invocation
                .split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect()
        })
        .collect()
}

/// Poll until the bespoke script recorded `want` invocations (the same
/// wait contract as `FakeHimalaya::wait_for_invocations`), on the async
/// runtime so the detached sweep keeps running while we wait.
async fn wait_for_records(path: &std::path::Path, want: usize) -> Option<Vec<Vec<String>>> {
    for _ in 0..100 {
        let records = recorded_argv(path);
        if records.len() >= want {
            return Some(records);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    None
}

#[test]
fn save_draft_records_the_revision_before_any_remote_call() {
    // The `add` fails: the journal entry must still exist (ADR 0002 §D.1 —
    // a crash mid-save can lose nothing).
    let fake = FakeHimalaya::spawn_full("ok", "ok", "error-json", "ok");
    let (backend, dir) = backend_with_journal(&fake);
    let err = block(backend.save_draft(ctx(), draft_snapshot(1, None))).expect_err("add fails");
    assert!(matches!(err, BackendError::Command { .. }));
    let entries = DraftJournal::open(dir.path().to_path_buf())
        .load_all()
        .expect("journal readable");
    assert_eq!(entries.len(), 1, "the revision was recorded first");
    assert_eq!(entries[0].saved_revision, 0, "nothing was confirmed remote");
}

#[test]
fn save_draft_without_a_known_drafts_mailbox_is_rejected() {
    let fake = FakeHimalaya::spawn_ok();
    let dir = TempDir::new().expect("journal tempdir");
    let backend = HimalayaCliBackend::new(
        fake.program().display().to_string(),
        Some(PathBuf::from(fake.config())),
        Some(String::from("probe")),
        aliases(&[("inbox", "INBOX")]), // no drafts alias, no cached listing
    )
    .with_journal(DraftJournal::open(dir.path().to_path_buf()));
    let err =
        block(backend.save_draft(ctx(), draft_snapshot(1, None))).expect_err("no drafts mailbox");
    assert!(
        matches!(err, BackendError::InvalidRequest(ref msg) if msg.contains("drafts")),
        "{err:?}"
    );
    assert!(fake.argv().is_empty(), "nothing was spawned");
}

// ── Send (plan §14, Phase 7.1/7.2) ───────────────────────────────────────

use tmail::domain::{OutboundMessage, OutgoingContent};

/// Backend with the configured account identity, as the real wiring builds
/// it (the `From` of outgoing mail).
fn backend_with_identity(fake: &FakeHimalaya) -> HimalayaCliBackend {
    let backend = HimalayaCliBackend::new(
        fake.program().display().to_string(),
        Some(PathBuf::from(fake.config())),
        Some(String::from("probe")),
        send_aliases(),
    );
    backend.with_account_identity(
        Some(String::from("probe@tmail.local")),
        Some(String::from("Tmail Probe")),
    )
}

fn outbound() -> OutboundMessage {
    OutboundMessage::from_fields(
        "Ada Lovelace <ada@example.org>",
        "",
        "",
        OutgoingContent {
            subject: String::from("Hello again"),
            body: String::from("Body line one.\nBody line two.\n"),
            in_reply_to: None,
            references: None,
        },
        Some(String::from("<123.send@tmail.local>")),
    )
    .expect("valid recipients")
}

fn outbound_with_bcc() -> OutboundMessage {
    OutboundMessage::from_fields(
        "Ada Lovelace <ada@example.org>, bob@example.org",
        "Carol <carol@example.org>",
        "Hidden One <one@hidden.example>, two@hidden.example",
        OutgoingContent {
            subject: String::from("Hello again"),
            body: String::from("Body line one.\nBody line two.\n"),
            in_reply_to: None,
            references: None,
        },
        Some(String::from("<123.send@tmail.local>")),
    )
    .expect("valid recipients")
}

#[test]
fn send_pipes_the_serialized_message_on_stdin_with_exact_argv() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    let outcome =
        block(backend_with_identity(&fake).send_message(ctx(), outbound())).expect("send succeeds");
    assert_eq!(outcome, tmail::domain::SendOutcome::Sent);
    assert_eq!(
        fake.argv(),
        vec![vec![
            "-c".to_string(),
            fake.config().display().to_string(),
            "-a".to_string(),
            "probe".to_string(),
            "message".to_string(),
            "send".to_string(),
            "--json".to_string(),
        ]]
    );
    // The piped bytes are the full RFC 5322 message (CRLF wire format,
    // library-ordered headers).
    let stdin = fake.stdin_bytes();
    let text = String::from_utf8(stdin).expect("serialized mail is UTF-8");
    assert!(text.contains("To: \"Ada Lovelace\" <ada@example.org>"));
    assert!(text.contains("Subject: Hello again"));
    assert!(text.contains("Message-ID: <123.send@tmail.local>"));
    assert!(text.contains("Body line one."));
}

/// Ticket kws6: sends that carry blind recipients deliver through the
/// explicit `smtp send` envelope — the account email is the reverse path
/// and every To/Cc/Bcc email a `--rcpt-to` forward path in header order —
/// while the piped bytes never market the Bcc list. Only the validated
/// email values ride argv; display names stay out of the envelope, and
/// the same success JSON makes the outcome identical to a normal send.
/// Because `smtp send` has no save-copy support, a definite success is
/// completed by appending the delivered bytes to the Sent mailbox
/// (review.md finding 1) — the second recorded invocation.
#[test]
fn send_with_bcc_uses_the_explicit_smtp_envelope_and_no_bcc_header() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    let message = outbound_with_bcc();
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), message)).expect("sent");
    assert_eq!(outcome, tmail::domain::SendOutcome::Sent);
    assert_eq!(
        fake.argv(),
        vec![
            vec![
                "-c".to_string(),
                fake.config().display().to_string(),
                "-a".to_string(),
                "probe".to_string(),
                "smtp".to_string(),
                "send".to_string(),
                "-f".to_string(),
                "probe@tmail.local".to_string(),
                "-t".to_string(),
                "ada@example.org".to_string(),
                "-t".to_string(),
                "bob@example.org".to_string(),
                "-t".to_string(),
                "carol@example.org".to_string(),
                "-t".to_string(),
                "one@hidden.example".to_string(),
                "-t".to_string(),
                "two@hidden.example".to_string(),
                "--json".to_string(),
            ],
            vec![
                "-c".to_string(),
                fake.config().display().to_string(),
                "-a".to_string(),
                "probe".to_string(),
                "message".to_string(),
                "add".to_string(),
                "-m".to_string(),
                "Sent".to_string(),
                "--json".to_string(),
            ]
        ]
    );
    let stdin = fake.stdin_bytes();
    let text = String::from_utf8(stdin).expect("serialized mail is UTF-8");
    // The visible recipients and body still reach the wire, the blind
    // list never does (header or body leak alike). The same message is
    // also piped again for the Sent append — the record holds both runs.
    assert!(
        text.contains("To: \"Ada Lovelace\" <ada@example.org>"),
        "{text}"
    );
    assert!(text.contains("carol@example.org"), "{text}");
    assert!(text.contains("Body line one."));
    assert!(
        text.lines().all(|line| !line.starts_with("Bcc:")),
        "a Bcc header reached the transmitted payload:\n{text}"
    );
    assert!(
        !text.contains("hidden.example"),
        "a blind address reached the transmitted payload:\n{text}"
    );
    assert_eq!(
        text.matches("Message-ID: <123.send@tmail.local>").count(),
        2,
        "the delivered message is piped once to smtp send and once to the Sent append"
    );
}

/// Review.md finding 1: the Sent append failing after a definite
/// delivery must not swallow the copy loss — the outcome becomes
/// `SentButCopyFailed` (delivery happened; the retry warning covers the
/// missing copy) and carries the CLI's failure detail.
#[test]
fn a_failing_sent_copy_of_a_delivered_bcc_send_is_not_quiet() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "error-json", "ok", "ok");
    let message = outbound_with_bcc();
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), message)).expect("sent");
    match outcome {
        tmail::domain::SendOutcome::SentButCopyFailed { code, detail } => {
            assert_eq!(code, Some(1));
            assert!(detail.contains("no such message"), "{detail}");
        }
        other => panic!("expected SentButCopyFailed, got {other:?}"),
    }
}

/// A non-Bcc send keeps the plain `message send` route untouched — no
/// extra append, whatever the account's save-copy policy does.
#[test]
fn bcc_free_sends_run_one_invocation_only() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    let outcome =
        block(backend_with_identity(&fake).send_message(ctx(), outbound())).expect("send succeeds");
    assert_eq!(outcome, tmail::domain::SendOutcome::Sent);
    assert_eq!(fake.argv().len(), 1, "{:#?}", fake.argv());
}

/// Ticket kws6: the explicit-envelope branch feeds the same Phase 0
/// classification — a pre-delivery dial failure stays safe to retry and
/// a DATA-phase EOF stays ambiguous — so duplicate-send handling works
/// for Bcc mail exactly like for the plain send path.
#[test]
fn bcc_send_outcomes_follow_the_phase_0_characterization() {
    let predelivery = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "predelivery");
    let outcome =
        block(backend_with_identity(&predelivery).send_message(ctx(), outbound_with_bcc()))
            .expect("classified");
    assert!(
        matches!(
            outcome,
            tmail::domain::SendOutcome::FailedBeforeDelivery { .. }
        ),
        "{outcome:?}"
    );

    let ambiguous = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ambiguous");
    let outcome = block(backend_with_identity(&ambiguous).send_message(ctx(), outbound_with_bcc()))
        .expect("classified");
    assert!(
        matches!(outcome, tmail::domain::SendOutcome::Unknown { .. }) && outcome.is_ambiguous(),
        "{outcome:?}"
    );
}

/// Acceptance (plan §19 Phase 7): integration fixtures parse the sent
/// output back into the expected headers/body. The bytes on the wire are
/// parsed with `mail-parser` — the library inside Himalaya — through the
/// same production mapping path.
#[cfg(feature = "test-fixtures")]
#[test]
fn sent_output_parses_back_into_expected_headers_and_body() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    block(backend_with_identity(&fake).send_message(ctx(), outbound())).expect("sent");
    let sent = tmail::backend::himalaya::fixtures::parse_raw_message(
        &fake.stdin_bytes(),
        "Sent",
        "sent-1",
    );
    assert_eq!(sent.headers.subject, "Hello again");
    assert_eq!(sent.headers.from.len(), 1);
    assert_eq!(sent.headers.from[0].display(), "Tmail Probe");
    assert_eq!(sent.headers.from[0].email, "probe@tmail.local");
    assert_eq!(sent.headers.to.len(), 1);
    assert_eq!(sent.headers.to[0].display(), "Ada Lovelace");
    assert_eq!(
        sent.headers.message_id.as_deref(),
        Some("123.send@tmail.local")
    );
    // mail-builder writes CRLF line endings on the wire (RFC 5322).
    assert_eq!(
        sent.plain_body.as_deref(),
        Some("Body line one.\r\nBody line two.\r\n")
    );
}

#[cfg(feature = "test-fixtures")]
#[test]
fn sent_reply_headers_parse_back_into_the_wire_format() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    let message = OutboundMessage {
        content: OutgoingContent {
            in_reply_to: Some(String::from("6053432595490343824@tmail.local")),
            references: Some(String::from(
                "6053432595490343824@tmail.local 111@tmail.local",
            )),
            ..outbound().content
        },
        ..outbound()
    };
    block(backend_with_identity(&fake).send_message(ctx(), message)).expect("sent");
    let sent = tmail::backend::himalaya::fixtures::parse_raw_message(
        &fake.stdin_bytes(),
        "Sent",
        "sent-1",
    );
    assert_eq!(
        sent.headers.in_reply_to.as_deref(),
        Some("6053432595490343824@tmail.local")
    );
    assert_eq!(
        sent.headers.references.as_deref(),
        Some("6053432595490343824@tmail.local 111@tmail.local")
    );
}

#[test]
fn send_outcomes_follow_the_phase_0_characterization() {
    // Exit 0 → Sent.
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), outbound())).unwrap();
    assert_eq!(outcome, tmail::domain::SendOutcome::Sent);
    // Dead port → FailedBeforeDelivery (nothing transmitted, retry safe).
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "predelivery");
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), outbound())).unwrap();
    assert!(matches!(
        outcome,
        tmail::domain::SendOutcome::FailedBeforeDelivery { code: Some(1), .. }
    ));
    assert!(!outcome.is_ambiguous());
    // DATA-phase EOF → Unknown (may already be delivered).
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ambiguous");
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), outbound())).unwrap();
    assert!(matches!(
        outcome,
        tmail::domain::SendOutcome::Unknown { code: Some(1), .. }
    ));
    assert!(outcome.is_ambiguous());
    // Anything unclassifiable → conservatively Unknown.
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "unclassifiable");
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), outbound())).unwrap();
    assert!(matches!(
        outcome,
        tmail::domain::SendOutcome::Unknown { .. }
    ));
}

#[test]
fn a_partial_envelope_page_keeps_the_items_it_listed() {
    // Exit 3 with an `errors` array: one unreadable envelope must not
    // discard the rest of the page.
    let fake = FakeHimalaya::spawn("ok", "partial-exit3");
    let page = block(backend(&fake, Some("probe")).list_messages(ctx(), page_request("INBOX", 0)))
        .expect("a partial page is still a page");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].subject, "Kept");
    assert_eq!(page.total, Some(2));
}

#[test]
fn a_partial_bulk_write_reports_the_failed_ids() {
    // The other ids were flagged; the failure is reported as a
    // non-retryable partial outcome (retrying would repeat the rest).
    let fake = FakeHimalaya::spawn_full("ok", "ok", "ok", "partial-exit3");
    let err = block(backend(&fake, Some("probe")).set_read_bulk(
        ctx(),
        vec![locator("INBOX", "env-1"), locator("INBOX", "env-2")],
        true,
    ))
    .expect_err("one id failed");
    match err {
        BackendError::Partial { error_code, detail } => {
            assert_eq!(error_code.as_deref(), Some("message-not-found"));
            assert!(detail.contains("env-2"), "{detail}");
        }
        other => panic!("expected a partial outcome, got {other:?}"),
    }
}

#[test]
fn a_single_item_partial_failure_reaches_the_ui() {
    // One id asked: its failure is the operation's failure, with the
    // stable code attached.
    let fake = FakeHimalaya::spawn_full("ok", "ok", "ok", "partial-exit3");
    let err = block(backend(&fake, Some("probe")).set_read(ctx(), locator("INBOX", "env-2"), true))
        .expect_err("the requested message failed");
    match err {
        BackendError::Partial { error_code, detail } => {
            assert_eq!(error_code.as_deref(), Some("message-not-found"));
            assert!(detail.contains("env-2"), "{detail}");
        }
        other => panic!("expected a partial outcome, got {other:?}"),
    }
}

#[test]
fn send_exit_three_receipts_map_to_their_outcomes() {
    use tmail::domain::SendOutcome;

    // Delivered but the copy failed: ambiguous, never a safe retry.
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "sent-copy-failed");
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), outbound())).unwrap();
    assert!(matches!(
        outcome,
        SendOutcome::SentButCopyFailed { code: Some(3), .. }
    ));
    assert!(outcome.is_ambiguous());
    assert!(outcome.detail().contains("mailbox-not-found"));

    // Queued by a sync engine: accepted, not delivered, retry duplicates.
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "queued");
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), outbound())).unwrap();
    assert!(matches!(outcome, SendOutcome::Unknown { .. }));
    assert!(outcome.is_ambiguous());

    // A refused recipient reached nobody: safe to retry.
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "refused");
    let outcome = block(backend_with_identity(&fake).send_message(ctx(), outbound())).unwrap();
    assert!(matches!(
        outcome,
        SendOutcome::FailedBeforeDelivery { code: Some(3), .. }
    ));
    assert!(!outcome.is_ambiguous());
    assert!(outcome.detail().contains("recipient-refused"));
}

#[test]
fn send_without_an_account_identity_is_refused_before_spawning() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    let backend = backend(&fake, Some("probe")); // no identity configured
    let err = block(backend.send_message(ctx(), outbound())).expect_err("no From identity");
    assert!(matches!(err, BackendError::InvalidRequest(ref msg) if msg.contains("email")));
    assert!(fake.argv().is_empty(), "nothing was spawned");
}

#[test]
fn send_without_recipients_is_refused_before_spawning() {
    let fake = FakeHimalaya::spawn_send("ok", "ok", "ok", "ok", "ok");
    let message = OutboundMessage::from_fields("", "", "", OutgoingContent::default(), None)
        .expect_err("no recipients");
    assert!(
        matches!(message, tmail::domain::SendBlocker::NoRecipients),
        "the blocker fires before the backend is reached"
    );
    // Defense in depth: a hand-built recipient-free message is refused too.
    let message = OutboundMessage {
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        content: OutgoingContent::default(),
        message_id: None,
        attachments: Vec::new(),
    };
    let err =
        block(backend_with_identity(&fake).send_message(ctx(), message)).expect_err("no rcpt");
    assert!(matches!(err, BackendError::InvalidRequest(ref msg) if msg.contains("recipients")));
    assert!(fake.argv().is_empty(), "nothing was spawned");
}

// ── Attachment saves (plan §15, Phase 8.4) ────────────────────────────────

use tmail::backend::AttachmentRequest;

fn save_request(filename: Option<&str>, dir: Option<PathBuf>) -> AttachmentRequest {
    AttachmentRequest {
        locator: locator("INBOX", "env-1"),
        part_id: 3,
        filename: filename.map(String::from),
        dir,
    }
}

#[test]
fn attachment_save_downloads_into_a_private_tempdir_then_lands_in_the_dest() {
    let fake = FakeHimalaya::spawn_attachment("ok");
    let dest = tempfile::TempDir::new().expect("dest dir");
    let request = save_request(Some("report.pdf"), Some(dest.path().to_path_buf()));
    let saved = block(backend(&fake, Some("probe")).save_attachment(ctx(), request))
        .expect("save succeeds");
    assert_eq!(saved, dest.path().join("report.pdf"));
    let bytes = std::fs::read(&saved).expect("saved file");
    assert_eq!(bytes, b"PDF-PAYLOAD-01", "exact bytes land");

    // One invocation, exact argv except the private tempdir name, which is
    // Tmail-generated and unpredictable by design. The directory travels as
    // a single argv entry (never shell-split).
    let argv = &fake.argv();
    assert_eq!(argv.len(), 1);
    let argv = &argv[0];
    let (head, rest) = argv.split_at(8);
    assert_eq!(
        head,
        vec![
            "-c",
            fake.config().display().to_string().as_str(),
            "-a",
            "probe",
            "attachment",
            "download",
            "-m",
            "INBOX",
        ]
    );
    assert_eq!(argv[8], "-d");
    let download_dir = Path::new(&argv[9]);
    assert!(download_dir.is_absolute(), "tempdir path is absolute");
    assert_eq!(&argv[10..], &["env-1", "3", "--json"]);
    // The row's reported path resolved inside the requested tempdir.
    let _ = rest;
}

#[test]
fn attachment_save_uses_the_part_id_mapped_from_message_read() {
    // Regression: `message read` reports 0-based part indexes while
    // `attachment download` expects the 1-based id (`part index + 1`).
    // A save driven by a mapped attachment — no hand-built part id —
    // must ask for the id himalaya actually serves.
    let fake = FakeHimalaya::spawn_attachment("ok");
    let backend = backend(&fake, Some("probe"));
    let message =
        block(backend.get_message(ctx(), locator("INBOX", "env-1"))).expect("read succeeds");
    let attachment = message.attachments.first().expect("fixture attachment");
    assert_eq!(attachment.part_id, 2, "fixture part index 1 → id 2");
    let dest = tempfile::TempDir::new().expect("dest dir");
    let request = AttachmentRequest {
        locator: MessageLocator {
            mailbox: message.mailbox_id.clone(),
            id: message.id.clone(),
            message_id: message.headers.message_id.clone(),
        },
        part_id: attachment.part_id,
        filename: attachment.name.clone(),
        dir: Some(dest.path().to_path_buf()),
    };
    let saved = block(backend.save_attachment(ctx(), request)).expect("save succeeds");
    assert_eq!(saved, dest.path().join("fake.pdf"));
    assert_eq!(std::fs::read(&saved).unwrap(), b"PDF-PAYLOAD-01");

    // The download argv carries the mapped 1-based id, and the fake's
    // echoed row id is what `find_row` matched.
    let argv = fake.argv();
    let download = argv.last().expect("download invocation");
    assert_eq!(&download[download.len() - 3..], &["env-1", "2", "--json"]);
}

#[test]
fn attachment_save_never_silently_overwrites() {
    let fake = FakeHimalaya::spawn_attachment("ok");
    let dest = tempfile::TempDir::new().expect("dest dir");
    let dir = dest.path().to_path_buf();
    // The name is already taken: a previous download must survive.
    std::fs::write(dir.join("report.pdf"), b"PREVIOUS").expect("seed collision");

    let backend = backend(&fake, Some("probe"));
    let first =
        block(backend.save_attachment(ctx(), save_request(Some("report.pdf"), Some(dir.clone()))))
            .expect("first save");
    assert_eq!(first, dir.join("report (1).pdf"));
    let second =
        block(backend.save_attachment(ctx(), save_request(Some("report.pdf"), Some(dir.clone()))))
            .expect("second save");
    assert_eq!(second, dir.join("report (2).pdf"));

    // The previous download is untouched; the new files carry the payload.
    assert_eq!(std::fs::read(dir.join("report.pdf")).unwrap(), b"PREVIOUS");
    assert_eq!(
        std::fs::read(dir.join("report (1).pdf")).unwrap(),
        b"PDF-PAYLOAD-01"
    );
    assert_eq!(
        std::fs::read(dir.join("report (2).pdf")).unwrap(),
        b"PDF-PAYLOAD-01"
    );
}

#[test]
fn attachment_save_reduces_hostile_filenames_to_one_component() {
    // The MIME metadata claims `../../evil.bin`. Tmail must not escape the
    // destination: only the final component may land there.
    let fake = FakeHimalaya::spawn_attachment("traversal");
    let dest = tempfile::TempDir::new().expect("dest dir");
    let dir = dest.path().to_path_buf();
    let saved = block(backend(&fake, Some("probe")).save_attachment(
        ctx(),
        save_request(Some("../../evil.bin"), Some(dir.clone())),
    ))
    .expect("save succeeds");
    assert_eq!(saved, dir.join("evil.bin"));
    assert_eq!(std::fs::read(&saved).unwrap(), b"EVIL-PAYLOAD");
    // Nothing escaped upward.
    assert!(
        !dest.path().parent().unwrap().join("evil.bin").exists(),
        "no traversal outside the destination"
    );
}

#[test]
fn attachment_save_without_a_request_name_uses_the_mime_row_name() {
    // The request carries no name: the download row's MIME filename fills
    // in (both are display names, reduced to one component before use).
    let fake = FakeHimalaya::spawn_attachment("ok");
    let dest = tempfile::TempDir::new().expect("dest dir");
    let saved = block(
        backend(&fake, Some("probe"))
            .save_attachment(ctx(), save_request(None, Some(dest.path().to_path_buf()))),
    )
    .expect("save succeeds");
    assert_eq!(saved, dest.path().join("report.pdf"));
    // The pure part-id fallback (no request name, no row name) is pinned
    // by the adapter's unit tests for `destination_component`.
}

#[test]
fn attachment_save_explicit_dir_wins_over_the_configured_one() {
    let fake = FakeHimalaya::spawn_attachment("ok");
    let dest = tempfile::TempDir::new().expect("dest dir");
    // The config would point elsewhere; the request's dir wins.
    let backend = backend(&fake, Some("probe"))
        .with_downloads_dir(Some(PathBuf::from("/definitely/not/this")));
    let saved = block(backend.save_attachment(
        ctx(),
        save_request(Some("report.pdf"), Some(dest.path().to_path_buf())),
    ))
    .expect("save succeeds");
    assert_eq!(saved, dest.path().join("report.pdf"));
    assert_eq!(std::fs::read(&saved).unwrap(), b"PDF-PAYLOAD-01");
}

#[test]
fn attachment_save_fails_safely_on_bad_output() {
    // Row for the wrong part id.
    let fake = FakeHimalaya::spawn_attachment("wrong-row");
    let dest = tempfile::TempDir::new().expect("dest dir");
    let err = block(backend(&fake, Some("probe")).save_attachment(
        ctx(),
        save_request(Some("report.pdf"), Some(dest.path().to_path_buf())),
    ))
    .expect_err("no row for part 3");
    assert!(matches!(err, BackendError::InvalidOutput(ref msg) if msg.contains("part 3")));

    // Row without an output path.
    let fake = FakeHimalaya::spawn_attachment("no-path");
    let err = block(backend(&fake, Some("probe")).save_attachment(
        ctx(),
        save_request(Some("report.pdf"), Some(dest.path().to_path_buf())),
    ))
    .expect_err("no path in row");
    assert!(matches!(err, BackendError::InvalidOutput(ref msg) if msg.contains("no output path")));

    // Himalaya reports a failure.
    let fake = FakeHimalaya::spawn_attachment("error-json");
    let err = block(backend(&fake, Some("probe")).save_attachment(
        ctx(),
        save_request(Some("report.pdf"), Some(dest.path().to_path_buf())),
    ))
    .expect_err("download failed");
    assert!(
        matches!(err, BackendError::Command { ref detail, .. } if detail.contains("no such attachment"))
    );
}

// ── Wizard credential test (ADR 0003 §3.4/W7) ────────────────────────────

use tmail::app::effect::Effect;
use tmail::app::operation::{
    AccountOperation, MailOperation, OperationKind, OperationOrigin, OperationOutcome,
};
use tmail::app::wizard::DraftAccountConfig;
use tmail::config::write::{DraftAccount, SecretStorage};
use tmail::runtime::tasks::OperationManager;

/// The draft the wizard carries into the credential test.
fn wizard_draft(name: &str) -> DraftAccountConfig {
    DraftAccount {
        name: name.to_string(),
        email: String::from("user@gmail.com"),
        display_name: Some(String::from("Test User")),
        imap_server: String::from("imaps://imap.gmail.com:993"),
        imap_starttls: false,
        smtp_server: String::from("smtps://smtp.gmail.com:465"),
        smtp_starttls: false,
        username: String::from("user@gmail.com"),
        secret: SecretStorage::Raw(String::from("app-password")),
        aliases: Vec::new(),
    }
}

/// Builds the manager the main loop uses, pointed at the fake himalaya,
/// runs the TestAccount effect to completion, and returns its outcome.
fn run_test_account(
    fake: &FakeHimalaya,
    draft: DraftAccountConfig,
    cancellation: CancellationToken,
) -> Result<OperationOutcome, Box<tmail::app::operation::OperationFailure>> {
    block(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let manager = OperationManager::new(
            std::sync::Arc::new(backend(fake, Some("probe"))),
            std::sync::Arc::new(tmail::backend::SystemOpener),
            std::sync::Arc::new(tmail::backend::SystemNotifier),
            std::sync::Arc::new(tmail::discovery::FakeDiscoverer),
            std::sync::Arc::new(tmail::backend::himalaya::HimalayaAccountTester::new(
                fake.program().display().to_string(),
            )),
            None,
            tx,
        );
        let effect = Effect {
            id: OperationId(77),
            origin: OperationOrigin::Foreground,
            kind: OperationKind::Account(AccountOperation::TestAccount {
                draft: Box::new(draft),
            }),
        };
        let ctx = RequestContext {
            operation: effect.id,
            cancellation,
        };
        manager.launch(effect, ctx);
        let result = rx.recv().await.expect("result for the launched effect");
        result.outcome.map_err(Box::new)
    })
}

#[test]
fn wizard_test_account_runs_the_real_plumbing_and_cleans_up() {
    let fake = FakeHimalaya::spawn("ok", "ok");
    let outcome = run_test_account(&fake, wizard_draft("gmail"), CancellationToken::new());

    match outcome.expect("the test succeeds") {
        OperationOutcome::TestAccountCompleted { mailboxes } => {
            let names: Vec<String> = mailboxes.iter().map(|m| m.name.clone()).collect();
            assert_eq!(
                names,
                vec![
                    String::from("INBOX"),
                    String::from("Archive"),
                    String::from("Sent"),
                ],
                "the canned listing from the fake himalaya"
            );
            assert!(
                mailboxes.iter().all(|m| m.role.is_none()),
                "the default fake reports no SPECIAL-USE attributes: {mailboxes:?}"
            );
        }
        other => panic!("expected a TestAccountCompleted payload, got {other:?}"),
    }

    // The invocation used a temporary 0600 config (not the fake's stub
    // config), the draft account name, and the plain mailbox list argv —
    // followed by the best-effort SPECIAL-USE read (issue m0wh).
    let invocations = fake.argv();
    assert_eq!(invocations.len(), 2, "mailbox list, then imap list");
    let argv = &invocations[0];
    assert_eq!(argv[0], "-c");
    let temp_config = PathBuf::from(&argv[1]);
    assert!(
        temp_config
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .starts_with("tmail-wizard-"),
        "the test runs against a tmail-wizard temp config: {temp_config:?}"
    );
    assert_eq!(
        &argv[2..7],
        &[
            "-a".to_string(),
            "gmail".to_string(),
            "mailbox".to_string(),
            "list".to_string(),
            "--json".to_string()
        ]
    );
    assert_eq!(
        &invocations[1],
        &[
            "-c".to_string(),
            temp_config.display().to_string(),
            "-a".to_string(),
            "gmail".to_string(),
            "imap".to_string(),
            "list".to_string(),
            "--all".to_string(),
            "--json".to_string(),
        ],
        "the special-use read shares the temp config"
    );
    assert!(
        !temp_config.exists(),
        "the temp config is deleted after the run (no credential left behind)"
    );
}

#[test]
fn wizard_test_account_carries_the_server_reported_special_use() {
    // The failure class from the report (issue m0wh): localized special
    // folders no name candidate list knows. The fake's `imap list` rows
    // carry the RFC 6154 attributes, and the payload surfaces the roles.
    let fake = FakeHimalaya::spawn_script_imap("special", "ok", "ok", "ok", "special");
    let outcome = run_test_account(&fake, wizard_draft("gmail"), CancellationToken::new());

    match outcome.expect("the test succeeds") {
        OperationOutcome::TestAccountCompleted { mailboxes } => {
            let roles: Vec<(String, String)> = mailboxes
                .iter()
                .filter_map(|m| m.role.map(|role| (role, m.name.clone())))
                .map(|(role, name)| (format!("{role:?}"), name))
                .collect();
            assert!(
                roles.contains(&("Trash".to_string(), "Odstraněné".to_string())),
                "the server-attributed trash must reach the payload: {roles:?}"
            );
            assert!(
                roles.contains(&("Drafts".to_string(), "Koncepty".to_string())),
                "the server-attributed drafts must reach the payload: {roles:?}"
            );
        }
        other => panic!("expected a TestAccountCompleted payload, got {other:?}"),
    }
}

#[test]
fn wizard_test_account_survives_a_failed_special_use_read() {
    // An older himalaya binary without the `imap` subcommand (or a
    // server without SPECIAL-USE) must not fail a test that already
    // passed: the roles degrade to None and name heuristics apply.
    let fake = FakeHimalaya::spawn_imap("error-json");
    let outcome = run_test_account(&fake, wizard_draft("gmail"), CancellationToken::new());

    match outcome.expect("the test succeeds") {
        OperationOutcome::TestAccountCompleted { mailboxes } => {
            assert_eq!(mailboxes.len(), 3);
            assert!(mailboxes.iter().all(|m| m.role.is_none()));
        }
        other => panic!("expected a TestAccountCompleted payload, got {other:?}"),
    }
}

#[test]
fn wizard_test_account_failure_is_a_sanitized_structural_failure() {
    let fake = FakeHimalaya::spawn("error-json", "ok");
    let outcome = run_test_account(&fake, wizard_draft("gmail"), CancellationToken::new());

    let failure = outcome.expect_err("the failing fake fails the test");
    assert_eq!(failure.code, Some(1));
    assert!(
        failure.detail.contains("account not found"),
        "the failure detail surfaces himalaya's error: {failure:?}"
    );
    assert!(
        !failure.detail.contains("app-password"),
        "no secret ever appears in the failure detail"
    );
}

#[test]
fn wizard_test_account_cancellation_suppresses_the_result() {
    let fake = FakeHimalaya::spawn("ok", "ok");
    let token = CancellationToken::new();
    let draft = wizard_draft("gmail");

    block(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let manager = OperationManager::new(
            std::sync::Arc::new(backend(&fake, Some("probe"))),
            std::sync::Arc::new(tmail::backend::SystemOpener),
            std::sync::Arc::new(tmail::backend::SystemNotifier),
            std::sync::Arc::new(tmail::discovery::FakeDiscoverer),
            std::sync::Arc::new(tmail::backend::himalaya::HimalayaAccountTester::new(
                fake.program().display().to_string(),
            )),
            None,
            tx,
        );
        // Cancel before launch: the run selects on the token and reports
        // Cancelled, which the manager suppresses — no result, no state
        // mutation (plan §11).
        token.cancel();
        let effect = Effect {
            id: OperationId(78),
            origin: OperationOrigin::Foreground,
            kind: OperationKind::Account(AccountOperation::TestAccount {
                draft: Box::new(draft),
            }),
        };
        let ctx = RequestContext {
            operation: effect.id,
            cancellation: token,
        };
        manager.launch(effect, ctx);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await;
        assert!(
            result.is_err() || result.expect("recv").is_none(),
            "a cancelled credential test must never produce a result"
        );
    });
}

#[test]
fn wizard_save_account_operation_reports_the_saved_file() {
    let fake = FakeHimalaya::spawn("ok", "ok");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    let draft = wizard_draft("gmail");

    block(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let manager = OperationManager::new(
            std::sync::Arc::new(backend(&fake, Some("probe"))),
            std::sync::Arc::new(tmail::backend::SystemOpener),
            std::sync::Arc::new(tmail::backend::SystemNotifier),
            std::sync::Arc::new(tmail::discovery::FakeDiscoverer),
            std::sync::Arc::new(tmail::backend::himalaya::HimalayaAccountTester::new(
                fake.program().display().to_string(),
            )),
            None,
            tx,
        );
        let effect = Effect {
            id: OperationId(79),
            origin: OperationOrigin::Foreground,
            kind: OperationKind::Account(AccountOperation::SaveAccount {
                path: path.clone(),
                draft: Box::new(draft),
                create: Vec::new(),
            }),
        };
        let ctx = RequestContext {
            operation: effect.id,
            cancellation: CancellationToken::new(),
        };
        manager.launch(effect, ctx);
        let result = rx.recv().await.expect("result");
        match result.outcome.expect("save succeeds") {
            OperationOutcome::AccountSaved {
                path: saved,
                created,
                permissions_warning,
                created_mailboxes,
            } => {
                assert_eq!(saved, path);
                assert!(created);
                assert_eq!(permissions_warning, None);
                assert!(created_mailboxes.is_empty(), "nothing requested");
            }
            other => panic!("expected AccountSaved, got {other:?}"),
        }
    });

    // The file really holds the account (the merge ran in the manager).
    let text = std::fs::read_to_string(dir.path().join("config.toml")).expect("written");
    assert!(text.contains("[accounts.gmail]"));
    assert!(text.contains("imap.sasl.plain.password.raw"));
}

#[test]
fn wizard_save_account_provisions_missing_special_mailboxes() {
    // The bare-Dovecot class (issue txps): the listing had Inbox only,
    // so the confirm step queues canonical folders for creation. The
    // manager creates them first (the fake records every success) and
    // only the server-confirmed names join the alias table.
    let fake = FakeHimalaya::spawn("ok", "ok");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    let mut draft = wizard_draft("gmail");
    draft.aliases = vec![
        (String::from("inbox"), String::from("INBOX")),
        (String::from("archive"), String::from("Archive")),
        (String::from("sent"), String::from("Sent")),
    ];

    block(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let manager = OperationManager::new(
            std::sync::Arc::new(backend(&fake, Some("probe"))),
            std::sync::Arc::new(tmail::backend::SystemOpener),
            std::sync::Arc::new(tmail::backend::SystemNotifier),
            std::sync::Arc::new(tmail::discovery::FakeDiscoverer),
            std::sync::Arc::new(tmail::backend::himalaya::HimalayaAccountTester::new(
                fake.program().display().to_string(),
            )),
            None,
            tx,
        );
        let effect = Effect {
            id: OperationId(80),
            origin: OperationOrigin::Foreground,
            kind: OperationKind::Account(AccountOperation::SaveAccount {
                path: path.clone(),
                draft: Box::new(draft),
                create: vec![
                    (String::from("drafts"), String::from("Drafts")),
                    (String::from("trash"), String::from("Trash")),
                ],
            }),
        };
        let ctx = RequestContext {
            operation: effect.id,
            cancellation: CancellationToken::new(),
        };
        manager.launch(effect, ctx);
        let result = rx.recv().await.expect("result");
        match result.outcome.expect("save succeeds") {
            OperationOutcome::AccountSaved {
                created_mailboxes, ..
            } => {
                assert_eq!(
                    created_mailboxes,
                    vec![String::from("Drafts"), String::from("Trash")],
                    "the server-confirmed creations ride the outcome"
                );
            }
            other => panic!("expected AccountSaved, got {other:?}"),
        }

        // The provisioning really ran: `imap create` per queued name,
        // then the verification listing.
        let invocations = fake.argv();
        let creates: Vec<&Vec<String>> = invocations
            .iter()
            .filter(|argv| argv.contains(&String::from("create")))
            .collect();
        assert_eq!(creates.len(), 2, "one create per queued folder");
        let verification = invocations
            .iter()
            .find(|argv| {
                argv.contains(&String::from("list")) && !argv.contains(&String::from("imap"))
            })
            .expect("the verification listing ran");
        assert!(
            verification.contains(&String::from("mailbox")),
            "the verification uses the shared listing: {verification:?}"
        );
    });

    // The saved account carries aliases for the provisioned folders.
    let text = std::fs::read_to_string(dir.path().join("config.toml")).expect("written");
    assert!(text.contains("mailbox.alias.drafts = \"Drafts\""), "{text}");
    assert!(text.contains("mailbox.alias.trash = \"Trash\""), "{text}");
}

#[test]
fn wizard_save_account_aborts_when_provisioning_fails() {
    // Review finding 44: the runtime comment claimed non-cancelled
    // provisioning failures degrade to "none created" and the save
    // proceeds; the code actually aborts the save. Pin the real
    // behavior: inside provisioning, per-folder create refusals degrade,
    // but a failure of the final verification listing makes
    // `ensure_mailboxes` return Err — which aborts the whole save.
    // The fake errors one `mailbox list` so the verification fails.
    let fake = FakeHimalaya::spawn_full("error-json", "ok", "ok", "ok");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");

    let outcome = block(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let manager = OperationManager::new(
            std::sync::Arc::new(backend(&fake, Some("probe"))),
            std::sync::Arc::new(tmail::backend::SystemOpener),
            std::sync::Arc::new(tmail::backend::SystemNotifier),
            std::sync::Arc::new(tmail::discovery::FakeDiscoverer),
            std::sync::Arc::new(tmail::backend::himalaya::HimalayaAccountTester::new(
                fake.program().display().to_string(),
            )),
            None,
            tx,
        );
        let effect = Effect {
            id: OperationId(81),
            origin: OperationOrigin::Foreground,
            kind: OperationKind::Account(AccountOperation::SaveAccount {
                path: path.clone(),
                draft: Box::new(wizard_draft("gmail")),
                create: vec![
                    (String::from("drafts"), String::from("Drafts")),
                    (String::from("trash"), String::from("Trash")),
                ],
            }),
        };
        let ctx = RequestContext {
            operation: effect.id,
            cancellation: CancellationToken::new(),
        };
        manager.launch(effect, ctx);
        let result = rx.recv().await.expect("result for the launched effect");
        result.outcome
    });
    assert!(
        outcome.is_err(),
        "a failed provisioning aborts the save, got {outcome:?}"
    );
    // The merge never ran: no config file was written.
    assert!(
        !dir.path().join("config.toml").exists(),
        "the aborted save must not write the account"
    );
}

// ── Bulk mark read (ticket aavy) ──────────────────────────────────────────

/// One batched `SetReadBulk` runs ONE `flag add` invocation carrying every
/// id — the fanout that tripped the IMAP server's throttling in the
/// reported failure must never come back.
#[test]
fn bulk_mark_read_runs_one_flag_invocation_for_the_whole_batch() {
    let fake = FakeHimalaya::spawn("ok", "ok");
    let outcome = block(async {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let manager = OperationManager::new(
            std::sync::Arc::new(backend(&fake, Some("probe"))),
            std::sync::Arc::new(tmail::backend::SystemOpener),
            std::sync::Arc::new(tmail::backend::SystemNotifier),
            std::sync::Arc::new(tmail::discovery::FakeDiscoverer),
            std::sync::Arc::new(tmail::backend::himalaya::HimalayaAccountTester::new(
                fake.program().display().to_string(),
            )),
            None,
            tx,
        );
        let locators: Vec<_> = ["env-1", "env-2", "env-3"]
            .iter()
            .map(|id| MessageLocator {
                mailbox: MailboxId(String::from("/root/maildir/INBOX")),
                id: MessageId(String::from(*id)),
                message_id: None,
            })
            .collect();
        let effect = Effect {
            id: OperationId(80),
            origin: OperationOrigin::Foreground,
            kind: OperationKind::Mail(MailOperation::SetReadBulk {
                locators,
                read: true,
            }),
        };
        let ctx = RequestContext {
            operation: effect.id,
            cancellation: CancellationToken::new(),
        };
        manager.launch(effect, ctx);
        let result = rx.recv().await.expect("result for the launched effect");
        result.outcome
    })
    .expect("the batched mark read succeeds");
    assert!(
        matches!(outcome, OperationOutcome::Done),
        "outcome: {outcome:?}"
    );

    // Exactly one flag invocation, carrying every id of the batch.
    let flag_runs: Vec<_> = fake
        .argv()
        .into_iter()
        .filter(|argv| argv.iter().any(|arg| arg == "flag"))
        .collect();
    assert_eq!(
        flag_runs.len(),
        1,
        "one process for the batch: {flag_runs:?}"
    );
    for id in ["env-1", "env-2", "env-3"] {
        assert!(
            flag_runs[0].iter().any(|arg| arg == id),
            "the invocation carries {id}: {flag_runs:?}"
        );
    }
}
