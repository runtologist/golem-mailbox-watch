//! The watch: its state, its polls and its reads. It reaches Golem and the IMAP server only
//! through [`Host`], so native tests drive it with a fake host and an in-memory IMAP server.

use crate::paging;
use crate::session::{self, imap_error};
use crate::watch::WatchConfig;
use golem_rust::{AgentId, Uuid};
use mailbox_watch_types::*;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::time::Duration;

/// The most messages in one batch, whatever `batchSize` says. With 64 KiB of header fields per
/// message, one poll's metadata fetch reads at most 6.5 MiB. An envelope can be about four
/// times its header input: `Sender` and `Reply-To` may copy `From`, and each byte that is not
/// UTF-8 becomes a three-byte replacement character. The envelopes of one batch stay below
/// about 26 MiB.
pub(crate) const MAX_BATCH_SIZE: u32 = 100;

/// What the watch needs from Golem and the network.
pub(crate) trait Host {
    type Stream: Read + Write;
    type Span: Span;
    fn config(&self) -> Result<WatchConfig, ConfigError>;
    fn now(&self) -> jiff::Timestamp;
    /// The agent ID of this watch, the `source` of its batches.
    fn self_id(&self) -> AgentId;
    fn start_span(&self, name: &str) -> Self::Span;
    /// Opens a logged-in IMAP session with the configured server and credentials.
    fn open(&self, config: &WatchConfig) -> Result<imap::Session<Self::Stream>, MailboxError>;
    /// Hands `batch` to `receiver`; `Ok` once Golem has accepted the call.
    async fn deliver(&self, receiver: &AgentId, batch: MailBatch) -> Result<(), MailboxError>;
    /// Schedules `tick(generation)` at `at` and returns the text form of its invocation ID.
    async fn schedule_tick(&self, generation: u64, at: jiff::Timestamp) -> Result<String, String>;
    async fn cancel_tick(&self, invocation: &str);
}

/// A trace span that takes its attributes when it ends.
pub(crate) trait Span {
    fn finish(self, attrs: Attrs);
}

pub(crate) type Attrs = Vec<(&'static str, String)>;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Cursor {
    uid_validity: u32,
    next_uid: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Backfill {
    since: jiff::Timestamp,
    /// The mailbox's UIDNEXT when the watch started; UIDs below it are filtered by `since`.
    high_uid: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PendingBatch {
    batch: MailBatch,
    next_uid: u32,
}

/// The whole state of a watch. It is also the agent's snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Watch {
    name: String,
    instance: u64,
    state: WatchState,
    start_from: Option<StartFrom>,
    cursor: Option<Cursor>,
    backfill: Option<Backfill>,
    pending: Option<PendingBatch>,
    generation: u64,
    /// The text form of the scheduled tick's invocation ID.
    pending_tick: Option<String>,
    consecutive_failures: u32,
    last_success: Option<jiff::Timestamp>,
    next_due: Option<jiff::Timestamp>,
    last_error: Option<MailboxError>,
}

impl Watch {
    pub fn new(name: String, instance: u64) -> Self {
        Watch {
            name,
            instance,
            state: WatchState::Created,
            start_from: None,
            cursor: None,
            backfill: None,
            pending: None,
            generation: 0,
            pending_tick: None,
            consecutive_failures: 0,
            last_success: None,
            next_due: None,
            last_error: None,
        }
    }

    pub async fn start(
        &mut self,
        host: &impl Host,
        from: StartFrom,
    ) -> Result<WatchStatus, WatchError> {
        if self.state != WatchState::Created {
            return Err(WatchError::AlreadyStarted);
        }
        let config = host.config().map_err(WatchError::InvalidConfig)?;
        receiver_id(&config).map_err(WatchError::InvalidConfig)?;
        for (field, value) in [("host", &config.host), ("username", &config.username)] {
            if value.is_none() {
                return Err(WatchError::InvalidConfig(ConfigError::MissingField(
                    field.into(),
                )));
            }
        }
        let first = stagger(&self.name, 0, secs(config.poll_interval_seconds));
        self.start_from = Some(from);
        self.state = WatchState::Running;
        self.reschedule(host, first)
            .await
            .map_err(schedule_failed)?;
        Ok(self.status())
    }

    pub async fn stop(&mut self, host: &impl Host) -> WatchStatus {
        if matches!(self.state, WatchState::Running | WatchState::Retrying) {
            self.state = WatchState::Stopped;
            self.cancel_pending_tick(host).await;
        }
        self.status()
    }

    pub async fn resume(&mut self, host: &impl Host) -> Result<WatchStatus, WatchError> {
        match self.state {
            WatchState::Created => return Err(WatchError::NotStarted),
            WatchState::Blocked => {
                if let Some(error @ MailboxError::UidValidityChanged { .. }) = &self.last_error {
                    return Err(WatchError::Blocked(error.clone()));
                }
            }
            WatchState::Stopped => {}
            WatchState::Running | WatchState::Retrying if self.pending_tick.is_some() => {
                return Ok(self.status());
            }
            WatchState::Running | WatchState::Retrying => {}
        }
        let interval = host.config().map_or(60, |c| c.poll_interval_seconds);
        self.state = WatchState::Running;
        self.consecutive_failures = 0;
        self.reschedule(host, stagger(&self.name, 0, secs(interval)))
            .await
            .map_err(schedule_failed)?;
        Ok(self.status())
    }

    pub fn status(&self) -> WatchStatus {
        WatchStatus {
            state: self.state.clone(),
            last_success: self.last_success,
            next_due: self.next_due,
            consecutive_failures: self.consecutive_failures,
            last_error: self.last_error.clone(),
            uid_validity: self.cursor.map(|c| c.uid_validity),
            next_uid: self.cursor.map(|c| c.next_uid),
            pending_batch: self.pending.as_ref().map(|p| p.batch.batch_id.clone()),
        }
    }

    /// Checks that `reference` belongs to this watch and its current UID epoch, fetches the
    /// message in a fresh session, and passes it to `read`.
    pub fn with_message<T>(
        &self,
        host: &impl Host,
        reference: MailRef,
        read: impl FnOnce(&WatchConfig, Fetched) -> Result<T, GetMessageError>,
    ) -> Result<T, GetMessageError> {
        if let Some(error) = reference_error(&reference, &self.name, self.instance, self.cursor) {
            return Err(error);
        }
        let config = host
            .config()
            .map_err(|e| GetMessageError::Unavailable(MailboxError::InvalidConfig(e)))?;
        let mut session = host.open(&config).map_err(GetMessageError::Unavailable)?;
        let fetched = fetch_message(&mut session, &config, &reference);
        let _ = session.logout();
        read(&config, fetched?)
    }

    /// Runs one poll and schedules the next. A tick of an earlier generation does nothing.
    pub async fn tick(&mut self, host: &impl Host, generation: u64) {
        if generation != self.generation
            || !matches!(self.state, WatchState::Running | WatchState::Retrying)
        {
            return;
        }
        self.pending_tick = None;
        self.next_due = None;
        let span = host.start_span("mailbox_watch.tick");
        let mut attrs = Attrs::new();
        set(&mut attrs, "mailbox.watch", &self.name);
        let (interval, batch_size) = match host.config() {
            Ok(c) => {
                set(&mut attrs, "mailbox.folder", &c.folder);
                (c.poll_interval_seconds, c.batch_size)
            }
            Err(_) => (60, 50),
        };
        let result = self
            .poll_once(host, batch_size.clamp(1, MAX_BATCH_SIZE))
            .await;
        if let Err(error) = &result {
            set_error(&mut attrs, error);
        }
        let delay = match result {
            Ok(more) => {
                set(&mut attrs, "mailbox.outcome", "ok");
                set(&mut attrs, "mailbox.more", more);
                self.state = WatchState::Running;
                self.consecutive_failures = 0;
                self.last_error = None;
                self.last_success = Some(host.now());
                if more { Duration::ZERO } else { secs(interval) }
            }
            Err(error) if blocks(&error) => {
                log::error!(watch = self.name.as_str(); "watch blocked: {error}");
                set(&mut attrs, "mailbox.outcome", "blocked");
                span.finish(attrs);
                self.state = WatchState::Blocked;
                self.last_error = Some(error);
                return;
            }
            Err(error) => {
                log::warn!(watch = self.name.as_str(); "poll failed: {error}");
                self.state = WatchState::Retrying;
                self.consecutive_failures += 1;
                set(&mut attrs, "mailbox.outcome", "retrying");
                set(
                    &mut attrs,
                    "mailbox.consecutive_failures",
                    self.consecutive_failures,
                );
                self.last_error = Some(error);
                // Capped at an hour, but never shorter than a healthy poll's interval.
                let backoff = Duration::from_secs(
                    (interval.max(1) as u64)
                        .saturating_mul(1 << self.consecutive_failures.min(6))
                        .min(3600)
                        .max(interval as u64),
                );
                let failures = self.consecutive_failures as u64;
                backoff + stagger(&self.name, failures, backoff / 4)
            }
        };
        if let Err(error) = self.reschedule(host, delay).await {
            log::error!(watch = self.name.as_str(); "watch blocked: {error}");
            // Replaces the poll's outcome: no tick is scheduled, so the watch waits for `resume()`.
            set(&mut attrs, "mailbox.outcome", "blocked");
            set_error(&mut attrs, &error);
        }
        span.finish(attrs);
    }

    /// Delivers a pending batch, then scans one page of the mailbox. Returns whether more
    /// messages are waiting.
    async fn poll_once(&mut self, host: &impl Host, batch_size: u32) -> Result<bool, MailboxError> {
        if self.pending.is_some() {
            self.deliver_pending(host).await?;
        }
        let config = host.config().map_err(MailboxError::InvalidConfig)?;
        let mut session = host.open(&config)?;
        let scanned = self.scan(host, &mut session, &config.folder, batch_size);
        let _ = session.logout();
        let more = scanned?;
        if self.pending.is_some() {
            self.deliver_pending(host).await?;
        }
        Ok(more)
    }

    fn scan<S: Read + Write>(
        &mut self,
        host: &impl Host,
        session: &mut imap::Session<S>,
        folder: &str,
        batch_size: u32,
    ) -> Result<bool, MailboxError> {
        let mut mailbox = session::examine(session, folder)?;
        let uid_validity = mailbox.uid_validity.ok_or_else(|| MailboxError::Protocol {
            detail: format!("the server did not report the UIDVALIDITY of {folder}"),
        })?;
        let uid_next = match mailbox.uid_next {
            Some(n) => n,
            None => {
                let next =
                    highest_uid(session)?
                        .checked_add(1)
                        .ok_or_else(|| MailboxError::Protocol {
                            detail: format!("{folder} has used up its UIDs"),
                        })?;
                // The search may have reported expunges; paging needs the count of an
                // `EXAMINE` that no other command followed.
                mailbox = session::examine(session, folder)?;
                if mailbox.uid_validity != Some(uid_validity) {
                    return Err(MailboxError::Protocol {
                        detail: format!("the UIDVALIDITY of {folder} changed during the poll"),
                    });
                }
                next
            }
        };

        let cursor = match self.cursor {
            Some(c) if c.uid_validity != uid_validity => {
                return Err(MailboxError::UidValidityChanged {
                    previous: c.uid_validity,
                    current: uid_validity,
                });
            }
            Some(c) => c,
            None => {
                let next_uid = match self.start_from {
                    Some(StartFrom::Since(since)) => {
                        self.backfill = Some(Backfill {
                            since,
                            high_uid: uid_next,
                        });
                        1
                    }
                    _ => uid_next,
                };
                let c = Cursor {
                    uid_validity,
                    next_uid,
                };
                self.cursor = Some(c);
                c
            }
        };

        // Page through the UIDs below `limit` with bounded search work per tick, however large
        // or sparse the backlog is.
        let (limit, since) = match self.backfill {
            Some(b) if cursor.next_uid < b.high_uid => (b.high_uid, search_since(b.since)),
            _ => {
                self.backfill = None;
                (uid_next, None)
            }
        };
        if cursor.next_uid >= limit {
            return Ok(false);
        }
        let mut index = session::Index(session);
        let paging::Page { uids, next_uid } = paging::page(
            &mut index,
            mailbox.exists,
            cursor.next_uid,
            limit - 1,
            since.as_deref(),
            batch_size,
        )?;
        let more = next_uid < limit || self.backfill.is_some();

        let mut messages = if uids.is_empty() {
            Vec::new()
        } else {
            fetch_metadata(session, &self.name, self.instance, uid_validity, &uids)?
        };
        if let Some(b) = self.backfill {
            // The page ends below `b.high_uid`, so only the date decides.
            messages.retain(|m| m.received_at >= b.since);
        }

        if messages.is_empty() {
            self.cursor = Some(Cursor {
                uid_validity,
                next_uid,
            });
        } else {
            let first = messages.first().map(|m| m.reference.uid).unwrap_or(0);
            let last = messages.last().map(|m| m.reference.uid).unwrap_or(0);
            self.pending = Some(PendingBatch {
                batch: MailBatch {
                    batch_id: BatchId(format!(
                        "{}:{}:{uid_validity}:{first}-{last}",
                        self.name, self.instance
                    )),
                    watch: WatchName(self.name.clone()),
                    source: host.self_id(),
                    messages,
                },
                next_uid,
            });
        }
        Ok(more)
    }

    /// Hands the pending batch to the receiver and advances the cursor once the receiver has
    /// durably accepted it.
    async fn deliver_pending(&mut self, host: &impl Host) -> Result<(), MailboxError> {
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        let span = host.start_span("mailbox_watch.deliver");
        let mut attrs = Attrs::new();
        set(&mut attrs, "mailbox.batch_id", &pending.batch.batch_id);
        set(&mut attrs, "mailbox.messages", pending.batch.messages.len());
        let delivered = async {
            let config = host.config().map_err(MailboxError::InvalidConfig)?;
            let receiver = receiver_id(&config).map_err(MailboxError::InvalidConfig)?;
            set(&mut attrs, "mailbox.receiver", receiver.uuid);
            host.deliver(&receiver, pending.batch.clone()).await
        }
        .await;
        if let Err(error) = &delivered {
            set_error(&mut attrs, error);
        }
        span.finish(attrs);
        delivered?;
        if let Some(cursor) = &mut self.cursor {
            cursor.next_uid = pending.next_uid;
        }
        self.pending = None;
        Ok(())
    }

    /// Schedules the next tick. On failure the watch is `Blocked` with the error: no tick is
    /// scheduled, so only `resume()` continues it.
    async fn reschedule(&mut self, host: &impl Host, delay: Duration) -> Result<(), MailboxError> {
        self.cancel_pending_tick(host).await;
        let at = host.now() + delay;
        match host.schedule_tick(self.generation, at).await {
            Ok(invocation) => {
                self.pending_tick = Some(invocation);
                self.next_due = Some(at);
                Ok(())
            }
            Err(detail) => {
                let error = MailboxError::ScheduleFailed { detail };
                self.state = WatchState::Blocked;
                self.last_error = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Invalidates every scheduled tick and withdraws the known one.
    async fn cancel_pending_tick(&mut self, host: &impl Host) {
        self.generation += 1;
        self.next_due = None;
        if let Some(invocation) = self.pending_tick.take() {
            host.cancel_tick(&invocation).await;
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    watch: Watch,
}

const SNAPSHOT_VERSION: u32 = 1;

/// The agent's snapshot: the whole watch with a format version.
pub(crate) fn save_snapshot(watch: &Watch) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&Snapshot {
        version: SNAPSHOT_VERSION,
        watch: watch.clone(),
    })
    .map_err(|e| e.to_string())
}

pub(crate) fn load_snapshot(bytes: &[u8]) -> Result<Watch, String> {
    let s: Snapshot = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if s.version != SNAPSHOT_VERSION {
        return Err(format!("unsupported snapshot version {}", s.version));
    }
    Ok(s.watch)
}

fn receiver_id(config: &WatchConfig) -> Result<AgentId, ConfigError> {
    let receiver = config
        .receiver
        .as_deref()
        .ok_or_else(|| ConfigError::MissingField("receiver".into()))?;
    Uuid::parse_str(receiver.trim())
        .map(AgentId::new)
        .map_err(|e| ConfigError::InvalidReceiver {
            detail: format!("not an agent ID: {e}"),
        })
}

fn secs(seconds: u32) -> Duration {
    Duration::from_secs(seconds.max(1) as u64)
}

/// A delay below `span` that is fixed for a watch name and `salt`, so watches started or retried
/// together spread out, and replay computes the same delay without recorded randomness.
fn stagger(name: &str, salt: u64, span: Duration) -> Duration {
    let span_ms = span.as_millis() as u64;
    if span_ms == 0 {
        return Duration::ZERO;
    }
    // FNV-1a, which is stable across Rust versions unlike the std hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes().chain(salt.to_le_bytes()) {
        hash = (hash ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    Duration::from_millis(hash % span_ms)
}

fn set(attrs: &mut Attrs, key: &'static str, value: impl std::fmt::Display) {
    attrs.push((key, value.to_string()));
}

/// Records `error` with its case in `mailbox.error.kind`, so a collector can group by it.
fn set_error(attrs: &mut Attrs, error: &MailboxError) {
    set(attrs, "mailbox.error.kind", error.kind());
    set(attrs, "mailbox.error", error);
}

/// Errors that need the operator: retrying cannot fix them, and `resume()` retries once fixed.
fn blocks(error: &MailboxError) -> bool {
    matches!(
        error,
        MailboxError::Tls { .. }
            | MailboxError::AuthenticationFailed { .. }
            | MailboxError::CredentialUnavailable { .. }
            | MailboxError::InvalidConfig(_)
            | MailboxError::UidValidityChanged { .. }
    )
}

fn schedule_failed(error: MailboxError) -> WatchError {
    match error {
        MailboxError::ScheduleFailed { detail } => WatchError::ScheduleFailed { detail },
        other => WatchError::ScheduleFailed {
            detail: other.to_string(),
        },
    }
}

/// The IMAP `SINCE` date for a backfill from `since`, one day early because `SINCE` compares
/// dates in the server's time zone; the exact `INTERNALDATE` filter follows. `None` when the
/// date is outside what IMAP can express, so the search runs without the prefilter.
fn search_since(since: jiff::Timestamp) -> Option<String> {
    let day = since
        .checked_sub(jiff::SignedDuration::from_hours(24))
        .ok()?;
    // 0001-01-01T00:00:00Z ..= 9999-12-31T23:59:59Z
    (-62_135_596_800..=253_402_300_799)
        .contains(&day.as_second())
        .then(|| day.strftime("%d-%b-%Y").to_string())
}

/// Why `reference` cannot be read through the watch `name`/`instance` at `cursor`, if it cannot.
fn reference_error(
    reference: &MailRef,
    name: &str,
    instance: u64,
    cursor: Option<Cursor>,
) -> Option<GetMessageError> {
    if reference.watch.0 != name || reference.instance != instance {
        return Some(GetMessageError::WrongWatch);
    }
    if cursor.map(|c| c.uid_validity) != Some(reference.uid_validity) {
        return Some(GetMessageError::StaleReference);
    }
    None
}

/// `TooLarge` when the reported or the fetched size exceeds `limit`. The fetch asks for at most
/// `limit + 1` bytes, so a server that under-reports the size is still caught.
fn size_error(reported: Option<u32>, fetched: usize, limit: u32) -> Option<GetMessageError> {
    let fetched = u32::try_from(fetched).unwrap_or(u32::MAX);
    let size = reported.unwrap_or(0).max(fetched);
    (size > limit).then_some(GetMessageError::TooLarge { size, limit })
}

fn highest_uid<S: Read + Write>(session: &mut imap::Session<S>) -> Result<u32, MailboxError> {
    Ok(session::uid_search(session, "UID *")?
        .into_iter()
        .max()
        .unwrap_or(0))
}

/// The attributes of one message, merged from every `FETCH` response that names its UID. A
/// server may split the attributes over several responses, or report a flag change of the same
/// message as a response of its own.
#[derive(Default)]
struct Merged<'a> {
    internal_date: Option<jiff::Timestamp>,
    size: Option<u32>,
    header: Option<&'a [u8]>,
    body: Option<&'a [u8]>,
}

/// The attributes of every UID in `fetches`. A response with message data but no UID cannot be
/// assigned to a message, so it is an error; one with only flags is a change notification.
fn merge_by_uid(
    fetches: &imap::types::Fetches,
) -> Result<std::collections::BTreeMap<u32, Merged<'_>>, MailboxError> {
    let mut merged = std::collections::BTreeMap::<u32, Merged>::new();
    for fetch in fetches.iter() {
        let data = (received_at(fetch), fetch.size, fetch.header(), fetch.body());
        let Some(uid) = fetch.uid else {
            if data.0.is_some() || data.1.is_some() || data.2.is_some() || data.3.is_some() {
                return Err(MailboxError::Protocol {
                    detail: format!("message data without a UID for message {}", fetch.message),
                });
            }
            continue;
        };
        let m = merged.entry(uid).or_default();
        m.internal_date = m.internal_date.or(data.0);
        m.size = m.size.or(data.1);
        m.header = m.header.or(data.2);
        m.body = m.body.or(data.3);
    }
    Ok(merged)
}

fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// The metadata of `uids` (ascending). A UID the server sends nothing for is checked with a
/// search: if the message is gone it is skipped, otherwise the poll fails without progress.
fn fetch_metadata<S: Read + Write>(
    session: &mut imap::Session<S>,
    watch: &str,
    instance: u64,
    uid_validity: u32,
    uids: &[u32],
) -> Result<Vec<MailMeta>, MailboxError> {
    let fetches = session
        .uid_fetch(
            uid_set(uids),
            format!("(UID INTERNALDATE RFC822.SIZE {})", envelope_fields()),
        )
        .map_err(|e| imap_error("fetch", e))?;
    let merged = merge_by_uid(&fetches)?;
    let missing: Vec<u32> = uids
        .iter()
        .copied()
        .filter(|uid| !merged.contains_key(uid))
        .collect();
    if !missing.is_empty() {
        let present = session::uid_search(session, &format!("UID {}", uid_set(&missing)))?;
        if let Some(uid) = present.iter().find(|uid| missing.contains(uid)) {
            return Err(MailboxError::Protocol {
                detail: format!("the server sent no data for message {uid}"),
            });
        }
    }
    let mut messages = Vec::new();
    for (uid, m) in merged {
        if uids.binary_search(&uid).is_err() {
            continue;
        }
        let received_at = m.internal_date.ok_or_else(|| MailboxError::Protocol {
            detail: format!("message {uid} has no INTERNALDATE"),
        })?;
        let header = m.header.ok_or_else(|| MailboxError::Protocol {
            detail: format!("the server sent no header fields for message {uid}"),
        })?;
        messages.push(MailMeta {
            reference: MailRef {
                watch: WatchName(watch.to_string()),
                instance,
                uid_validity,
                uid,
            },
            envelope: mailbox_watch_parse::envelope(header),
            received_at,
            size: m.size,
        });
    }
    Ok(messages)
}

fn fetch_message<S: Read + Write>(
    session: &mut imap::Session<S>,
    config: &WatchConfig,
    reference: &MailRef,
) -> Result<Fetched, GetMessageError> {
    let unavailable = |e: imap::Error| GetMessageError::Unavailable(imap_error("fetch", e));
    let mailbox =
        session::examine(session, &config.folder).map_err(GetMessageError::Unavailable)?;
    if mailbox.uid_validity != Some(reference.uid_validity) {
        return Err(GetMessageError::StaleReference);
    }
    let uid = reference.uid.to_string();
    let limit = config.max_message_bytes;
    let sizes = session
        .uid_fetch(&uid, "(UID RFC822.SIZE)")
        .map_err(unavailable)?;
    let sizes = merge_by_uid(&sizes).map_err(GetMessageError::Unavailable)?;
    let reported = sizes
        .get(&reference.uid)
        .ok_or(GetMessageError::NotFound)?
        .size;
    if let Some(error) = size_error(reported, 0, limit) {
        return Err(error);
    }
    let fetches = session
        .uid_fetch(
            &uid,
            format!(
                "(UID INTERNALDATE RFC822.SIZE {} BODY.PEEK[]<0.{}>)",
                envelope_fields(),
                limit.saturating_add(1)
            ),
        )
        .map_err(unavailable)?;
    let merged = merge_by_uid(&fetches).map_err(GetMessageError::Unavailable)?;
    let m = merged
        .get(&reference.uid)
        .ok_or(GetMessageError::NotFound)?;
    let incomplete = |what: &str| {
        GetMessageError::Unavailable(MailboxError::Protocol {
            detail: format!("the server sent no {what} for message {uid}"),
        })
    };
    let body = m.body.ok_or_else(|| incomplete("body"))?;
    if let Some(error) = size_error(m.size, body.len(), limit) {
        return Err(error);
    }
    let received_at = m.internal_date.ok_or_else(|| incomplete("INTERNALDATE"))?;
    let header = m.header.ok_or_else(|| incomplete("header fields"))?;
    Ok(Fetched {
        meta: MailMeta {
            reference: reference.clone(),
            envelope: mailbox_watch_parse::envelope(header),
            received_at,
            size: m.size,
        },
        raw: body.to_vec(),
    })
}

pub(crate) struct Fetched {
    pub meta: MailMeta,
    pub raw: Vec<u8>,
}

pub(crate) fn parse_content(
    config: &WatchConfig,
    raw: &[u8],
) -> Result<mailbox_watch_parse::Content, GetMessageError> {
    mailbox_watch_parse::content(raw, config.max_text_bytes as usize).ok_or_else(unparsable)
}

fn unparsable() -> GetMessageError {
    GetMessageError::Unparsable
}

fn received_at(fetch: &imap::types::Fetch) -> Option<jiff::Timestamp> {
    jiff::Timestamp::from_second(fetch.internal_date()?.timestamp()).ok()
}

/// The fetch item for the envelope's header fields, one byte longer than the envelope uses, so
/// that a cut is visible. It bounds what the server sends however long the header is.
fn envelope_fields() -> String {
    format!(
        "BODY.PEEK[HEADER.FIELDS ({})]<0.{}>",
        mailbox_watch_parse::ENVELOPE_FIELDS,
        mailbox_watch_parse::MAX_ENVELOPE_BYTES + 1
    )
}

#[cfg(test)]
mod recovery;

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> jiff::Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn backfill_search_date_is_one_day_early_and_omitted_out_of_range() {
        assert_eq!(
            search_since(ts("2026-12-13T05:00:00Z")).as_deref(),
            Some("12-Dec-2026")
        );
        assert_eq!(
            search_since(ts("0001-01-02T00:00:00Z")).as_deref(),
            Some("01-Jan-0001")
        );
        assert_eq!(search_since(ts("0001-01-01T12:00:00Z")), None);
        assert_eq!(search_since(jiff::Timestamp::MIN), None);
    }

    #[test]
    fn references_from_another_watch_or_epoch_are_rejected() {
        let reference = MailRef {
            watch: WatchName("inbox".into()),
            instance: 7,
            uid_validity: 100,
            uid: 1,
        };
        let cursor = Some(Cursor {
            uid_validity: 100,
            next_uid: 5,
        });
        assert_eq!(reference_error(&reference, "inbox", 7, cursor), None);
        assert_eq!(
            reference_error(&reference, "inbox", 8, cursor),
            Some(GetMessageError::WrongWatch)
        );
        assert_eq!(
            reference_error(&reference, "orders", 7, cursor),
            Some(GetMessageError::WrongWatch)
        );
        let renumbered = Some(Cursor {
            uid_validity: 101,
            next_uid: 5,
        });
        assert_eq!(
            reference_error(&reference, "inbox", 7, renumbered),
            Some(GetMessageError::StaleReference)
        );
    }

    #[test]
    fn size_cap_uses_the_larger_of_reported_and_fetched_size() {
        let too_large = |size| Some(GetMessageError::TooLarge { size, limit: 4096 });
        assert_eq!(size_error(Some(1), 4097, 4096), too_large(4097));
        assert_eq!(size_error(Some(5000), 0, 4096), too_large(5000));
        assert_eq!(size_error(None, 4096, 4096), None);
        assert_eq!(size_error(None, 0, 4096), None);
    }
}
