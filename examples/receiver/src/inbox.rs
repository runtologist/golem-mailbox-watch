use golem_rust::{agent_definition, agent_implementation};
use mailbox_watch_types::*;

#[agent_definition]
pub trait MailInbox {
    fn new(name: String) -> Self;
    fn on_mail_batch(&mut self, batch: MailBatch);
    fn batch_ids(&self) -> Vec<BatchId>;
    fn received(&self) -> Vec<MailMeta>;
    /// Reads a received message through its source watcher.
    async fn open(&self, reference: MailRef) -> Result<ParsedMessage, String>;
    /// Fetches one attachment through its source watcher; returns its content type and size.
    async fn attachment(&self, reference: MailRef, part: PartId) -> Result<(String, u32), String>;
}

struct MailInboxImpl {
    batches: Vec<MailBatch>,
    duplicates: u32,
}

#[agent_implementation]
impl MailInbox for MailInboxImpl {
    fn new(_name: String) -> Self {
        Self {
            batches: Vec::new(),
            duplicates: 0,
        }
    }

    fn on_mail_batch(&mut self, batch: MailBatch) {
        if self.batches.iter().any(|b| b.batch_id == batch.batch_id) {
            self.duplicates += 1;
            return;
        }
        self.batches.push(batch);
    }

    fn batch_ids(&self) -> Vec<BatchId> {
        self.batches.iter().map(|b| b.batch_id.clone()).collect()
    }

    fn received(&self) -> Vec<MailMeta> {
        self.batches
            .iter()
            .flat_map(|b| b.messages.clone())
            .collect()
    }

    async fn open(&self, reference: MailRef) -> Result<ParsedMessage, String> {
        let source = self.source(&reference)?;
        source
            .read_message(reference)
            .await
            .map_err(|e| e.to_string())?
            .value
            .map_err(|e| format!("{e:?}"))
    }

    async fn attachment(&self, reference: MailRef, part: PartId) -> Result<(String, u32), String> {
        let source = self.source(&reference)?;
        let attachment = source
            .get_attachment(reference, part)
            .await
            .map_err(|e| e.to_string())?
            .value
            .map_err(|e| format!("{e:?}"))?;
        Ok((
            attachment.info.content_type,
            attachment.content.len() as u32,
        ))
    }
}

impl MailInboxImpl {
    /// The watcher that delivered the message with this reference.
    fn source(&self, reference: &MailRef) -> Result<MailSourceClient, String> {
        let batch = self
            .batches
            .iter()
            .find(|b| b.messages.iter().any(|m| &m.reference == reference))
            .ok_or("unknown reference")?;
        MailSourceClient::get_by_id(&batch.source).map_err(|e| e.to_string())
    }
}
