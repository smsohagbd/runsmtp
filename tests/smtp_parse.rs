use resend_relay::smtp::parse_message;

#[test]
fn parses_reply_to_header_for_resend_broadcast() {
    let parsed = parse_message(
        "From: Campaign <campaign@example.com>\r\nReply-To: Replies <replies@example.com>\r\nSubject: Campaign\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello",
    );
    assert_eq!(
        parsed
            .headers
            .get("Reply-To")
            .and_then(|value| value.as_str()),
        Some("Replies <replies@example.com>")
    );
}
