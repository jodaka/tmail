# Himalaya 3.0.0 wire-contract probe

Captured against `himalaya v3.0.0` (macos aarch64, `+gmail +imap +jmap
+maildir +mbox +msgraph +pimdir +rustls-ring +sieve +smtp +vendored`) over a
throwaway Maildir account, 2026-11-30. Every command Tmail invokes is listed
with its exit status and the shape it prints; the large payloads live in the
`fixtures/himalaya/*.json` files beside this note.

## Configuration

- `-c <file>` takes one path per flag (no `:` splitting).
- Only `[accounts.*]` may live in the Himalaya file: an unknown root key
  fails the load (`unknown field 'tmail'`). Tmail's `--migrate` moves a
  legacy `[tmail]` table out.
- Every default path is read and deep-merged; Tmail always forwards the one
  path it resolved, so the merge order does not apply to it.

## Read paths

| Command | Exit | Output |
| --- | --- | --- |
| `mailbox list --json --counts` | 0 | `{mailboxes:[{id,name,role,total,unread}],errors:[]}`; maildir counts are `null` |
| `imap list -A --json` | 0 | `{status:"OK",mailboxes:[{name,delimiter,attributes}]}`; a refusal is `{status:"NO"\|"BAD",text}` with exit 3 |
| `imap create <name>` | 0 | `{status:"OK",mailbox,done}`; an existing mailbox is a `NO` completion (exit 3) |
| `envelope list -m M -p 1 -s 25 --json` | 0 | `{envelopes:[{id,messageId,inReplyTo,flags,subject,from,to,date,size,hasAttachment}],nextPage,total,errors}`; `subject` is `null` when absent; dates are RFC 3339 (`Z` for UTC) |
| `envelope search -m M --json -- QUERY` | 0 | same listing, `total:null`, `nextPage`; an invalid query exits 1 with `{code:"search-invalid",error,sources}`; an unsupported clause exits 3 with `search-unsupported` |
| `message read -m M ID --json` | 0 | flattened envelope row + `{headers:{from,to,cc,bcc,replyTo,sender,subject,date,messageId,inReplyTo,references,listId,listUnsubscribe,precedence,autoSubmitted,invalid},text,html,parts:[{id,role,mime,filename,size,contentId,charset,method}]}` |
| `attachment list -m M ID --json` | 0 | `{attachments:[{id,filename,mime,size,role,contentId,path:null}]}` |
| `attachment download -m M -d DIR ID PART --json` | 0 | same rows with `path` filled; an unknown id exits 1/3 with `message-not-found`/`attachment` error |
| `message parse [EML] --json` | 0 | the read view alone (not used by Tmail) |

`message read` part ids are 1-based depth-first positions among **all** parts,
so containers make them gap: a PDF under `multipart/mixed > multipart/alternative`
was id `5` (root 1, alternative 2, text 3, html 4, PDF 5). `attachment download`
takes that same id. Sizes are decoded bytes (the captured PDF was 9 bytes for
base64 `JVBERi0xLjQK`).

## Write paths

| Command | Exit | Output |
| --- | --- | --- |
| `flag add\|remove -m M --flag F ID... --json` | 0 | `{flags:[{raw,iana}],count,queued,errors:[]}` |
| same, one unknown id | 3 | `{...,count:0,errors:[{id,code:"message-not-found",error,sources}]}`; the other ids are acted on |
| `message move --from A --to B IDs --json` | 0 | `{count,queued,errors:[]}`; partial → exit 3 with `errors` |
| `message delete -m M IDs --json` | 0 | `{action,count,ids,queued,errors:[]}`; partial → exit 3 with `errors` |
| `message add -m M --flag draft --json` (stdin) | 0 | `{id,saved,sent,queued,errors:[]}` |
| `message send --json` (stdin) | 0 | `{id,saved,sent,queued,errors:[]}`; see `send-outcomes.md` |
| `smtp send -f FROM -t RCPT... --json` (stdin) | 0 | `{mailFrom,rcptTo}`; a refusal is `{refusals:[{status,reason,message,code,retryAfter}]}` exit 3 |

A failure object is `{code,error,sources,backtrace}`; `code` is `null` when the
failure is not one a caller can act on. `himalaya json-schema --dir DIR` writes
one schema per command plus `himalaya-error.json` and `himalaya-item-error.json`
(the checked-in subset sits in `fixtures/himalaya/schemas/`).

## Search language

`envelope search` reads the pimdir SEARCH §8 grammar: `from:`, `to:`, `cc:`,
`bcc:`, `with:`, `subject:`, `body:`, `is:read|unread|flagged|answered|draft`,
`tag:`, `has:attachment`, `mid:`, `date:` (day, month, year, instant, range
`a..b`, relative `30min`/`5h`/`3d`/`2w`/`1mo`/`1y`), bare words (whole
message), `or`, `not`/`-`, parentheses, quoted phrases and `prefix*`.
`--sort newest-first|oldest-first|title|sender|relevance`. A query beginning
with `-` must follow `--` on the command line. Without `--sort`, maildir
returned newest-first in the probe.
