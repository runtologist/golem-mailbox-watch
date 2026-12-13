use mailbox_watch_parse::{MAX_ENVELOPE_BYTES, attachment, content, envelope};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/{name}.eml",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn pdf() -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend(0..=255u8);
    pdf.extend(b"\n%%EOF\n");
    pdf
}

fn parts(name: &str) -> Vec<(String, Option<String>, String, bool)> {
    content(&fixture(name), usize::MAX)
        .unwrap()
        .attachments
        .into_iter()
        .map(|a| (a.part.0, a.filename, a.content_type, a.inline))
        .collect()
}

fn text(name: &str) -> (String, bool) {
    let text = content(&fixture(name), usize::MAX).unwrap().text.unwrap();
    (text.text, text.from_html)
}

#[test]
fn alternative_has_text_and_html_and_no_attachments() {
    let c = content(&fixture("alternative"), usize::MAX).unwrap();
    assert_eq!(c.text.unwrap().text.trim_end(), "Hello in plain text.");
    assert!(c.html.unwrap().contains("<b>HTML</b>"));
    assert!(c.attachments.is_empty());
}

#[test]
fn pdf_in_mixed_is_section_2_below_the_alternative() {
    assert_eq!(
        parts("mixed_pdf"),
        vec![(
            "2".into(),
            Some("report.pdf".into()),
            "application/pdf".into(),
            false
        )]
    );
    let a = attachment(&fixture("mixed_pdf"), "2").unwrap().unwrap();
    assert_eq!(a.content, pdf());
    assert_eq!(text("mixed_pdf").0.trim_end(), "Hello in plain text.");
}

#[test]
fn unknown_part_is_none() {
    assert_eq!(attachment(&fixture("mixed_pdf"), "1.1").unwrap(), None);
    assert_eq!(attachment(&fixture("mixed_pdf"), "3").unwrap(), None);
}

#[test]
fn inline_image_keeps_its_content_id() {
    let c = content(&fixture("related_inline"), usize::MAX).unwrap();
    let image = &c.attachments[0];
    assert_eq!(image.part.0, "2");
    assert_eq!(image.content_id.as_deref(), Some("logo@x"));
    assert!(image.inline);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(0..64u8);
    assert_eq!(
        attachment(&fixture("related_inline"), "2")
            .unwrap()
            .unwrap()
            .content,
        png
    );
}

#[test]
fn forwarded_message_is_one_attachment() {
    let a = parts("forwarded");
    assert_eq!(a.len(), 1);
    assert_eq!((a[0].0.as_str(), a[0].2.as_str()), ("2", "message/rfc822"));
    let inner = attachment(&fixture("forwarded"), "2")
        .unwrap()
        .unwrap()
        .content;
    assert!(String::from_utf8_lossy(&inner).contains("Subject: Fixture inner"));
    assert_eq!(text("forwarded").0.trim_end(), "See the forwarded mail.");
}

#[test]
fn charsets_and_transfer_encodings_are_decoded() {
    assert_eq!(
        text("latin1_qp").0.trim_end(),
        "Grüße aus Köln, übermorgen."
    );
    assert_eq!(text("sjis").0.trim_end(), "こんにちは世界");
}

#[test]
fn rfc2231_file_name_is_decoded() {
    assert_eq!(parts("rfc2231")[0].1.as_deref(), Some("€ rates.pdf"));
    let a = attachment(&fixture("rfc2231"), "2").unwrap().unwrap();
    assert_eq!(a.content, pdf());
    // The size Dovecot's BODYSTRUCTURE reports for this part.
    assert_eq!(a.info.encoded_size, 374);
}

#[test]
fn html_only_message_gets_text_from_html() {
    let (text, from_html) = text("html_only");
    assert!(from_html);
    assert_eq!(text.trim(), "Only HTML here.");
}

#[test]
fn unterminated_multipart_still_yields_the_decoded_attachment() {
    assert_eq!(
        parts("broken_boundary"),
        vec![(
            "2".into(),
            Some("data.bin".into()),
            "application/octet-stream".into(),
            false
        )]
    );
    let a = attachment(&fixture("broken_boundary"), "2")
        .unwrap()
        .unwrap();
    assert_eq!(a.content, (0..8u8).collect::<Vec<_>>());
    assert_eq!(
        text("broken_boundary").0.trim_end(),
        "Body before the attachment."
    );
}

#[test]
fn long_text_is_truncated_at_a_character_boundary() {
    // "Grüße" puts the two-byte "ü" at bytes 2..4, so a limit of 3 must stop before it.
    let c = content(&fixture("latin1_qp"), 3).unwrap().text.unwrap();
    assert_eq!(c.text, "Gr");
    assert!(c.truncated);
}

fn nested(depth: usize) -> Vec<u8> {
    let mut raw = String::from("From: a@example.com\r\nSubject: deep\r\n");
    for level in 0..depth {
        raw.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=\"b{level}\"\r\n\r\n--b{level}\r\n"
        ));
    }
    raw.push_str("Content-Type: text/plain\r\n\r\nhello\r\n");
    for level in (0..depth).rev() {
        raw.push_str(&format!("--b{level}--\r\n"));
    }
    raw.into_bytes()
}

/// Runs `f` on a smaller stack than a wasm guest's default, so a recursion over the nesting of a
/// message fails here.
fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn multiparts_below_the_depth_limit_stay_one_opaque_part() {
    on_small_stack(|| {
        let parsed = content(&nested(10_000), usize::MAX).unwrap();
        assert_eq!(parsed.text, None);
        let [deepest] = &parsed.attachments[..] else {
            panic!("{:?}", parsed.attachments)
        };
        let levels = deepest.part.0.split('.').count();
        assert!(levels < mailbox_watch_parse::MAX_DEPTH, "{levels} levels");
        let part = attachment(&nested(10_000), &deepest.part.0)
            .unwrap()
            .unwrap();
        assert!(part.content.starts_with(b"--b"));
    });
}

#[test]
fn a_deep_transfer_encoded_attached_message_is_one_attachment() {
    // mail-parser decodes and parses an encoded message/rfc822 part during the parse.
    let inner = nested_messages(10_000);
    let encoded = base64(&inner);
    let raw = format!(
        "Subject: outer\r\nContent-Type: multipart/mixed; boundary=\"o\"\r\n\r\n--o\r\n\
         Content-Type: text/plain\r\n\r\nsee attached\r\n--o\r\n\
         Content-Type: message/rfc822\r\nContent-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n--o--\r\n"
    )
    .into_bytes();
    on_small_stack(move || {
        let parsed = content(&raw, 1000).unwrap();
        assert_eq!(parsed.text.unwrap().text.trim(), "see attached");
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].content_type, "message/rfc822");
        let part = attachment(&raw, "2").unwrap().unwrap();
        assert_eq!(part.content, inner);
    });
}

fn base64(bytes: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for (i, chunk) in bytes.chunks(3).enumerate() {
        if i > 0 && i % 19 == 0 {
            out.push_str("\r\n");
        }
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (j, b)| n | (*b as u32) << (16 - 8 * j));
        for j in 0..4 {
            out.push(if j <= chunk.len() {
                A[(n >> (18 - 6 * j)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

#[test]
fn nesting_up_to_the_limit_still_parses() {
    // The root message counts as one level, so the text body may sit below MAX_DEPTH - 1
    // multiparts.
    let depth = mailbox_watch_parse::MAX_DEPTH - 1;
    let parsed = content(&nested(depth), usize::MAX).unwrap();
    assert_eq!(parsed.text.unwrap().text.trim(), "hello");
    let parsed = content(&nested(depth + 1), usize::MAX).unwrap();
    assert_eq!(parsed.text, None);
}

/// A multipart message with `count` one-line attachments, numbered from 1.
fn many_parts(count: usize) -> Vec<u8> {
    let mut raw =
        String::from("Subject: many\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n");
    for i in 1..=count {
        raw.push_str(&format!(
            "--b\r\nContent-Type: application/octet-stream\r\n\
             Content-Disposition: attachment; filename=\"{i}.bin\"\r\n\r\npart{i}\r\n"
        ));
    }
    raw.push_str("--b--\r\n");
    raw.into_bytes()
}

#[test]
fn messages_with_more_parts_than_the_limit_are_unparsable() {
    // The root multipart is one part, so `limit - 1` attachments reach the limit exactly.
    let limit = mailbox_watch_parse::MAX_PARTS;
    let raw = many_parts(limit - 1);
    let parsed = content(&raw, usize::MAX).unwrap();
    assert_eq!(parsed.attachments.len(), limit - 1);
    let last = attachment(&raw, &(limit - 1).to_string()).unwrap().unwrap();
    assert_eq!(last.content, format!("part{}", limit - 1).as_bytes());

    let raw = many_parts(limit + 50);
    assert_eq!(content(&raw, usize::MAX), None);
    assert!(attachment(&raw, "9999").is_none());
}

#[test]
fn attachment_nested_in_a_multipart_child_keeps_its_section() {
    let raw = b"From: a@example.com\r\nSubject: nested\r\nContent-Type: multipart/mixed; boundary=\"o\"\r\n\r\n\
--o\r\nContent-Type: multipart/mixed; boundary=\"i\"\r\n\r\n\
--i\r\nContent-Type: text/plain\r\n\r\nbody\r\n\
--i\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\nContent-Transfer-Encoding: base64\r\n\r\nAAEC\r\n\
--i--\r\n--o--\r\n";
    let parts = content(raw, usize::MAX).unwrap().attachments;
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].part.0, "1.2");
    assert_eq!(
        attachment(raw, "1.2").unwrap().unwrap().content,
        vec![0, 1, 2]
    );
}

/// A message that wraps itself `depth` times as a `message/rfc822` attachment.
fn nested_messages(depth: usize) -> Vec<u8> {
    let mut raw = b"Subject: core\r\n\r\ncore\r\n".to_vec();
    for _ in 0..depth {
        let mut outer = b"Subject: wrap\r\nContent-Type: message/rfc822\r\n\r\n".to_vec();
        outer.extend(raw);
        raw = outer;
    }
    raw
}

#[test]
fn deeply_nested_messages_do_not_exhaust_the_stack() {
    let raw = nested_messages(10_000);
    on_small_stack(move || {
        let parsed = content(&raw, 1000).unwrap();
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].content_type, "message/rfc822");
        let first = attachment(&raw, "1").unwrap().unwrap();
        assert!(first.content.starts_with(b"Subject: wrap"));
    });
}

fn addresses(list: &[mailbox_watch_types::MailAddress]) -> Vec<&str> {
    list.iter().filter_map(|a| a.address.as_deref()).collect()
}

#[test]
fn envelopes_match_imap_envelope_semantics() {
    let e = envelope(
        b"Date: Fri, 13 Nov 2026\r\n 10:00:00 +0000\r\n\
          Subject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe?=\r\n\
          From: Bob <bob@example.com>\r\n\
          To: undisclosed-recipients:;\r\n\
          Cc: Team: carol@example.com, eve@example.com;, dan@example.com\r\n\
          Message-ID: <m1@example.com>\r\n\
          In-Reply-To: <m0@example.com>\r\n",
    );
    assert_eq!(e.subject.as_deref(), Some("Grüße"));
    assert_eq!(e.date.as_deref(), Some("Fri, 13 Nov 2026 10:00:00 +0000"));
    assert_eq!(e.message_id.as_deref(), Some("<m1@example.com>"));
    assert_eq!(e.in_reply_to.as_deref(), Some("<m0@example.com>"));
    assert!(e.to.is_empty());
    assert_eq!(
        addresses(&e.cc),
        ["carol@example.com", "eve@example.com", "dan@example.com"]
    );
    // Like IMAP ENVELOPE, an absent Sender and Reply-To come from From.
    assert_eq!(
        e.sender.as_ref().and_then(|a| a.address.as_deref()),
        Some("bob@example.com")
    );
    assert_eq!(addresses(&e.reply_to), ["bob@example.com"]);
    assert!(!e.truncated);

    let e = envelope(
        b"From: bob@example.com\r\nSender: list@example.com\r\nReply-To: team@example.com\r\n",
    );
    assert_eq!(
        e.sender.and_then(|a| a.address).as_deref(),
        Some("list@example.com")
    );
    assert_eq!(addresses(&e.reply_to), ["team@example.com"]);
}

#[test]
fn address_lists_keep_their_first_addresses_up_to_the_limit() {
    let max = mailbox_watch_parse::MAX_ADDRESSES;
    let list = |n: usize| {
        (0..n)
            .map(|i| format!("u{i}@example.com"))
            .collect::<Vec<_>>()
            .join(",")
    };
    // 3,000 addresses fit in the 64 KiB header slice.
    let e = envelope(format!("From: {}\r\nCc: {}\r\n", list(3_000), list(max)).as_bytes());
    assert!(e.truncated);
    assert_eq!(e.from.len(), max);
    assert_eq!(e.from[0].address.as_deref(), Some("u0@example.com"));
    // Reply-To is filled from the capped From.
    assert_eq!(e.reply_to.len(), max);
    assert_eq!(e.cc.len(), max);

    for field in ["To", "Cc", "Reply-To", "Sender"] {
        let e = envelope(format!("From: a@example.com\r\n{field}: {}\r\n", list(3_000)).as_bytes());
        assert!(e.truncated, "{field}");
        let len = match field {
            "To" => e.to.len(),
            "Cc" => e.cc.len(),
            "Reply-To" => e.reply_to.len(),
            _ => usize::from(e.sender.is_some()),
        };
        assert_eq!(len, if field == "Sender" { 1 } else { max }, "{field}");
    }

    let long = "n".repeat(mailbox_watch_parse::MAX_NAME_CHARS + 10);
    let e = envelope(format!("From: \"{long}\" <a@example.com>\r\n").as_bytes());
    assert!(e.truncated);
    let name = e.from[0].name.as_deref().unwrap();
    assert_eq!(name.chars().count(), mailbox_watch_parse::MAX_NAME_CHARS);

    let e = envelope(format!("From: {}\r\n", list(max)).as_bytes());
    assert!(!e.truncated);
    assert_eq!(e.from.len(), max);
}

#[test]
fn envelope_fields_cut_at_the_limit_are_dropped_whole() {
    let limit = MAX_ENVELOPE_BYTES as usize;
    let subject = b"Subject: kept\r\n";
    let mut header = subject.to_vec();
    header.extend(b"To: a@example.com,\r\n");
    // A folded recipient list that runs past the limit.
    while header.len() <= limit + 1 {
        header.extend(b" r@example.com,\r\n");
    }
    let e = envelope(&header[..limit + 1]);
    assert!(e.truncated);
    assert_eq!(e.subject.as_deref(), Some("kept"));
    assert!(e.to.is_empty(), "a cut field is not partly kept");

    // Exactly at the limit nothing is cut.
    let mut exact = subject.to_vec();
    exact.resize(limit - 2, b'x');
    exact.extend(b"\r\n");
    assert!(!envelope(&exact).truncated);
}

#[test]
fn text_attachments_keep_their_octets() {
    // "Grüße" in ISO-8859-1, quoted-printable: 5 bytes, not the 7 of its UTF-8 form.
    let raw = b"Subject: notes\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n\
                Content-Type: text/plain\r\n\r\nsee attached\r\n--b\r\n\
                Content-Type: text/plain; charset=iso-8859-1\r\n\
                Content-Disposition: attachment; filename=\"notes.txt\"\r\n\
                Content-Transfer-Encoding: quoted-printable\r\n\r\nGr=FC=DFe\r\n--b--\r\n";
    let a = attachment(raw, "2").unwrap().unwrap();
    assert_eq!(a.content, b"Gr\xfc\xdfe");
    assert_eq!(a.info.encoded_size, 9);
}
