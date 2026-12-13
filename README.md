# Golem mailbox watcher

A Golem 2 package that watches IMAP mailboxes. Each `MailboxWatch` agent polls one mailbox folder over TLS and sends batches of new-message metadata to a receiver agent, which can then fetch messages on demand.

- `watcher/`: the `MailboxWatch` agent component, published as the `mailbox-watch` package.
- `types/`: the `mailbox-watch-types` crate with the batch, reference and error types that receivers use.
- `parse/`: the `mailbox-watch-parse` crate that parses messages for the read methods.
- `examples/receiver/`: an example application that installs the package and receives batches.

## Documentation

- [Operator guide](docs/operator-guide.md): install the package and set up watches.
- [Receiver guide](docs/receiver-guide.md): write an agent that receives batches and reads messages.
- [Reference](docs/reference.md): configuration, methods, states, errors and spans.
- [Operations](docs/operations.md): stop, resume, blocked watches and password rotation.
- [Data handling](docs/data-handling.md): what Golem stores and what to treat as untrusted.
- [Changelog](CHANGELOG.md)
