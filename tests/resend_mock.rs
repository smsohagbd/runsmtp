use resend_relay::{
    config::ResendConfig,
    resend::client::{
        ensure_unsubscribe, ensure_unsubscribe_with_url, inject_resend_unsubscribe,
        unsubscribe_url_from_header, BroadcastRequest, ResendClient,
    },
};
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config(base_url: String) -> ResendConfig {
    ResendConfig {
        base_url,
        min_interval_ms: 0,
        inject_unsubscribe: true,
        webhook_secret: String::new(),
    }
}

#[tokio::test]
async fn creates_contact_segment_broadcast_and_reads_status() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/contacts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "contact-1" })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/contacts/contact-1/segments/segment-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/broadcasts"))
        .and(header("idempotency-key", "relay-batch-7"))
        .and(body_partial_json(json!({
            "name": "Resend Relay batch 7",
            "send": true,
            "reply_to": "Replies <replies@example.com>"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "broadcast-1" })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/broadcasts/broadcast-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "status": "sent" })))
        .mount(&server)
        .await;

    let http = reqwest::Client::new();
    let client = ResendClient::new(
        &config(server.uri()),
        &http,
        "re_test_key".to_string(),
        "segment-1".to_string(),
    );

    let contact_id = client.create_contact("user@example.com").await.unwrap();
    assert_eq!(contact_id, "contact-1");
    client.add_to_segment(&contact_id).await.unwrap();

    let broadcast_id = client
        .create_broadcast(BroadcastRequest {
            name: "Resend Relay batch 7",
            from: "Sender <send@example.com>",
            subject: "Hello",
            html: "<p>Hi</p>",
            text: "Hi",
            reply_to: Some("Replies <replies@example.com>"),
            idempotency: "relay-batch-7",
        })
        .await
        .unwrap();
    assert_eq!(broadcast_id, "broadcast-1");
    assert_eq!(
        client.broadcast_status(&broadcast_id).await.unwrap(),
        "sent"
    );
}

#[tokio::test]
async fn existing_contact_falls_back_to_lookup() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/contacts"))
        .respond_with(
            ResponseTemplate::new(409)
                .set_body_json(json!({ "message": "contact already exists" })),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/contacts/user@example.com"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "contact-9" })))
        .mount(&server)
        .await;

    let http = reqwest::Client::new();
    let client = ResendClient::new(
        &config(server.uri()),
        &http,
        "re_test_key".to_string(),
        "segment-1".to_string(),
    );

    let contact_id = client.create_contact("user@example.com").await.unwrap();
    assert_eq!(contact_id, "contact-9");
}

#[tokio::test]
async fn rate_limit_is_reported_for_cooldown() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/contacts"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({ "message": "slow down" })))
        .mount(&server)
        .await;

    let http = reqwest::Client::new();
    let client = ResendClient::new(
        &config(server.uri()),
        &http,
        "re_test_key".to_string(),
        "segment-1".to_string(),
    );

    let error = client.create_contact("user@example.com").await.unwrap_err();
    assert!(error.needs_cooldown());
}

#[test]
fn unsubscribe_footer_is_injected_once() {
    let (html, text) = ensure_unsubscribe("<p>Hello</p>", "Hello");
    assert!(html.contains("RESEND_UNSUBSCRIBE_URL"));
    assert!(text.contains("Unsubscribe"));

    let (html, text) = ensure_unsubscribe("<p>Hello</p><a href=\"x\">Unsubscribe</a>", "Hello");
    assert_eq!(html, "<p>Hello</p><a href=\"x\">Unsubscribe</a>");
    assert_eq!(text, "Hello");
}

#[test]
fn resend_unsubscribe_toggle_injects_resend_placeholder() {
    let (html, text) = inject_resend_unsubscribe("<p>Hello</p>", "Hello");
    assert!(html.contains("href=\"{{{RESEND_UNSUBSCRIBE_URL}}}\""));
    assert!(text.contains("{{{RESEND_UNSUBSCRIBE_URL}}}"));

    let (html, text) = inject_resend_unsubscribe(&html, &text);
    assert_eq!(html.matches("RESEND_UNSUBSCRIBE_URL").count(), 1);
    assert_eq!(text.matches("RESEND_UNSUBSCRIBE_URL").count(), 1);
}

#[test]
fn app_list_unsubscribe_url_is_used_instead_of_resend_placeholder() {
    let url = unsubscribe_url_from_header(
        "<mailto:leave@example.com>, <https://example.com/unsubscribe?id=42&source=email>",
    )
    .unwrap();
    let (html, text) = ensure_unsubscribe_with_url("<p>Hello</p>", "Hello", Some(url));

    assert!(html.contains("href=\"https://example.com/unsubscribe?id=42&amp;source=email\""));
    assert!(text.contains("https://example.com/unsubscribe?id=42&source=email"));
    assert!(!html.contains("RESEND_UNSUBSCRIBE_URL"));
    assert!(!text.contains("RESEND_UNSUBSCRIBE_URL"));
}

#[test]
fn existing_body_unsubscribe_link_is_preserved() {
    let (html, text) = ensure_unsubscribe_with_url(
        "<a href=\"https://example.com/unsubscribe?id=42\">Manage preferences</a>",
        "Manage preferences",
        Some("https://example.com/unsubscribe?id=42"),
    );

    assert_eq!(
        html,
        "<a href=\"https://example.com/unsubscribe?id=42\">Manage preferences</a>"
    );
    assert_eq!(text, "Manage preferences");
}
