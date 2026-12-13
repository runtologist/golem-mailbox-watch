//! Prints each attachment of a message as `<part> <hex of decoded content>`.
fn main() {
    let raw = std::fs::read(std::env::args().nth(1).expect("path")).expect("read");
    let content = mailbox_watch_parse::content(&raw, usize::MAX).expect("parse");
    for info in content.attachments {
        let attachment = mailbox_watch_parse::attachment(&raw, &info.part.0)
            .unwrap()
            .unwrap();
        let hex: String = attachment
            .content
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        println!("{} {hex}", info.part);
    }
}
