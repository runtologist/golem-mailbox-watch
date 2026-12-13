# Operations

## Stop and resume

```shell
golem agent invoke 'MailboxWatch("support-inbox")' stop
golem agent invoke 'MailboxWatch("support-inbox")' resume
```

`stop()` takes effect after the current poll. A batch that Golem already accepted is still processed by the receiver. `resume()` continues from the saved cursor, so mail that arrived while the watch was stopped is delivered. A `start(Now)` watch that is stopped before its first successful poll has no cursor yet; `resume()` then starts from the next poll, and mail that arrived in between is not delivered.

## A watch is retrying

`status()` shows `Retrying` and a `last_error`. The watch keeps retrying with backoff on its own. Typical causes:

- `Connection`: the server is down, or the host or port is wrong. Check that the card has a `connect` grant for the exact `host:port`.
- `ReceiverDenied`: the card's receiver grant names another component or agent type, or does not allow `invoke : *`.
- `ReceiverNotFound`: the `receiver` agent ID is wrong, or the receiver was deleted.
- `ReceiverIncompatible`: the receiver was built against other types. Rebuild it against the types crate of the installed package.
- `Protocol`: the server sent a response the watch cannot use. If it names one message, such as one the server lists but sends no data for, every poll stops at that message until the server is fixed or the message is deleted. Mail after it is not delivered meanwhile. To skip it, delete the watch, create it again, and start it with `Since(...)` at the start of the third day after that message's receipt date, in UTC. The backfill asks the server for messages from one day before `Since`, by date, and the server compares dates in its own time zone, so an earlier `Since` can reach the message again. Mail received between the message and that `Since` is not delivered; the new watch cannot read it, so read it in another mail client.

The watch keeps the undelivered batch with the same `batch_id` and sends it again until Golem accepts it. Acceptance means Golem queued the invocation, not that the receiver processed it, and a batch can arrive again when acceptance and the watch's checkpoint race. Receivers deduplicate by `batch_id`.

## A watch is blocked

`status()` shows `Blocked`. Fix the cause, then call `resume()`:

| `last_error` | Fix |
| --- | --- |
| `AuthenticationFailed` | Update the password: `golem secret update password --value-stdin` |
| `Tls` | Set `caPem` to the server's CA, with `keepPublicRoots` if the watch also needs the public roots, or correct `host` to a name in the certificate |
| `CredentialUnavailable` | Check the card's `hold` and `reveal` grants for `password` |
| `InvalidConfig` | Correct the named field |
| `ScheduleFailed` | Nothing to correct in the watch; Golem could not schedule the next poll. Call `resume()` once Golem accepts invocations again |

Configuration is fixed when the watch is created. To change `host`, `username`, `receiver` or `caPem`, delete the watch and create it again; the new watch starts from `start(...)`. The new watch has another `instance`, so it rejects references from its predecessor's batches with `WrongWatch`, and its batch IDs differ from the old ones.

## The password secret is missing

A watch that polls while the `password` secret does not exist fails as an agent: `golem agent get` shows `Failed`, and creating the secret afterwards does not recover it. Delete the watch, create it again, and start it with `Since(...)` from the last mail its receiver got.

## The folder's UID epoch changed

`UidValidityChanged` means the server renumbered the folder, for example because it was deleted and created again. The cursor and every reference from earlier batches are invalid, and `resume()` refuses. Create a new watch with another name and start it with `Since(...)` to deliver the mail you need again. Readers of earlier references get `StaleReference`.

## Rotate the password

Update the secret in place:

```shell
printf '%s' "$NEW_PASSWORD" | golem secret update password --value-stdin
```

The next poll uses the new value; the cursor does not change. If the server stopped accepting the old password before you updated the secret, the watch is blocked with `AuthenticationFailed`: call `resume()`.

## Delete a watch created by mistake

A watch invoked before `golem agent create --keyed` exists without configuration, and `start` fails with `MissingField`. Delete it and create it properly:

```shell
golem agent delete 'MailboxWatch("support-inbox")'
```

## Moving to shared environments

Until Golem can bind a different secret to each watch, every account needs its own environment. When per-agent secret binding is available, this guide will describe how to move watches of several accounts into one environment.
