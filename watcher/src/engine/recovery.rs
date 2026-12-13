//! Drives the watch through its public methods with a fake Golem host and a scripted IMAP server.

use super::*;
use golem_rust::agentic::Secret;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

/// The fake host completes every future at once.
fn block_on<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the fake host never suspends"),
    }
}

struct Msg {
    uid: u32,
    /// The day of November 2026 the server received the message.
    day: u32,
    raw: Vec<u8>,
    /// What the server reports as RFC822.SIZE, when it differs from the raw size.
    reported_size: Option<u32>,
}

fn msg(uid: u32, day: u32) -> Msg {
    Msg {
        uid,
        day,
        raw: format!("From: Bob <bob@example.com>\r\nSubject: m{uid}\r\n\r\nbody {uid}\r\n")
            .into_bytes(),
        reported_size: None,
    }
}

/// Deviations of the scripted server from a plain answer, each for testing one response the
/// watch must handle.
#[derive(Default)]
struct Quirks {
    /// Leave UIDNEXT out of EXAMINE, so the watch searches for the highest UID.
    hide_uid_next: bool,
    hide_uid_validity: bool,
    /// Add an untagged `NO` warning to EXAMINE, which RFC 3501 allows.
    examine_warning: bool,
    /// Complete the next `UID SEARCH` without a `SEARCH` response.
    silent_search: bool,
    /// Expunge the first message and report it during the next `UID SEARCH`.
    expunge_during_search: bool,
    /// Change UIDVALIDITY during the next `UID SEARCH`.
    renumber_during_search: bool,
    /// Expunge the last message and report it during the next ordinary FETCH, which RFC 3501
    /// forbids.
    expunge_during_fetch: bool,
    /// Expunge the first requested message before answering the next metadata `UID FETCH`.
    expunge_before_metadata: bool,
    /// Leave the UID out of `UID FETCH` responses.
    uidless_fetch: bool,
    /// Send no `UID FETCH` data for this UID, although the message exists.
    omit_from_fetch: Option<u32>,
    /// Leave INTERNALDATE out of `UID FETCH` responses.
    drop_internal_date: bool,
    /// Leave the header fields out of `UID FETCH` responses.
    drop_header: bool,
    /// Answer EXAMINE with a tagged `NO`.
    reject_examine: bool,
    /// Add a flags-only `FETCH` response for this unrequested UID to every `UID FETCH`.
    unrequested_flags: Option<u32>,
    /// Send each message's flags in a response of its own before its data.
    flags_first: bool,
    /// Answer LOGIN with `NO` and this text.
    reject_login: Option<&'static str>,
}

struct Server {
    uid_validity: u32,
    uid_next: u32,
    messages: Vec<Msg>,
    quirks: Quirks,
    commands: Vec<String>,
}

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];

impl Server {
    fn new(messages: Vec<Msg>) -> Rc<RefCell<Server>> {
        let uid_next = messages
            .iter()
            .map(|m| m.uid.saturating_add(1))
            .max()
            .unwrap_or(1);
        Rc::new(RefCell::new(Server {
            uid_validity: 7,
            uid_next,
            messages,
            quirks: Quirks::default(),
            commands: Vec::new(),
        }))
    }

    fn add(&mut self, m: Msg) {
        self.uid_next = m.uid + 1;
        self.messages.push(m);
    }

    fn respond(&mut self, line: &str) -> Vec<u8> {
        self.commands.push(line.to_string());
        let (tag, command) = line.split_once(' ').unwrap();
        let upper = command.to_ascii_uppercase();
        let ok = format!("{tag} OK done\r\n");
        let mut out = String::new();
        if upper.starts_with("LOGIN") {
            if let Some(text) = self.quirks.reject_login {
                return format!("{tag} NO {text}\r\n").into_bytes();
            }
        } else if upper.starts_with("EXAMINE") {
            if self.quirks.reject_examine {
                return format!("{tag} NO no such folder\r\n").into_bytes();
            }
            out = format!("* {} EXISTS\r\n", self.messages.len());
            if !self.quirks.hide_uid_validity {
                out.push_str(&format!("* OK [UIDVALIDITY {}] ok\r\n", self.uid_validity));
            }
            if !self.quirks.hide_uid_next {
                out.push_str(&format!("* OK [UIDNEXT {}] ok\r\n", self.uid_next));
            }
            if self.quirks.examine_warning {
                out.push_str("* NO [ALERT] mailbox almost full\r\n");
            }
        } else if upper.starts_with("LOGOUT") {
            out = "* BYE bye\r\n".into();
        } else if let Some(query) = upper.strip_prefix("UID SEARCH ") {
            out = self.search(query);
        } else if let Some(rest) = command.strip_prefix("FETCH ") {
            out = self.fetch_positions(rest);
        } else if let Some(rest) = command.strip_prefix("UID FETCH ") {
            if let Some(uid) = self.quirks.unrequested_flags {
                out = format!("* 9 FETCH (UID {uid} FLAGS (\\Seen))\r\n");
            }
            return [out.into_bytes(), self.fetch(rest), ok.into_bytes()].concat();
        } else {
            panic!("unexpected command {line}");
        }
        out.push_str(&ok);
        out.into_bytes()
    }

    /// Answers `UID <set> [SINCE dd-Mon-yyyy]`. Every message was received at 10:00 UTC on its
    /// day of November 2026, so the date comparison is exact.
    fn search(&mut self, query: &str) -> String {
        let mut out = String::new();
        if std::mem::take(&mut self.quirks.expunge_during_search) {
            out.push_str("* 1 EXPUNGE\r\n");
            self.messages.remove(0);
        }
        if std::mem::take(&mut self.quirks.renumber_during_search) {
            self.uid_validity += 1;
        }
        let mut words = query.split(' ');
        assert_eq!(words.next(), Some("UID"), "{query}");
        let set = words.next().unwrap();
        let since = match (words.next(), words.next()) {
            (Some("SINCE"), Some(date)) => Some(day_of_november(date)),
            (None, None) => None,
            other => panic!("unexpected search criteria {other:?}"),
        };
        if std::mem::take(&mut self.quirks.silent_search) {
            return out;
        }
        let highest = self.messages.iter().map(|m| m.uid).max();
        let found: Vec<String> = self
            .messages
            .iter()
            .filter(|m| in_set(set, m.uid, highest.unwrap_or(0)))
            .filter(|m| since.is_none_or(|day| m.day >= day))
            .map(|m| m.uid.to_string())
            .collect();
        out + &format!("* SEARCH {}\r\n", found.join(" "))
    }

    /// Answers an ordinary `FETCH <positions> (UID)`.
    fn fetch_positions(&mut self, rest: &str) -> String {
        let (set, items) = rest.split_once(' ').unwrap();
        assert_eq!(items, "(UID)");
        let mut out = String::new();
        if std::mem::take(&mut self.quirks.expunge_during_fetch) {
            out.push_str(&format!("* {} EXPUNGE\r\n", self.messages.len()));
            self.messages.pop();
        }
        for position in set.split(',') {
            let position: usize = position.parse().unwrap();
            if let Some(m) = self.messages.get(position - 1) {
                out.push_str(&format!("* {position} FETCH (UID {})\r\n", m.uid));
            }
        }
        out
    }

    /// Answers `UID FETCH <uids> (...)` with exactly the requested items.
    fn fetch(&mut self, rest: &str) -> Vec<u8> {
        let (set, items) = rest.split_once(' ').unwrap();
        if items.contains("HEADER.FIELDS")
            && std::mem::take(&mut self.quirks.expunge_before_metadata)
        {
            let first: u32 = set.split(',').next().unwrap().parse().unwrap();
            self.messages.retain(|m| m.uid != first);
        }
        let highest = self.messages.iter().map(|m| m.uid).max().unwrap_or(0);
        let mut out = Vec::new();
        for (i, m) in self.messages.iter().enumerate() {
            if !in_set(set, m.uid, highest) || self.quirks.omit_from_fetch == Some(m.uid) {
                continue;
            }
            let uid = if self.quirks.uidless_fetch {
                String::new()
            } else {
                format!("UID {} ", m.uid)
            };
            if self.quirks.flags_first {
                out.extend_from_slice(
                    format!("* {} FETCH ({uid}FLAGS (\\Seen))\r\n", i + 1).as_bytes(),
                );
            }
            let mut line = format!("* {} FETCH ({uid}", i + 1).into_bytes();
            let mut fields = Vec::new();
            if items.contains("INTERNALDATE") && !self.quirks.drop_internal_date {
                fields.push(
                    format!("INTERNALDATE \"{:02}-Nov-2026 10:00:00 +0000\"", m.day).into_bytes(),
                );
            }
            if items.contains("RFC822.SIZE") {
                let size = m.reported_size.unwrap_or(m.raw.len() as u32);
                fields.push(format!("RFC822.SIZE {size}").into_bytes());
            }
            if let Some((_, after)) = items
                .split_once("BODY.PEEK[HEADER.FIELDS (")
                .filter(|_| !self.quirks.drop_header)
            {
                let (names, rest) = after.split_once(')').unwrap();
                let limit: usize = rest
                    .split_once("]<0.")
                    .and_then(|(_, n)| n.split_once('>'))
                    .map(|(n, _)| n.parse().unwrap())
                    .expect("the header fetch must be partial");
                let header = header_fields(&m.raw, names);
                let header = &header[..header.len().min(limit)];
                let mut field =
                    format!("BODY[HEADER.FIELDS ({names})]<0> {{{}}}\r\n", header.len())
                        .into_bytes();
                field.extend_from_slice(header);
                fields.push(field);
            }
            if let Some((_, n)) = items.split_once("BODY.PEEK[]<0.") {
                let limit: usize = n.trim_end_matches(['>', ')']).parse().unwrap();
                let body = &m.raw[..m.raw.len().min(limit)];
                let mut field = format!("BODY[]<0> {{{}}}\r\n", body.len()).into_bytes();
                field.extend_from_slice(body);
                fields.push(field);
            }
            line.extend(fields.join(&b' '));
            line.extend_from_slice(b")\r\n");
            out.extend(line);
        }
        out
    }
}

/// Whether `uid` is in the UID set `set`, such as `3,5:7` or `*`.
fn in_set(set: &str, uid: u32, highest: u32) -> bool {
    let value = |v: &str| {
        if v == "*" {
            highest
        } else {
            v.parse().unwrap()
        }
    };
    set.split(',').any(|part| match part.split_once(':') {
        Some((a, b)) => {
            let (a, b) = (value(a), value(b));
            assert!(a <= b, "reversed range {part}");
            (a..=b).contains(&uid)
        }
        None => value(part) == uid,
    })
}

/// The day of a `dd-Nov-2026` search date, as a day of November 2026: 0 for earlier months.
fn day_of_november(date: &str) -> u32 {
    let mut parts = date.split('-');
    let (day, month, year) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    let month = MONTHS.iter().position(|m| *m == month).unwrap() + 1;
    match (year, month) {
        ("2026", 11) => day.parse().unwrap(),
        ("2026", m) if m < 11 => 0,
        _ => panic!("unexpected date {date}"),
    }
}

/// The header fields of `raw` named in the space-separated list `names`, with their folded
/// continuation lines, and the blank line that ends them.
fn header_fields(raw: &[u8], names: &str) -> Vec<u8> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(raw.len(), |i| i + 2);
    let names: Vec<String> = names.split(' ').map(str::to_ascii_uppercase).collect();
    let mut out = Vec::new();
    let mut keep = false;
    for line in raw[..end].split_inclusive(|b| *b == b'\n') {
        if !matches!(line.first(), Some(b' ' | b'\t')) {
            let name = line.split(|b| *b == b':').next().unwrap_or_default();
            keep = names.contains(&String::from_utf8_lossy(name).trim().to_ascii_uppercase());
        }
        if keep {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// One connection to the scripted server.
struct FakeStream {
    server: Rc<RefCell<Server>>,
    written: Vec<u8>,
    out: VecDeque<u8>,
}

impl Read for FakeStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.out.len());
        for (slot, byte) in buf.iter_mut().zip(self.out.drain(..n)) {
            *slot = byte;
        }
        Ok(n)
    }
}

impl Write for FakeStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.written.extend_from_slice(buf);
        while let Some(end) = self.written.windows(2).position(|w| w == b"\r\n") {
            let line: Vec<u8> = self.written.drain(..end + 2).collect();
            let line = String::from_utf8(line).unwrap();
            let response = self.server.borrow_mut().respond(line.trim_end());
            self.out.extend(response);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

type Spans = Rc<RefCell<Vec<(String, Attrs)>>>;

struct FakeSpan {
    name: String,
    spans: Spans,
}

impl Span for FakeSpan {
    fn finish(self, attrs: Attrs) {
        self.spans.borrow_mut().push((self.name, attrs));
    }
}

const RECEIVER: &str = "6f1c1d2e-0000-4000-8000-000000000001";

struct FakeHost {
    server: Rc<RefCell<Server>>,
    max_message_bytes: u32,
    opens: Cell<u32>,
    /// How many of the next deliveries fail.
    failing_deliveries: Cell<u32>,
    delivered: RefCell<Vec<MailBatch>>,
    failing_schedules: Cell<bool>,
    /// The generation and due time of every scheduled tick.
    scheduled: RefCell<Vec<(u64, jiff::Timestamp)>>,
    batch_size: Cell<u32>,
    poll_interval_seconds: Cell<u32>,
    missing_host: Cell<bool>,
    missing_username: Cell<bool>,
    receiver: RefCell<Option<String>>,
    cancelled: RefCell<Vec<String>>,
    spans: Spans,
}

impl FakeHost {
    fn new(server: Rc<RefCell<Server>>) -> Self {
        FakeHost {
            server,
            max_message_bytes: 1000,
            opens: Cell::new(0),
            failing_deliveries: Cell::new(0),
            delivered: RefCell::new(Vec::new()),
            failing_schedules: Cell::new(false),
            scheduled: RefCell::new(Vec::new()),
            batch_size: Cell::new(2),
            poll_interval_seconds: Cell::new(60),
            missing_host: Cell::new(false),
            missing_username: Cell::new(false),
            receiver: RefCell::new(Some(RECEIVER.into())),
            cancelled: RefCell::new(Vec::new()),
            spans: Spans::default(),
        }
    }

    fn delivered_uids(&self) -> Vec<Vec<u32>> {
        self.delivered
            .borrow()
            .iter()
            .map(|b| b.messages.iter().map(|m| m.reference.uid).collect())
            .collect()
    }

    fn last_outcome(&self) -> Option<String> {
        let spans = self.spans.borrow();
        let (_, attrs) = spans
            .iter()
            .rev()
            .find(|(n, _)| n == "mailbox_watch.tick")?;
        attrs
            .iter()
            .rev()
            .find(|(k, _)| *k == "mailbox.outcome")
            .map(|(_, v)| v.clone())
    }
}

impl Host for FakeHost {
    type Stream = FakeStream;
    type Span = FakeSpan;

    fn config(&self) -> Result<WatchConfig, ConfigError> {
        Ok(WatchConfig {
            host: (!self.missing_host.get()).then(|| "imap.test".into()),
            port: 993,
            username: (!self.missing_username.get()).then(|| "alice".into()),
            password: Secret::new(vec!["password".into()]),
            folder: "INBOX".into(),
            receiver: self.receiver.borrow().clone(),
            poll_interval_seconds: self.poll_interval_seconds.get(),
            batch_size: self.batch_size.get(),
            io_timeout_seconds: 30,
            max_message_bytes: self.max_message_bytes,
            max_text_bytes: 1000,
            ca_pem: None,
            keep_public_roots: false,
        })
    }

    fn now(&self) -> jiff::Timestamp {
        "2026-12-13T12:00:00Z".parse().unwrap()
    }

    fn self_id(&self) -> AgentId {
        AgentId::new(Uuid::nil())
    }

    fn start_span(&self, name: &str) -> FakeSpan {
        FakeSpan {
            name: name.into(),
            spans: self.spans.clone(),
        }
    }

    fn open(&self, _: &WatchConfig) -> Result<imap::Session<Self::Stream>, MailboxError> {
        self.opens.set(self.opens.get() + 1);
        let stream = FakeStream {
            server: self.server.clone(),
            written: Vec::new(),
            out: b"* OK ready\r\n".iter().copied().collect(),
        };
        let mut client = imap::Client::new(stream);
        client.read_greeting().unwrap();
        client
            .login("alice", "password")
            .map_err(|(e, _)| session::login_error(e))
    }

    async fn deliver(&self, receiver: &AgentId, batch: MailBatch) -> Result<(), MailboxError> {
        assert_eq!(receiver.uuid.to_string(), RECEIVER);
        if self.failing_deliveries.get() > 0 {
            self.failing_deliveries
                .set(self.failing_deliveries.get() - 1);
            return Err(MailboxError::ReceiverFailed {
                detail: "down".into(),
            });
        }
        self.delivered.borrow_mut().push(batch);
        Ok(())
    }

    async fn schedule_tick(&self, generation: u64, at: jiff::Timestamp) -> Result<String, String> {
        if self.failing_schedules.get() {
            return Err("scheduler unavailable".into());
        }
        self.scheduled.borrow_mut().push((generation, at));
        Ok(format!("tick-{generation}"))
    }

    async fn cancel_tick(&self, invocation: &str) {
        self.cancelled.borrow_mut().push(invocation.into());
    }
}

fn since_nov_10() -> StartFrom {
    StartFrom::Since("2026-11-10T00:00:00Z".parse().unwrap())
}

fn started(host: &FakeHost, from: StartFrom) -> Watch {
    let mut watch = Watch::new("inbox".into(), 42);
    block_on(watch.start(host, from)).unwrap();
    watch
}

/// Runs the tick that the watch scheduled last, as Golem would.
fn tick(watch: &mut Watch, host: &FakeHost) {
    let (generation, _) = *host.scheduled.borrow().last().expect("a scheduled tick");
    block_on(watch.tick(host, generation));
}

/// The delay of the tick scheduled last.
fn last_delay(host: &FakeHost) -> jiff::SignedDuration {
    let (_, at) = *host.scheduled.borrow().last().unwrap();
    at.duration_since(host.now())
}

fn reference(watch: &Watch, uid: u32) -> MailRef {
    MailRef {
        watch: WatchName("inbox".into()),
        instance: 42,
        uid_validity: watch.status().uid_validity.unwrap(),
        uid,
    }
}

#[test]
fn backfill_and_live_mail_arrive_once_in_order() {
    // Received before the backfill start: 1, 3, 4 and the live 11. UIDs 5 to 8 are gone.
    let server = Server::new(vec![
        msg(1, 1),
        msg(2, 12),
        msg(3, 2),
        msg(4, 3),
        msg(9, 20),
        msg(10, 21),
    ]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    for _ in 0..5 {
        tick(&mut watch, &host);
    }
    server.borrow_mut().add(msg(11, 1));
    server.borrow_mut().add(msg(12, 25));
    for _ in 0..3 {
        tick(&mut watch, &host);
    }
    assert_eq!(host.delivered_uids(), [vec![2], vec![9, 10], vec![11, 12]]);
    // The server-side SINCE prefilter keeps the old messages out of the metadata fetches.
    for command in server
        .borrow()
        .commands
        .iter()
        .filter(|c| c.contains("HEADER.FIELDS"))
    {
        let uids = command.split(' ').nth(3).unwrap();
        assert!(
            uids.split(',').all(|u| !["1", "3", "4"].contains(&u)),
            "{command}"
        );
    }
    let status = watch.status();
    assert_eq!((status.next_uid, status.pending_batch), (Some(13), None));
    assert_eq!(status.state, WatchState::Running);
}

#[test]
fn huge_uid_gaps_are_paged_by_position_without_commands_that_allow_expunges() {
    let server = Server::new(vec![
        msg(10, 12),
        msg(11, 12),
        msg(1_000_000, 12),
        msg(2_000_000, 12),
        msg(3_000_000, 12),
    ]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, StartFrom::Now);
    tick(&mut watch, &host);
    assert_eq!(watch.status().next_uid, Some(3_000_001));
    // Rewind the cursor as if 12 were the next UID to read.
    watch.cursor = Some(Cursor {
        uid_validity: 7,
        next_uid: 12,
    });
    server.borrow_mut().commands.clear();
    tick(&mut watch, &host);
    tick(&mut watch, &host);
    assert_eq!(
        host.delivered_uids(),
        [vec![1_000_000, 2_000_000], vec![3_000_000]]
    );
    let commands = server.borrow().commands.clone();
    let searches = commands.iter().filter(|c| c.contains("UID SEARCH")).count();
    assert_eq!(searches, 2, "{commands:#?}");
    // Between each EXAMINE and the first search, only ordinary FETCH commands.
    for (i, command) in commands.iter().enumerate() {
        if command.contains("EXAMINE") {
            let next_search = commands[i..]
                .iter()
                .position(|c| c.contains("UID SEARCH"))
                .map_or(commands.len(), |n| i + n);
            for c in &commands[i + 1..next_search] {
                assert!(c.split_once(' ').unwrap().1.starts_with("FETCH "), "{c}");
            }
        }
    }
}

#[test]
fn an_expunge_reported_while_reading_positions_leaves_the_cursor() {
    let server = Server::new(vec![msg(1, 12), msg(2, 12), msg(3, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    server.borrow_mut().quirks.expunge_during_fetch = true;
    tick(&mut watch, &host);
    let status = watch.status();
    assert_eq!(status.state, WatchState::Retrying);
    assert!(
        matches!(&status.last_error, Some(MailboxError::Protocol { detail }) if detail.contains("expunged")),
        "{:?}",
        status.last_error
    );
    assert_eq!((status.next_uid, status.pending_batch), (Some(1), None));
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![1, 2]]);
}

#[test]
fn a_failed_delivery_keeps_the_cursor_and_redelivers_the_same_batch() {
    let server = Server::new(vec![msg(1, 12), msg(2, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    host.failing_deliveries.set(1);
    tick(&mut watch, &host);
    let status = watch.status();
    assert_eq!(status.state, WatchState::Retrying);
    assert_eq!(status.consecutive_failures, 1);
    assert!(matches!(
        status.last_error,
        Some(MailboxError::ReceiverFailed { .. })
    ));
    assert_eq!(status.next_uid, Some(1));
    let pending = status.pending_batch.expect("the batch is kept");
    assert_eq!(host.last_outcome().as_deref(), Some("retrying"));

    // A larger batch size must not rebuild the pending batch under another ID.
    host.batch_size.set(3);
    server.borrow_mut().add(msg(3, 13));
    tick(&mut watch, &host);
    assert_eq!(watch.status().consecutive_failures, 0);
    tick(&mut watch, &host);
    let delivered = host.delivered.borrow();
    assert_eq!(delivered[0].batch_id, pending);
    assert_eq!(host.delivered_uids(), [vec![1, 2], vec![3]]);
    assert_eq!(watch.status().state, WatchState::Running);
    assert_eq!(watch.status().next_uid, Some(4));
}

#[test]
fn a_pending_batch_is_delivered_before_the_next_scan_can_rebuild_it() {
    let server = Server::new(vec![msg(1, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, StartFrom::Now);
    tick(&mut watch, &host);
    server.borrow_mut().add(msg(2, 13));
    server.borrow_mut().add(msg(3, 13));
    host.failing_deliveries.set(1);
    tick(&mut watch, &host);
    let pending = watch.status().pending_batch.expect("the batch is kept");
    // With a larger batch, a scan before delivery would replace [2, 3] with [2, 3, 4].
    host.batch_size.set(3);
    server.borrow_mut().add(msg(4, 13));
    tick(&mut watch, &host);
    tick(&mut watch, &host);
    assert_eq!(host.delivered.borrow()[0].batch_id, pending);
    assert_eq!(host.delivered_uids(), [vec![2, 3], vec![4]]);
}

#[test]
fn ticks_of_an_earlier_generation_or_a_stopped_watch_do_nothing() {
    let host = FakeHost::new(Server::new(vec![msg(1, 12)]));
    let mut watch = started(&host, StartFrom::Now);
    let first = watch.generation;
    block_on(watch.stop(&host));
    assert_eq!(*host.cancelled.borrow(), [format!("tick-{first}")]);
    block_on(watch.tick(&host, first));
    tick(&mut watch, &host);
    assert_eq!(host.opens.get(), 0);

    block_on(watch.resume(&host)).unwrap();
    block_on(watch.tick(&host, first));
    assert_eq!(host.opens.get(), 0);
    tick(&mut watch, &host);
    assert_eq!(host.opens.get(), 1);
}

#[test]
fn a_failed_reschedule_blocks_the_watch_until_resume() {
    let host = FakeHost::new(Server::new(vec![msg(1, 12)]));
    let mut watch = started(&host, StartFrom::Now);
    host.failing_schedules.set(true);
    tick(&mut watch, &host);
    let status = watch.status();
    assert_eq!(status.state, WatchState::Blocked);
    assert_eq!(status.next_due, None);
    assert!(matches!(
        status.last_error,
        Some(MailboxError::ScheduleFailed { .. })
    ));
    assert_eq!(host.last_outcome().as_deref(), Some("blocked"));

    assert!(matches!(
        block_on(watch.resume(&host)),
        Err(WatchError::ScheduleFailed { .. })
    ));
    host.failing_schedules.set(false);
    let status = block_on(watch.resume(&host)).unwrap();
    assert_eq!(status.state, WatchState::Running);
    assert!(status.next_due.is_some());
    tick(&mut watch, &host);
    assert_eq!(watch.status().last_error, None);
}

#[test]
fn rejected_credentials_block_until_fixed_and_resumed() {
    let server = Server::new(vec![msg(1, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    server.borrow_mut().quirks.reject_login = Some("[AUTHENTICATIONFAILED] bad");
    tick(&mut watch, &host);
    assert_eq!(watch.status().state, WatchState::Blocked);
    tick(&mut watch, &host);
    assert_eq!(host.opens.get(), 1, "a blocked watch does not poll");

    server.borrow_mut().quirks.reject_login = None;
    block_on(watch.resume(&host)).unwrap();
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![1]]);
}

#[test]
fn a_renumbered_folder_blocks_and_resume_refuses() {
    let server = Server::new(vec![msg(1, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, StartFrom::Now);
    tick(&mut watch, &host);
    server.borrow_mut().uid_validity = 8;
    tick(&mut watch, &host);
    let error = MailboxError::UidValidityChanged {
        previous: 7,
        current: 8,
    };
    assert_eq!(watch.status().state, WatchState::Blocked);
    assert_eq!(
        block_on(watch.resume(&host)),
        Err(WatchError::Blocked(error))
    );
}

#[test]
fn reads_reject_references_of_another_watch_or_server_epoch() {
    let server = Server::new(vec![msg(1, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    let raw = |r| watch.with_message(&host, r, |_, f| Ok(f.raw));

    let opens = host.opens.get();
    let mut other = reference(&watch, 1);
    other.instance = 41;
    assert_eq!(raw(other), Err(GetMessageError::WrongWatch));
    assert_eq!(
        host.opens.get(),
        opens,
        "no connection for a foreign reference"
    );

    assert_eq!(raw(reference(&watch, 1)), Ok(msg(1, 12).raw));
    assert_eq!(raw(reference(&watch, 5)), Err(GetMessageError::NotFound));
    server.borrow_mut().uid_validity = 8;
    assert_eq!(
        raw(reference(&watch, 1)),
        Err(GetMessageError::StaleReference)
    );
}

#[test]
fn reads_never_request_more_than_the_limit_plus_one_byte() {
    let mut big = msg(2, 12);
    big.raw = vec![b'x'; 300];
    big.reported_size = Some(50);
    let server = Server::new(vec![msg(1, 12), big]);
    let mut host = FakeHost::new(server.clone());
    host.max_message_bytes = 100;
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);

    let read = watch.with_message(&host, reference(&watch, 2), |_, f| Ok(f.raw));
    assert_eq!(
        read,
        Err(GetMessageError::TooLarge {
            size: 101,
            limit: 100
        })
    );
    // A message the server reports as too large is not fetched at all.
    server.borrow_mut().messages[1].reported_size = Some(5000);
    let read = watch.with_message(&host, reference(&watch, 2), |_, f| Ok(f.raw));
    assert_eq!(
        read,
        Err(GetMessageError::TooLarge {
            size: 5000,
            limit: 100
        })
    );
    let commands = &server.borrow().commands;
    let body_fetches: Vec<_> = commands
        .iter()
        .filter(|c| c.contains("BODY.PEEK[]"))
        .collect();
    assert_eq!(body_fetches.len(), 1);
    assert!(body_fetches[0].contains("BODY.PEEK[]<0.101>"));
}

#[test]
fn a_restored_snapshot_delivers_its_pending_batch() {
    let server = Server::new(vec![msg(1, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    host.failing_deliveries.set(1);
    tick(&mut watch, &host);
    let pending = watch.status().pending_batch.unwrap();

    let mut restored = load_snapshot(&save_snapshot(&watch).unwrap()).unwrap();
    assert_eq!(restored, watch);
    let mut future: serde_json::Value =
        serde_json::from_slice(&save_snapshot(&watch).unwrap()).unwrap();
    future["version"] = 2.into();
    assert!(load_snapshot(&serde_json::to_vec(&future).unwrap()).is_err());
    tick(&mut restored, &host);
    assert_eq!(host.delivered.borrow()[0].batch_id, pending);
    assert_eq!(restored.status().next_uid, Some(2));
}

#[test]
fn an_expunge_before_positions_are_read_does_not_stop_the_poll() {
    // Without UIDNEXT the watch searches for the highest UID, and the server reports an
    // expunge in that search's response. The watch examines the folder again and pages with
    // the new count.
    let server = Server::new(vec![msg(1, 12), msg(2, 12), msg(3, 12), msg(4, 12)]);
    server.borrow_mut().quirks.hide_uid_next = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    server.borrow_mut().quirks.expunge_during_search = true;
    tick(&mut watch, &host);
    tick(&mut watch, &host);
    assert_eq!(watch.status().last_error, None);
    assert_eq!(host.delivered_uids(), [vec![2, 3], vec![4]]);
}

#[test]
fn envelopes_are_read_from_a_bounded_header_slice() {
    let mut long = msg(2, 12);
    let recipients: Vec<String> = (0..10_000).map(|i| format!("r{i}@example.com")).collect();
    long.raw = format!(
        "From: Bob <bob@example.com>\r\nTo: {}\r\nSubject: long\r\n\r\nbody\r\n",
        recipients.join(", ")
    )
    .into_bytes();
    let server = Server::new(vec![msg(1, 12), long]);
    let mut host = FakeHost::new(server.clone());
    host.max_message_bytes = 1_000_000;
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);

    let delivered = host.delivered.borrow();
    let [short, long] = &delivered[0].messages[..] else {
        panic!("one batch of two")
    };
    assert_eq!(short.envelope.subject.as_deref(), Some("m1"));
    assert_eq!(
        short.envelope.from[0].address.as_deref(),
        Some("bob@example.com")
    );
    assert!(!short.envelope.truncated);
    // The cut `To` field is dropped whole; `From` before it survives.
    assert!(long.envelope.truncated);
    assert!(long.envelope.to.is_empty());
    assert_eq!(
        long.envelope.from[0].address.as_deref(),
        Some("bob@example.com")
    );
    for command in server
        .borrow()
        .commands
        .iter()
        .filter(|c| c.contains("UID FETCH"))
    {
        assert!(command.contains("HEADER.FIELDS (DATE SUBJECT FROM SENDER REPLY-TO TO CC MESSAGE-ID IN-REPLY-TO)]<0.65537>"), "{command}");
        assert!(!command.contains("ENVELOPE"), "{command}");
    }

    // A read returns the same metadata as the batch.
    let read = watch.with_message(&host, reference(&watch, 2), |_, f| Ok(f.meta));
    assert_eq!(read.as_ref(), Ok(long));
}

#[test]
fn an_untagged_no_warning_in_examine_does_not_stop_polls_or_reads() {
    let server = Server::new(vec![msg(1, 12)]);
    server.borrow_mut().quirks.examine_warning = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![1]]);
    let read = watch.with_message(&host, reference(&watch, 1), |_, f| Ok(f.raw));
    assert_eq!(read, Ok(msg(1, 12).raw));
}

#[test]
fn a_search_without_a_search_response_is_an_error_not_an_empty_result() {
    let server = Server::new(vec![msg(1, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    server.borrow_mut().quirks.silent_search = true;
    tick(&mut watch, &host);
    let status = watch.status();
    assert_eq!(status.state, WatchState::Retrying);
    assert!(matches!(
        status.last_error,
        Some(MailboxError::Protocol { .. })
    ));
    assert_eq!(status.next_uid, Some(1));
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![1]]);
}

#[test]
fn fetch_data_without_a_uid_is_an_error_not_a_skipped_message() {
    let server = Server::new(vec![msg(1, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    server.borrow_mut().quirks.uidless_fetch = true;
    tick(&mut watch, &host);
    let status = watch.status();
    assert_eq!(status.state, WatchState::Retrying);
    let Some(MailboxError::Protocol { detail }) = status.last_error else {
        panic!("{status:?}");
    };
    assert!(detail.contains("without a UID"), "{detail}");
    assert_eq!((status.next_uid, status.pending_batch), (Some(1), None));
    assert!(host.delivered_uids().is_empty());
}

#[test]
fn a_fetch_without_internaldate_or_header_fields_fails_the_poll() {
    for quirk in [
        |q: &mut Quirks| q.drop_internal_date = true,
        |q: &mut Quirks| q.drop_header = true,
    ] {
        let server = Server::new(vec![msg(1, 12)]);
        let host = FakeHost::new(server.clone());
        let mut watch = started(&host, since_nov_10());
        quirk(&mut server.borrow_mut().quirks);
        tick(&mut watch, &host);
        let status = watch.status();
        assert!(
            matches!(status.last_error, Some(MailboxError::Protocol { .. })),
            "{status:?}"
        );
        assert_eq!((status.next_uid, status.pending_batch), (Some(1), None));
    }
}

#[test]
fn a_folder_the_server_refuses_retries_as_folder_unavailable() {
    let server = Server::new(vec![msg(1, 12)]);
    server.borrow_mut().quirks.reject_examine = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    let status = watch.status();
    assert_eq!(status.state, WatchState::Retrying);
    assert!(matches!(
        status.last_error,
        Some(MailboxError::FolderUnavailable { .. })
    ));
}

#[test]
fn a_message_the_fetch_leaves_out_fails_the_poll_while_it_exists() {
    let server = Server::new(vec![msg(1, 12), msg(2, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    server.borrow_mut().quirks.omit_from_fetch = Some(1);
    tick(&mut watch, &host);
    let status = watch.status();
    assert_eq!(status.state, WatchState::Retrying);
    assert!(matches!(
        status.last_error,
        Some(MailboxError::Protocol { .. })
    ));
    assert_eq!((status.next_uid, status.pending_batch), (Some(1), None));
    assert!(host.delivered_uids().is_empty());
}

#[test]
fn flag_updates_for_messages_that_were_not_requested_are_ignored() {
    let server = Server::new(vec![msg(1, 12), msg(2, 13)]);
    server.borrow_mut().quirks.unrequested_flags = Some(99);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![1, 2]]);
    assert_eq!(watch.status().state, WatchState::Running);
}

#[test]
fn reads_without_internaldate_or_header_fields_are_unavailable() {
    for quirk in [
        |q: &mut Quirks| q.drop_internal_date = true,
        |q: &mut Quirks| q.drop_header = true,
    ] {
        let server = Server::new(vec![msg(1, 12)]);
        let host = FakeHost::new(server.clone());
        let mut watch = started(&host, since_nov_10());
        tick(&mut watch, &host);
        quirk(&mut server.borrow_mut().quirks);
        let read = watch.with_message(&host, reference(&watch, 1), |_, f| Ok(f.raw));
        assert!(
            matches!(
                read,
                Err(GetMessageError::Unavailable(MailboxError::Protocol { .. }))
            ),
            "{read:?}"
        );
    }
}

#[test]
fn start_refuses_a_watch_without_host_or_username() {
    for field in ["host", "username"] {
        let host = FakeHost::new(Server::new(vec![]));
        host.missing_host.set(field == "host");
        host.missing_username.set(field == "username");
        let mut watch = Watch::new("inbox".into(), 42);
        assert_eq!(
            block_on(watch.start(&host, StartFrom::Now)),
            Err(WatchError::InvalidConfig(ConfigError::MissingField(
                field.into()
            )))
        );
        assert_eq!(watch.status().state, WatchState::Created);
    }
}

#[test]
fn flag_updates_in_their_own_responses_are_merged_by_uid() {
    let server = Server::new(vec![msg(1, 12), msg(2, 13)]);
    server.borrow_mut().quirks.flags_first = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![1, 2]]);
    let read = watch.with_message(&host, reference(&watch, 2), |_, f| Ok((f.meta, f.raw)));
    let (meta, raw) = read.unwrap();
    assert_eq!(raw, msg(2, 13).raw);
    assert_eq!(meta, host.delivered.borrow()[0].messages[1]);
}

#[test]
fn a_message_expunged_before_its_metadata_is_skipped_after_a_check() {
    let server = Server::new(vec![msg(1, 12), msg(2, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    server.borrow_mut().quirks.expunge_before_metadata = true;
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![2]]);
    assert_eq!(watch.status().next_uid, Some(3));
    let commands = server.borrow().commands.clone();
    assert!(
        commands.iter().any(|c| c.ends_with("UID SEARCH UID 1")),
        "{commands:#?}"
    );
}

#[test]
fn without_uidnext_the_highest_uid_must_leave_room_for_the_next() {
    let server = Server::new(vec![msg(1, 12), msg(u32::MAX - 1, 12)]);
    server.borrow_mut().quirks.hide_uid_next = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, StartFrom::Now);
    tick(&mut watch, &host);
    assert_eq!(watch.status().next_uid, Some(u32::MAX));
    assert_eq!(watch.status().last_error, None);

    let server = Server::new(vec![msg(1, 12), msg(u32::MAX, 12)]);
    server.borrow_mut().quirks.hide_uid_next = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, StartFrom::Now);
    tick(&mut watch, &host);
    assert!(matches!(
        watch.status().last_error,
        Some(MailboxError::Protocol { .. })
    ));
}

#[test]
fn a_folder_without_uidvalidity_or_renumbered_mid_poll_is_not_paged() {
    let server = Server::new(vec![msg(1, 12)]);
    server.borrow_mut().quirks.hide_uid_validity = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    assert!(matches!(
        watch.status().last_error,
        Some(MailboxError::Protocol { .. })
    ));
    assert_eq!(watch.status().uid_validity, None);

    let server = Server::new(vec![msg(1, 12)]);
    server.borrow_mut().quirks.hide_uid_next = true;
    server.borrow_mut().quirks.renumber_during_search = true;
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    assert!(matches!(
        watch.status().last_error,
        Some(MailboxError::Protocol { .. })
    ));
    assert!(host.delivered_uids().is_empty());
}

#[test]
fn polls_follow_immediately_while_mail_waits_and_back_off_on_failure() {
    let server = Server::new((1..=5).map(|uid| msg(uid, 12)).collect());
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    assert_eq!(
        last_delay(&host),
        jiff::SignedDuration::ZERO,
        "more mail waits"
    );
    tick(&mut watch, &host);
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![1, 2], vec![3, 4], vec![5]]);
    // The next scan ends the backfill and finds nothing more.
    tick(&mut watch, &host);
    assert_eq!(
        last_delay(&host),
        jiff::SignedDuration::from_secs(60),
        "caught up"
    );

    server.borrow_mut().add(msg(6, 13));
    host.failing_deliveries.set(10);
    // The cap: 60 s × 2^6 would be 3840 s, so later failures wait an hour plus jitter.
    for failures in 1..=8u32 {
        tick(&mut watch, &host);
        let base = Duration::from_secs(60 * (1u64 << failures.min(6)).min(60));
        let expected = base + stagger("inbox", failures as u64, base / 4);
        assert_eq!(
            last_delay(&host).as_secs() as u64,
            expected.as_secs(),
            "after {failures} failures"
        );
    }

    // A failed poll never retries sooner than a healthy watch polls.
    host.poll_interval_seconds.set(7200);
    tick(&mut watch, &host);
    assert!(
        last_delay(&host).as_secs() >= 7200,
        "{:?}",
        last_delay(&host)
    );
}

#[test]
fn start_and_resume_refuse_or_ignore_what_they_cannot_change() {
    let host = FakeHost::new(Server::new(vec![]));
    *host.receiver.borrow_mut() = Some("not-a-uuid".into());
    let mut watch = Watch::new("inbox".into(), 42);
    assert!(matches!(
        block_on(watch.start(&host, StartFrom::Now)),
        Err(WatchError::InvalidConfig(
            ConfigError::InvalidReceiver { .. }
        ))
    ));
    *host.receiver.borrow_mut() = Some(RECEIVER.into());
    block_on(watch.start(&host, StartFrom::Now)).unwrap();
    assert_eq!(
        block_on(watch.start(&host, StartFrom::Now)),
        Err(WatchError::AlreadyStarted)
    );
    // A running watch with a scheduled tick keeps it.
    let scheduled = host.scheduled.borrow().len();
    block_on(watch.resume(&host)).unwrap();
    assert_eq!(host.scheduled.borrow().len(), scheduled);
}

#[test]
fn a_batch_never_exceeds_the_cap_whatever_batch_size_says() {
    let server = Server::new((1..=150).map(|uid| msg(uid, 12)).collect());
    let host = FakeHost::new(server.clone());
    host.batch_size.set(1000);
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    tick(&mut watch, &host);
    let sizes: Vec<usize> = host.delivered_uids().iter().map(Vec::len).collect();
    assert_eq!(sizes, [MAX_BATCH_SIZE as usize, 50]);
}

#[test]
fn a_backfill_ends_at_its_start_watermark_and_counts_later_mail_whatever_its_date() {
    let server = Server::new(vec![msg(1, 12), msg(2, 1), msg(3, 12)]);
    let host = FakeHost::new(server.clone());
    host.batch_size.set(1);
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    // Mail with an old receipt date arrives after the backfill started.
    server.borrow_mut().add(msg(4, 1));
    for _ in 0..4 {
        tick(&mut watch, &host);
    }
    assert_eq!(host.delivered_uids(), [vec![1], vec![3], vec![4]]);

    // A page that would span the watermark ends at it, so the old-dated UID 4 is not filtered
    // by the backfill date.
    let server = Server::new(vec![msg(1, 12), msg(2, 12), msg(3, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(&host, since_nov_10());
    tick(&mut watch, &host);
    server.borrow_mut().add(msg(4, 1));
    for _ in 0..3 {
        tick(&mut watch, &host);
    }
    assert_eq!(host.delivered_uids(), [vec![1, 2], vec![3], vec![4]]);
}

#[test]
fn the_backfill_includes_mail_received_exactly_at_its_start() {
    let server = Server::new(vec![msg(1, 11), msg(2, 12)]);
    let host = FakeHost::new(server.clone());
    let mut watch = started(
        &host,
        StartFrom::Since("2026-11-12T10:00:00Z".parse().unwrap()),
    );
    tick(&mut watch, &host);
    assert_eq!(host.delivered_uids(), [vec![2]]);
}

#[test]
fn login_failures_retry_only_for_a_leading_unavailable_code() {
    for (text, state) in [
        ("[UNAVAILABLE] try later", WatchState::Retrying),
        (
            "Login failed [UNAVAILABLE] mentioned in prose",
            WatchState::Blocked,
        ),
    ] {
        let server = Server::new(vec![]);
        server.borrow_mut().quirks.reject_login = Some(text);
        let host = FakeHost::new(server);
        let mut watch = started(&host, StartFrom::Now);
        tick(&mut watch, &host);
        assert_eq!(watch.status().state, state, "{text}");
    }
}

#[test]
fn only_errors_that_need_the_operator_block() {
    let detail = String::new;
    for (error, blocking) in [
        (MailboxError::Tls { detail: detail() }, true),
        (
            MailboxError::AuthenticationFailed { detail: detail() },
            true,
        ),
        (
            MailboxError::CredentialUnavailable { detail: detail() },
            true,
        ),
        (MailboxError::InvalidConfig(ConfigError::Unavailable), true),
        (
            MailboxError::UidValidityChanged {
                previous: 1,
                current: 2,
            },
            true,
        ),
        (MailboxError::Connection { detail: detail() }, false),
        (MailboxError::ServerUnavailable { detail: detail() }, false),
        (MailboxError::Protocol { detail: detail() }, false),
        (MailboxError::ReceiverDenied { detail: detail() }, false),
        (MailboxError::ReceiverFailed { detail: detail() }, false),
    ] {
        assert_eq!(blocks(&error), blocking, "{error:?}");
    }
}
