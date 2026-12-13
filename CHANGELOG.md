# Changelog

Receivers compile against `mailbox-watch-types`, so every change to the shared types is listed here. Each release tag `vX.Y.Z` covers the package and the types crate together.

## 0.1.0

First release.

- `MailboxWatch` polls one IMAP folder over implicit TLS and delivers `MailBatch` values to a receiver agent.
- Shared types: `WatchName`, `BatchId`, `PartId`, `MailRef`, `MailAddress`, `Envelope`, `MailMeta`, `AttachmentInfo`, `MessageText`, `ParsedMessage`, `Attachment`, `MailBatch`, `StartFrom`, `WatchState`, `WatchStatus`, `WatchError`, `MailboxError`, `ConfigError`, `GetMessageError`.
- Clients: `MailReceiverClient` and `MailSourceClient`.
