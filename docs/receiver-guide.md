# Receiver guide

A receiver is any durable agent with an `on_mail_batch(batch: MailBatch)` method. The watcher binds to it by agent ID, so the receiver's agent type and component name are free. `examples/receiver` is a complete receiver.

## Depend on the types crate

```toml
[dependencies]
golem-rust = { git = "https://github.com/golemcloud/golem", rev = "8645afcc4d1f0a2c061679ef32cf852b3fc07d06", features = ["export_golem_agentic"] }
mailbox-watch-types = { git = "https://github.com/runtologist/golem-mailbox-watch", tag = "v0.1.0" }
```

Use the tag of the installed package version: each release `vX.Y.Z` tags the package and the types crate together. Use the `golem-rust` revision that the package's `Cargo.toml` pins, so both sides agree on the schema types. The crate holds the batch, reference and error types, and the `MailSourceClient` that calls the watcher back.

## Receive batches

```rust
use golem_rust::{agent_definition, agent_implementation};
use mailbox_watch_types::*;

#[agent_definition]
pub trait MailInbox {
    fn new(name: String) -> Self;
    fn on_mail_batch(&mut self, batch: MailBatch);
}

struct MailInboxImpl {
    seen: Vec<BatchId>,
}

#[agent_implementation]
impl MailInbox for MailInboxImpl {
    fn new(_name: String) -> Self {
        Self { seen: Vec::new() }
    }

    fn on_mail_batch(&mut self, batch: MailBatch) {
        if self.seen.contains(&batch.batch_id) {
            return;
        }
        self.seen.push(batch.batch_id.clone());
        for meta in &batch.messages {
            // meta.envelope.subject, meta.envelope.from, meta.received_at, ...
        }
    }
}
```

- A batch holds one to `batchSize` messages, in ascending UID order. It carries only metadata: the `MailMeta` of each message is its reference, its envelope, the server's receipt time and its size.
- The watcher delivers a batch again after a failed attempt, with the same `batch_id`. Deduplicate by `batch_id`, and key per-message side effects by `meta.reference`.
- `on_mail_batch` must return quickly. The watcher advances its cursor once Golem has accepted the call; it does not wait for processing and does not learn about processing failures. Do slow work, such as fetching bodies, in a later invocation.
- Header fields can be absent in malformed mail, so every envelope field is an `Option` or a possibly empty list. Group syntax such as `undisclosed-recipients:;` gives an empty list. As in IMAP `ENVELOPE`, a missing `Sender` or `Reply-To` is filled from `From`. The watch reads at most 64 KiB of the envelope's header fields per message; when they are longer, `envelope.truncated` is set and the fields that did not fit, typically the end of a long `To` or `Cc` list, are missing. Each address list keeps its first 100 addresses, and each display name its first 256 characters; a longer list or name also sets `envelope.truncated`. Read the raw message with `get_message` when you need them all.

## Read messages

Send reads to the watcher that sent the batch, `batch.source`, with the reference from the batch:

```rust
let source = MailSourceClient::get_by_id(&batch.source)?;
let text = source.read_text(meta.reference.clone()).await?.value;
```

| Method | Returns |
| --- | --- |
| `read_text(ref)` | `Option<MessageText>`: the plain-text body, or text converted from HTML when the message has only HTML |
| `list_attachments(ref)` | `Vec<AttachmentInfo>`, without content |
| `read_message(ref)` | `ParsedMessage`: the same `MailMeta` as the batch, plus `references`, text, HTML and attachments |
| `get_attachment(ref, part)` | `Attachment`: the `AttachmentInfo` and the bytes without transfer encoding, by the `part` of an `AttachmentInfo`. Text attachments keep their charset. |
| `get_message(ref)` | The raw RFC 822 bytes |

Reads work while the watch is stopped. They fail with a `GetMessageError`:

- `WrongWatch`: the reference belongs to another watch. Send it to `batch.source`.
- `WrongWatch` also covers a reference from an earlier watch that was deleted and created again under the same name.
- `StaleReference`: the folder's UID epoch changed. The message cannot be read through this reference.
- `NotFound`: the message was deleted or expunged.
- `TooLarge { size, limit }`: the message is larger than the watch's `maxMessageBytes`. `size` is the larger of the size the server reports and the bytes fetched, which stop at `limit + 1`.
- `NoSuchPart`: the message has no attachment with this part ID.
- `Unparsable`: the message could not be parsed. `get_message` still returns its bytes.
- `Unavailable(MailboxError)`: the server could not be reached or rejected the read. Retry later.

Text and HTML above `maxTextBytes` come back with `truncated` or `html_truncated` set. HTML is returned as sent: sanitize it before you render it. Treat every attachment as untrusted.

## Grants

The receiver needs permission to invoke the watcher's read methods. Add it to the receiver's card:

```yaml
agents:
  MailInbox:
    initialCard:
      lowerBound:
        positive:
          - "agent(?env/mailbox-watch:watcher/MailboxWatch(*)) @ ?agent : invoke : *"
```

The watcher's own card must allow it to invoke the receiver; see the [operator guide](operator-guide.md#2-grant-the-watcher-its-permissions).

## Schema changes

The receiver compiles against the types crate. When a package release changes the shared types, the [changelog](../CHANGELOG.md) says so. A receiver built against other types makes delivery fail with `ReceiverIncompatible`, and the watch retries until the receiver is updated.
