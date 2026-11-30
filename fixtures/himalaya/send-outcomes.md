# Send-outcome characterization (Himalaya 3.x)

Real probes against `himalaya v3.0.0` (`message send`) with the local SMTP sink
(`fixtures/himalaya/smtp_sink.py`) and a Maildir account, macOS arm64.

Himalaya 3 defines the exit statuses:

| Exit | Meaning |
| --- | --- |
| 0 | success (the receipt says whether it was sent or queued) |
| 1 | no answer: network, TLS, local error |
| 2 | usage-invalid: the command line was refused before connecting |
| 3 | server refusal, or a partial outcome with an `errors` array |

## Probes

| Scenario | Exit | stdout (JSON) | Tmail classification |
| --- | --- | --- | --- |
| sink accepts | 0 | `{"id":null,"saved":false,"sent":true,"queued":false,"errors":[]}` | `Sent` |
| `message.send.save-copy` names a missing mailbox | 3 | `{"id":null,"saved":false,"sent":true,"queued":false,"errors":[{"code":"mailbox-not-found","error":"Message sent, but saving a copy to NoSuchBox failed"}]}` | `SentButCopyFailed` |
| dead port (connection refused) | 1 | `{"code":null,"error":"connect 127.0.0.1:3525","sources":["Connection refused (os error 61)"]}` | `FailedBeforeDelivery` |
| sink closes after the DATA payload | 1 | `{"code":null,"error":"SMTP DATA failed: Reached unexpected EOF on SMTP stream"}` | `Unknown` |
| unknown flag | 2 | `{"code":"usage-invalid","error":"unexpected argument '--bogus' found ..."}` | `FailedBeforeDelivery` |
| sync engine queues the send (pimdir) | 0 | `{"sent":false,"queued":true,...}` | `Unknown` (queued, not confirmed) |
| a refused recipient (`smtp send`) | 3 | `{"refusals":[{"status":550,"code":"recipient-refused","message":"..."}]}` | `FailedBeforeDelivery` |

The DATA-phase EOF case is **ambiguous**: the sink received the payload while
himalaya reported an error. Tmail must classify transport errors during or
after DATA as `SendOutcome::Unknown` and warn that a retry may duplicate the
message.

## Classification algorithm (backend adapter)

1. exit 0, `queued:true` and not `sent:true` → `Unknown` (accepted for a later
   sync, nothing delivered yet; retrying enqueues another copy).
2. exit 0 otherwise → `Sent`.
3. exit 2 → `FailedBeforeDelivery` (nothing transmitted).
4. exit 3 with a receipt: `sent:true` → `SentButCopyFailed` (the message went
   out; never invite a retry as if nothing was delivered); `queued:true` →
   `Unknown`; otherwise the receipt's `errors` → `FailedBeforeDelivery`.
5. exit 3 with a pre-delivery `code` (`recipient-refused`, `permission-denied`,
   `quota-exceeded`, `rate-limited`, `usage-invalid`, `capability-missing`,
   `message-not-found`, `stdin-taken`, attachment errors) →
   `FailedBeforeDelivery`.
6. exit 1 with a pre-DATA marker (`connect `, DNS/TLS/auth failures) →
   `FailedBeforeDelivery`; DATA-phase markers (`SMTP DATA`, `SMTP write`) and
   ambiguous transport phrases (reset/closed/broken pipe/EOF/timeout) →
   `Unknown`.
7. anything else → `Unknown` (conservative).

A send killed at the 30 s budget is always `Unknown` (it may have completed
mid-DATA), never a structural failure.

The Bcc route still uses the explicit-envelope `smtp send` (Keep-Bcc on the
wire), whose success prints `{mailFrom, rcptTo}` and whose refusals print
`{"refusals":[...]}` with exit 3; the algorithm above applies unchanged.
