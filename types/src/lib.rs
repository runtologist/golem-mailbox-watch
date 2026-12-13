use golem_rust::{AgentId, Schema, agent_client};
use serde::{Deserialize, Serialize};

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
        #[schema(transparent)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(
    /// The key of a watch, such as `support-inbox`.
    WatchName
);
string_id!(
    /// Identifies a batch across delivery attempts:
    /// `<watch>:<instance>:<uid_validity>:<first>-<last>`.
    BatchId
);
string_id!(
    /// The IMAP section number of a message part, such as `2` or `1.2`.
    PartId
);

/// Identifies one message of one watch. Valid only against the watch named in `watch` and the
/// mailbox UID epoch `uid_validity`.
#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MailRef {
    pub watch: WatchName,
    /// Set when the watch is created. A watch deleted and created again under the same name has
    /// another `instance`, so it rejects the references of its predecessor.
    pub instance: u64,
    pub uid_validity: u32,
    pub uid: u32,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MailAddress {
    pub name: Option<String>,
    pub address: Option<String>,
}

/// The envelope of a message, from its header fields in the same form as IMAP `ENVELOPE`.
/// Every field may be absent in a malformed message.
#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Envelope {
    pub from: Vec<MailAddress>,
    /// The single mailbox that sent the message, filled from `from` when the message has no
    /// `Sender` header.
    pub sender: Option<MailAddress>,
    /// Filled from `from` when the message has no `Reply-To` header.
    pub reply_to: Vec<MailAddress>,
    pub to: Vec<MailAddress>,
    pub cc: Vec<MailAddress>,
    pub subject: Option<String>,
    /// The `Date` header as sent.
    pub date: Option<String>,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    /// Some header data is missing: the fields were longer than the watch reads (64 KiB per
    /// message), so the fields that did not fit are missing, or an address list had more than
    /// 100 addresses, so only its first 100 are kept.
    pub truncated: bool,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MailMeta {
    pub reference: MailRef,
    pub envelope: Envelope,
    /// The server's receipt time (IMAP INTERNALDATE).
    pub received_at: jiff::Timestamp,
    /// The message size the server reports (IMAP RFC822.SIZE).
    pub size: Option<u32>,
}

/// One attachment of a message, without its content.
#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AttachmentInfo {
    pub part: PartId,
    pub filename: Option<String>,
    /// The MIME type, such as `application/pdf`.
    pub content_type: String,
    /// The size of the part in its transfer encoding.
    pub encoded_size: u32,
    pub content_id: Option<String>,
    pub inline: bool,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MessageText {
    pub text: String,
    /// The text was cut at the watch's text limit.
    pub truncated: bool,
    /// The message has no plain-text body; `text` was converted from its HTML body.
    pub from_html: bool,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ParsedMessage {
    pub meta: MailMeta,
    /// The message IDs of the `References` header.
    pub references: Vec<String>,
    pub text: Option<MessageText>,
    /// The HTML body as sent. Not sanitized.
    pub html: Option<String>,
    pub html_truncated: bool,
    pub attachments: Vec<AttachmentInfo>,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Attachment {
    pub info: AttachmentInfo,
    /// The decoded content.
    pub content: Vec<u8>,
}

/// A nonempty list of new messages. `batch_id` is stable across delivery attempts of the same
/// batch, so a receiver can deduplicate. `source` is the watcher to send `get_message` to.
#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MailBatch {
    pub batch_id: BatchId,
    pub watch: WatchName,
    pub source: AgentId,
    pub messages: Vec<MailMeta>,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum StartFrom {
    /// Only messages that arrive after the first successful mailbox check.
    Now,
    /// Existing messages received at or after this instant, then all new messages.
    Since(jiff::Timestamp),
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum WatchState {
    Created,
    Running,
    Retrying,
    Stopped,
    Blocked,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WatchStatus {
    pub state: WatchState,
    pub last_success: Option<jiff::Timestamp>,
    pub next_due: Option<jiff::Timestamp>,
    pub consecutive_failures: u32,
    pub last_error: Option<MailboxError>,
    pub uid_validity: Option<u32>,
    pub next_uid: Option<u32>,
    pub pending_batch: Option<BatchId>,
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum WatchError {
    AlreadyStarted,
    NotStarted,
    /// The watch is blocked by this error. `resume()` fails with it only when it is
    /// `UidValidityChanged`; after any other blocking error is fixed, `resume()` continues.
    Blocked(MailboxError),
    InvalidConfig(ConfigError),
    ScheduleFailed {
        detail: String,
    },
}

/// Why a watch could not poll, deliver a batch or fetch a message. `detail` is the message of
/// the server or library that failed.
#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum MailboxError {
    /// The DNS lookup, the connect or a read or write failed, timed out or lost the connection.
    Connection { detail: String },
    /// The TLS handshake failed, for example because the server certificate was rejected.
    /// Blocks the watch.
    Tls { detail: String },
    /// The server rejected the username or password. Blocks the watch.
    AuthenticationFailed { detail: String },
    /// The watch cannot read its `password` secret. Blocks the watch.
    CredentialUnavailable { detail: String },
    /// The watch configuration is missing or invalid. Blocks the watch.
    InvalidConfig(ConfigError),
    /// The server refused `LOGIN` with a temporary response code: `UNAVAILABLE`, `INUSE`, `LIMIT`
    /// or `SERVERBUG` (RFC 5530).
    ServerUnavailable { detail: String },
    /// The server refused to open the folder.
    FolderUnavailable { folder: String, detail: String },
    /// The server sent a response the watch cannot use.
    Protocol { detail: String },
    /// The UID epoch of the folder changed, so the cursor and every earlier reference are no
    /// longer valid. Blocks the watch until it is replaced by a new one.
    UidValidityChanged { previous: u32, current: u32 },
    /// The watch's permissions do not allow it to invoke the receiver.
    ReceiverDenied { detail: String },
    /// The receiver agent, its type or its `on_mail_batch` method does not exist.
    ReceiverNotFound { detail: String },
    /// The receiver's `on_mail_batch` does not accept the batch, for example because its
    /// parameter has another schema.
    ReceiverIncompatible { detail: String },
    /// The receiver failed to accept the batch.
    ReceiverFailed { detail: String },
    /// The watch could not schedule its next poll.
    ScheduleFailed { detail: String },
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ConfigError {
    /// The configuration could not be read.
    Unavailable,
    /// A field that each watch must set at creation is missing, such as `host`.
    MissingField(String),
    InvalidHost {
        detail: String,
    },
    InvalidReceiver {
        detail: String,
    },
    InvalidCaPem {
        detail: String,
    },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("the configuration could not be read"),
            Self::MissingField(field) => {
                write!(f, "`{field}` must be set when the watch is created")
            }
            Self::InvalidHost { detail } => write!(f, "invalid host: {detail}"),
            Self::InvalidReceiver { detail } => write!(f, "invalid receiver: {detail}"),
            Self::InvalidCaPem { detail } => write!(f, "invalid caPem: {detail}"),
        }
    }
}

impl MailboxError {
    /// A short stable name of the case, such as `tls`, for logs and span attributes.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Connection { .. } => "connection",
            Self::Tls { .. } => "tls",
            Self::AuthenticationFailed { .. } => "authentication_failed",
            Self::CredentialUnavailable { .. } => "credential_unavailable",
            Self::InvalidConfig(_) => "invalid_config",
            Self::ServerUnavailable { .. } => "server_unavailable",
            Self::FolderUnavailable { .. } => "folder_unavailable",
            Self::Protocol { .. } => "protocol",
            Self::UidValidityChanged { .. } => "uid_validity_changed",
            Self::ReceiverDenied { .. } => "receiver_denied",
            Self::ReceiverNotFound { .. } => "receiver_not_found",
            Self::ReceiverIncompatible { .. } => "receiver_incompatible",
            Self::ReceiverFailed { .. } => "receiver_failed",
            Self::ScheduleFailed { .. } => "schedule_failed",
        }
    }
}

impl std::fmt::Display for MailboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(error) => write!(f, "invalid_config: {error}"),
            Self::FolderUnavailable { folder, detail } => {
                write!(f, "folder_unavailable: {folder}: {detail}")
            }
            Self::UidValidityChanged { previous, current } => write!(
                f,
                "uid_validity_changed: from {previous} to {current}; create a new watch"
            ),
            Self::Connection { detail }
            | Self::Tls { detail }
            | Self::AuthenticationFailed { detail }
            | Self::CredentialUnavailable { detail }
            | Self::ServerUnavailable { detail }
            | Self::Protocol { detail }
            | Self::ReceiverDenied { detail }
            | Self::ReceiverNotFound { detail }
            | Self::ReceiverIncompatible { detail }
            | Self::ReceiverFailed { detail }
            | Self::ScheduleFailed { detail } => write!(f, "{}: {detail}", self.kind()),
        }
    }
}

#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum GetMessageError {
    /// The reference belongs to a different watch.
    WrongWatch,
    /// The mailbox UID epoch changed; the reference no longer identifies a message.
    StaleReference,
    /// No message with this UID exists (it was deleted or expunged).
    NotFound,
    TooLarge {
        size: u32,
        limit: u32,
    },
    /// The message has no attachment with this part ID.
    NoSuchPart,
    /// The message could not be parsed.
    Unparsable,
    Unavailable(MailboxError),
}

/// The method a receiver agent implements. Any durable agent type with this method can receive
/// batches; the watcher binds to it by agent ID.
#[agent_client]
pub trait MailReceiver {
    fn on_mail_batch(&self, batch: MailBatch);
}

/// The watcher methods a receiver calls, bound by the `source` agent ID of a batch.
#[agent_client]
pub trait MailSource {
    fn get_message(&self, reference: MailRef) -> Result<Vec<u8>, GetMessageError>;
    fn read_text(&self, reference: MailRef) -> Result<Option<MessageText>, GetMessageError>;
    fn list_attachments(&self, reference: MailRef) -> Result<Vec<AttachmentInfo>, GetMessageError>;
    fn read_message(&self, reference: MailRef) -> Result<ParsedMessage, GetMessageError>;
    fn get_attachment(
        &self,
        reference: MailRef,
        part: PartId,
    ) -> Result<Attachment, GetMessageError>;
}
