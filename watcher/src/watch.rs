use crate::engine::{self, Attrs, Watch, parse_content};
use crate::session::{self, Endpoint, TlsStream};
use golem_rust::agentic::reflection::{GolemReflectError, RemoteAgentError};
use golem_rust::agentic::{Config, Secret};
use golem_rust::bindings::golem::api::context::{self, Attribute, AttributeValue};
use golem_rust::{
    AgentId, ConfigSchema, Invocation, OwnedInvocationId, ScheduledTime, agent_definition,
    agent_implementation,
};
use mailbox_watch_types::*;
use std::time::Duration;

#[derive(ConfigSchema)]
pub struct WatchConfig {
    /// Set per watch at creation; deploy accepts a missing value.
    pub host: Option<String>,
    #[config_schema(default = "993")]
    pub port: u16,
    pub username: Option<String>,
    #[config_schema(secret)]
    pub password: Secret<String>,
    #[config_schema(default = r#""INBOX""#)]
    pub folder: String,
    /// Agent ID (UUID) of the agent that receives `on_mail_batch`.
    pub receiver: Option<String>,
    #[config_schema(default = "60")]
    pub poll_interval_seconds: u32,
    #[config_schema(default = "50")]
    pub batch_size: u32,
    #[config_schema(default = "30")]
    pub io_timeout_seconds: u32,
    #[config_schema(default = "10485760")]
    pub max_message_bytes: u32,
    /// The longest text or HTML body that the read methods return before truncating.
    #[config_schema(default = "1048576")]
    pub max_text_bytes: u32,
    /// PEM certificates to trust instead of the public web PKI roots.
    pub ca_pem: Option<String>,
    /// Trust the `ca_pem` certificates in addition to the public web PKI roots.
    #[config_schema(default = "false")]
    pub keep_public_roots: bool,
}

#[agent_definition(snapshotting = "every(10)")]
pub trait MailboxWatch {
    fn new(name: String, #[agent_config] config: Config<WatchConfig>) -> Self;

    /// Starts watching. Fails if the watch was already started.
    async fn start(&mut self, from: StartFrom) -> Result<WatchStatus, WatchError>;

    /// Stops polling after the current tick. The cursor is kept.
    async fn stop(&mut self) -> WatchStatus;

    /// Resumes polling from the saved cursor.
    async fn resume(&mut self) -> Result<WatchStatus, WatchError>;

    fn status(&self) -> WatchStatus;

    /// Fetches the original RFC 822 bytes of a message without marking it read.
    async fn get_message(&self, reference: MailRef) -> Result<Vec<u8>, GetMessageError>;

    /// The text body, or text converted from the HTML body when the message has no text body.
    async fn read_text(&self, reference: MailRef) -> Result<Option<MessageText>, GetMessageError>;

    /// The attachments of a message, without their content.
    async fn list_attachments(
        &self,
        reference: MailRef,
    ) -> Result<Vec<AttachmentInfo>, GetMessageError>;

    /// The metadata, text, HTML and attachment list of a message.
    async fn read_message(&self, reference: MailRef) -> Result<ParsedMessage, GetMessageError>;

    /// The decoded content of one attachment, by the `part` of its `AttachmentInfo`.
    async fn get_attachment(
        &self,
        reference: MailRef,
        part: PartId,
    ) -> Result<Attachment, GetMessageError>;

    /// Runs one poll. Scheduled by the watch itself; a tick of an earlier generation does nothing.
    async fn tick(&mut self, generation: u64);
}

/// The watch's link to Golem: its config, durable RPC, scheduling and tracing.
struct GolemHost {
    config: Config<WatchConfig>,
}

impl engine::Host for GolemHost {
    type Stream = TlsStream;
    type Span = GolemSpan;

    fn config(&self) -> Result<WatchConfig, ConfigError> {
        self.config.get().map_err(|_| ConfigError::Unavailable)
    }

    fn now(&self) -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    fn self_id(&self) -> AgentId {
        golem_rust::agentic::get_agent_id()
    }

    fn start_span(&self, name: &str) -> GolemSpan {
        GolemSpan(context::start_span(name))
    }

    fn open(&self, config: &WatchConfig) -> Result<imap::Session<TlsStream>, MailboxError> {
        let missing =
            |field: &str| MailboxError::InvalidConfig(ConfigError::MissingField(field.into()));
        let host = config.host.as_deref().ok_or_else(|| missing("host"))?;
        let username = config
            .username
            .as_deref()
            .ok_or_else(|| missing("username"))?;
        let password = config
            .password
            .get()
            .map_err(|e| MailboxError::CredentialUnavailable {
                detail: format!("{e:?}"),
            })?;
        session::open(
            &Endpoint {
                host,
                port: config.port,
                ca_pem: config.ca_pem.as_deref(),
                keep_public_roots: config.keep_public_roots,
                io_timeout: Duration::from_secs(config.io_timeout_seconds.max(1) as u64),
            },
            username,
            &password,
        )
    }

    async fn deliver(&self, receiver: &AgentId, batch: MailBatch) -> Result<(), MailboxError> {
        let client = MailReceiverClient::get_by_id(receiver).map_err(receiver_error)?;
        client
            .trigger_on_mail_batch(batch)
            .await
            .map(|_| ())
            .map_err(receiver_error)
    }

    async fn schedule_tick(&self, generation: u64, at: jiff::Timestamp) -> Result<String, String> {
        let mut client = MailboxWatchClient::bind_self().map_err(|e| e.to_string())?;
        let invocation = client
            .schedule_tick(
                generation,
                ScheduledTime {
                    seconds: at.as_second(),
                    nanoseconds: at.subsec_nanosecond() as u32,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(invocation.id().to_string())
    }

    async fn cancel_tick(&self, invocation: &str) {
        if let Ok(id) = invocation.parse::<OwnedInvocationId>() {
            let _ = Invocation::<()>::get(&id).cancel().await;
        }
    }
}

struct GolemSpan(context::Span);

impl engine::Span for GolemSpan {
    /// Sets all attributes in one call, because every call is a durable host call with its own
    /// oplog entries.
    fn finish(self, attrs: Attrs) {
        let attrs: Vec<Attribute> = attrs
            .into_iter()
            .map(|(key, value)| Attribute {
                key: key.to_string(),
                value: AttributeValue::String(value),
            })
            .collect();
        self.0.set_attributes(&attrs);
    }
}

struct MailboxWatchImpl {
    host: GolemHost,
    watch: Watch,
}

#[agent_implementation]
impl MailboxWatch for MailboxWatchImpl {
    fn new(name: String, #[agent_config] config: Config<WatchConfig>) -> Self {
        let instance = jiff::Timestamp::now().as_nanosecond() as u64;
        Self {
            host: GolemHost { config },
            watch: Watch::new(name, instance),
        }
    }

    async fn start(&mut self, from: StartFrom) -> Result<WatchStatus, WatchError> {
        self.watch.start(&self.host, from).await
    }

    async fn stop(&mut self) -> WatchStatus {
        self.watch.stop(&self.host).await
    }

    async fn resume(&mut self) -> Result<WatchStatus, WatchError> {
        self.watch.resume(&self.host).await
    }

    fn status(&self) -> WatchStatus {
        self.watch.status()
    }

    async fn get_message(&self, reference: MailRef) -> Result<Vec<u8>, GetMessageError> {
        self.watch
            .with_message(&self.host, reference, |_, fetched| Ok(fetched.raw))
    }

    async fn read_text(&self, reference: MailRef) -> Result<Option<MessageText>, GetMessageError> {
        self.watch
            .with_message(&self.host, reference, |config, fetched| {
                Ok(parse_content(config, &fetched.raw)?.text)
            })
    }

    async fn list_attachments(
        &self,
        reference: MailRef,
    ) -> Result<Vec<AttachmentInfo>, GetMessageError> {
        self.watch
            .with_message(&self.host, reference, |config, fetched| {
                Ok(parse_content(config, &fetched.raw)?.attachments)
            })
    }

    async fn read_message(&self, reference: MailRef) -> Result<ParsedMessage, GetMessageError> {
        self.watch
            .with_message(&self.host, reference, |config, fetched| {
                let content = parse_content(config, &fetched.raw)?;
                Ok(ParsedMessage {
                    meta: fetched.meta,
                    references: content.references,
                    text: content.text,
                    html: content.html,
                    html_truncated: content.html_truncated,
                    attachments: content.attachments,
                })
            })
    }

    async fn get_attachment(
        &self,
        reference: MailRef,
        part: PartId,
    ) -> Result<Attachment, GetMessageError> {
        self.watch
            .with_message(&self.host, reference, |_, fetched| {
                mailbox_watch_parse::attachment(&fetched.raw, &part.0)
                    .ok_or(GetMessageError::Unparsable)?
                    .ok_or(GetMessageError::NoSuchPart)
            })
    }

    async fn tick(&mut self, generation: u64) {
        self.watch.tick(&self.host, generation).await
    }

    async fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        engine::save_snapshot(&self.watch)
    }

    async fn load_snapshot(
        bytes: Vec<u8>,
        _context: golem_rust::agentic::SnapshotRestoreContext,
    ) -> Result<Self, String> {
        Ok(Self {
            host: GolemHost {
                config: Config::new(),
            },
            watch: engine::load_snapshot(&bytes)?,
        })
    }
}

fn receiver_error(error: GolemReflectError) -> MailboxError {
    let detail = error.to_string();
    match error {
        GolemReflectError::Denied(_) => MailboxError::ReceiverDenied { detail },
        GolemReflectError::AgentTypeNotFound(_)
        | GolemReflectError::MethodNotFound { .. }
        | GolemReflectError::RemoteNotFound(_)
        | GolemReflectError::RemoteAgent(RemoteAgentError::InvalidMethod(_)) => {
            MailboxError::ReceiverNotFound { detail }
        }
        GolemReflectError::InvalidInput(_)
        | GolemReflectError::InvalidType(_)
        | GolemReflectError::InvalidSchemaValue { .. }
        | GolemReflectError::SchemaRender(_)
        | GolemReflectError::SchemaEncode(_)
        | GolemReflectError::ProtocolError(_)
        | GolemReflectError::RemoteAgent(
            RemoteAgentError::InvalidInput(_) | RemoteAgentError::InvalidType(_),
        ) => MailboxError::ReceiverIncompatible { detail },
        GolemReflectError::InvalidAgentId(_) => {
            MailboxError::InvalidConfig(ConfigError::InvalidReceiver { detail })
        }
        _ => MailboxError::ReceiverFailed { detail },
    }
}
