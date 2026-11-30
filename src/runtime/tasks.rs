//! The operation manager (plan §11): spawns one task per typed effect,
//! hands each request its `OperationId` and cancellation token, and feeds
//! results back into the reducer through the task result channel as
//! `Action::BackendCompleted`.
//!
//! Responsibilities:
//! - launch effects against the backend without blocking the UI loop;
//! - bound the concurrent backend child processes (issue 1v38): servers
//!   cap concurrent sessions per user (Gmail ~15; Exchange varies), so a
//!   burst of effects queues on a small permit pool instead of stacking
//!   dozens of simultaneous logins that the server rejects with
//!   confusing auth errors — cache, notification, and platform-open
//!   effects bypass the pool since they spawn no mail-server child
//!   (issue p723);
//! - map typed [`BackendError`]s into modal-ready [`OperationFailure`]s,
//!   sanitizing every detail before it can reach logs or the UI (plan §12);
//! - suppress results of cancelled operations — cancellation also
//!   terminates the child process the adapter owns (Phase 3.2), and the
//!   reducer rejects results for removed operation ids.

use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedSender;

use crate::app::effect::Effect;
use crate::app::operation::{
    AccountOperation, CacheOperation, DraftOperation, FileOperation, MailOperation, NotifyRequest,
    OperationFailure, OperationKind, OperationOutcome, OperationResult, PlatformOperation,
};
use crate::backend::{
    AccountTester, BackendError, MailBackend, Notifier, PathOpener, RequestContext,
};
use crate::discovery::EmailConfigDiscoverer;
use crate::domain::sanitize::sanitize;

/// Concurrent backend child processes the manager allows at once
/// (issue 1v38): small enough that a page load plus a bulk action never
/// trips a per-user session cap (Gmail ~15), large enough that the
/// search, the previews, and one or two interactive operations all make
/// progress. Queued operations acquire a permit before dispatching; the
/// spawn itself stays unbounded so cancellation tokens stay live.
///
/// The budget is *split in two* (ticket d5rf): interactive work gets the
/// foreground half and background-origin work gets the rest — half is
/// rounded *up* for the interactive pool so pressing Enter never waits
/// behind decoration. Both pools draw from the same total, so concurrent
/// mail-server sessions never exceed the total, but a background preview
/// can no longer occupy the last slot an interactive operation is about
/// to wait for.
///
/// Configurable (`[tmail.mail].max_concurrent_backend_calls`, ticket
/// 49eq): the caller passes the validated budget from the config file, so
/// a user with a fast terminal connection can raise the pool. Bounds and
/// the default live in [`crate::config`] next to the parser.
///
/// The two halves of the backend budget.
#[derive(Debug, Clone)]
struct PermitPools {
    /// Background-origin child processes (previews, timer refreshes).
    background: Arc<Semaphore>,
    /// Interactive child processes — what the user is waiting on.
    foreground: Arc<Semaphore>,
}

impl PermitPools {
    fn new(budget: usize) -> Self {
        // The config parser clamps the budget into
        // `[MIN_CONCURRENT_BACKEND_CALLS, MAX_CONCURRENT_BACKEND_CALLS]`,
        // so both halves are non-empty: a background pool of zero permits
        // would park previews and the timer refresh forever, and an empty
        // foreground one would park every interactive operation.
        debug_assert!(
            crate::config::MIN_CONCURRENT_BACKEND_CALLS <= budget,
            "the backend-call budget must contain a foreground and a background slot"
        );
        Self {
            background: Arc::new(Semaphore::new(crate::config::background_permits(budget))),
            foreground: Arc::new(Semaphore::new(crate::config::foreground_permits(budget))),
        }
    }

    /// The pool this effect queues on. Background-origin work is
    /// deliberately kept off the interactive pool (ticket d5rf).
    fn for_effect(&self, effect: &Effect) -> &Semaphore {
        if effect.is_background() {
            &self.background
        } else {
            &self.foreground
        }
    }
}

/// Whether the effect dispatches a mail-backend child process (issue
/// p723): only those queue on the bounded pool. The pool bounds
/// concurrent mail-server sessions against per-user caps (issue 1v38);
/// purely local work — cache file I/O, notifications, attachment-file
/// walks, platform opens — never touches the mail server, and holding a
/// permit for it would only invert priorities: a page-apply cache flood
/// could starve an interactive `LoadPage` (the pool holds the whole
/// interactive budget),
/// and a hung child would starve cache hits in return. Denylist, so a
/// new backend arm defaults to permitted (safe direction: the pool
/// bounds the dispatching, not the spawn).
fn uses_backend_process(kind: &OperationKind) -> bool {
    match kind {
        OperationKind::Mail(op) => op.uses_backend_process(),
        OperationKind::Draft(op) => op.uses_backend_process(),
        OperationKind::Files(op) => op.uses_backend_process(),
        OperationKind::Platform(op) => op.uses_backend_process(),
        OperationKind::Account(op) => op.uses_backend_process(),
        OperationKind::Notify(request) => request.uses_backend_process(),
        OperationKind::Cache(op) => op.uses_backend_process(),
    }
}

/// Spawns backend tasks for the effects the reducer emits.
pub struct OperationManager {
    backend: Arc<dyn MailBackend>,
    /// Platform open-with adapter for `OpenPath` effects (plan §15,
    /// Phase 8.5): `open`/`xdg-open`, spawned directly.
    opener: Arc<dyn PathOpener>,
    /// New-mail notification adapter (ticket b28p): terminal bell or
    /// `notify-rust`. Injected like the opener so tests never ring or
    /// pop a real notification.
    notifier: Arc<dyn Notifier>,
    /// The email settings discoverer for the wizard's `DiscoverConfig`
    /// effects (ADR 0003 §3.7): injected like the backend and opener,
    /// so tests and smoke runs swap in a fake.
    discoverer: Arc<dyn EmailConfigDiscoverer>,
    /// The wizard credential-test adapter (ADR 0003 §3.4): injected like
    /// the discoverer, so the manager stays adapter-agnostic and tests
    /// swap in a fake (ticket 55t6).
    tester: Arc<dyn AccountTester>,
    /// The summary/message cache (ticket haeb): cache reads and writes
    /// are file I/O, so they run here on the blocking pool — the reducer
    /// stays I/O-free. `None` disables caching (unknown data dir).
    cache: Option<crate::app::page_cache::PageCache>,
    /// Bounds the concurrently *dispatching* backend children (issue
    /// 1v38, gated by [`uses_backend_process`] — issue p723): only tasks
    /// running a mail-backend child process acquire one permit and hold it
    /// to completion; local work dispatches without one. Split by origin
    /// (ticket d5rf), so a background preview never occupies the permit an
    /// interactive operation is about to wait for. Sized from the
    /// configured `[tmail.mail].max_concurrent_backend_calls` budget
    /// (ticket 49eq).
    permits: PermitPools,
    results: UnboundedSender<OperationResult>,
}

impl OperationManager {
    /// Build a manager with the documented default backend-call budget
    /// (see [`crate::config::DEFAULT_MAX_CONCURRENT_BACKEND_CALLS`]);
    /// size the pools from a configured budget with
    /// [`OperationManager::with_backend_call_budget`].
    pub fn new(
        backend: Arc<dyn MailBackend>,
        opener: Arc<dyn PathOpener>,
        notifier: Arc<dyn Notifier>,
        discoverer: Arc<dyn EmailConfigDiscoverer>,
        tester: Arc<dyn AccountTester>,
        cache: Option<crate::app::page_cache::PageCache>,
        results: UnboundedSender<OperationResult>,
    ) -> Self {
        Self {
            backend,
            opener,
            notifier,
            discoverer,
            tester,
            cache,
            permits: PermitPools::new(crate::config::DEFAULT_MAX_CONCURRENT_BACKEND_CALLS),
            results,
        }
    }

    /// Size the permit pools from a configured
    /// `[tmail.mail].max_concurrent_backend_calls` value (ticket 49eq):
    /// the validated budget from the config file, so a user with a fast
    /// terminal connection can raise the pool. Production callers chain
    /// this right after [`OperationManager::new`]; tests keep the default.
    pub fn with_backend_call_budget(mut self, backend_call_budget: usize) -> Self {
        self.permits = PermitPools::new(backend_call_budget);
        self
    }

    /// Launch one effect. The cancellation token comes from the operation
    /// registry (`AppState.session.operations`), so `Esc` reaches the child process.
    ///
    /// Only effects that dispatch a mail-backend child process acquire one
    /// permit first (issue 1v38, gated per [`uses_backend_process`]): a
    /// burst of backend calls queues on the pool instead of stacking
    /// unbounded concurrent IMAP sessions the server would reject, while
    /// local work (cache I/O, notifications, platform opens) dispatches
    /// immediately (issue p723). The spawn itself is unbounded, so a queued
    /// task still observes its cancellation token and exits silently — the
    /// permit (if taken) drops and the result is suppressed exactly like a
    /// cancelled in-flight operation.
    ///
    /// Ticket d5rf: the pool is chosen by the effect's origin, so a
    /// background preview queues on its own smaller pool and can never
    /// occupy the permit an interactive operation is about to wait for.
    /// The two pools share the configured backend-call budget (ticket
    /// 49eq), so concurrent mail-server sessions never exceed it.
    ///
    /// Ticket xvcp: cancellation is observed at the pool gate too — the
    /// acquire races the token, and the dispatch is re-checked once the
    /// permit is in hand, so an operation cancelled while queued never
    /// dispatches (a cancelled `send` must not start a child at all, and
    /// the queue wait itself is bounded by the cancel).
    pub fn launch(&self, effect: Effect, ctx: RequestContext) {
        let backend = Arc::clone(&self.backend);
        let opener = Arc::clone(&self.opener);
        let notifier = Arc::clone(&self.notifier);
        let discoverer = Arc::clone(&self.discoverer);
        let tester = Arc::clone(&self.tester);
        let cache = self.cache.clone();
        let permits = self.permits.clone();
        let results = self.results.clone();
        let id = effect.id;
        tokio::spawn(async move {
            tracing::debug!(id = %id, "operation launched");
            // Issue 1v38 / p723: only backend child processes queue behind
            // the bounded pool. `acquire` can only fail when the semaphore
            // is closed, and the manager never closes it. The wait races
            // the cancellation token (ticket xvcp): a cancelled entry
            // leaves the queue without a permit instead of dispatching on
            // the next free slot.
            let pool = permits.for_effect(&effect);
            let _permit = if uses_backend_process(&effect.kind) {
                tokio::select! {
                    _ = ctx.cancellation.cancelled() => {
                        tracing::debug!(id = %id, "operation cancelled while queued");
                        return;
                    }
                    permit = async {
                        pool
                            .acquire()
                            .await
                            .expect("semaphore never closed")
                    } => Some(permit),
                }
            } else {
                None
            };
            // The token may have fired between the acquire and this
            // dispatch: never create a child for it (ticket xvcp). A
            // cancelled in-flight run is suppressed by the same
            // Cancelled-arm machinery once it dispatches.
            if ctx.cancellation.is_cancelled() {
                tracing::debug!(id = %id, "operation cancelled at dispatch; result suppressed");
                return;
            }
            match run_effect(
                &backend,
                &opener,
                &notifier,
                &discoverer,
                &tester,
                &cache,
                &effect,
                &ctx,
            )
            .await
            {
                Some(outcome) => {
                    // The channel lives for the whole session; a send
                    // failure means the loop is shutting down and the
                    // result can be dropped.
                    let _ = results.send(OperationResult { id, outcome });
                }
                None => {
                    // Cancelled before completion: no result, no modal
                    // (plan §11: cancelled work never mutates state).
                    tracing::debug!(id = %id, "operation cancelled; result suppressed");
                }
            }
        });
    }
}

/// Execute one effect and translate the backend result. `None` means the
/// operation was cancelled — there is nothing to report.
///
/// The plain `OperationKind` arms dispatch through [`run_call`]: a backend
/// call, a success payload, and the shared `operation_failure` error
/// mapping. Only the arms with a different control shape (attachment
/// explorer, platform opener, editor, discovery, credential test, account
/// save) are spelled out.
#[allow(clippy::too_many_arguments)]
async fn run_effect(
    backend: &Arc<dyn MailBackend>,
    opener: &Arc<dyn PathOpener>,
    notifier: &Arc<dyn Notifier>,
    discoverer: &Arc<dyn EmailConfigDiscoverer>,
    tester: &Arc<dyn AccountTester>,
    cache: &Option<crate::app::page_cache::PageCache>,
    effect: &Effect,
    ctx: &RequestContext,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    // Issue ceh0: the dispatch is per family — each family runner owns
    // its variants' calls, so a new operation lands in one family module
    // instead of a central ~400-line match.
    match &effect.kind {
        OperationKind::Mail(op) => run_mail_call(backend, effect, ctx, op).await,
        OperationKind::Draft(op) => run_draft_call(backend, effect, ctx, op).await,
        OperationKind::Files(op) => run_files_call(backend, effect, ctx, op).await,
        OperationKind::Platform(op) => run_platform_call(opener, effect, op).await,
        OperationKind::Account(op) => run_account_call(discoverer, tester, effect, ctx, op).await,
        OperationKind::Notify(request) => run_notify_call(notifier, request).await,
        OperationKind::Cache(op) => run_cache_call(cache, op).await,
    }
}

// ── Mail family: list/reader reads, flags, moves ─────────────────────────

async fn run_mail_call(
    backend: &Arc<dyn MailBackend>,
    effect: &Effect,
    ctx: &RequestContext,
    op: &MailOperation,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    match op {
        MailOperation::LoadMailboxes => {
            run_call(
                effect,
                ctx,
                |c| backend.list_mailboxes(c),
                OperationOutcome::Mailboxes,
            )
            .await
        }
        MailOperation::LoadPage(request) => {
            run_call(
                effect,
                ctx,
                {
                    let request = request.clone();
                    move |c| backend.list_messages(c, request)
                },
                OperationOutcome::Page,
            )
            .await
        }
        MailOperation::Search(request) => {
            run_call(
                effect,
                ctx,
                {
                    let request = request.clone();
                    move |c| backend.search_messages(c, request)
                },
                OperationOutcome::Page,
            )
            .await
        }
        // Reader load and list preview (ticket wxtx): the manager derives
        // the list row's one-line preview on the blocking pool, so the
        // reducer never spends a frame on a full body conversion (ticket
        // j3zr).
        MailOperation::LoadMessage(locator) | MailOperation::Preview(locator) => {
            run_message_call(backend, effect, ctx, locator).await
        }
        // Draft reopen and the list-initiated composer seed share the same
        // backend call and payload shape, but neither ever renders a list
        // row, so no preview is derived for them.
        MailOperation::OpenDraft(locator) | MailOperation::SeedComposer { locator, .. } => {
            run_call(
                effect,
                ctx,
                {
                    let locator = locator.clone();
                    move |c| backend.get_message(c, locator)
                },
                |message| OperationOutcome::Message(Box::new(message)),
            )
            .await
        }
        MailOperation::SetRead { locator, read } => {
            run_call(
                effect,
                ctx,
                {
                    let locator = locator.clone();
                    let read = *read;
                    move |c| backend.set_read(c, locator, read)
                },
                |_| OperationOutcome::Done,
            )
            .await
        }
        // One backend call for the whole selection (ticket aavy).
        MailOperation::SetReadBulk { locators, read } => {
            run_call(
                effect,
                ctx,
                {
                    let locators = locators.clone();
                    let read = *read;
                    move |c| backend.set_read_bulk(c, locators, read)
                },
                |_| OperationOutcome::Done,
            )
            .await
        }
        MailOperation::SetStarred { locator, starred } => {
            run_call(
                effect,
                ctx,
                {
                    let locator = locator.clone();
                    let starred = *starred;
                    move |c| backend.set_starred(c, locator, starred)
                },
                |_| OperationOutcome::Done,
            )
            .await
        }
        MailOperation::Archive(locator) => {
            run_call(
                effect,
                ctx,
                {
                    let locator = locator.clone();
                    move |c| backend.archive(c, locator)
                },
                |_| OperationOutcome::Done,
            )
            .await
        }
        MailOperation::Trash(locator) => {
            run_call(
                effect,
                ctx,
                {
                    let locator = locator.clone();
                    move |c| backend.trash(c, locator)
                },
                |_| OperationOutcome::Done,
            )
            .await
        }
        MailOperation::ArchiveBulk(locators) => {
            run_call(
                effect,
                ctx,
                {
                    let locators = locators.clone();
                    move |c| backend.archive_bulk(c, locators)
                },
                |_| OperationOutcome::Done,
            )
            .await
        }
        MailOperation::TrashBulk(locators) => {
            run_call(
                effect,
                ctx,
                {
                    let locators = locators.clone();
                    move |c| backend.trash_bulk(c, locators)
                },
                |_| OperationOutcome::Done,
            )
            .await
        }
    }
}

// ── Draft family: autosave/push, restore, discard/sent cleanup, send ─────

async fn run_draft_call(
    backend: &Arc<dyn MailBackend>,
    effect: &Effect,
    ctx: &RequestContext,
    op: &DraftOperation,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    match op {
        DraftOperation::SaveDraft { draft } => {
            // Shared, not copied (issue 6m97): the launch path takes a
            // refcount bump; the registry holds the same payload alive
            // for the retry intent, so the one deep copy left is the
            // backend's own by-value parameter.
            let draft = Arc::clone(draft);
            run_call(
                effect,
                ctx,
                move |c| backend.save_draft(c, (*draft).clone()),
                |remote_id| OperationOutcome::DraftSaved { remote_id },
            )
            .await
        }
        DraftOperation::LoadDrafts => {
            run_call(
                effect,
                ctx,
                |c| backend.load_drafts(c),
                OperationOutcome::Drafts,
            )
            .await
        }
        DraftOperation::DeleteDraft { draft, .. } => {
            // Shared, not copied (issue 6m97): as with `SaveDraft`.
            let draft = Arc::clone(draft);
            run_call(
                effect,
                ctx,
                move |c| backend.delete_draft(c, (*draft).clone()),
                |_| OperationOutcome::Done,
            )
            .await
        }
        DraftOperation::Send { message, .. } => {
            // Shared, not copied (issue 6m97): as with `SaveDraft`. The
            // carried draft snapshot belongs to the reducer's confirmed-send
            // cleanup; the backend only needs the message.
            let message = Arc::clone(message);
            run_call(
                effect,
                ctx,
                move |c| backend.send_message(c, (*message).clone()),
                OperationOutcome::SendOutcome,
            )
            .await
        }
    }
}

// ── Files family: attachment validation, chooser, save ───────────────────

async fn run_files_call(
    backend: &Arc<dyn MailBackend>,
    effect: &Effect,
    ctx: &RequestContext,
    op: &FileOperation,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    match op {
        FileOperation::ReadAttachment { path } => {
            run_call(
                effect,
                ctx,
                {
                    let path = path.clone();
                    move |c| backend.read_attachment(c, path)
                },
                OperationOutcome::Attachment,
            )
            .await
        }
        FileOperation::ListAttachmentFiles { path } => {
            // The directory walk is file I/O: it hops to the blocking pool
            // so the single-threaded runtime never stalls (plan §3).
            let path = path.clone();
            match tokio::task::spawn_blocking(move || build_attachment_explorer(path.as_deref()))
                .await
            {
                Ok(Ok(explorer)) => Some(Ok(OperationOutcome::Explorer(Box::new(explorer)))),
                Ok(Err(detail)) => Some(Err(plain_failure(effect, &detail))),
                Err(err) => Some(Err(plain_failure(
                    effect,
                    &format!("directory listing task failed: {err}"),
                ))),
            }
        }
        FileOperation::SaveAttachment { request, .. } => {
            run_call(
                effect,
                ctx,
                {
                    let request = request.clone();
                    move |c| backend.save_attachment(c, request)
                },
                OperationOutcome::SavedPath,
            )
            .await
        }
    }
}

// ── Platform family: desktop handoffs ─────────────────────────────────────

async fn run_platform_call(
    opener: &Arc<dyn PathOpener>,
    effect: &Effect,
    op: &PlatformOperation,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    match op {
        PlatformOperation::OpenPath { path } => {
            tracing::debug!(path = %path.display(), "opening with platform handler");
            // Spawned directly (argv, no shell); not cancellable, so no
            // token dance here — the handler app owns its own lifetime.
            match opener.open(path).await {
                Ok(()) => Some(Ok(OperationOutcome::Done)),
                Err(err) => Some(Err(plain_failure(
                    effect,
                    &format!("`{}` could not be opened: {err}", path.display()),
                ))),
            }
        }
        PlatformOperation::OpenUrl { url } => {
            // The logged representation is masked (review 28): a URL can
            // carry userinfo (`https://user:pass@host`), and the debug
            // log must not preserve it — the dispatched URL is unchanged.
            tracing::debug!(url = %sanitize(url), "opening link with platform handler");
            // Spawned directly (argv, no shell); the opener itself refuses
            // non-web schemes before dispatching (ticket hc9n).
            match opener.open_url(url).await {
                Ok(()) => Some(Ok(OperationOutcome::Done)),
                Err(err) => Some(Err(plain_failure(
                    effect,
                    &format!("`{url}` could not be opened: {err}"),
                ))),
            }
        }
        // The external editor never reaches the manager: the main loop
        // runs it synchronously on the terminal owner (plan §14, Phase
        // 11). This arm keeps the match total; reaching it would mean the
        // editor was spawned behind a suspended TUI, so nothing is
        // reported and the registry entry is finished by the real runner.
        PlatformOperation::EditExternally { .. } => {
            tracing::error!(id = %effect.id, "external editor effect reached the operation manager");
            None
        }
    }
}

// ── Account family: wizard discovery, credential test, save ──────────────

async fn run_account_call(
    discoverer: &Arc<dyn EmailConfigDiscoverer>,
    tester: &Arc<dyn AccountTester>,
    effect: &Effect,
    ctx: &RequestContext,
    op: &AccountOperation,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    match op {
        // Wizard discovery (ADR 0003 §3.3): the injected discoverer runs
        // the bounded blocking client on its own worker thread. `Err` is
        // a discoverer-level break surfaced like every operation failure;
        // `Ok(empty)` strictly means "nothing found in time".
        AccountOperation::DiscoverConfig { email } => match discoverer.discover(email).await {
            Ok(services) => Some(Ok(OperationOutcome::Discovered(services))),
            // The typed discovery error is flattened to its display form at
            // the modal boundary (plan §12: typed errors at the backend,
            // display strings at the app layer); the source chain surfaces
            // in logs above.
            Err(err) => Some(Err(plain_failure(effect, &err.to_string()))),
        },
        // Wizard credential test (ADR 0003 §3.4): the injected tester runs
        // its credential path against a temporary 0600 config; the detail
        // of a failure is sanitized below like every other backend error.
        AccountOperation::TestAccount { draft } => {
            match tester.test_account(draft, ctx.cancellation.clone()).await {
                Ok(mailboxes) => Some(Ok(OperationOutcome::TestAccountCompleted { mailboxes })),
                Err(err) => operation_failure(effect, err).map(Err),
            }
        } // Wizard save (ADR 0003 §3.6): server-side provisioning first
        // (issue txps) — the missing special folders are created best
        // effort and only the server-confirmed ones join the alias
        // table — then the format-preserving merge runs on the blocking
        // pool (file I/O), keeping the reducer I/O-free and the runtime
        // loop unblocked.
        AccountOperation::SaveAccount {
            path,
            draft,
            create,
        } => {
            let path = path.clone();
            let mut draft = draft.as_ref().clone();
            let create = create.clone();
            let confirmed = if create.is_empty() {
                Vec::new()
            } else {
                let names: Vec<String> = create.iter().map(|(_, name)| name.clone()).collect();
                match tester
                    .ensure_mailboxes(&draft, &names, ctx.cancellation.clone())
                    .await
                {
                    Ok(confirmed) => confirmed,
                    // Review finding 44 (comment/behavior agreement): any
                    // provisioning failure aborts the whole save — merely
                    // cancelled provisioning produces no failure at all
                    // (the mapper turns `Cancelled` into `None`), so the
                    // user sees no error and the save silently never
                    // happens. Non-cancelled errors surface here as a
                    // visible failure; the save never proceeds with only
                    // part of the previewed folders created. Inside
                    // `ensure_mailbox_names` itself, per-folder refusals
                    // (e.g. "already exists") degrade there, and the
                    // server-confirmed subset still returns Ok.
                    Err(err) => return operation_failure(effect, err).map(Err),
                }
            };
            let created_mailboxes = confirmed.clone();
            for (role, name) in &create {
                if confirmed.iter().any(|item| item == name)
                    && !draft.aliases.iter().any(|(key, _)| key == role)
                {
                    draft.aliases.push((role.clone(), name.clone()));
                }
            }
            match tokio::task::spawn_blocking(move || {
                crate::config::write::save_account(&path, &draft)
            })
            .await
            {
                Ok(Ok(report)) => Some(Ok(OperationOutcome::AccountSaved {
                    path: report.path,
                    created: report.created,
                    permissions_warning: report.permissions_warning,
                    created_mailboxes,
                })),
                Ok(Err(detail)) => Some(Err(plain_failure(effect, &detail))),
                Err(err) => Some(Err(plain_failure(
                    effect,
                    &format!("account save task failed: {err}"),
                ))),
            }
        }
    }
}

// ── Notify family: best-effort new-mail side effects ──────────────────────

async fn run_notify_call(
    notifier: &Arc<dyn Notifier>,
    request: &NotifyRequest,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    match request {
        // One byte to stdout — but a write to a flow-controlled
        // or full tty buffer can block, so it hops to the blocking
        // pool like the Desktop arm. A single-byte write cannot
        // split a frame's escape sequences (each `write(2)` lands
        // whole), so offloading it is safe for the terminal.
        NotifyRequest::Bell => {
            let notifier = Arc::clone(notifier);
            let rung = tokio::task::spawn_blocking(move || notifier.bell()).await;
            match rung {
                Ok(Ok(())) => tracing::debug!("bell rung"),
                Ok(Err(err)) => tracing::warn!(%err, "bell notification failed"),
                Err(err) => tracing::warn!(%err, "bell task failed"),
            }
        }
        // notify-rust blocks while the desktop service answers,
        // and the main runtime is single-threaded: the delivery
        // runs on the blocking pool so the frame loop never waits.
        NotifyRequest::Desktop { summary, body } => {
            let notifier = Arc::clone(notifier);
            let summary = summary.clone();
            let body = body.clone();
            let delivered = tokio::task::spawn_blocking(move || {
                let result = notifier.notify(&summary, &body);
                if result.is_ok() {
                    tracing::debug!(summary = %summary, "desktop notification sent");
                }
                result
            })
            .await;
            match delivered {
                Ok(Ok(())) => {}
                Ok(Err(detail)) => tracing::warn!(detail = %detail, "notification failed"),
                Err(err) => tracing::warn!(%err, "notification task failed"),
            }
        }
    }
    Some(Ok(OperationOutcome::Done))
}

// ── Cache family: off-thread summary/message/mailbox cache I/O ────────────
//
// Every arm hops to the blocking pool: the main runtime is
// single-threaded, and a cache read or write must never stall the
// frame loop. Reads never fail — a broken cache degrades to a
// miss; writes are best-effort (failures are logged inside the
// cache) and always report Done.

async fn run_cache_call(
    cache: &Option<crate::app::page_cache::PageCache>,
    op: &CacheOperation,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    match op {
        CacheOperation::CacheListLoad {
            mailbox,
            query,
            offset,
            limit,
            ..
        } => {
            let mailbox = mailbox.clone();
            let query = query.clone();
            let offset = *offset;
            let limit = *limit;
            let page = run_cache(cache, move |cache| {
                cache.load(&mailbox, query.as_deref(), offset, limit)
            })
            .await;
            Some(Ok(match page {
                Some(page) => OperationOutcome::CachedPage(page),
                None => OperationOutcome::CacheMiss,
            }))
        }
        CacheOperation::CacheListStore {
            mailbox,
            query,
            page,
        } => {
            let mailbox = mailbox.clone();
            let query = query.clone();
            // Shared, not copied (issue cbkz): the store path travels by
            // reference count, never a deep page copy.
            let page = Arc::clone(page);
            run_cache_store(cache, move |cache| {
                cache.store(&mailbox, query.as_deref(), &page)
            })
            .await;
            Some(Ok(OperationOutcome::Done))
        }
        CacheOperation::CacheListEvict {
            mailbox,
            query,
            offset,
        } => {
            let mailbox = mailbox.clone();
            let query = query.clone();
            let offset = *offset;
            run_cache_store(cache, move |cache| {
                match offset {
                    // One named page under one query namespace…
                    Some(offset) => cache.evict(&mailbox, query.as_deref(), offset),
                    // …or the whole mailbox sweep (review 14).
                    None => cache.evict_mailbox(&mailbox),
                }
            })
            .await;
            Some(Ok(OperationOutcome::Done))
        }
        CacheOperation::CacheMailboxesLoad => {
            let mailboxes = run_cache(cache, move |cache| cache.load_mailboxes()).await;
            Some(Ok(match mailboxes {
                Some(mailboxes) => OperationOutcome::CachedMailboxes(mailboxes),
                None => OperationOutcome::CacheMiss,
            }))
        }
        CacheOperation::CacheMailboxesStore { mailboxes } => {
            let mailboxes = mailboxes.clone();
            run_cache_store(cache, move |cache| cache.store_mailboxes(&mailboxes)).await;
            Some(Ok(OperationOutcome::Done))
        }
        CacheOperation::CacheMessageLoad { locator } => {
            let mailbox = locator.mailbox.clone();
            let id = locator.id.0.clone();
            let message = run_cache(cache, move |cache| cache.load_message(&mailbox, &id)).await;
            Some(Ok(match message {
                Some(message) => OperationOutcome::CachedMessage(Box::new(message)),
                None => OperationOutcome::CacheMiss,
            }))
        }
        CacheOperation::CachePreviewLoad { locator } => {
            let mailbox = locator.mailbox.clone();
            let id = locator.id.0.clone();
            // The preview derivation rides the same blocking-pool hop as
            // the read itself (ticket j3zr): one row's snippet is a full
            // HTML→text pass, and a page starts many of these at once.
            let served = run_cache(cache, move |cache| {
                cache.load_message(&mailbox, &id).map(|message| {
                    let preview = crate::view::rich::preview_text(&message);
                    (message, preview)
                })
            })
            .await;
            Some(Ok(match served {
                Some((message, preview)) => OperationOutcome::MessagePreview {
                    message: Box::new(message),
                    preview,
                },
                None => OperationOutcome::CacheMiss,
            }))
        }
        CacheOperation::CacheMessageStore {
            mailbox,
            id,
            message,
        } => {
            let mailbox = mailbox.clone();
            let id = id.clone();
            // Shared, not copied (ticket pa64): the store closure takes a
            // refcount bump, never a body clone.
            let message = Arc::clone(message);
            run_cache_store(cache, move |cache| {
                cache.store_message(&mailbox, &id, &message)
            })
            .await;
            Some(Ok(OperationOutcome::Done))
        }
    }
}

/// Run one cache read on the blocking pool. `None` when caching is
/// disabled or the entry is absent — both are ordinary misses.
async fn run_cache<T, F>(cache: &Option<crate::app::page_cache::PageCache>, task: F) -> Option<T>
where
    F: FnOnce(crate::app::page_cache::PageCache) -> Option<T> + Send + 'static,
    T: Send + 'static,
{
    let cache = cache.clone()?;
    tokio::task::spawn_blocking(move || task(cache))
        .await
        .unwrap_or_else(|err| {
            tracing::debug!(%err, "cache read task failed");
            None
        })
}

/// Run one cache write on the blocking pool. Best-effort: a failed task
/// is logged, never surfaced — the cache is an optimization.
async fn run_cache_store<F>(cache: &Option<crate::app::page_cache::PageCache>, task: F)
where
    F: FnOnce(crate::app::page_cache::PageCache) + Send + 'static,
{
    let Some(cache) = cache.clone() else {
        return;
    };
    if let Err(err) = tokio::task::spawn_blocking(move || task(cache)).await {
        tracing::debug!(%err, "cache write task failed");
    }
}

/// Run one backend call through the shared outcome/error translation:
/// success maps `value` through `build`, failure maps through
/// [`operation_failure`], and `None` means the operation was cancelled
/// while it waited for a permit ([`OperationManager::launch`] leaves the
/// queue silently in that case). Collapses the per-kind copies of the same
/// success/error match.
///
/// Generic over the mapped type so a caller that needs the raw value first
/// — [`run_message_call`] derives the list preview off the runtime before
/// building an outcome — can take it without a stand-in mapping.
async fn run_call<F, Fut, T, O>(
    effect: &Effect,
    ctx: &RequestContext,
    call: F,
    build: impl Fn(T) -> O,
) -> Option<Result<O, OperationFailure>>
where
    F: FnOnce(RequestContext) -> Fut,
    Fut: std::future::Future<Output = crate::backend::BackendResult<T>>,
{
    match call(ctx.clone()).await {
        Ok(value) => Some(Ok(build(value))),
        Err(err) => operation_failure(effect, err).map(Err),
    }
}

/// Fetch one full message and derive the list row's preview with it,
/// off the runtime (ticket j3zr).
///
/// The preview is a full HTML→text conversion over the body — tens of
/// milliseconds for a large message — and the runtime is single-threaded
/// (plan §3), so running it inline here would stall the frame loop. The
/// decode of the child output already hops to the pool (`decode_on_pool`),
/// and this is the same trade one argument later: the message crosses
/// into the reducer with everything the list row needs attached.
///
/// `None` means the operation was cancelled while it waited for a permit,
/// exactly as [`run_call`] reports it.
async fn run_message_call(
    backend: &Arc<dyn MailBackend>,
    effect: &Effect,
    ctx: &RequestContext,
    locator: &crate::domain::MessageLocator,
) -> Option<Result<OperationOutcome, OperationFailure>> {
    let locator = locator.clone();
    let fetched = run_call(effect, ctx, move |c| backend.get_message(c, locator), |m| m).await?;
    let outcome = match fetched {
        Err(failure) => Err(failure),
        Ok(message) => {
            let derived = tokio::task::spawn_blocking(move || {
                let preview = crate::view::rich::preview_text(&message);
                (message, preview)
            })
            .await;
            match derived {
                Ok((message, preview)) => Ok(OperationOutcome::MessagePreview {
                    message: Box::new(message),
                    preview,
                }),
                Err(join) => Err(plain_failure(
                    effect,
                    &format!("message preview task failed: {join}"),
                )),
            }
        }
    };
    Some(outcome)
}

/// A structural failure that is not a [`BackendError`] (file I/O in the
/// manager: the attachment explorer, the platform opener, the account
/// save, the credential-test timeout): same shape and sanitize path as
/// [`operation_failure`], minus the exit code.
fn plain_failure(effect: &Effect, detail: &str) -> OperationFailure {
    tracing::debug!(id = %effect.id, "operation failed");
    OperationFailure {
        code: None,
        // Sanitized before entering state/UI or logs (plan §12).
        detail: sanitize(detail),
        retry: Some(effect.retry_spec()),
        // Structural failures are never ambiguous (plan §12).
        ambiguous: false,
    }
}

/// Build the attachment chooser's explorer state for `path` (ticket
/// 95x0). `None` means the user's home directory — where attachments
/// usually live — with the working directory as the fallback; an
/// unreachable home falls back to the working directory too.
fn build_attachment_explorer(
    path: Option<&std::path::Path>,
) -> Result<ratatui_explorer::FileExplorer, String> {
    let target = path
        .map(std::path::Path::to_path_buf)
        .or_else(crate::domain::paths::home_dir)
        .filter(|dir| dir.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| {
            String::from("no home or working directory available for the attachment chooser")
        })?;
    tracing::debug!(path = %target.display(), "listing attachment chooser directory");
    let listed = target.display().to_string();
    ratatui_explorer::FileExplorerBuilder::build_with_working_dir(target)
        .map_err(|err| format!("could not list `{listed}`: {err}"))
}

/// Map a backend error into a modal-ready failure (plan §12): exit status,
/// sanitized detail, and the typed retry intent. Cancelled operations
/// produce no failure at all. These failures are always *structural*
/// (the request could not even run: missing identity, refused request,
/// spawn I/O) — a send that ran and failed is classified inside
/// [`SendOutcome`](crate::domain::SendOutcome) instead, so nothing here
/// is ever ambiguous (plan §12).
fn operation_failure(effect: &Effect, err: BackendError) -> Option<OperationFailure> {
    if matches!(err, BackendError::Cancelled) {
        return None;
    }
    let (code, detail) = match &err {
        BackendError::Command {
            program,
            code,
            error_code,
            detail,
        } => (
            *code,
            match error_code {
                Some(error_code) => {
                    format!("`{program}` command failed ({error_code}): {detail}")
                }
                None => format!("`{program}` command failed: {detail}"),
            },
        ),
        BackendError::Partial { error_code, detail } => {
            let detail = match error_code {
                Some(error_code) => format!("{error_code}: {detail}"),
                None => detail.clone(),
            };
            return Some(OperationFailure {
                code: None,
                detail: sanitize(&detail),
                // A partial write already changed what it could: retrying
                // the whole batch would repeat the successful items.
                retry: None,
                ambiguous: false,
            });
        }
        BackendError::InvalidOutput(detail) | BackendError::InvalidRequest(detail) => {
            (None, detail.clone())
        }
        BackendError::File(detail) => (None, detail.clone()),
        BackendError::Spawn { program, source } => (
            None,
            format!("`{program}` executable could not be run: {source}"),
        ),
        BackendError::Timeout { program, secs } => {
            (None, format!("`{program}` call timed out after {secs}s"))
        }
        BackendError::Io(err) => (None, err.to_string()),
        BackendError::Cancelled => unreachable!("matched above"),
    };
    tracing::debug!(id = %effect.id, ?code, "operation failed");
    Some(OperationFailure {
        code,
        // Sanitized before entering state/UI or logs (plan §12).
        detail: sanitize(&detail),
        retry: Some(effect.retry_spec()),
        // Structural failures are never ambiguous: a send that ran is
        // classified into SendOutcome by the backend (plan §12) — its
        // budget kill included (ticket frmm: a send timeout is
        // delivery-ambiguous and never reaches this mapping) — and every
        // other operation has no delivery side effect to guess about.
        ambiguous: false,
    })
}

/// No test drives `TestAccount` through the manager yet: the fake
/// refuses everything so an accidental call is loud.
#[cfg(test)]
struct InertTester;

#[cfg(test)]
#[async_trait::async_trait]
impl AccountTester for InertTester {
    async fn test_account(
        &self,
        _draft: &crate::config::write::DraftAccount,
        _cancellation: tokio_util::sync::CancellationToken,
    ) -> crate::backend::BackendResult<Vec<crate::domain::TestedMailbox>> {
        Err(BackendError::InvalidRequest(String::from("unused")))
    }

    async fn ensure_mailboxes(
        &self,
        _draft: &crate::config::write::DraftAccount,
        _names: &[String],
        _cancellation: tokio_util::sync::CancellationToken,
    ) -> crate::backend::BackendResult<Vec<String>> {
        Err(BackendError::InvalidRequest(String::from("unused")))
    }
}

/// The configured budget the test managers build with (ticket 49eq):
/// the documented `[tmail.mail].max_concurrent_backend_calls` default.
#[cfg(test)]
const MAX_CONCURRENT_BACKEND_CALLS: usize = crate::config::DEFAULT_MAX_CONCURRENT_BACKEND_CALLS;

/// The interactive half of [`MAX_CONCURRENT_BACKEND_CALLS`], per the
/// config split (half rounded up, ticket d5rf).
#[cfg(test)]
const FOREGROUND_PERMITS: usize =
    crate::config::foreground_permits(crate::config::DEFAULT_MAX_CONCURRENT_BACKEND_CALLS);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::operation::{OperationId, OperationOrigin};
    use crate::backend::BackendResult;
    use crate::domain::{
        Mailbox, MailboxId, Message, MessageId, MessageLocator, MessageSummary, Page, PageRequest,
        SearchRequest,
    };
    use std::time::Duration;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use tokio_util::sync::CancellationToken;

    fn ctx(id: u64, token: &CancellationToken) -> RequestContext {
        RequestContext {
            operation: OperationId(id),
            cancellation: token.clone(),
        }
    }

    fn page_request(mailbox: &str) -> PageRequest {
        PageRequest {
            mailbox_id: MailboxId(String::from(mailbox)),
            offset: 0,
            limit: 20,
        }
    }

    fn command_error(code: Option<i32>, detail: &str) -> BackendError {
        BackendError::Command {
            program: String::from("fake-himalaya"),
            code,
            error_code: None,
            detail: detail.to_owned(),
        }
    }

    /// Fake backend: per-operation latency and optional failure, honoring
    /// cancellation the way the real adapter does.
    struct FakeBackend {
        mailboxes_delay: Duration,
        messages_delay: Duration,
        /// `(exit code, detail)` of a failed command.
        error: Option<(Option<i32>, String)>,
        /// Journal-restored drafts for `load_drafts`.
        drafts: Vec<crate::domain::RestoredDraft>,
    }

    impl FakeBackend {
        fn ok() -> Self {
            Self {
                mailboxes_delay: Duration::ZERO,
                messages_delay: Duration::ZERO,
                error: None,
                drafts: Vec::new(),
            }
        }

        fn failing(code: Option<i32>, detail: &str) -> Self {
            Self {
                mailboxes_delay: Duration::ZERO,
                messages_delay: Duration::ZERO,
                error: Some((code, String::from(detail))),
                drafts: Vec::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl MailBackend for FakeBackend {
        async fn list_mailboxes(&self, req: RequestContext) -> BackendResult<Vec<Mailbox>> {
            tokio::select! {
                _ = tokio::time::sleep(self.mailboxes_delay) => match &self.error {
                    Some((code, detail)) => Err(command_error(*code, detail)),
                    None => Ok(Vec::new()),
                },
                _ = req.cancellation.cancelled() => Err(BackendError::Cancelled),
            }
        }

        async fn list_messages(
            &self,
            req: RequestContext,
            _page: PageRequest,
        ) -> BackendResult<Page<MessageSummary>> {
            tokio::select! {
                _ = tokio::time::sleep(self.messages_delay) => match &self.error {
                    Some((code, detail)) => Err(command_error(*code, detail)),
                    None => Ok(Page::empty(20)),
                },
                _ = req.cancellation.cancelled() => Err(BackendError::Cancelled),
            }
        }

        async fn search_messages(
            &self,
            req: RequestContext,
            _request: SearchRequest,
        ) -> BackendResult<Page<MessageSummary>> {
            tokio::select! {
                _ = tokio::time::sleep(self.messages_delay) => match &self.error {
                    Some((code, detail)) => Err(command_error(*code, detail)),
                    None => Ok(Page::empty(20)),
                },
                _ = req.cancellation.cancelled() => Err(BackendError::Cancelled),
            }
        }

        async fn get_message(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
        ) -> BackendResult<Message> {
            Ok(Message {
                id: MessageId(String::from("fake")),
                mailbox_id: MailboxId(String::from("fake")),
                headers: Default::default(),
                plain_body: None,
                html_body: None,
                attachments: Vec::new(),
            })
        }

        async fn set_read(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
            _read: bool,
        ) -> BackendResult<()> {
            Ok(())
        }

        async fn set_starred(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
            _starred: bool,
        ) -> BackendResult<()> {
            Ok(())
        }

        async fn archive(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
        ) -> BackendResult<()> {
            Ok(())
        }

        async fn trash(&self, _req: RequestContext, _locator: MessageLocator) -> BackendResult<()> {
            Ok(())
        }

        async fn save_draft(
            &self,
            _req: RequestContext,
            draft: crate::domain::DraftSnapshot,
        ) -> BackendResult<MessageId> {
            // Fake confirmation; failures come from the error injection.
            Ok(MessageId(format!("remote-{}", draft.revision)))
        }

        async fn load_drafts(
            &self,
            _req: RequestContext,
        ) -> BackendResult<Vec<crate::domain::RestoredDraft>> {
            Ok(self.drafts.clone())
        }

        async fn delete_draft(
            &self,
            _req: RequestContext,
            _draft: crate::domain::DraftSnapshot,
        ) -> BackendResult<()> {
            Ok(())
        }

        async fn send_message(
            &self,
            _req: RequestContext,
            _message: crate::domain::OutboundMessage,
        ) -> BackendResult<crate::domain::SendOutcome> {
            Ok(crate::domain::SendOutcome::Sent)
        }

        async fn read_attachment(
            &self,
            _req: RequestContext,
            _path: std::path::PathBuf,
        ) -> BackendResult<crate::domain::DraftAttachment> {
            Ok(crate::domain::DraftAttachment {
                path: std::path::PathBuf::from("/tmp/validated.pdf"),
                name: String::from("validated.pdf"),
                size: 10,
            })
        }

        async fn save_attachment(
            &self,
            _req: RequestContext,
            request: crate::domain::AttachmentRequest,
        ) -> BackendResult<std::path::PathBuf> {
            let dir = request
                .dir
                .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
            Ok(dir.join(
                request
                    .filename
                    .unwrap_or_else(|| String::from("attachment")),
            ))
        }
    }

    /// No test drives `TestAccount` through the manager yet: the fake
    /// (`super::InertTester`) refuses everything so an accidental call
    /// is loud.
    /// The managers build with the documented default budget: see the
    /// module-level test constants `MAX_CONCURRENT_BACKEND_CALLS` and
    /// `FOREGROUND_PERMITS` (ticket 49eq).
    fn manager(
        backend: Arc<dyn MailBackend>,
    ) -> (OperationManager, UnboundedReceiver<OperationResult>) {
        manager_with_opener(backend, Arc::new(RecordingOpener::default()))
    }
    fn manager_with_opener(
        backend: Arc<dyn MailBackend>,
        opener: Arc<dyn PathOpener>,
    ) -> (OperationManager, UnboundedReceiver<OperationResult>) {
        manager_with_notifier(backend, opener, Arc::new(RecordingNotifier::default()))
    }

    fn manager_with_notifier(
        backend: Arc<dyn MailBackend>,
        opener: Arc<dyn PathOpener>,
        notifier: Arc<dyn Notifier>,
    ) -> (OperationManager, UnboundedReceiver<OperationResult>) {
        let (tx, rx) = unbounded_channel();
        (
            OperationManager::new(
                backend,
                opener,
                notifier,
                std::sync::Arc::new(crate::discovery::FakeDiscoverer),
                std::sync::Arc::new(InertTester),
                None,
                tx,
            ),
            rx,
        )
    }

    /// A PathOpener double that records the paths and URLs it was asked to
    /// open.
    #[derive(Default)]
    struct RecordingOpener {
        opened: std::sync::Mutex<Vec<std::path::PathBuf>>,
        urls: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl PathOpener for RecordingOpener {
        async fn open(&self, path: &std::path::Path) -> std::io::Result<()> {
            self.opened
                .lock()
                .expect("opener lock")
                .push(path.to_path_buf());
            Ok(())
        }

        async fn open_url(&self, url: &str) -> std::io::Result<()> {
            self.urls.lock().expect("opener lock").push(url.to_string());
            Ok(())
        }
    }

    impl RecordingOpener {
        fn opened(&self) -> Vec<std::path::PathBuf> {
            self.opened.lock().expect("opener lock").clone()
        }

        fn urls(&self) -> Vec<String> {
            self.urls.lock().expect("opener lock").clone()
        }
    }

    /// A `Notifier` double: records bells and desktop notifications, so
    /// tests never ring a terminal or pop a real notification.
    #[derive(Default)]
    struct RecordingNotifier {
        bells: std::sync::atomic::AtomicUsize,
        desktop: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl Notifier for RecordingNotifier {
        fn bell(&self) -> std::io::Result<()> {
            self.bells.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn notify(
            &self,
            summary: &str,
            body: &str,
        ) -> Result<(), crate::backend::notifier::NotifyError> {
            self.desktop
                .lock()
                .expect("notifier lock")
                .push((summary.to_string(), body.to_string()));
            Ok(())
        }
    }

    impl RecordingNotifier {
        fn bell_count(&self) -> usize {
            self.bells.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn desktop(&self) -> Vec<(String, String)> {
            self.desktop.lock().expect("notifier lock").clone()
        }
    }

    fn effect(kind: OperationKind) -> (Effect, CancellationToken) {
        effect_with_id(kind, 7)
    }

    fn effect_with_id(kind: OperationKind, id: u64) -> (Effect, CancellationToken) {
        (
            Effect {
                id: OperationId(id),
                kind,
                origin: OperationOrigin::Foreground,
            },
            CancellationToken::new(),
        )
    }

    /// The same, started as *background* work (ticket d5rf: what queues on
    /// the background permit pool).
    fn effect_background(kind: OperationKind) -> (Effect, CancellationToken) {
        let (mut effect, token) = effect(kind);
        effect.origin = OperationOrigin::Background;
        (effect, token)
    }

    #[tokio::test]
    async fn launches_effects_and_delivers_results() {
        let (manager, mut rx) = manager(Arc::new(FakeBackend::ok()));
        let (effect, token) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
        manager.launch(effect.clone(), ctx(7, &token));
        let result = rx.recv().await.expect("result");
        assert_eq!(result.id, effect.id);
        assert!(result.outcome.is_ok());
    }

    #[tokio::test]
    async fn slow_operations_do_not_block_following_work() {
        // One 400 ms operation plus one instant one: the fast result must
        // arrive well before the slow one (plan §3: the UI never blocks).
        // Mailbox listing is slow; page loads are instant.
        let backend = Arc::new(FakeBackend {
            mailboxes_delay: Duration::from_millis(400),
            messages_delay: Duration::ZERO,
            error: None,
            drafts: Vec::new(),
        });
        let (manager, mut rx) = manager(backend);
        let (slow, slow_token) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
        let slow_id = slow.id;
        manager.launch(slow, ctx(1, &slow_token));
        let (fast, fast_token) = effect(OperationKind::Mail(MailOperation::LoadPage(
            page_request("inbox"),
        )));
        let fast_id = fast.id;
        manager.launch(fast, ctx(2, &fast_token));

        let started = std::time::Instant::now();
        let first = rx.recv().await.expect("fast result");
        assert_eq!(first.id, fast_id, "fast operation finishes first");
        assert!(started.elapsed() < Duration::from_millis(300));
        let second = rx.recv().await.expect("slow result");
        assert_eq!(second.id, slow_id);
    }

    #[tokio::test]
    async fn concurrent_backend_calls_are_bounded_by_the_permit_pool() {
        // Issue 1v38: a burst of effects must queue on the semaphore
        // instead of stacking unbounded concurrent backend children.
        // A fake that counts simultaneous occupants: each call parks
        // while the test probes the count.
        struct CountingBackend {
            occupants: std::sync::Mutex<usize>,
            probe: tokio::sync::watch::Sender<usize>,
        }

        #[async_trait::async_trait]
        impl MailBackend for CountingBackend {
            async fn list_mailboxes(&self, _req: RequestContext) -> BackendResult<Vec<Mailbox>> {
                let now = {
                    let mut occupants = self.occupants.lock().expect("occupant lock");
                    *occupants += 1;
                    *occupants
                };
                let _ = self.probe.send(now);
                // Hold the slot until the test lets go.
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(Vec::new())
            }

            async fn list_messages(
                &self,
                _req: RequestContext,
                _page: PageRequest,
            ) -> BackendResult<Page<MessageSummary>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn search_messages(
                &self,
                _req: RequestContext,
                _request: SearchRequest,
            ) -> BackendResult<Page<MessageSummary>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn get_message(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<Message> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn set_read(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
                _read: bool,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn set_starred(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
                _starred: bool,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn archive(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn trash(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn save_draft(
                &self,
                _req: RequestContext,
                _draft: crate::domain::DraftSnapshot,
            ) -> BackendResult<MessageId> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn load_drafts(
                &self,
                _req: RequestContext,
            ) -> BackendResult<Vec<crate::domain::RestoredDraft>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn delete_draft(
                &self,
                _req: RequestContext,
                _draft: crate::domain::DraftSnapshot,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn send_message(
                &self,
                _req: RequestContext,
                _message: crate::domain::OutboundMessage,
            ) -> BackendResult<crate::domain::SendOutcome> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn read_attachment(
                &self,
                _req: RequestContext,
                _path: std::path::PathBuf,
            ) -> BackendResult<crate::domain::DraftAttachment> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn save_attachment(
                &self,
                _req: RequestContext,
                _request: crate::domain::AttachmentRequest,
            ) -> BackendResult<std::path::PathBuf> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }
        }

        let occupants = std::sync::Mutex::new(0usize);
        let (probe_tx, mut probe_rx) = tokio::sync::watch::channel(0usize);
        let backend = Arc::new(CountingBackend {
            occupants,
            probe: probe_tx,
        });
        let (manager, _rx) = manager(Arc::clone(&backend) as _);

        // Launch a burst well past the pool size, half of it background
        // origin (ticket d5rf): the interactive half queues on the
        // interactive pool, the background half on its own, and neither
        // stacks past the shared budget.
        let burst = 8;
        let mut tokens = Vec::new();
        for i in 0..burst {
            let token = CancellationToken::new();
            let (effect, _) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
            let effect = if i % 2 == 1 {
                Effect {
                    origin: OperationOrigin::Background,
                    ..effect
                }
            } else {
                effect
            };
            manager.launch(effect, ctx(i as u64, &token));
            tokens.push(token);
        }

        // The shared budget admits exactly `MAX_CONCURRENT_BACKEND_CALLS`;
        // the rest must stay queued (no more occupants ever).
        let deadline = Duration::from_secs(5);
        tokio::time::timeout(
            deadline,
            probe_rx.wait_for(|c| *c >= MAX_CONCURRENT_BACKEND_CALLS),
        )
        .await
        .expect("the pool admits the bounded count")
        .expect("watch sender alive");
        // Let any queued entry that could still be admitted run: if the
        // bound were the *sum* of two independent pools, the peak would
        // climb past the budget here.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let peak = *probe_rx.borrow();
        assert_eq!(
            peak, MAX_CONCURRENT_BACKEND_CALLS,
            "queued calls must wait instead of stacking"
        );
        assert!(peak < burst, "the burst must not run all at once");
    }

    #[test]
    fn the_configured_budget_scales_the_pools() {
        // The configured `[tmail.mail].max_concurrent_backend_calls`
        // (ticket 49eq) splits into both pools; half rounded up is the
        // interactive share, so an odd budget still keeps the background
        // remainder at least one.
        let pools = PermitPools::new(10);
        assert_eq!(pools.foreground.available_permits(), 5);
        assert_eq!(pools.background.available_permits(), 5);

        let pools = PermitPools::new(7);
        assert_eq!(pools.foreground.available_permits(), 4);
        assert_eq!(pools.background.available_permits(), 3);

        // The validated floor: one slot per pool.
        let pools = PermitPools::new(2);
        assert_eq!(pools.foreground.available_permits(), 1);
        assert_eq!(pools.background.available_permits(), 1);
    }

    /// Ticket d5rf: a background preview must never occupy the permit an
    /// interactive operation is about to wait for. The reducer admits
    /// the configured preview window (ticket 49eq: the default budget 6
    #[test]
    fn a_partial_outcome_is_reported_without_a_retry() {
        let (effect, _) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
        let failure = operation_failure(
            &effect,
            BackendError::Partial {
                error_code: Some(String::from("message-not-found")),
                detail: String::from("env-2: message-not-found: Gone"),
            },
        )
        .expect("a partial outcome is a failure");
        assert!(failure.retry.is_none(), "a partial retry would repeat work");
        assert!(!failure.ambiguous);
        assert_eq!(failure.code, None);
        assert!(failure.detail.contains("message-not-found"));
        assert!(failure.detail.contains("env-2"));
    }

    /// splits into 3 + 3 with the rolling window of 6) so before the
    /// fix a foreground `LoadPage` waited behind queue of decorative work.
    #[tokio::test]
    async fn interactive_work_never_waits_behind_background_previews() {
        let backend = Arc::new(FakeBackend {
            // Holders park in `list_mailboxes`; the interactive call under
            // test goes through `list_messages` and returns at once.
            mailboxes_delay: Duration::from_secs(30),
            messages_delay: Duration::ZERO,
            error: None,
            drafts: Vec::new(),
        });
        let (manager, mut rx) = manager(Arc::clone(&backend) as _);

        // More background holders than the background pool holds: the
        // surplus queues behind them.
        for i in 0..6 {
            let (effect, _token) =
                effect_background(OperationKind::Mail(MailOperation::LoadMailboxes));
            let id = effect.id;
            manager.launch(effect, ctx(i, &CancellationToken::new()));
            assert_eq!(id, OperationId(7), "the test helper's fixed id");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        // The interactive call: on the old single pool this waited for a
        // parked holder to finish.
        let (effect, token) = effect(OperationKind::Mail(MailOperation::LoadPage(page_request(
            "inbox",
        ))));
        let id = effect.id;
        manager.launch(effect, ctx(90, &token));
        let result = tokio::time::timeout(Duration::from_millis(2000), rx.recv())
            .await
            .expect("interactive work must not wait behind previews")
            .expect("interactive work succeeds");
        assert_eq!(result.id, id);
        assert!(matches!(result.outcome, Ok(OperationOutcome::Page(_))));
    }

    /// The interactive half of the split admits at most
    /// [`FOREGROUND_PERMITS`] children, however large the burst.
    #[tokio::test]
    async fn the_interactive_pool_is_bounded_by_its_own_budget() {
        struct CountingBackend {
            probe: tokio::sync::watch::Sender<usize>,
        }

        #[async_trait::async_trait]
        impl MailBackend for CountingBackend {
            async fn list_mailboxes(&self, _req: RequestContext) -> BackendResult<Vec<Mailbox>> {
                let now = self.probe.borrow().wrapping_add(1);
                let _ = self.probe.send(now);
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(Vec::new())
            }

            async fn list_messages(
                &self,
                _req: RequestContext,
                _page: PageRequest,
            ) -> BackendResult<Page<MessageSummary>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn search_messages(
                &self,
                _req: RequestContext,
                _request: SearchRequest,
            ) -> BackendResult<Page<MessageSummary>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn get_message(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<Message> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn set_read(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
                _read: bool,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn set_starred(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
                _starred: bool,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn archive(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn trash(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn save_draft(
                &self,
                _req: RequestContext,
                _draft: crate::domain::DraftSnapshot,
            ) -> BackendResult<MessageId> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn load_drafts(
                &self,
                _req: RequestContext,
            ) -> BackendResult<Vec<crate::domain::RestoredDraft>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn delete_draft(
                &self,
                _req: RequestContext,
                _draft: crate::domain::DraftSnapshot,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn send_message(
                &self,
                _req: RequestContext,
                _message: crate::domain::OutboundMessage,
            ) -> BackendResult<crate::domain::SendOutcome> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn read_attachment(
                &self,
                _req: RequestContext,
                _path: std::path::PathBuf,
            ) -> BackendResult<crate::domain::DraftAttachment> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn save_attachment(
                &self,
                _req: RequestContext,
                _request: crate::domain::AttachmentRequest,
            ) -> BackendResult<std::path::PathBuf> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }
        }

        let (probe_tx, mut probe_rx) = tokio::sync::watch::channel(0usize);
        let backend = Arc::new(CountingBackend { probe: probe_tx });
        let (manager, _rx) = manager(Arc::clone(&backend) as _);

        for i in 0..8 {
            let (effect, _) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
            manager.launch(effect, ctx(i as u64, &CancellationToken::new()));
        }

        tokio::time::timeout(
            Duration::from_secs(5),
            probe_rx.wait_for(|c| *c >= FOREGROUND_PERMITS),
        )
        .await
        .expect("the interactive pool admits its budget")
        .expect("watch sender alive");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            *probe_rx.borrow(),
            FOREGROUND_PERMITS,
            "an interactive burst must not stack past the interactive pool"
        );
    }

    #[tokio::test]
    async fn cache_io_does_not_queue_behind_the_backend_permit_pool() {
        // Issue p723 acceptance: a cache-read flood must not wait for the
        // backend pool. Four backend children occupy every permit and
        // park at a gate; cache effects then complete immediately — they
        // spawn no mail-server child, so they neither queue on the pool
        // nor wait for the parked children.
        struct GatedBackend {
            /// Count of calls that entered (and parked inside) the fake,
            /// on a watch channel the test polls.
            arrivals: tokio::sync::watch::Sender<usize>,
            /// The parked calls hold until the test releases this.
            gate: tokio::sync::watch::Receiver<bool>,
        }

        async fn park_until_released(gate: &tokio::sync::watch::Receiver<bool>) {
            let mut gate = gate.clone();
            while !*gate.borrow_and_update() {
                if gate.changed().await.is_err() {
                    return; // Sender dropped: proceed, never hang.
                }
            }
        }

        #[async_trait::async_trait]
        impl MailBackend for GatedBackend {
            async fn list_mailboxes(&self, _req: RequestContext) -> BackendResult<Vec<Mailbox>> {
                let now = self.arrivals.borrow().wrapping_add(1);
                let _ = self.arrivals.send(now);
                park_until_released(&self.gate).await;
                Ok(Vec::new())
            }

            async fn list_messages(
                &self,
                _req: RequestContext,
                _page: PageRequest,
            ) -> BackendResult<Page<MessageSummary>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn search_messages(
                &self,
                _req: RequestContext,
                _request: SearchRequest,
            ) -> BackendResult<Page<MessageSummary>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn get_message(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<Message> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn set_read(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
                _read: bool,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn set_starred(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
                _starred: bool,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn archive(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn trash(
                &self,
                _req: RequestContext,
                _locator: MessageLocator,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn save_draft(
                &self,
                _req: RequestContext,
                _draft: crate::domain::DraftSnapshot,
            ) -> BackendResult<MessageId> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn load_drafts(
                &self,
                _req: RequestContext,
            ) -> BackendResult<Vec<crate::domain::RestoredDraft>> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn delete_draft(
                &self,
                _req: RequestContext,
                _draft: crate::domain::DraftSnapshot,
            ) -> BackendResult<()> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn send_message(
                &self,
                _req: RequestContext,
                _message: crate::domain::OutboundMessage,
            ) -> BackendResult<crate::domain::SendOutcome> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn read_attachment(
                &self,
                _req: RequestContext,
                _path: std::path::PathBuf,
            ) -> BackendResult<crate::domain::DraftAttachment> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }

            async fn save_attachment(
                &self,
                _req: RequestContext,
                _request: crate::domain::AttachmentRequest,
            ) -> BackendResult<std::path::PathBuf> {
                Err(BackendError::InvalidRequest(String::from("unused")))
            }
        }

        let (arrival_tx, mut arrival_rx) = tokio::sync::watch::channel(0usize);
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
        let backend = Arc::new(GatedBackend {
            arrivals: arrival_tx,
            gate: gate_rx,
        });
        let dir = tempfile::TempDir::new().expect("tempdir");
        let cache = crate::app::page_cache::PageCache::open(
            dir.path().to_path_buf(),
            crate::app::page_cache::CacheLimits::default(),
        );
        let (tx, mut rx) = unbounded_channel();
        let manager = OperationManager::new(
            Arc::clone(&backend) as _,
            Arc::new(RecordingOpener::default()),
            Arc::new(RecordingNotifier::default()),
            std::sync::Arc::new(crate::discovery::FakeDiscoverer),
            std::sync::Arc::new(InertTester),
            Some(cache),
            tx,
        );

        // 1. Occupy every permit: `MAX_CONCURRENT_BACKEND_CALLS` backend
        //    children park inside the fake, so both pools are at capacity
        //    and stay there (ticket d5rf: interactive bookings fill the
        //    interactive pool, the rest fill the background one).
        for i in 0..MAX_CONCURRENT_BACKEND_CALLS {
            let token = CancellationToken::new();
            let (effect, _) = effect_with_id(
                OperationKind::Mail(MailOperation::LoadMailboxes),
                100 + i as u64,
            );
            let effect = if i < FOREGROUND_PERMITS {
                effect
            } else {
                Effect {
                    origin: OperationOrigin::Background,
                    ..effect
                }
            };
            manager.launch(effect, ctx(i as u64, &token));
        }
        tokio::time::timeout(
            Duration::from_secs(5),
            arrival_rx.wait_for(|count| *count >= MAX_CONCURRENT_BACKEND_CALLS),
        )
        .await
        .expect("all backend children entered and parked")
        .expect("watch sender alive");

        // 2. The cache flood (reads and one store): with the fix these
        //    dispatch without touching the exhausted pool.
        let flood = [
            OperationKind::Cache(CacheOperation::CacheMailboxesLoad),
            OperationKind::Cache(CacheOperation::CacheListLoad {
                mailbox: MailboxId(String::from("INBOX")),
                query: None,
                offset: 0,
                limit: 20,
                fresh_background_on_hit: false,
            }),
            OperationKind::Cache(CacheOperation::CacheMessageLoad {
                locator: MessageLocator {
                    mailbox: MailboxId(String::from("INBOX")),
                    id: MessageId(String::from("m1")),
                    message_id: None,
                },
            }),
            OperationKind::Cache(CacheOperation::CacheMailboxesStore {
                mailboxes: Vec::new(),
            }),
        ];
        let flood_ids: Vec<_> = flood
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                let (effect, token) = effect_with_id(kind.clone(), 200 + i as u64);
                let id = effect.id;
                manager.launch(effect, ctx(i as u64, &token));
                id
            })
            .collect();

        // 3. Every cache result lands while the pool is still fully
        //    occupied by parked backend children — a permit-less dispatch
        //    (the pre-fix manager made these wait for a permit, and the
        //    parked children never released one).
        let deadline = Duration::from_secs(5);
        for _ in 0..flood_ids.len() {
            let result = tokio::time::timeout(deadline, rx.recv())
                .await
                .expect("cache results arrive while the pool is parked")
                .expect("cache result");
            assert!(
                flood_ids.contains(&result.id),
                "unexpected result id {:?}",
                result.id
            );
            assert!(result.outcome.is_ok(), "cache effect completed");
        }

        // Tidy shutdown: release the gate and let the children return.
        let _ = gate_tx.send(true);
        for _ in 0..MAX_CONCURRENT_BACKEND_CALLS {
            let _ = rx.recv().await;
        }
    }

    #[test]
    fn cache_and_local_effects_do_not_consume_a_backend_permit() {
        // The denylist direction: backend arms (and unknown future ones)
        // acquire a permit; purely local arms never do.
        assert!(uses_backend_process(&OperationKind::Mail(
            MailOperation::LoadMailboxes
        )));
        assert!(uses_backend_process(&OperationKind::Mail(
            MailOperation::LoadPage(page_request("inbox"))
        )));
        assert!(uses_backend_process(&OperationKind::Draft(
            DraftOperation::Send {
                message: Arc::new(
                    crate::domain::OutboundMessage::from_fields(
                        "dest@example.com",
                        "",
                        "",
                        crate::domain::OutgoingContent::default(),
                        None,
                    )
                    .expect("valid recipients")
                ),
                draft: Arc::new(crate::domain::DraftSnapshot {
                    local_id: crate::domain::DraftId(String::from("local-1")),
                    message_id: Some(String::from("<1@tmail.local>")),
                    in_reply_to: None,
                    references: None,
                    remote_id: None,
                    to: String::from("dest@example.com"),
                    cc: String::new(),
                    bcc: String::new(),
                    subject: String::new(),
                    body: String::new(),
                    attachments: Vec::new(),
                    revision: 1,
                }),
            }
        )));
        assert!(!uses_backend_process(&OperationKind::Cache(
            CacheOperation::CacheMailboxesLoad
        )));
        assert!(!uses_backend_process(&OperationKind::Cache(
            CacheOperation::CacheListLoad {
                mailbox: MailboxId(String::from("INBOX")),
                query: None,
                offset: 0,
                limit: 20,
                fresh_background_on_hit: false,
            }
        )));
        assert!(!uses_backend_process(&OperationKind::Cache(
            CacheOperation::CachePreviewLoad {
                locator: MessageLocator {
                    mailbox: MailboxId(String::from("INBOX")),
                    id: MessageId(String::from("m1")),
                    message_id: None,
                },
            }
        )));
        assert!(!uses_backend_process(&OperationKind::Files(
            FileOperation::ListAttachmentFiles {
                path: Some(std::path::PathBuf::from("/tmp"))
            }
        )));
        assert!(!uses_backend_process(&OperationKind::Notify(
            crate::app::operation::NotifyRequest::Bell,
        )));
    }

    #[tokio::test]
    async fn cancelled_operations_produce_no_result() {
        let backend = Arc::new(FakeBackend {
            mailboxes_delay: Duration::from_secs(30),
            messages_delay: Duration::ZERO,
            error: None,
            drafts: Vec::new(),
        });
        let (manager, mut rx) = manager(backend);
        let (effect, token) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
        manager.launch(effect, ctx(7, &token));
        // Give the task time to start sleeping, then cancel.
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
        let result = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        assert!(result.is_err(), "cancelled operations must be silent");
    }

    /// Ticket xvcp: an operation cancelled while queued on the bounded
    /// pool must never dispatch. Four long holders saturate the pool;
    /// the fifth entry (id 5) is cancelled mid-queue and then one holder
    /// (in flight, id 1) is cancelled too, freeing its permit — the
    /// queue must retire the cancelled entry silently instead of
    /// dispatching a child on the freed slot (a cancelled send would
    /// otherwise start real network traffic). The pool stays usable for
    /// fresh work afterwards.
    #[tokio::test]
    async fn cancellation_while_queued_prevents_dispatch() {
        let backend = Arc::new(FakeBackend {
            mailboxes_delay: Duration::from_secs(30),
            messages_delay: Duration::ZERO,
            error: None,
            drafts: Vec::new(),
        });
        let (manager, mut rx) = manager(backend);
        let mut holder_tokens = Vec::new();
        // One holder per interactive permit: the pool the queued entry
        // below actually waits on (ticket d5rf splits the budget, so
        // filling only the interactive half is what occupies it).
        for id in 1..=FOREGROUND_PERMITS as u64 {
            let (effect, token) =
                effect_with_id(OperationKind::Mail(MailOperation::LoadMailboxes), id);
            manager.launch(effect, ctx(id, &token));
            holder_tokens.push(token);
        }
        // Every interactive permit is dispatched behind the pool.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let (queued_effect, queued_token) =
            effect_with_id(OperationKind::Mail(MailOperation::LoadMailboxes), 5);
        manager.launch(queued_effect, ctx(5, &queued_token));
        // The entry sits on the pool (nothing dispatches while the
        // holders run).
        tokio::time::sleep(Duration::from_millis(100)).await;
        queued_token.cancel();

        // Free one permit: the queued entry would acquire it next.
        holder_tokens[0].cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let nothing = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
        assert!(
            nothing.is_err(),
            "the queued-cancelled op must dispatch nothing, the freed holder must stay silent"
        );

        // The pool is healthy for operations that were never cancelled:
        // this one dispatches on the freed permit and completes at once
        // (`messages_delay` is ZERO).
        let (fresh, fresh_token) = effect_with_id(
            OperationKind::Mail(MailOperation::LoadPage(page_request("inbox"))),
            6,
        );
        manager.launch(fresh, ctx(6, &fresh_token));
        let result = tokio::time::timeout(Duration::from_millis(2000), rx.recv())
            .await
            .expect("pool serves fresh work")
            .expect("fresh work succeeds");
        assert_eq!(result.id, OperationId(6));
        assert!(matches!(result.outcome, Ok(OperationOutcome::Page(_))));
    }

    #[tokio::test]
    async fn failures_carry_code_retry_and_sanitized_detail() {
        let detail = "password=hunter2 token=abc connect refused";
        let backend = Arc::new(FakeBackend::failing(Some(3), detail));
        let (manager, mut rx) = manager(backend);
        let (effect, token) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
        let retry_spec = effect.retry_spec();
        manager.launch(effect, ctx(7, &token));

        let result = rx.recv().await.expect("result");
        let Err(failure) = result.outcome else {
            panic!("expected failure");
        };
        assert_eq!(failure.code, Some(3));
        assert_eq!(failure.retry, Some(retry_spec));
        assert!(!failure.ambiguous);
        assert!(
            !failure.detail.contains("hunter2"),
            "detail: {}",
            failure.detail
        );
        assert!(
            !failure.detail.contains("abc"),
            "detail: {}",
            failure.detail
        );
        assert!(failure.detail.contains("connect refused"));
    }

    #[test]
    fn a_timeout_failure_surfaces_typed_and_retryable() {
        // Ticket 183r: the timeout is an ordinary surfaced failure — not
        // suppressed like a cancellation — and retryable.
        let err = BackendError::Timeout {
            program: String::from("himalaya"),
            secs: 30,
        };
        let (effect, _) = effect(OperationKind::Mail(MailOperation::LoadMailboxes));
        let retry_spec = effect.retry_spec();
        let failure = operation_failure(&effect, err).expect("surfaced");
        assert_eq!(failure.code, None);
        assert_eq!(failure.retry, Some(retry_spec));
        assert!(!failure.ambiguous);
        assert_eq!(failure.detail, "`himalaya` call timed out after 30s");
    }

    #[tokio::test]
    async fn open_path_effects_spawn_the_platform_opener_directly() {
        let backend = Arc::new(FakeBackend::ok());
        let opener = Arc::new(RecordingOpener::default());
        let (manager, mut rx) = manager_with_opener(backend, Arc::clone(&opener) as _);
        let path = std::path::PathBuf::from("/tmp/report final (1).pdf");
        let (effect, token) = effect(OperationKind::Platform(PlatformOperation::OpenPath {
            path: path.clone(),
        }));
        assert!(!effect.kind.is_cancellable(), "opens are not cancellable");
        manager.launch(effect, ctx(9, &token));
        let result = rx.recv().await.expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::Done));
        // The path traveled whole — spaces and parens intact, no shell.
        assert_eq!(opener.opened(), vec![path]);
    }

    #[tokio::test]
    async fn open_failures_name_the_path_and_stay_retryable() {
        struct RefusingOpener;
        #[async_trait::async_trait]
        impl PathOpener for RefusingOpener {
            async fn open(&self, _path: &std::path::Path) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "no opener",
                ))
            }

            async fn open_url(&self, _url: &str) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "no opener",
                ))
            }
        }
        let backend = Arc::new(FakeBackend::ok());
        let (manager, mut rx) = manager_with_opener(backend, Arc::new(RefusingOpener));
        let (effect, token) = effect(OperationKind::Platform(PlatformOperation::OpenPath {
            path: std::path::PathBuf::from("/tmp/x.pdf"),
        }));
        let retry = effect.retry_spec();
        manager.launch(effect, ctx(9, &token));
        let result = rx.recv().await.expect("result");
        let Err(failure) = result.outcome else {
            panic!("expected failure");
        };
        assert!(failure.detail.contains("/tmp/x.pdf"));
        assert!(failure.detail.contains("no opener"));
        assert_eq!(failure.retry, Some(retry));
    }

    #[tokio::test]
    async fn open_url_effects_spawn_the_platform_opener_directly() {
        let backend = Arc::new(FakeBackend::ok());
        let opener = Arc::new(RecordingOpener::default());
        let (manager, mut rx) = manager_with_opener(backend, Arc::clone(&opener) as _);
        let url = String::from("https://example.org/a?b=1&c=2#frag");
        let (effect, token) = effect(OperationKind::Platform(PlatformOperation::OpenUrl {
            url: url.clone(),
        }));
        assert!(!effect.kind.is_cancellable(), "opens are not cancellable");
        manager.launch(effect, ctx(11, &token));
        let result = rx.recv().await.expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::Done));
        // The whole URL traveled — query and fragment intact, no shell.
        assert_eq!(opener.urls(), vec![url]);
    }

    #[tokio::test]
    async fn bell_notifications_ring_via_the_injected_notifier() {
        let backend = Arc::new(FakeBackend::ok());
        let notifier = Arc::new(RecordingNotifier::default());
        let (manager, mut rx) = manager_with_notifier(
            backend,
            Arc::new(RecordingOpener::default()),
            Arc::clone(&notifier) as _,
        );
        let (effect, token) = effect(OperationKind::Notify(NotifyRequest::Bell));
        manager.launch(effect, ctx(21, &token));
        let result = rx.recv().await.expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::Done));
        assert_eq!(notifier.bell_count(), 1, "the bell rings once");
    }

    #[tokio::test]
    async fn desktop_notifications_carry_the_reducer_text() {
        let backend = Arc::new(FakeBackend::ok());
        let notifier = Arc::new(RecordingNotifier::default());
        let (manager, mut rx) = manager_with_notifier(
            backend,
            Arc::new(RecordingOpener::default()),
            Arc::clone(&notifier) as _,
        );
        let (effect, token) = effect(OperationKind::Notify(NotifyRequest::Desktop {
            summary: String::from("Ada Example"),
            body: String::from("Lunch?"),
        }));
        manager.launch(effect, ctx(22, &token));
        let result = rx.recv().await.expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::Done));
        assert_eq!(
            notifier.desktop(),
            vec![(String::from("Ada Example"), String::from("Lunch?"))]
        );
    }

    #[tokio::test]
    async fn a_failing_notifier_still_completes_the_operation() {
        struct RefusingNotifier;
        impl Notifier for RefusingNotifier {
            fn bell(&self) -> std::io::Result<()> {
                Err(std::io::Error::other("no bell"))
            }

            fn notify(
                &self,
                _summary: &str,
                _body: &str,
            ) -> Result<(), crate::backend::notifier::NotifyError> {
                Err(crate::backend::notifier::NotifyError(String::from(
                    "no notification service",
                )))
            }
        }
        let backend = Arc::new(FakeBackend::ok());
        let (manager, mut rx) = manager_with_notifier(
            backend,
            Arc::new(RecordingOpener::default()),
            Arc::new(RefusingNotifier),
        );
        let (effect, token) = effect(OperationKind::Notify(NotifyRequest::Desktop {
            summary: String::from("x"),
            body: String::from("y"),
        }));
        manager.launch(effect, ctx(23, &token));
        // Best-effort: a notification failure is logged, never surfaced.
        let result = rx.recv().await.expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::Done));
    }

    #[tokio::test]
    async fn open_url_failures_name_the_link_and_stay_retryable() {
        struct RefusingUrlOpener;
        #[async_trait::async_trait]
        impl PathOpener for RefusingUrlOpener {
            async fn open(&self, _path: &std::path::Path) -> std::io::Result<()> {
                Ok(())
            }

            async fn open_url(&self, _url: &str) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "no browser",
                ))
            }
        }
        let backend = Arc::new(FakeBackend::ok());
        let (manager, mut rx) = manager_with_opener(backend, Arc::new(RefusingUrlOpener));
        let (effect, token) = effect(OperationKind::Platform(PlatformOperation::OpenUrl {
            url: String::from("https://example.org/x"),
        }));
        let retry = effect.retry_spec();
        manager.launch(effect, ctx(12, &token));
        let result = rx.recv().await.expect("result");
        let Err(failure) = result.outcome else {
            panic!("expected failure");
        };
        assert!(failure.detail.contains("https://example.org/x"));
        assert!(failure.detail.contains("no browser"));
        assert_eq!(failure.retry, Some(retry));
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::app::effect::Effect;
    use crate::app::operation::{OperationId, OperationOrigin, OperationOutcome};
    use crate::app::page_cache::{CacheLimits, PageCache};
    use crate::backend::BackendResult;
    use crate::domain::{
        Mailbox, MailboxId, Message, MessageId, MessageLocator, MessageSummary, Page, PageRequest,
    };
    use std::time::Duration;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use tokio_util::sync::CancellationToken;

    fn manager_with_cache(
        cache: Option<PageCache>,
    ) -> (OperationManager, UnboundedReceiver<OperationResult>) {
        let (tx, rx) = unbounded_channel();
        (
            OperationManager::new(
                Arc::new(StubBackend),
                Arc::new(InertOpener),
                Arc::new(InertNotifier),
                Arc::new(crate::discovery::FakeDiscoverer),
                Arc::new(InertTester),
                cache,
                tx,
            ),
            rx,
        )
    }

    fn ctx(id: u64, token: &CancellationToken) -> RequestContext {
        RequestContext {
            operation: OperationId(id),
            cancellation: token.clone(),
        }
    }

    struct InertOpener;

    #[async_trait::async_trait]
    impl PathOpener for InertOpener {
        async fn open(&self, _path: &std::path::Path) -> std::io::Result<()> {
            Err(std::io::Error::other("unused"))
        }

        async fn open_url(&self, _url: &str) -> std::io::Result<()> {
            Err(std::io::Error::other("unused"))
        }
    }

    struct InertNotifier;

    impl Notifier for InertNotifier {
        fn bell(&self) -> std::io::Result<()> {
            Err(std::io::Error::other("unused"))
        }

        fn notify(
            &self,
            _summary: &str,
            _body: &str,
        ) -> Result<(), crate::backend::notifier::NotifyError> {
            Err(crate::backend::notifier::NotifyError(String::from(
                "unused",
            )))
        }
    }

    /// A backend the cache arms never touch: cache work is file I/O only.
    struct StubBackend;

    #[async_trait::async_trait]
    impl MailBackend for StubBackend {
        async fn list_mailboxes(&self, _req: RequestContext) -> BackendResult<Vec<Mailbox>> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn list_messages(
            &self,
            _req: RequestContext,
            _page: PageRequest,
        ) -> BackendResult<Page<MessageSummary>> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn search_messages(
            &self,
            _req: RequestContext,
            _request: crate::domain::SearchRequest,
        ) -> BackendResult<Page<MessageSummary>> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn get_message(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
        ) -> BackendResult<Message> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn set_read(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
            _read: bool,
        ) -> BackendResult<()> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn set_starred(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
            _starred: bool,
        ) -> BackendResult<()> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn archive(
            &self,
            _req: RequestContext,
            _locator: MessageLocator,
        ) -> BackendResult<()> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn trash(&self, _req: RequestContext, _locator: MessageLocator) -> BackendResult<()> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn save_draft(
            &self,
            _req: RequestContext,
            _draft: crate::domain::DraftSnapshot,
        ) -> BackendResult<MessageId> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn load_drafts(
            &self,
            _req: RequestContext,
        ) -> BackendResult<Vec<crate::domain::RestoredDraft>> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn delete_draft(
            &self,
            _req: RequestContext,
            _draft: crate::domain::DraftSnapshot,
        ) -> BackendResult<()> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn send_message(
            &self,
            _req: RequestContext,
            _message: crate::domain::OutboundMessage,
        ) -> BackendResult<crate::domain::SendOutcome> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn read_attachment(
            &self,
            _req: RequestContext,
            _path: std::path::PathBuf,
        ) -> BackendResult<crate::domain::DraftAttachment> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }

        async fn save_attachment(
            &self,
            _req: RequestContext,
            _request: crate::domain::AttachmentRequest,
        ) -> BackendResult<std::path::PathBuf> {
            Err(BackendError::InvalidRequest(String::from("unused")))
        }
    }

    fn effect(kind: OperationKind) -> (Effect, CancellationToken) {
        (
            Effect {
                id: OperationId(7),
                kind,
                origin: OperationOrigin::Foreground,
            },
            CancellationToken::new(),
        )
    }

    fn summary(id: &str) -> MessageSummary {
        MessageSummary {
            id: MessageId(String::from(id)),
            mailbox_id: MailboxId(String::from("INBOX")),
            message_id: None,
            from: Vec::new(),
            to: Vec::new(),
            subject: String::from(id),
            snippet: None,
            timestamp: chrono::DateTime::parse_from_rfc3339("2026-09-02T10:00:00+00:00")
                .expect("fixed ts"),
            is_read: false,
            is_starred: false,
            has_attachments: false,
        }
    }

    /// Ticket j3zr: a preview cache read answers with the message *and* its
    /// one-line snippet, derived inside the same blocking-pool hop as the
    /// read. Before this, the reducer called `preview_text` itself — a full
    /// HTML→text conversion on the frame thread, once per visible row.
    /// The payload shape is the contract: the reducer can no longer parse a
    /// body even if it wanted to.
    #[tokio::test]
    async fn a_preview_read_carries_the_derived_snippet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = PageCache::open(dir.path().to_path_buf(), CacheLimits::default());
        let mut message = Message {
            id: MessageId(String::from("m1")),
            mailbox_id: MailboxId(String::from("INBOX")),
            headers: crate::domain::MessageHeaders::default(),
            plain_body: Some(String::from("first body line\nsecond body line")),
            html_body: Some(String::from("<p><b>first</b> body line</p>")),
            attachments: Vec::new(),
        };
        message.headers.subject = String::from("m1");
        cache.store_message(&MailboxId(String::from("INBOX")), "m1", &message);
        let (manager, mut rx) = manager_with_cache(Some(cache));
        let (effect, token) = effect(OperationKind::Cache(CacheOperation::CachePreviewLoad {
            locator: MessageLocator {
                mailbox: MailboxId(String::from("INBOX")),
                id: MessageId(String::from("m1")),
                message_id: None,
            },
        }));
        manager.launch(effect, ctx(7, &token));
        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("result")
            .expect("result");
        let Ok(OperationOutcome::MessagePreview { message, preview }) = result.outcome else {
            panic!(
                "expected a message-with-preview payload: {:?}",
                result.outcome
            );
        };
        assert_eq!(message.id.0, "m1");
        // HTML wins over plain, and the markup is gone — the very
        // derivation `view::rich::preview_text` performs.
        assert_eq!(preview.as_deref(), Some("first body line"));
    }

    #[tokio::test]
    async fn a_cached_page_read_serves_the_page_off_thread() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = PageCache::open(dir.path().to_path_buf(), CacheLimits::default());
        cache.store(
            &MailboxId(String::from("INBOX")),
            None,
            &crate::domain::Page {
                items: vec![summary("m1")],
                offset: 0,
                limit: 20,
                total: None,
            },
        );
        let (manager, mut rx) = manager_with_cache(Some(cache));
        let (effect, token) = effect(OperationKind::Cache(CacheOperation::CacheListLoad {
            mailbox: MailboxId(String::from("INBOX")),
            query: None,
            offset: 0,
            limit: 20,
            fresh_background_on_hit: true,
        }));
        manager.launch(effect, ctx(7, &token));
        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("result")
            .expect("result");
        assert!(matches!(
            result.outcome,
            Ok(OperationOutcome::CachedPage(page)) if page.items.len() == 1
        ));
    }

    #[tokio::test]
    async fn a_missing_cache_entry_reads_as_a_miss_never_a_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = PageCache::open(dir.path().to_path_buf(), CacheLimits::default());
        let (manager, mut rx) = manager_with_cache(Some(cache));
        let (effect, token) = effect(OperationKind::Cache(CacheOperation::CacheListLoad {
            mailbox: MailboxId(String::from("INBOX")),
            query: None,
            offset: 0,
            limit: 20,
            fresh_background_on_hit: true,
        }));
        manager.launch(effect, ctx(7, &token));
        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("result")
            .expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::CacheMiss));
    }

    #[tokio::test]
    async fn cache_stores_write_off_thread_and_report_done() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = PageCache::open(dir.path().to_path_buf(), CacheLimits::default());
        let (manager, mut rx) = manager_with_cache(Some(cache.clone()));
        let (effect, token) = effect(OperationKind::Cache(CacheOperation::CacheMessageStore {
            mailbox: MailboxId(String::from("INBOX")),
            id: String::from("m1"),
            message: std::sync::Arc::new(Message {
                id: MessageId(String::from("m1")),
                mailbox_id: MailboxId(String::from("INBOX")),
                headers: Default::default(),
                plain_body: Some(String::from("body")),
                html_body: None,
                attachments: Vec::new(),
            }),
        }));
        manager.launch(effect, ctx(7, &token));
        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("result")
            .expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::Done));
        // The write actually landed (on the blocking pool).
        assert!(
            cache
                .load_message(&MailboxId(String::from("INBOX")), "m1")
                .is_some()
        );
    }

    #[tokio::test]
    async fn cache_work_without_a_cache_is_a_miss_or_a_noop() {
        let (manager, mut rx) = manager_with_cache(None);
        let (load, token) = effect(OperationKind::Cache(CacheOperation::CacheMailboxesLoad));
        manager.launch(load, ctx(1, &token));
        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("result")
            .expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::CacheMiss));

        let (store, token) = effect(OperationKind::Cache(CacheOperation::CacheMailboxesStore {
            mailboxes: Vec::new(),
        }));
        manager.launch(store, ctx(2, &token));
        let result = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("result")
            .expect("result");
        assert_eq!(result.outcome, Ok(OperationOutcome::Done));
    }
}
