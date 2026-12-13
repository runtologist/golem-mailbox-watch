# Data handling

- **Durable history holds mail data.** Golem records every agent's history. The watcher's history holds the metadata of every batch, every value a read method returned, and every byte read from the server (as TLS ciphertext). The receiver's history holds the batches and read results it received. Golem keeps this history; the package does not delete it. Do not treat the package as an email archive, and limit who can read the agents' history accordingly.
- **No message bodies in batches.** Batches carry only metadata. Bodies and attachments are fetched only when a receiver reads them.
- **Read-only access.** The watcher opens the folder read-only and fetches with `BODY.PEEK`, so it never marks mail as read, moves or deletes it.
- **Untrusted content.** HTML and attachments are returned as sent. Sanitize HTML before rendering it, and scan attachments before opening them.
- **Credentials.** The package ships no credentials. The password lives in the environment's `password` secret and never appears in the watcher's state, status or history.
