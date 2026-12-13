# Operator guide

This guide sets up one environment that watches the folders of one mailbox account and delivers new mail to a receiver agent. Watch another account in another environment.

## Before you start

- A Golem 2 server with outbound sockets enabled. In the server configuration, set `outbound_sockets.enabled = true`.
- An IMAP account that accepts a password or an app password over implicit TLS (usually port 993). OAuth-only accounts, STARTTLS and IMAP IDLE are not supported.
- An application with a receiver agent. The [receiver guide](receiver-guide.md) shows how to write one; `examples/receiver` is a complete example.

## 1. Install the package

In the directory of your application's `golem.yaml`:

```shell
golem install oci://<registry>/golem-mailbox-watch:<version>
```

The command pins the package and its digest in `golem.yaml`. Golem checks the package signature against its bundled trust store, which holds only Golem's own key, so it reports this package's signer as unverifiable. To verify it, pass the published public key:

```shell
golem install --trust-store mailbox-watch.pub oci://<registry>/golem-mailbox-watch:<version>
```

Golem installs the package in both cases. Check for the line `Package signer ... verified`.

## 2. Grant the watcher its permissions

Add the watcher's card to `golem.yaml`. Replace the mailbox host and port, and the receiver's component and agent type:

```yaml
agents:
  MailboxWatch:
    package: mailbox-watch
    initialCard:
      lowerBound:
        positive:
          - "env(?agent) @ ?agent : read : GOLEM_AGENT_ID"
          - "env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE"
          - "config(?agent) @ ?agent : read : *"
          - "secret(?env) @ ?agent : hold : password"
          - "secret(?env) @ ?agent : reveal : password"
          - "network() @ ?agent : connect : imap.example.com:993"
          - "agent(?env/my-app:receiver/MailInbox(*)) @ ?agent : invoke : *"
          - "agent(?env/mailbox-watch:watcher/MailboxWatch(*)) @ ?agent : invoke : tick"
```

- `package: mailbox-watch` is required: it tells Golem that the entry configures the installed agent type.
- The receiver grant must allow every method (`invoke : *`). Golem checks `invoke` on all methods when the watcher binds to the receiver by its agent ID.
- The agent type in a grant needs the exact component name, such as `my-app:receiver`. A `*` in that position is invalid.
- Wildcard network grants, including the default card's, reach only public addresses. A server on the Golem host or a private network needs its own `connect` grant, as above.

Then build and deploy:

```shell
golem build --yes
golem deploy --yes
```

## 3. Store the password

```shell
printf '%s' "$IMAP_PASSWORD" | golem secret create password --type String --value-stdin
```

Every watch in the environment uses this secret, so all watches in one environment log in as the same account.

## 4. Create a watch per folder

Create the receiver agent first and note its agent ID:

```shell
golem agent invoke 'MailInbox("support")' batch_ids
golem agent get 'MailInbox("support")'          # prints "Agent ID: <uuid>"
```

Then create the watch with its configuration. Always use `golem agent create --keyed`: invoking a method on a watch that does not exist creates it without configuration.

```shell
golem agent create --keyed 'MailboxWatch("support-inbox")' \
  --config 'host="imap.example.com"' \
  --config 'username="support@example.com"' \
  --config 'receiver="<receiver agent id>"'
```

Optional settings, such as `folder` or `pollIntervalSeconds`, are listed in the [reference](reference.md#configuration). For a server whose certificate is not signed by a public CA, pass its CA with `--config "caPem=$(jq -Rs . < ca.pem)"`.

## 5. Start the watch

```shell
golem agent invoke 'MailboxWatch("support-inbox")' start 'Now'
golem agent invoke 'MailboxWatch("support-inbox")' start 'Since(Datetime("2026-12-01T00:00:00Z"))'
```

`Now` delivers only mail that arrives after the first successful poll. `Since` first delivers existing mail that the server received at or after the instant, then all new mail. The first poll waits a fixed offset of up to one poll interval, so watches started together do not connect at the same moment.

## 6. Check it works

```shell
golem agent invoke 'MailboxWatch("support-inbox")' status
```

`state` is `Running` and `last_success` is set after the first poll. If the state is `Retrying` or `Blocked`, `last_error` names the problem; see [operations](operations.md).

## Optional: export traces

Each poll is a `mailbox_watch.tick` span and each delivery a `mailbox_watch.deliver` span. To export them, enable Golem's OTLP exporter plugin for the watcher; see the [reference](reference.md#spans) for the attributes.
