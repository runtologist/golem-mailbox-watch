# Reference

## Configuration

Set each field with `--config <name>=<value>` when you create the watch. Values use the CLI's value syntax, so strings are quoted: `--config 'host="imap.example.com"'`. Deploy accepts the watch without the per-watch fields; `start` fails with `InvalidConfig(MissingField(...))` until they are set.

| Field | Default | Meaning |
| --- | --- | --- |
| `host` | required per watch | The IMAP server's host name. It must match the server certificate. |
| `port` | `993` | The implicit-TLS IMAP port. |
| `username` | required per watch | The IMAP login name. |
| `receiver` | required per watch | The agent ID (UUID) of the agent that receives `on_mail_batch`. |
| `folder` | `"INBOX"` | The folder to watch, as its Unicode name, such as `"Entwürfe"`. The watch encodes it for IMAP. |
| `pollIntervalSeconds` | `60` | The time between polls when no mail is waiting. |
| `batchSize` | `50` | The most messages in one batch, at most 100; larger values are treated as 100. A poll looks at up to 10 × `batchSize` messages, however far apart their UIDs are. Paging takes at most 32 position lookups, one boundary fetch and 10 searches. A server that does not report UIDNEXT adds one search and one `EXAMINE` per poll, and a fetch that leaves out a requested message adds one search to check whether it was expunged. With more waiting, the next poll follows at once. |
| `ioTimeoutSeconds` | `30` | The longest a connect, read or write may wait without progress. |
| `maxMessageBytes` | `10485760` | The largest message that the read methods fetch. The watch never downloads more than this plus one byte of message, even when the server reports a wrong size, plus up to 65,537 bytes of header fields for the envelope. |
| `maxTextBytes` | `1048576` | The longest text or HTML body that the read methods return before they truncate it. |
| `caPem` | none | PEM certificates to trust. Without it, the watch trusts the public web PKI roots built into the package. A value without any certificate fails with `InvalidConfig(InvalidCaPem)`. |
| `keepPublicRoots` | `false` | Trust the `caPem` certificates in addition to the public roots instead of in place of them. |

The password is the environment secret `password` (type `String`). Client certificates are not supported.

## Methods

| Method | Meaning |
| --- | --- |
| `start(from)` | Starts the watch. `Now` delivers mail that arrives after the first successful poll; `Since(Datetime(...))` first delivers existing mail that the server received at or after that instant. Fails with `AlreadyStarted` after the first call. |
| `stop()` | Stops polling after the current poll. The cursor is kept. |
| `resume()` | Continues polling from the cursor, including mail that arrived while stopped. Also continues a blocked watch after its cause is fixed, except after a `UidValidityChanged`. On a running or retrying watch it changes nothing; the scheduled poll stays. |
| `status()` | The state, the last successful poll, the next poll, the failure count, the last error, the cursor and the pending batch. |
| `get_message`, `read_text`, `list_attachments`, `read_message`, `get_attachment` | Read one message; see the [receiver guide](receiver-guide.md#read-messages). |
| `tick(generation)` | Internal: the watch schedules it for itself. |

## Watch states

| State | Meaning |
| --- | --- |
| `Created` | Created, not started. |
| `Running` | Polling; the last poll succeeded. |
| `Retrying` | The last poll failed with a retryable error. The next poll waits `pollIntervalSeconds × 2^min(failures, 6)`, at most one hour but never less than `pollIntervalSeconds`, plus up to a quarter of that. |
| `Stopped` | Stopped by `stop()`. |
| `Blocked` | Stopped by an error that needs the operator. `last_error` names it. |

## Errors

`MailboxError` is the last error in the status and the cause of `WatchError::Blocked` and `GetMessageError::Unavailable`.

| Case | Cause | During polling |
| --- | --- | --- |
| `Connection` | DNS lookup, connect, read or write failed, timed out or lost the connection | retries |
| `Tls` | The TLS handshake failed, such as a rejected certificate. A TLS error later in the session is a `Connection` error | blocks |
| `AuthenticationFailed` | The server rejected the login | blocks |
| `CredentialUnavailable` | The `password` secret exists but cannot be revealed | blocks |
| `InvalidConfig(ConfigError)` | A field is missing or invalid | blocks |
| `ServerUnavailable` | The server answered `LOGIN` with `[UNAVAILABLE]`, `[INUSE]`, `[LIMIT]` or `[SERVERBUG]` | retries |
| `FolderUnavailable` | The server refused to open the folder | retries |
| `Protocol` | The server sent a response the watch cannot use, such as a message without its data, or an untagged `NO` or `BAD` inside a `FETCH` response | retries |
| `UidValidityChanged` | The folder's UID epoch changed | blocks; `resume()` refuses |
| `ReceiverDenied` | The watcher's card does not allow it to invoke the receiver | retries |
| `ReceiverNotFound` | The receiver agent, its type or its `on_mail_batch` method does not exist | retries |
| `ReceiverIncompatible` | The receiver's `on_mail_batch` takes another schema | retries |
| `ReceiverFailed` | The receiver failed to accept the batch | retries |
| `ScheduleFailed` | The watch could not schedule its next poll | blocks, since no poll is scheduled; `resume()` reschedules it |

`ConfigError` cases: `Unavailable`, `MissingField(name)`, `InvalidHost`, `InvalidReceiver`, `InvalidCaPem`.

`WatchError` cases: `AlreadyStarted`, `NotStarted`, `Blocked(MailboxError)`, `InvalidConfig(ConfigError)`, `ScheduleFailed`.

`GetMessageError` cases are listed in the [receiver guide](receiver-guide.md#read-messages).

## Spans

Enable Golem's `golem-otlp-exporter` plugin to export them. Every attribute value is a string.

| Span | Attributes |
| --- | --- |
| `mailbox_watch.tick` | `mailbox.watch`, `mailbox.folder`, `mailbox.outcome` (`ok`, `retrying` or `blocked`), `mailbox.more`, `mailbox.consecutive_failures`, `mailbox.error.kind`, `mailbox.error` |
| `mailbox_watch.deliver` (inside a tick) | `mailbox.batch_id`, `mailbox.messages`, `mailbox.receiver`, `mailbox.error.kind`, `mailbox.error` |

`mailbox.error.kind` is the snake-case name of the `MailboxError` case, such as `authentication_failed`. Golem has no guest API for custom metrics; derive counts and latencies from the spans in your collector.

## Limits

- One `password` secret per environment, so one mailbox account per environment.
- Watches deliver only to receivers in their environment.
- Message reads fetch the whole message, up to `maxMessageBytes`.
- The envelope comes from at most 64 KiB of each message's `Date`, `Subject`, `From`, `Sender`, `Reply-To`, `To`, `Cc`, `Message-ID` and `In-Reply-To` fields, in polls and reads alike. A field cut at that limit is dropped whole and `envelope.truncated` is set. Each address list keeps its first 100 addresses, and `envelope.truncated` is also set when a list is longer.
- The parsing reads follow MIME nesting to 32 levels, with the message itself as the first, so a text body may sit below at most 31 multiparts. A multipart deeper than that is one opaque part: its children are not listed. Each attached message (`message/rfc822`) is listed as one attachment and not expanded.
- Messages with more than 10,000 MIME parts return `Unparsable` from the parsing reads; `get_message` still returns their bytes.
- `encoded_size` is the size of the part in its transfer encoding. `get_attachment` returns the part's bytes with the transfer encoding removed and does not convert the charset of text attachments.
- If the `password` secret does not exist, Golem fails the watch agent itself instead of returning an error to it: the agent ends `Failed` and does not recover when the secret is created later. Create the secret before starting watches, and do not delete it while they run.
- GreenMail 2.1, a common test server, answers the bounded body fetch without the space RFC 3501 requires, so message reads against it fail with `Connection`. Polling works.
- Implicit TLS only; no STARTTLS, OAuth or IMAP IDLE.
