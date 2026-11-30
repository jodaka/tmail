//! Fake `himalaya` executable for backend contract tests (plan §19 Phase 2,
//! plan §20 "Backend adapter: fake `himalaya` executable").
//!
//! The fake is a small bash script written into a per-test temp directory
//! with its behavior and record-file paths baked in (no environment
//! variables, so tests never mutate process env). It:
//!
//! 1. records its exact argv (NUL-separated per invocation), letting
//!    contract tests assert precise, shell-free argument handling;
//! 2. records everything it receives on stdin (read-only commands must get
//!    none);
//! 3. emits canned JSON per subcommand, or deliberately broken output
//!    (malformed, non-UTF-8, exit 1 with JSON errors, stderr-only errors)
//!    to prove the adapter fails safely (ADR 0001 finding 1).
//!
//! This file doubles as the shared helper for `backend_contract.rs` via
//! `#[path]`, so everything here is exercised by its own smoke test too.

#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

/// A fake `himalaya` executable plus its stub config, all inside one
/// temporary directory that is removed when this value is dropped.
pub struct FakeHimalaya {
    program: PathBuf,
    config: PathBuf,
    argv_log: PathBuf,
    stdin_record: PathBuf,
    _dir: TempDir,
}

impl FakeHimalaya {
    /// Spawn the fake with per-subcommand behavior modes:
    ///
    /// mailbox: `ok` | `error-json` | `error-stderr` | `slow`
    /// envelope: `ok` | `empty` | `partial` | `malformed` | `non-utf8`
    ///           | `error-json` | `error-stderr` | `slow` | `draft-stray`
    ///           | `signal`
    /// message (`read`/`move`/`delete`/`add`): `ok` | `error-json` | `slow`
    /// flag (`add`/`remove`): `ok` | `error-json` | `slow`
    pub fn spawn(mailbox_mode: &'static str, envelope_mode: &'static str) -> Self {
        Self::spawn_full(mailbox_mode, envelope_mode, "ok", "ok")
    }

    /// The fake with every subcommand mode set explicitly.
    pub fn spawn_full(
        mailbox_mode: &'static str,
        envelope_mode: &'static str,
        message_mode: &'static str,
        flag_mode: &'static str,
    ) -> Self {
        Self::spawn_script(mailbox_mode, envelope_mode, message_mode, flag_mode, SCRIPT)
    }

    /// The fake with a dedicated `message send` behavior mode (`ok`
    /// | `ambiguous` | `predelivery` | `unclassifiable` | `error-json`
    /// | `slow`), for the Phase 7 send-outcome contract tests.
    pub fn spawn_send(
        mailbox_mode: &'static str,
        envelope_mode: &'static str,
        message_mode: &'static str,
        flag_mode: &'static str,
        send_mode: &'static str,
    ) -> Self {
        Self::spawn_script_send(
            mailbox_mode,
            envelope_mode,
            message_mode,
            flag_mode,
            send_mode,
            SCRIPT,
        )
    }

    /// The fake built from an explicit script body (custom envelope
    /// fixtures for draft reconciliation tests). The send mode defaults
    /// to `ok`.
    pub fn spawn_script(
        mailbox_mode: &'static str,
        envelope_mode: &'static str,
        message_mode: &'static str,
        flag_mode: &'static str,
        script_template: &str,
    ) -> Self {
        Self::spawn_script_send(
            mailbox_mode,
            envelope_mode,
            message_mode,
            flag_mode,
            "ok",
            script_template,
        )
    }

    /// [`Self::spawn_script`] with the `message send` mode set explicitly.
    pub fn spawn_script_send(
        mailbox_mode: &'static str,
        envelope_mode: &'static str,
        message_mode: &'static str,
        flag_mode: &'static str,
        send_mode: &'static str,
        script_template: &str,
    ) -> Self {
        Self::spawn_script_attachment(
            mailbox_mode,
            envelope_mode,
            message_mode,
            flag_mode,
            send_mode,
            "ok",
            script_template,
        )
    }

    /// The fake with a dedicated `attachment download` behavior mode
    /// (`ok` | `traversal` | `wrong-row` | `error-json` | `no-path`
    /// | `slow`), for the Phase 8.4 save contract tests.
    pub fn spawn_attachment(attachment_mode: &'static str) -> Self {
        Self::spawn_script_attachment("ok", "ok", "ok", "ok", "ok", attachment_mode, SCRIPT)
    }

    /// The fake with a dedicated `imap list` behavior mode (`ok`
    /// | `special` | `error-json` | `slow`), for the wizard credential
    /// test's SPECIAL-USE read (issue m0wh). The default `ok` mode
    /// answers the shared shape without any special attributes.
    pub fn spawn_imap(imap_mode: &'static str) -> Self {
        Self::spawn_script_imap("ok", "ok", "ok", "ok", imap_mode)
    }

    /// [`Self::spawn_script_attachment`] with the `imap list` mode set
    /// explicitly.
    pub fn spawn_script_imap(
        mailbox_mode: &'static str,
        envelope_mode: &'static str,
        message_mode: &'static str,
        flag_mode: &'static str,
        imap_mode: &'static str,
    ) -> Self {
        Self::spawn_script_full(
            mailbox_mode,
            envelope_mode,
            message_mode,
            flag_mode,
            "ok",
            "ok",
            imap_mode,
            SCRIPT,
        )
    }

    /// The lowest-level constructor: every subcommand mode explicit.
    pub fn spawn_script_attachment(
        mailbox_mode: &'static str,
        envelope_mode: &'static str,
        message_mode: &'static str,
        flag_mode: &'static str,
        send_mode: &'static str,
        attachment_mode: &'static str,
        script_template: &str,
    ) -> Self {
        Self::spawn_script_full(
            mailbox_mode,
            envelope_mode,
            message_mode,
            flag_mode,
            send_mode,
            attachment_mode,
            "ok",
            script_template,
        )
    }

    /// Every mode explicit, `imap list` included. The default `ok` mode
    /// answers the shared least-common-denominator shape (names only,
    /// no SPECIAL-USE), mirroring a healthy himalaya against a server
    /// that advertises no RFC 6154 attributes. The eight plain string
    /// modes are the shape callers already speak (one per fake
    /// subcommand); a modes struct would add ceremony without a second
    /// user, so the lint is waived on this test-double constructor.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_script_full(
        mailbox_mode: &'static str,
        envelope_mode: &'static str,
        message_mode: &'static str,
        flag_mode: &'static str,
        send_mode: &'static str,
        attachment_mode: &'static str,
        imap_mode: &'static str,
        script_template: &str,
    ) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let program = dir.path().join("himalaya");
        let argv_log = dir.path().join("argv.log");
        let stdin_record = dir.path().join("stdin.record");
        let config = dir.path().join("config.toml");

        let script = script_template
            .replace("@ARGV_LOG@", &argv_log.display().to_string())
            .replace("@STDIN_RECORD@", &stdin_record.display().to_string())
            .replace("@MAILBOX_MODE@", mailbox_mode)
            .replace("@ENVELOPE_MODE@", envelope_mode)
            .replace("@MESSAGE_MODE@", message_mode)
            .replace("@FLAG_MODE@", flag_mode)
            .replace("@SEND_MODE@", send_mode)
            .replace("@ATTACHMENT_MODE@", attachment_mode)
            .replace("@IMAP_MODE@", imap_mode);

        let mut file = fs::File::create(&program).expect("write fake script");
        file.write_all(script.as_bytes())
            .expect("write fake script");
        drop(file);
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))
            .expect("make fake executable");
        fs::write(&config, "[accounts.probe]\nemail = \"probe@tmail.local\"\n")
            .expect("write stub config");

        Self {
            program,
            config,
            argv_log,
            stdin_record,
            _dir: dir,
        }
    }

    /// The fake with all subcommands behaving like a healthy himalaya.
    pub fn spawn_ok() -> Self {
        Self::spawn("ok", "ok")
    }

    /// Executable path to hand to the backend under test.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Stub config file whose path the backend must forward with `-c`.
    pub fn config(&self) -> &Path {
        &self.config
    }

    /// Recorded argv per invocation, in call order.
    pub fn argv(&self) -> Vec<Vec<String>> {
        let bytes = fs::read(&self.argv_log).unwrap_or_default();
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

    /// Everything the fake received on stdin across all invocations.
    pub fn stdin_bytes(&self) -> Vec<u8> {
        fs::read(&self.stdin_record).unwrap_or_default()
    }

    /// Poll until the fake has recorded `wanted` invocations (the draft
    /// cleanup runs in detached tasks; tests wait for it explicitly).
    pub fn wait_for_invocations(&self, wanted: usize) -> Option<Vec<Vec<String>>> {
        for _ in 0..100 {
            let argv = self.argv();
            if argv.len() >= wanted {
                return Some(argv);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    }
}

const SCRIPT: &str = r#"#!/usr/bin/env bash
# Fake himalaya for Tmail contract tests (generated; do not edit by hand).
set -u
ARGV_LOG="@ARGV_LOG@"
STDIN_RECORD="@STDIN_RECORD@"

# Exact argv record: NUL-separated args, one newline per invocation.
# A mkdir critical section serializes concurrent appends (cleanup runs in
# detached tasks); two appends each stay atomic under O_APPEND.
while ! mkdir "$ARGV_LOG.lock" 2>/dev/null; do sleep 0.01; done
printf '%s\0' "$@" >> "$ARGV_LOG"
printf '\n' >> "$ARGV_LOG"
rmdir "$ARGV_LOG.lock"

# Read-only commands must receive no stdin; record whatever arrives.
# Appends: several invocations (draft save + detached cleanup) share the
# log, and a null-stdin invocation must not truncate earlier records.
while ! mkdir "$STDIN_RECORD.lock" 2>/dev/null; do sleep 0.01; done
cat >> "$STDIN_RECORD"
rmdir "$STDIN_RECORD.lock"

# Identify the subcommand anywhere in argv (global flags like `-c` come
# first on real invocations). For `message`, `smtp`, `attachment` and
# `imap`, the operation is the word that follows (read/move/delete, send,
# download, list/create).
SUB=""
OP=""
prev=""
for a in "$@"; do
  case "$prev" in
    message) OP="$a" ;;
    smtp) OP="$a" ;;
    attachment) OP="$a" ;;
    imap) OP="$a" ;;
  esac
  case "$a" in
    mailbox) SUB="mailbox" ;;
    envelope) SUB="envelope" ;;
    message) SUB="message" ;;
    smtp) SUB="smtp" ;;
    flag) SUB="flag" ;;
    attachment) SUB="attachment" ;;
    imap) SUB="imap" ;;
  esac
  prev="$a"
done

# The provisioning state (issue txps): every successful `imap create`
# appends the folder name, and the shared `mailbox list` reflects the
# union, mimicking a live server.
CREATED_LOG="$ARGV_LOG.created"

if [ "$SUB" = "imap" ] && [ "$OP" = "create" ]; then
  case "@IMAP_MODE@" in
    error-json)
      printf '%s' '{"error":"mailbox already exists","sources":["imap"]}'
      exit 1
      ;;
    slow)
      sleep 30 &
      wait
      ;;
    *)
      NAME=""
      p2=""
      for a in "$@"; do
        case "$p2" in
          create) NAME="$a" ;;
        esac
        p2="$a"
      done
      while ! mkdir "$CREATED_LOG.lock" 2>/dev/null; do sleep 0.01; done
      printf '%s\n' "$NAME" >> "$CREATED_LOG"
      rmdir "$CREATED_LOG.lock"
      printf '%s' '{"action":"created"}'
      ;;
  esac
  exit 0
fi

if [ "$SUB" = "imap" ]; then
  case "@IMAP_MODE@" in
    ok)
      # The shared least-common-denominator shape: names, no SPECIAL-USE
      # attributes (a server that never advertises RFC 6154).
      printf '%s' '{"status":"OK","mailboxes":[{"name":"INBOX","delimiter":"/","attributes":["\\HasNoChildren"]},{"name":"Archive","delimiter":"/","attributes":["\\HasNoChildren"]},{"name":"Sent","delimiter":"/","attributes":["\\HasNoChildren"]}]}'
      ;;
    special)
      # Localized special folders carrying their RFC 6154 attributes —
      # the failure class from the report (issue m0wh): no name
      # candidate list can match these, only the server's own word can.
      printf '%s' '{"status":"OK","mailboxes":[{"name":"INBOX","delimiter":"/","attributes":["\\HasNoChildren"]},{"name":"Odstraněné","delimiter":"/","attributes":["\\HasNoChildren","\\Trash"]},{"name":"Koncepty","delimiter":"/","attributes":["\\HasNoChildren","\\Drafts"]},{"name":"Odeslané","delimiter":"/","attributes":["\\HasNoChildren","\\Sent"]}]}'
      ;;
    error-json)
      printf '%s' '{"error":"no imap backend","sources":["config"]}'
      exit 1
      ;;
    slow)
      sleep 30 &
      wait
      ;;
  esac
  exit 0
fi

if [ "$SUB" = "mailbox" ]; then
  case "@MAILBOX_MODE@" in
    ok)
      # The base listing plus every folder a previous `imap create`
      # provisioned (the state lives next to the argv log).
      BASE='{"mailboxes":[{"id":"/root/maildir/INBOX","name":"INBOX","total":null,"unread":null},{"id":"/root/maildir/Archive","name":"Archive","total":null,"unread":null},{"id":"Sent","name":"Sent"}'
      if [ -f "$CREATED_LOG" ]; then
        while IFS= read -r n; do
          [ -n "$n" ] && BASE="$BASE,{\"id\":\"$n\",\"name\":\"$n\",\"total\":null,\"unread\":null}"
        done < "$CREATED_LOG"
      fi
      printf '%s%s' "$BASE" ']}'
      ;;
    special)
      # Localized special folders, no attributes (the shared listing
      # never carries them) — pairs with the `imap list` special mode.
      printf '%s' '{"mailboxes":[{"id":"INBOX","name":"INBOX"},{"id":"Odstraněné","name":"Odstraněné"},{"id":"Koncepty","name":"Koncepty"},{"id":"Odeslané","name":"Odeslané"}]}'
      ;;
    error-json)
      printf '%s' '{"error":"account not found","sources":["config"]}'
      exit 1
      ;;
    error-stderr)
      printf '%s' 'disk on fire' >&2
      exit 3
      ;;
    slow)
      # Long-running invocation for cancellation tests: hangs for 30s
      # unless killed. It never gets to print. The sleep runs as a
      # background grandchild (deterministic process tree: bash stays
      # alive waiting on it), so a kill that reaches only the direct
      # child leaves the grandchild holding the pipe write ends — the
      # regression behind ticket 2b7m.
      sleep 30 &
      wait
      ;;
  esac
  exit 0
fi

if [ "$SUB" = "envelope" ]; then
  case "@ENVELOPE_MODE@" in
    ok)
      printf '%s' '{"envelopes":[{"id":"env-1","messageId":"1@tmail.local","inReplyTo":[],"flags":[{"raw":"\\Flagged","iana":"flagged"}],"subject":"Welcome","from":[{"name":"Ada","email":"ada@example.org"}],"to":[{"name":null,"email":"probe@tmail.local"}],"date":"2026-09-02T10:03:40+03:00","size":319,"hasAttachment":false},{"id":"env-2","messageId":null,"inReplyTo":[],"flags":[{"raw":"\\Seen","iana":"seen"}],"subject":"Plain","from":[{"name":null,"email":"bob@example.org"}],"to":[],"date":"2026-09-02T10:03:40+03:00","size":100,"hasAttachment":false},{"id":"env-3","messageId":null,"inReplyTo":[],"flags":[],"subject":"Grüße 🎉","from":[],"to":[],"date":null,"size":null,"hasAttachment":false}],"nextPage":null,"total":3,"errors":[]}'
      ;;
    empty)
      printf '%s' '{"envelopes":[],"nextPage":null,"total":0,"errors":[]}'
      ;;
    partial-exit3)
      printf '%s' '{"envelopes":[{"id":"env-1","messageId":"1@tmail.local","inReplyTo":[],"flags":[],"subject":"Kept","from":[],"to":[],"date":null,"size":null,"hasAttachment":false}],"nextPage":null,"total":2,"errors":[{"id":"env-2","code":"message-unreadable","error":"No header"}]}'
      exit 3
      ;;
    partial)
      printf '%s' '{"envelopes":[{"id":"only-id"}]}'
      ;;
    malformed)
      printf '%s' 'not json at all'
      ;;
    non-utf8)
      printf '\377\376\001\002binary junk'
      ;;
    error-json)
      printf '%s' '{"error":"mailbox not found","sources":["maildir"]}'
      exit 1
      ;;
    error-stderr)
      printf '%s' 'boom' >&2
      exit 4
      ;;
    draft-stray)
      # One stale draft copy whose Message-ID matches the contract tests'
      # draft snapshot (<123.draft@tmail.local>), as reconciliation sweeps
      # must find it.
      printf '%s' '{"envelopes":[{"id":"stray-1","messageId":"123.draft@tmail.local","inReplyTo":[],"flags":[{"raw":"\\Draft","iana":"draft"}],"subject":"stale","from":[],"to":[],"date":null,"size":null,"hasAttachment":false}],"nextPage":null,"total":1,"errors":[]}'
      ;;
    signal)
      # Die by signal (SIGKILL): the wait status carries no exit code, so
      # the adapter must still fail typed instead of panicking.
      kill -9 "$$"
      sleep 30
      ;;
    slow)
      # Long-running invocation for cancellation tests: hangs for 30s
      # unless killed. It never gets to print. The sleep runs as a
      # background grandchild (deterministic process tree: bash stays
      # alive waiting on it), so a kill that reaches only the direct
      # child leaves the grandchild holding the pipe write ends — the
      # regression behind ticket 2b7m.
      sleep 30 &
      wait
      ;;
  esac
  exit 0
fi

if [ "$SUB" = "message" ] || [ "$SUB" = "smtp" ]; then
  if [ "$OP" = "send" ]; then
    # Phase 7 send-outcome modes (fixtures/himalaya/send-outcomes.md),
    # shared by `message send` and the explicit-envelope `smtp send`
    # (ticket kws6): both print the same JSON surface.
    case "@SEND_MODE@" in
      ok)
        printf '%s' '{"id":"sent-1","saved":false,"sent":true,"queued":false,"errors":[]}'
        ;;
      ambiguous)
        # Probe-verified ambiguous failure: payload was transmitted, then
        # the connection died during DATA.
        printf '%s' '{"error":"SMTP DATA failed: Reached unexpected EOF"}'
        exit 1
        ;;
      sent-copy-failed)
        # Delivered, but the Sent copy failed: exit 3 with sent:true.
        printf '%s' '{"id":"sent-1","saved":false,"sent":true,"queued":false,"errors":[{"id":null,"code":"mailbox-not-found","error":"No Sent mailbox"}]}'
        exit 3
        ;;
      queued)
        printf '%s' '{"id":null,"saved":true,"sent":false,"queued":true,"errors":[]}'
        ;;
      refused)
        printf '%s' '{"refusals":[{"status":550,"code":"recipient-refused","message":"No such user"}]}'
        exit 3
        ;;
      predelivery)
        printf '%s' '{"error":"connect 127.0.0.1:3425: connection refused"}'
        exit 1
        ;;
      unclassifiable)
        printf '%s' '{"error":"something odd happened"}'
        exit 1
        ;;
      error-json)
        printf '%s' '{"error":"send refused","sources":["smtp"]}'
        exit 1
        ;;
      slow)
        sleep 30 &
        wait
        ;;
    esac
    exit 0
  fi
  case "@MESSAGE_MODE@" in
    ok)
      case "$OP" in
        read)
          printf '%s' '{"id":"env-1","messageId":"1@tmail.local","inReplyTo":[],"flags":[],"subject":"Contract test","from":[{"name":"Ada","email":"ada@example.org"}],"to":[{"name":null,"email":"probe@tmail.local"}],"date":"2026-09-02T10:03:40+03:00","size":100,"hasAttachment":true,"etag":null,"headers":{"from":[{"name":"Ada","email":"ada@example.org"}],"to":[{"name":null,"email":"probe@tmail.local"}],"cc":[],"bcc":[],"replyTo":[],"sender":[],"subject":"Contract test","date":"2026-09-02T10:03:40+03:00","messageId":"1@tmail.local","inReplyTo":[],"references":[],"listId":null,"listUnsubscribe":null,"precedence":null,"autoSubmitted":null,"invalid":{}},"text":"Hello from the fake.\n","html":null,"parts":[{"id":"1","role":"body","mime":"text/plain","filename":null,"size":21,"contentId":null,"charset":"utf-8","method":null},{"id":"2","role":"attachment","mime":"application/pdf","filename":"fake.pdf","size":3,"contentId":null,"charset":null,"method":null}]}'
          ;;
        move)
          printf '%s' '{"count":1,"queued":false,"errors":[]}'
          ;;
        delete)
          printf '%s' '{"action":"movedToTrash","count":1,"ids":["env-1"],"queued":false,"errors":[]}'
          ;;
        add)
          # Draft creation (ADR 0002 finding 1): the new backend id.
          printf '%s' '{"id":"new-draft-1","saved":true,"sent":false,"queued":false,"errors":[]}'
          ;;
      esac
      ;;
    error-json)
      printf '%s' '{"error":"no such message","sources":["maildir"]}'
      exit 1
      ;;
    slow)
      # Long-running invocation for cancellation tests: hangs for 30s
      # unless killed. It never gets to print. The sleep runs as a
      # background grandchild (deterministic process tree: bash stays
      # alive waiting on it), so a kill that reaches only the direct
      # child leaves the grandchild holding the pipe write ends — the
      # regression behind ticket 2b7m.
      sleep 30 &
      wait
      ;;
  esac
  exit 0
fi

if [ "$SUB" = "flag" ]; then
  case "@FLAG_MODE@" in
    ok)
      # The flag commands echo the affected flags, not the resulting state
      # (ADR 0001 finding 6).
      printf '%s' '{"flags":[{"raw":"\\Seen","iana":"seen"}],"count":1,"queued":false,"errors":[]}'
      ;;
    partial-exit3)
      printf '%s' '{"flags":[{"raw":"\\Seen","iana":"seen"}],"count":1,"queued":false,"errors":[{"id":"env-2","code":"message-not-found","error":"Message not found in the mailbox"}]}'
      exit 3
      ;;
    error-json)
      printf '%s' '{"error":"mailbox not found","sources":["maildir"]}'
      exit 1
      ;;
    slow)
      sleep 30 &
      wait
      ;;
  esac
  exit 0
fi

if [ "$SUB" = "attachment" ]; then
  # The `-d` destination directory is the value after the flag; the
  # requested attachment id is the positional before `--json`.
  DIR=""
  ID=""
  p2=""
  for a in "$@"; do
    case "$p2" in
      -d) DIR="$a" ;;
    esac
    if [ "$a" = "--json" ]; then ID="$p2"; fi
    p2="$a"
  done
  case "@ATTACHMENT_MODE@" in
    ok)
      # Act like himalaya: write the decoded part into the requested
      # directory and report the row with the output path. The row's id
      # echoes the requested id so an off-by-one request fails the match
      # here instead of silently succeeding.
      mkdir -p "$DIR"
      printf 'PDF-PAYLOAD-01' > "$DIR/report.pdf"
      printf '%s' '{"attachments":[{"id":"'"$ID"'","filename":"report.pdf","mime":"application/pdf","size":14,"role":"attachment","contentId":null,"path":"'"$DIR"'/report.pdf"}]}'
      ;;
    traversal)
      # A hostile filename in the MIME metadata; the file itself lives
      # inside the requested dir, but the reported name carries separators.
      mkdir -p "$DIR"
      printf 'EVIL-PAYLOAD' > "$DIR/evil.bin"
      printf '%s' '{"attachments":[{"id":"3","filename":"../../evil.bin","mime":"application/octet-stream","size":12,"role":"attachment","contentId":null,"path":"'"$DIR"'/evil.bin"}]}'
      ;;
    wrong-row)
      printf '%s' '{"attachments":[{"id":"9","filename":"other.bin","mime":"application/octet-stream","size":1,"role":"attachment","contentId":null,"path":""}]}'
      ;;
    no-path)
      printf '%s' '{"attachments":[{"id":"3","filename":"report.pdf","mime":"application/pdf","size":14,"role":"attachment","contentId":null,"path":null}]}'
      ;;
    error-json)
      printf '%s' '{"error":"no such attachment","sources":["maildir"]}'
      exit 1
      ;;
    slow)
      sleep 30 &
      wait
      ;;
  esac
  exit 0
fi

printf '%s' '{"error":"unsupported subcommand"}'
exit 1
"#;

#[test]
fn fake_executes_records_argv_and_stdin() {
    let fake = FakeHimalaya::spawn_ok();
    assert!(fake.config().exists(), "stub config must exist");

    let output = Command::new(fake.program())
        .args(["-c", "/tmp/stub.toml", "mailbox", "list", "--json"])
        .stdin(Stdio::null())
        .output()
        .expect("run fake");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"mailboxes\""));

    assert_eq!(
        fake.argv(),
        vec![vec![
            "-c".to_string(),
            "/tmp/stub.toml".to_string(),
            "mailbox".to_string(),
            "list".to_string(),
            "--json".to_string(),
        ]]
    );
    assert!(fake.stdin_bytes().is_empty());
}

#[test]
fn fake_envelope_ok_emits_canned_envelopes() {
    let fake = FakeHimalaya::spawn_ok();
    let output = Command::new(fake.program())
        .args([
            "envelope", "list", "-m", "INBOX", "-p", "1", "-s", "20", "--json",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run fake");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Grüße 🎉"));
    assert_eq!(fake.argv().len(), 1);
}
