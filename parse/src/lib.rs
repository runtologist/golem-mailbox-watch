//! Parses RFC 822 messages into the watcher's content types. Part IDs are IMAP section numbers,
//! so an attachment listed here can later be fetched by its section from the server.

use mail_parser::{AddressList, HeaderName, Message, MessageParser, MessagePart, PartKind};
use mailbox_watch_types::{Attachment, AttachmentInfo, Envelope, MailAddress, MessageText, PartId};

/// The content of a message, without the IMAP metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct Content {
    pub references: Vec<String>,
    pub text: Option<MessageText>,
    pub html: Option<String>,
    pub html_truncated: bool,
    pub attachments: Vec<AttachmentInfo>,
}

/// The header fields the envelope comes from, as an IMAP `HEADER.FIELDS` list.
pub const ENVELOPE_FIELDS: &str = "DATE SUBJECT FROM SENDER REPLY-TO TO CC MESSAGE-ID IN-REPLY-TO";

/// The most bytes of the [`ENVELOPE_FIELDS`] of one message that the envelope is built from.
/// The watch fetches one byte more, so it can tell that the fields were cut.
pub const MAX_ENVELOPE_BYTES: u32 = 65536;

/// The deepest nesting of multiparts and attached messages that is parsed. A part below it is
/// kept as one opaque part, so the part tree and its numbering stay small.
pub const MAX_DEPTH: usize = 32;

/// The most MIME parts of a message that the parsing reads accept. A message with more is
/// unparsable: the parser keeps everything after its last part in that part, which would turn
/// the rest of the message into one wrong attachment.
pub const MAX_PARTS: usize = 10_000;

/// The most addresses kept in each address list of an envelope. Without a limit, 64 KiB of
/// header fields could parse into more than 16,000 addresses.
pub const MAX_ADDRESSES: usize = 100;

/// The most characters kept of each display name. With [`MAX_ADDRESSES`], it bounds an address
/// list by size, not only by count.
pub const MAX_NAME_CHARS: usize = 256;

/// The parser. It stores a message in flat lists whatever its nesting, so no step recurses over
/// the depth of a message.
fn parser() -> MessageParser {
    // One part more than accepted, so a message that reaches the limit is told from one that
    // has exactly `MAX_PARTS` parts.
    MessageParser::new()
        .max_depth(MAX_DEPTH)
        .max_parts(MAX_PARTS + 1)
}

/// Parses `raw`; `None` when it is not a message or has more than [`MAX_PARTS`] parts.
fn parse(raw: &[u8]) -> Option<Message<'_>> {
    parser()
        .parse(raw)
        .filter(|message| message.parts().len() <= MAX_PARTS)
}

/// The envelope of a message from the bytes of its [`ENVELOPE_FIELDS`], fetched with
/// `BODY.PEEK[HEADER.FIELDS (...)]<0.n>`. Fields beyond [`MAX_ENVELOPE_BYTES`] are dropped, and a
/// field cut at the limit is dropped whole; `truncated` reports either. Like IMAP `ENVELOPE`, an
/// absent `Sender` or `Reply-To` is filled from `From`, and group syntax contributes only its
/// members. Each address list keeps its first [`MAX_ADDRESSES`] addresses; `truncated` also
/// reports a longer list.
pub fn envelope(header: &[u8]) -> Envelope {
    let limit = MAX_ENVELOPE_BYTES as usize;
    let truncated = header.len() > limit;
    let header = if truncated {
        // Keep the fields that end before the limit: cut after the last line break that is not
        // followed by a folded continuation.
        let head = &header[..=limit];
        let end = (0..limit)
            .rev()
            .find(|&i| head[i] == b'\n' && !matches!(head[i + 1], b' ' | b'\t'))
            .map_or(0, |i| i + 1);
        &header[..end]
    } else {
        header
    };
    let mut header = header.to_vec();
    header.extend_from_slice(b"\r\n");
    let Some(message) = parser().parse_headers(&header) else {
        return Envelope {
            truncated,
            ..Envelope::default()
        };
    };
    let headers = message.headers();
    let mut cut = false;
    let mut addresses = |list| {
        let mut list = addresses(list, &mut cut);
        if list.len() > MAX_ADDRESSES {
            list.truncate(MAX_ADDRESSES);
            cut = true;
        }
        list
    };
    let from = addresses(headers.from());
    let sender = addresses(headers.sender());
    let reply_to = addresses(headers.reply_to());
    let to = addresses(headers.to());
    let cc = addresses(headers.cc());
    let raw = |name: HeaderName| {
        headers
            .get(name)
            .map(|h| {
                String::from_utf8_lossy(h.raw_value())
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|v| !v.is_empty())
    };
    let or_from = |list: Vec<MailAddress>| if list.is_empty() { from.clone() } else { list };
    Envelope {
        sender: or_from(sender).into_iter().next(),
        reply_to: or_from(reply_to),
        to,
        cc,
        subject: headers
            .subject()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        date: raw(HeaderName::Date),
        message_id: raw(HeaderName::MessageId),
        in_reply_to: raw(HeaderName::InReplyTo),
        from,
        truncated: truncated || cut,
    }
}

/// The mailboxes of an address header with an address; groups contribute their members.
/// Display names are cut to [`MAX_NAME_CHARS`]; `cut` reports it.
fn addresses(list: Option<AddressList>, cut: &mut bool) -> Vec<MailAddress> {
    list.iter()
        .flat_map(|l| l.mailboxes())
        .filter_map(|m| {
            m.address().map(|address| MailAddress {
                name: m
                    .name()
                    .map(|name| match name.char_indices().nth(MAX_NAME_CHARS) {
                        Some((end, _)) => {
                            *cut = true;
                            name[..end].to_string()
                        }
                        None => name.to_string(),
                    }),
                address: Some(address.to_string()),
            })
        })
        .collect()
}

/// Parses `raw`; text and HTML longer than `max_text_bytes` are cut at a character boundary.
/// Returns `None` when the bytes are not a message or have more than [`MAX_PARTS`] parts.
pub fn content(raw: &[u8], max_text_bytes: usize) -> Option<Content> {
    let message = parse(raw)?;
    let sections = sections(&message);

    let text_parts = message.text_body().len();
    let text = (text_parts > 0).then(|| {
        let from_html = message
            .text_body()
            .all(|part| matches!(part.kind(), PartKind::Html));
        let joined = (0..text_parts)
            .filter_map(|i| message.body_text(i))
            .collect::<Vec<_>>()
            .join("\n");
        let (text, truncated) = truncate(joined, max_text_bytes);
        MessageText {
            text,
            truncated,
            from_html,
        }
    });

    let html_parts: Vec<String> = message
        .html_body()
        .filter(|part| matches!(part.kind(), PartKind::Html))
        .filter_map(|part| part.text().map(|t| t.into_owned()))
        .collect();
    let (html, html_truncated) = if html_parts.is_empty() {
        (None, false)
    } else {
        let (html, truncated) = truncate(html_parts.join("\n"), max_text_bytes);
        (Some(html), truncated)
    };

    let attachments = message
        .attachments()
        .filter_map(|part| info(&part, section(&sections, &part)?))
        .collect();

    Some(Content {
        references: message
            .references()
            .map(|ids| ids.iter().map(str::to_string).collect())
            .unwrap_or_default(),
        text,
        html,
        html_truncated,
        attachments,
    })
}

/// The content of the attachment with IMAP section `part`, decoded from its transfer encoding
/// but not converted from its charset. `None` when the message cannot be parsed or has more than
/// [`MAX_PARTS`] parts, `Some(None)`
/// when it has no such attachment.
pub fn attachment(raw: &[u8], part: &str) -> Option<Option<Attachment>> {
    let message = parse(raw)?;
    let sections = sections(&message);
    Some(message.attachments().find_map(|p| {
        if section(&sections, &p)? != part {
            return None;
        }
        Some(Attachment {
            info: info(&p, part)?,
            content: p.decoded().into_owned(),
        })
    }))
}

/// The IMAP section number of every part of the root message, by part. A message that is not
/// multipart has its body at section `1`; the children of a multipart are numbered from 1 below
/// it. The parts inside an attached message are not numbered.
fn sections(message: &Message) -> Vec<(mail_parser::PartId, String)> {
    let root = message.root_part();
    if !root.is_multipart() {
        return vec![(root.id(), "1".to_string())];
    }
    let mut out = Vec::new();
    // The tree is at most `MAX_DEPTH` deep, so the stack of open multiparts stays small.
    let mut open = vec![(root, String::new())];
    while let Some((part, prefix)) = open.pop() {
        for (index, child) in part.children().enumerate() {
            let section = if prefix.is_empty() {
                (index + 1).to_string()
            } else {
                format!("{prefix}.{}", index + 1)
            };
            if child.is_multipart() {
                open.push((child, section.clone()));
            }
            out.push((child.id(), section));
        }
    }
    out
}

fn section<'a>(
    sections: &'a [(mail_parser::PartId, String)],
    part: &MessagePart,
) -> Option<&'a str> {
    sections
        .iter()
        .find(|(id, _)| *id == part.id())
        .map(|(_, section)| section.as_str())
}

fn info(part: &MessagePart, section: &str) -> Option<AttachmentInfo> {
    let content_type = part
        .content_type()
        .map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{sub}", ct.ctype()),
            None => ct.ctype().to_string(),
        })
        .unwrap_or_else(|| "application/octet-stream".to_string())
        .to_ascii_lowercase();
    let disposition = part
        .content_disposition()
        .map(|cd| cd.ctype().to_ascii_lowercase());
    Some(AttachmentInfo {
        part: PartId(section.to_string()),
        filename: part.attachment_name().map(str::to_string),
        content_type,
        // The body in its transfer encoding, as IMAP BODYSTRUCTURE counts it: without the line
        // break that belongs to the next delimiter.
        encoded_size: u32::try_from(part.raw_body().len()).unwrap_or(u32::MAX),
        content_id: part
            .content_id()
            .map(|id| id.trim_matches(['<', '>']).to_string()),
        inline: match disposition.as_deref() {
            Some(d) => d == "inline",
            None => part.content_id().is_some(),
        },
    })
}

fn truncate(mut text: String, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}
