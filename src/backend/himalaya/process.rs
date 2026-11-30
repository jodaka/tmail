//! Child-process handling for the Himalaya CLI (ADR 0001 decision 2).
//!
//! Every invocation uses `tokio::process::Command` with argv arrays only —
//! never a shell string — with stdout/stderr piped and drained by dedicated
//! bounded tasks so a full pipe can never deadlock and a chatty child can
//! never grow our memory without limit (a backend pouring more than the
//! pipe caps below is killed and reported by typed error). `kill_on_drop(true)`
//! is set as a safety net, and the request's cancellation token terminates
//! the owned child with an exact-pid SIGKILL (the pattern proven by the Phase 0
//! probe), so cancelling never leaks a running himalaya or widens the kill
//! to unrelated processes (plan §21).

use std::process::Stdio;

use crate::backend::traits::{BackendError, BackendResult};
use serde::de::DeserializeOwned;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::dto;

/// Raw result of one child process run.
#[derive(Debug)]
pub(crate) struct ChildOutput {
    /// The executable that was run, echoed into command failures so
    /// [`BackendError::Command`] names the configured program (issue 5ab7)
    /// instead of a backend name baked into the shared error type.
    pub program: String,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// How long the cancellation path waits for a SIGKILLed child to be
/// reaped before giving up on it (immediate in practice; the bound only
/// covers a child stuck in uninterruptible disk sleep).
const REAP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Wall-clock budget for one ordinary backend child run (ticket 183r): a
/// hung himalaya (a blackholing IMAP server, a network stall) must
/// release its permit and report a failure instead of pinning the bounded
/// pool forever. 30 s matches the wizard credential-test budget
/// (ADR 0003 §3.4): generous for a healthy server, finite for a dead one.
/// The budget is per child run — a bulk operation looping over mailbox
/// groups gets it per group, never a shared total.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Size caps for one child run's captured pipes (byte streams, not
/// commands): a backend that pours more into a pipe than a decode can
/// plausibly want is misbehaving, and buffering it whole would be an
/// unbounded-memory DoS on our own process (determinism of the review
/// finding: the 30 s budget bounds time, not bytes).
///
/// `stdout` comfortably covers the largest legitimate dumps: a full
/// `message read` JSON carries the decoded text and HTML bodies (Himalaya
/// 3 no longer serializes attachment bytes into the view), so even a
/// message respecting the outgoing draft-attachment budget (25 MiB) stays
/// well under this. Anything beyond is reported by typed error instead of
/// buffered. `stderr` carries diagnostics only (`error_detail`), so a
/// meager megabyte is already far more than an error line needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutputPipeCaps {
    stdout: usize,
    stderr: usize,
}

const MIB: usize = 1024 * 1024;
const OUTPUT_PIPE_CAPS: OutputPipeCaps = OutputPipeCaps {
    stdout: 128 * MIB,
    stderr: MIB,
};

/// Terminate the child (and ideally its whole tree) on cancellation, and
/// log whatever could not be killed (ticket 8s0g: the `kill(2)` result was
/// silently ignored, so an `EPERM` left the tree running with nothing
/// said).
#[cfg(unix)]
fn kill_child_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    // Negative pid targets the child's *process group* (the child was
    // spawned with `process_group(0)`, so its group id is its pid): the
    // SIGKILL reaches the child and everything it forked, closing every
    // pipe write end so the readers above finish immediately (ticket
    // 2b7m). No pid→pgid reuse race: the child is an unreaped zombie or
    // alive at this point — we never `wait` before the kill — so the
    // group it leads cannot have been recycled.
    // SAFETY: kill(2) with an int pgid/signal; the group was created by
    // this spawn and contains only our child tree.
    let sent = unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    if sent == 0 {
        return;
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        // The group is already gone (the child exited between spawn and
        // cancellation): nothing left to kill.
        tracing::debug!(pid, "cancelled child's process group is already gone");
        return;
    }
    tracing::warn!(pid, %err, "process-group kill failed; killing the direct child");
    if let Err(kill_err) = child.start_kill() {
        tracing::warn!(pid, %kill_err, "direct-child kill failed too");
    }
}

/// Windows fallback: there is no `process_group(0)` equivalent wired up
/// here yet, so cancellation kills the direct himalaya child only (`start_
/// kill` → `TerminateProcess`). A grandchild held alive by the child would
/// keep any shared pipe ends open; readers notice EOF only after it exits,
/// so cancellation there is bounded by the grandchild's lifetime — the
/// `REAP_GRACE`-then-abort path below still guarantees non-blocking
/// cancellation (Windows port, issue y90w).
#[cfg(not(unix))]
fn kill_child_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    if let Err(kill_err) = child.start_kill() {
        tracing::warn!(pid, %kill_err, "direct-child kill failed");
    }
}

/// Run `program args` capturing stdout/stderr separately. stdin is null:
/// Phase 2/3 operations are read-only. If `token` fires while the child
/// runs, the child is SIGKILLed by pid and [`BackendError::Cancelled`] is
/// returned. A child exceeding [`CALL_TIMEOUT`] is killed the same way and
/// [`BackendError::Timeout`] is returned (ticket 183r).
pub(crate) async fn run(
    program: &str,
    args: &[String],
    token: &CancellationToken,
) -> BackendResult<ChildOutput> {
    run_with_stdin(program, args, None, token).await
}

/// [`run`] with a stdin payload: how serialized drafts/mail reach himalaya
/// (plan §11: "Pipe serialized mail to stdin when required"). The payload
/// moves in — the writer task owns its bytes, so a several-MiB draft or
/// send never exists twice (review finding 18).
pub(crate) async fn run_with_stdin(
    program: &str,
    args: &[String],
    input: Option<Vec<u8>>,
    token: &CancellationToken,
) -> BackendResult<ChildOutput> {
    run_bounded(program, args, input, token, CALL_TIMEOUT).await
}

/// [`run_with_stdin`] with an explicit budget (tests exercise the timeout
/// path with a short one) and pipe caps (tests exercise the breach path
/// with small ones).
async fn run_bounded(
    program: &str,
    args: &[String],
    input: Option<Vec<u8>>,
    token: &CancellationToken,
    budget: std::time::Duration,
) -> BackendResult<ChildOutput> {
    run_bounded_with_caps(program, args, input, token, budget, OUTPUT_PIPE_CAPS).await
}

async fn run_bounded_with_caps(
    program: &str,
    args: &[String],
    input: Option<Vec<u8>>,
    token: &CancellationToken,
    budget: std::time::Duration,
    caps: OutputPipeCaps,
) -> BackendResult<ChildOutput> {
    tracing::debug!(program, args = ?args, stdin = input.is_some(), "spawning himalaya");
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Own process group (ticket 2b7m): cancellation can then kill the
    // whole tree. Killing only the direct child would leave any
    // grandchild it forked alive *holding the pipe write ends*, and the
    // output readers below would block on EOF until that grandchild
    // exits on its own (observed as a 30s cancellation on CI).
    // Unix-only: tokio's `process_group` has no Windows equivalent yet;
    // see the `#[cfg(not(unix))]` note on `kill_child_tree`.
    #[cfg(unix)]
    command.process_group(0);
    // Ticket xvcp: a request cancelled before dispatch must never create
    // a child at all — the spawn participates in network side effects the
    // moment it runs (IMAP/DIAL/DATA), and the select below can only
    // observe cancellation after the child exists.
    if token.is_cancelled() {
        tracing::debug!(program, "child cancelled before spawn");
        return Err(BackendError::Cancelled);
    }
    let mut child = command
        .spawn()
        // Name the configured program here (issue 5ab7): the spawn failure
        // is the user-facing "executable not found" case, and the bare
        // "No such file or directory" alone tells nothing actionable.
        .map_err(|source| BackendError::Spawn {
            program: program.to_owned(),
            source,
        })?;

    // Write stdin from a dedicated task so a child that never reads cannot
    // block us either. The payload moved in — the writer task owns its
    // bytes, no duplicate copy ships.
    let stdin_task = match (input, child.stdin.take()) {
        (Some(bytes), Some(mut pipe)) => Some(tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            pipe.write_all(&bytes).await?;
            pipe.shutdown().await
        })),
        _ => None,
    };

    // The read cap is tripped when a reader meets it mid-stream (either
    // pipe): the token wakes the select below, which kills the child —
    // its truncated bytes are unusable for any decode, and leaving it
    // running would only block it forever on a full pipe.
    let output_breach = CancellationToken::new();
    // Drain pipes from separate bounded tasks so a chatty child can never
    // block us, and can never grow our memory without limit either.
    let stdout_task = child.stdout.take().map(|mut pipe| {
        let breach = output_breach.clone();
        tokio::spawn(async move {
            match read_capped(&mut pipe, caps.stdout).await {
                Ok(bytes) => Ok(bytes),
                Err(ReaderError::TooLarge) => {
                    breach.cancel();
                    Err(std::io::Error::other(String::from(
                        "child stdout exceeded the pipe cap",
                    )))
                }
                Err(ReaderError::Io(err)) => Err(err),
            }
        })
    });
    let stderr_task = child.stderr.take().map(|mut pipe| {
        let breach = output_breach.clone();
        tokio::spawn(async move {
            match read_capped(&mut pipe, caps.stderr).await {
                Ok(bytes) => Ok(bytes),
                Err(ReaderError::TooLarge) => {
                    breach.cancel();
                    Err(std::io::Error::other(String::from(
                        "child stderr exceeded the pipe cap",
                    )))
                }
                Err(ReaderError::Io(err)) => Err(err),
            }
        })
    });

    // Exact-pid termination of a child we own; SIGKILL for determinism.
    let pid = child.id();
    tokio::select! {
        biased;
        _ = token.cancelled() => {
            terminate(&mut child, pid, stdin_task, stdout_task, stderr_task).await;
            Err(BackendError::Cancelled)
        }
        // The pipe caps are byte ceilings, not conclusions: a reader met
        // its cap mid-stream, the truncated bytes are unusable for any
        // decode, and the child must die now rather than block forever on
        // a full pipe (review finding 18).
        _ = output_breach.cancelled() => {
            tracing::warn!(
                program,
                stdout_cap = caps.stdout,
                stderr_cap = caps.stderr,
                "backend child output exceeded the pipe caps; killing the child"
            );
            terminate(&mut child, pid, stdin_task, stdout_task, stderr_task).await;
            Err(BackendError::InvalidOutput(format!(
                "`{program}` wrote more than {} (stdout) or {} (stderr) over its pipes; \
                 the run was killed instead of buffering the rest",
                crate::ui::text::human_size(caps.stdout as u64),
                crate::ui::text::human_size(caps.stderr as u64),
            )))
        }
        // Ticket 183r: a hung child (a blackholing server) releases its
        // permit after the budget instead of holding it forever. The
        // teardown mirrors cancellation exactly — kill the tree we own,
        // drop the pipes, reap within the grace.
        _ = tokio::time::sleep(budget) => {
            tracing::warn!(program, secs = budget.as_secs(), "backend call timed out; killing the child");
            terminate(&mut child, pid, stdin_task, stdout_task, stderr_task).await;
            Err(BackendError::Timeout {
                program: program.to_owned(),
                secs: budget.as_secs(),
            })
        }
        status = child.wait() => {
            let status = status?;
            if let Some(task) = stdin_task {
                // A write failure (e.g. child died early) surfaces through
                // the exit status; the payload is regenerable. Still log
                // it — a silently broken pipe would hide real delivery
                // problems behind unrelated exit codes (review pbcn).
                if let Err(err) = task.await {
                    tracing::warn!(program, %err, "stdin write to the backend child failed");
                }
            }
            let stdout = match stdout_task {
                Some(task) => join_reader(task).await?,
                None => Vec::new(),
            };
            let stderr = match stderr_task {
                Some(task) => join_reader(task).await?,
                None => Vec::new(),
            };
            Ok(ChildOutput {
                program: program.to_owned(),
                code: status.code(),
                stdout,
                stderr,
            })
        }
    }
}

/// The shared teardown of the cancellation and timeout paths: kill the
/// child tree we own, abort the pipe tasks, and reap within the grace.
///
/// Abort, never await (ticket 8s0g): the kill is expected to close every
/// pipe and let these tasks finish, but a pipe holder the kill could not
/// reach (a D-state child, an EPERM'd group) would otherwise stall the
/// teardown exactly when it must not. Aborting drops each future at its
/// await point and releases the pipe; the buffered output is discarded
/// anyway — a cancelled or timed-out run reports its typed error, never
/// data.
///
/// The reap itself is bounded (ticket 8s0g): the SIGKILL above makes the
/// exit immediate, so an expiry here can only mean the signal never
/// reached the process (uninterruptible disk sleep). Dropping the wait
/// future leaves the reaping to tokio's driver, and dropping `child`
/// re-arms `kill_on_drop` for the direct child.
async fn terminate(
    child: &mut tokio::process::Child,
    pid: Option<u32>,
    stdin_task: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    stdout_task: Option<tokio::task::JoinHandle<std::io::Result<Vec<u8>>>>,
    stderr_task: Option<tokio::task::JoinHandle<std::io::Result<Vec<u8>>>>,
) {
    kill_child_tree(child, pid);
    if let Some(task) = stdin_task {
        task.abort();
    }
    if let Some(task) = stdout_task {
        task.abort();
    }
    if let Some(task) = stderr_task {
        task.abort();
    }
    if tokio::time::timeout(REAP_GRACE, child.wait())
        .await
        .is_err()
    {
        tracing::warn!(pid, "terminated child did not exit within the reap grace");
    }
}

/// Await one pipe-reader task; a panicked reader is surfaced as I/O.
async fn join_reader(
    task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
) -> BackendResult<Vec<u8>> {
    let bytes = task.await.unwrap_or_else(|join| {
        Err(std::io::Error::other(format!(
            "output reader failed: {join}"
        )))
    })?;
    Ok(bytes)
}

/// Why a bounded read stopped.
enum ReaderError {
    /// The stream failed on the way (a pipe error of its own).
    Io(std::io::Error),
    /// `cap` bytes were read and the stream kept talking: EOF is nowhere
    /// in sight, and the extra bytes would only sit in memory. The caller
    /// kills the child — truncation makes the capture unusable anyway.
    TooLarge,
}

/// Read `pipe` to EOF, collecting at most `cap` bytes. Reading in fixed
/// chunks bounds the buffer's growth to the cap; reading everything a
/// child emits (`read_to_end`) is how a misbehaving backend becomes an
/// OOM. Reaching the cap is deliberately *not* treated as EOF: that would
/// leave an over-producing child writing into a pipe nobody drains, which
/// wedges it until the timeout kills it — the breach signal instead lets
/// the parent kill it immediately and report the real cause.
async fn read_capped(
    pipe: &mut (impl tokio::io::AsyncRead + Unpin),
    cap: usize,
) -> Result<Vec<u8>, ReaderError> {
    const READ_CHUNK: usize = 64 * 1024;
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; READ_CHUNK];
    loop {
        let read = pipe.read(&mut chunk).await.map_err(ReaderError::Io)?;
        if read == 0 {
            return Ok(buffer);
        }
        if buffer.len().saturating_add(read) > cap {
            return Err(ReaderError::TooLarge);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Decode one successful child run into the expected DTO (ADR 0001 finding
/// 1: exit status is authoritative; stdout is JSON in both success and
/// error cases). Non-zero exits become [`BackendError::Command`], and any
/// parse failure — including truncated or non-UTF-8 output — becomes a
/// non-panicking [`BackendError::InvalidOutput`].
pub(crate) fn decode<T: DeserializeOwned>(output: ChildOutput) -> BackendResult<T> {
    if output.code != Some(0) {
        return Err(command_error(&output));
    }
    serde_json::from_slice(&output.stdout).map_err(|err| {
        BackendError::InvalidOutput(format!(
            "invalid JSON ({}): {:?}",
            err,
            snippet(&output.stdout)
        ))
    })
}

/// A decoded payload beside the per-item failures a partial outcome
/// reports (Himalaya 3: exit 3 with an `errors` array).
#[derive(Debug)]
pub(crate) struct Partial<T> {
    pub value: T,
    pub errors: Vec<dto::ItemErrorDto>,
}

/// Decode a listing or write that may have completed in part: exit 0 and
/// exit 3 both carry the payload, and exit 3 names the items left out.
/// Anything else is a failure. An exit 3 with no `errors` is a refusal
/// (no item was served), reported as the command error.
pub(crate) fn decode_partial<T: DeserializeOwned>(
    output: ChildOutput,
) -> BackendResult<Partial<T>> {
    if !matches!(output.code, Some(0 | 3)) {
        return Err(command_error(&output));
    }
    let mut payload: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        BackendError::InvalidOutput(format!(
            "invalid JSON ({}): {:?}",
            err,
            snippet(&output.stdout)
        ))
    })?;
    let mut errors: Vec<dto::ItemErrorDto> = payload
        .get_mut("errors")
        .map(|errors| serde_json::from_value(std::mem::take(errors)).unwrap_or_default())
        .unwrap_or_default();
    if output.code == Some(3) && errors.is_empty() {
        return Err(command_error(&output));
    }
    errors.shrink_to_fit();
    let value = serde_json::from_value(payload).map_err(|err| {
        BackendError::InvalidOutput(format!(
            "invalid JSON ({}): {:?}",
            err,
            snippet(&output.stdout)
        ))
    })?;
    Ok(Partial { value, errors })
}

/// [`decode_partial`] on the blocking pool (the same reasoning as
/// [`decode_on_pool`]).
pub(crate) async fn decode_partial_on_pool<T: DeserializeOwned + Send + 'static>(
    output: ChildOutput,
) -> BackendResult<Partial<T>> {
    match tokio::task::spawn_blocking(move || decode_partial(output)).await {
        Ok(result) => result,
        Err(join) => Err(BackendError::Io(std::io::Error::other(format!(
            "decode task failed: {join}"
        )))),
    }
}

/// Exit-status check for child runs whose output carries no decodable
/// payload (review finding 2): the draft-deletion phases only need "the
/// child did the job or it did not" — and [`run`] reports `Ok` for any
/// child that merely exited, so the status must be judged explicitly.
pub(crate) fn require_success(output: ChildOutput) -> BackendResult<()> {
    if output.code == Some(0) {
        return Ok(());
    }
    Err(command_error(&output))
}

/// [`decode`] on the blocking pool: parsing child output is CPU work over
/// bytes that can reach tens of megabytes (a full message dump, a large
/// listing), and the main runtime is single-threaded (plan §3) — the frame
/// loop must never spend itself on a serde parse.
pub(crate) async fn decode_on_pool<T: DeserializeOwned + Send + 'static>(
    output: ChildOutput,
) -> BackendResult<T> {
    match tokio::task::spawn_blocking(move || decode(output)).await {
        Ok(result) => result,
        Err(join) => Err(BackendError::Io(std::io::Error::other(format!(
            "decode task failed: {join}"
        )))),
    }
}

/// Build the error for a non-zero exit. Prefers the JSON error object on
/// stdout (ADR 0001 finding 1), then stderr, then a generic note; carries
/// Himalaya 3's stable `code` when the failure has one.
fn command_error(output: &ChildOutput) -> BackendError {
    BackendError::Command {
        program: output.program.clone(),
        code: output.code,
        error_code: error_code_from_stdout_json(&output.stdout),
        detail: error_detail(output),
    }
}

/// Human-facing diagnostic for a failed child run: the JSON failure on
/// stdout when present (the v3 `error` object, a `refusals` list, or a
/// partial outcome's `errors`), else stderr, else a generic note. Shared
/// with send classification (Phase 7.2), which needs the detail without
/// the error wrapper.
pub(crate) fn error_detail(output: &ChildOutput) -> String {
    detail_from_stdout_json(&output.stdout)
        .or_else(|| nonempty_lossy(&output.stderr))
        .unwrap_or_else(|| "no diagnostic output".to_string())
}

/// Extract the actionable text from a JSON failure payload. The stable
/// `code` leads the `error` prose, because the modal must show both.
fn detail_from_stdout_json(stdout: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(stdout).ok()?;
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        let mut detail = match value.get("code").and_then(serde_json::Value::as_str) {
            Some(code) => format!("{code}: {error}"),
            None => error.to_owned(),
        };
        if let Some(sources) = value.get("sources").and_then(serde_json::Value::as_array) {
            let sources: Vec<&str> = sources
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect();
            if !sources.is_empty() {
                detail.push_str(&format!(" ({})", sources.join("; ")));
            }
        }
        return Some(detail);
    }
    for key in ["refusals", "errors"] {
        let Some(items) = value.get(key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        let lines: Vec<String> = items.iter().map(failure_line).collect();
        if !lines.is_empty() {
            return Some(lines.join("; "));
        }
    }
    None
}

/// One line of a `refusals` or `errors` entry: the code, then the prose
/// or the server text, prefixed by the item id when it has one.
fn failure_line(value: &serde_json::Value) -> String {
    let id = value.get("id").and_then(serde_json::Value::as_str);
    let code = value.get("code").and_then(serde_json::Value::as_str);
    let status = value
        .get("status")
        .and_then(|status| status.as_u64().or_else(|| status.as_str()?.parse().ok()));
    let message = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("reason").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("text").and_then(serde_json::Value::as_str))
        .unwrap_or("failed");
    let mut line = String::new();
    if let Some(id) = id {
        line.push_str(id);
        line.push_str(": ");
    }
    if let Some(code) = code {
        line.push_str(code);
        line.push_str(": ");
    } else if let Some(status) = status {
        line.push_str(&format!("{status}: "));
    }
    line.push_str(message);
    line
}

/// Himalaya 3's stable code for a failure, from the top-level object, a
/// refusal, or a partial outcome's first item.
pub(crate) fn error_code_from_stdout_json(stdout: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(stdout).ok()?;
    if let Some(code) = value.get("code").and_then(serde_json::Value::as_str) {
        return Some(code.to_owned());
    }
    for key in ["refusals", "errors"] {
        if let Some(code) = value
            .get(key)
            .and_then(serde_json::Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|item| {
                    item.get("code")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
            })
        {
            return Some(code);
        }
    }
    None
}

fn nonempty_lossy(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// Lossy, bounded preview for error messages; never panics on bad bytes.
/// (Coincidentally the same 200 as `view::rich::MAX_PREVIEW_WIDTH`; that
/// one caps list-row previews, this one caps process-output snippets in
/// error details.)
fn snippet(bytes: &[u8]) -> String {
    const MAX_SNIPPET_BYTES: usize = 200;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_SNIPPET_BYTES)]);
    if bytes.len() > MAX_SNIPPET_BYTES {
        format!("{text}…")
    } else {
        text.into_owned()
    }
}

#[cfg(all(test, unix))]
mod timeout_tests {
    use super::*;
    use std::time::Duration;

    fn token() -> CancellationToken {
        CancellationToken::new()
    }

    /// A hung child must die at the budget and surface the typed timeout
    /// error (ticket 183r) — never an indefinite permit hold.
    #[tokio::test]
    async fn a_hung_child_times_out_with_a_typed_error() {
        let started = std::time::Instant::now();
        let err = run_bounded(
            "sleep",
            &["100".into()],
            None,
            &token(),
            std::time::Duration::from_millis(150),
        )
        .await
        .expect_err("a hung child must fail");
        match &err {
            BackendError::Timeout { program, secs } => {
                assert_eq!(program, "sleep");
                assert_eq!(*secs, 0, "the test budget is sub-second");
            }
            other => panic!("expected a Timeout, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the budget fired promptly, not at the OS level"
        );
    }

    /// The timeout must not wedge the child machinery: a normal command
    /// still runs to completion afterwards.
    #[tokio::test]
    async fn a_normal_child_runs_to_completion() {
        let output = run_bounded(
            "echo",
            &["ok".into()],
            None,
            &token(),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("echo runs");
        assert_eq!(output.code, Some(0));
        assert_eq!(output.stdout, b"ok\n");
    }

    /// Cancellation still wins over the timeout and reports Cancelled.
    #[tokio::test]
    async fn cancellation_still_wins() {
        let cancel = token();
        let args = [String::from("100")];
        let wait = run_bounded("sleep", &args, None, &cancel, Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        let err = wait.await.expect_err("cancelled");
        assert!(matches!(err, BackendError::Cancelled), "got {err:?}");
    }

    /// The stdin payload the caller owns reaches the child whole — the
    /// writer task holds the moved bytes, no clone ships (review
    /// finding 18).
    #[tokio::test]
    async fn the_stdin_payload_reaches_the_child_unmoved() {
        let payload = b"hello stdin".to_vec();
        let output = run_bounded("cat", &[], Some(payload), &token(), Duration::from_secs(10))
            .await
            .expect("cat runs");
        assert_eq!(output.code, Some(0));
        assert_eq!(output.stdout, b"hello stdin");
    }

    /// A chatty child runs into the pipe cap: the run dies promptly with
    /// the typed output error instead of sinking gigabytes into RSS, and
    /// the child is killed rather than wedged on a full pipe (review
    /// finding 18).
    #[tokio::test]
    async fn an_output_flood_over_the_caps_is_killed_and_reported() {
        let started = std::time::Instant::now();
        let err = run_bounded_with_caps(
            "sh",
            &["-c".into(), "yes tmail-breath".into()],
            None,
            &token(),
            std::time::Duration::from_secs(30),
            OutputPipeCaps {
                stdout: MIB,
                stderr: MIB,
            },
        )
        .await
        .expect_err("a flood must be refused");
        match &err {
            BackendError::InvalidOutput(detail) => {
                assert!(
                    detail.contains("wrote more than 1.0 MB (stdout) or 1.0 MB (stderr)"),
                    "{detail}"
                );
            }
            other => panic!("expected an output-cap InvalidOutput, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the breach kills the child promptly, not at the timeout"
        );
    }

    /// A deliberately truncated capture disables itself: below the caps a
    /// normal child is decoded whole, proving the cap lives on the byte
    /// count the pipes carry, not on the budget wall clock.
    #[tokio::test]
    async fn output_under_the_caps_decodes_whole() {
        let output = run_bounded_with_caps(
            "sh",
            &["-c".into(), "head -c 65536 /dev/zero | tr '\\0' 'x'".into()],
            None,
            &token(),
            std::time::Duration::from_secs(10),
            OutputPipeCaps {
                stdout: 128 * 1024,
                stderr: 1024,
            },
        )
        .await
        .expect("a cap-sized output still decodes");
        assert_eq!(output.stdout.len(), 65536);
    }

    /// Ticket xvcp: a request whose token is already cancelled must never
    /// create a child — the spawn participates in network side effects
    /// the moment it runs, and the typed Cancelled surfaces before any
    /// of that can happen.
    #[tokio::test]
    async fn a_pre_cancelled_token_spawns_nothing() {
        let cancel = token();
        cancel.cancel();
        let started = std::time::Instant::now();
        let err = run("sleep", &["100".into()], &cancel)
            .await
            .expect_err("cancelled before dispatch");
        assert!(matches!(err, BackendError::Cancelled), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "no spawn and no reap grace on a pre-cancelled token"
        );
        // The child never ran: no side effect it could have owned.
        let side = tempfile::Builder::new()
            .prefix("tmail-nospawn-proof")
            .tempfile()
            .expect("temp file");
        let path = side.path().to_path_buf();
        drop(side);
        let err = run(
            "sh",
            &["-c".to_string(), format!("touch {}", path.display())],
            &cancel,
        )
        .await
        .expect_err("cancelled before dispatch");
        assert!(matches!(err, BackendError::Cancelled), "{err:?}");
        assert!(!path.exists(), "the child must not have run");
    }

    /// The timed-out child is actually gone: the exact process the run
    /// spawned is reaped by the time the typed error is returned, leaving
    /// no zombie `sleep` holding a pipe (the pool stays usable). The child
    /// records its own pid, so the check names that process instead of
    /// counting every `sleep` on the host — CI runner machinery and
    /// sibling tests run `sleep`s of their own.
    #[tokio::test]
    async fn the_timed_out_child_is_reaped() {
        let pid_file = tempfile::Builder::new()
            .prefix("tmail-reaped-child")
            .tempfile()
            .expect("temp file");
        let path = pid_file.path().to_path_buf();
        drop(pid_file);
        let err = run_bounded(
            "sh",
            &[
                "-c".into(),
                format!("echo $$ > '{}'; exec sleep 100", path.display()),
            ],
            None,
            &token(),
            // A generous budget: the pid write races nothing (it lands at
            // exec), so the extra wall time only absorbs slow runner
            // scheduling before the timeout kills the child.
            std::time::Duration::from_secs(1),
        )
        .await
        .expect_err("timed out");
        assert!(matches!(err, BackendError::Timeout { .. }));
        // The reap is part of the teardown: `terminate` waits for the
        // killed child within the grace before returning the error, so a
        // pid that still answers (alive or zombie) is a leaked process.
        let pid: i32 = std::fs::read_to_string(&path)
            .expect("the child recorded its pid before sleeping")
            .trim()
            .parse()
            .expect("a numeric pid");
        // SAFETY: signal 0 probes the pid without delivering a signal.
        let probe = unsafe { libc::kill(pid, 0) };
        let err = std::io::Error::last_os_error();
        assert_eq!(probe, -1, "the killed child is still alive");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ESRCH),
            "the killed child left a process behind: {err}"
        );
    }

    #[test]
    fn require_success_judges_the_exit_status() {
        let clean = ChildOutput {
            program: String::from("himalaya"),
            code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert!(require_success(clean).is_ok());

        let failed = ChildOutput {
            program: String::from("himalaya"),
            code: Some(1),
            stdout: br#"{"error":"database is locked"}"#.to_vec(),
            stderr: Vec::new(),
        };
        let err = require_success(failed).expect_err("nonzero exit");
        match err {
            BackendError::Command { code, detail, .. } => {
                assert_eq!(code, Some(1));
                assert!(detail.contains("database is locked"), "{detail}");
            }
            other => panic!("unexpected error {other:?}"),
        }
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;

    fn output(code: i32, stdout: &str) -> ChildOutput {
        ChildOutput {
            program: String::from("himalaya"),
            code: Some(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn a_partial_listing_decodes_its_items_and_errors() {
        let partial = decode_partial::<serde_json::Value>(output(
            3,
            r#"{"envelopes":[{"id":"a"}],
                "errors":[{"id":"b","code":"message-unreadable","error":"No header"}]}"#,
        ))
        .expect("exit 3 with errors is still a payload");
        assert_eq!(partial.value["envelopes"][0]["id"], "a");
        assert_eq!(partial.errors.len(), 1);
        assert_eq!(
            partial.errors[0].code.as_deref(),
            Some("message-unreadable")
        );
        assert_eq!(
            partial.errors[0].summary(),
            "b: message-unreadable: No header"
        );
    }

    #[test]
    fn an_exit_three_without_item_errors_is_a_refusal() {
        let err = decode_partial::<serde_json::Value>(output(
            3,
            r#"{"code":"mailbox-not-found","error":"No such mailbox"}"#,
        ))
        .unwrap_err();
        match err {
            BackendError::Command {
                error_code, detail, ..
            } => {
                assert_eq!(error_code.as_deref(), Some("mailbox-not-found"));
                assert_eq!(detail, "mailbox-not-found: No such mailbox");
            }
            other => panic!("expected a command error, got {other:?}"),
        }
    }

    #[test]
    fn an_exit_two_is_a_command_error_with_its_code() {
        let err = decode_partial::<serde_json::Value>(output(
            2,
            r#"{"code":"usage-invalid","error":"unexpected argument"}"#,
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            BackendError::Command {
                code: Some(2),
                error_code: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn refusals_and_item_errors_render_readable_details() {
        let refusals = error_detail(&output(
            3,
            r#"{"refusals":[{"status":550,"code":"recipient-refused","message":"No such user"}]}"#,
        ));
        assert_eq!(refusals, "recipient-refused: No such user");

        let items = error_detail(&output(
            3,
            r#"{"errors":[{"id":"7","code":"message-not-found","error":"Gone"},
                           {"id":null,"error":"No code"}]}"#,
        ));
        assert_eq!(items, "7: message-not-found: Gone; No code");

        let coded = error_detail(&output(
            1,
            r#"{"code":"search-invalid","error":"Query refused","sources":["pimdir"]}"#,
        ));
        assert_eq!(coded, "search-invalid: Query refused (pimdir)");
    }

    #[test]
    fn a_failure_without_a_code_keeps_a_null_code() {
        assert_eq!(
            error_code_from_stdout_json(br#"{"errors":[{"id":"1","error":"plain"}]}"#),
            None
        );
        assert_eq!(
            error_code_from_stdout_json(br#"{"error":"plain","code":null}"#),
            None
        );
    }
}
