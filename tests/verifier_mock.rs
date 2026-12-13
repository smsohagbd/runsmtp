use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use resend_relay::{
    config::VerifierConfig,
    verifier::{Verdict, Verifier},
};
use wiremock::matchers::{header, method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config(url: String) -> VerifierConfig {
    VerifierConfig {
        url,
        username: Some("verifier".to_string()),
        password: "secret".to_string(),
        timeout_secs: 5,
        concurrency: 1,
        max_attempts: 3,
    }
}

fn sse(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body.to_string())
}

#[tokio::test]
async fn rcpt_success_is_valid() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/live/delivery/.+$"))
        .respond_with(sse(
            "event: event\ndata: [{\"type\":\"rcptToSuccess\"}]\n\nevent: event\ndata: [{\"type\":\"completed\"}]\n\n",
        ))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(server.uri())).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Valid);
}

#[tokio::test]
async fn rcpt_error_is_invalid() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/live/delivery/.+$"))
        .respond_with(sse(
            "event: event\ndata: [{\"type\":\"rcptToError\",\"reason\":\"550 no such user\"}]\n\nevent: event\ndata: [{\"type\":\"completed\"}]\n\n",
        ))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(server.uri())).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Invalid);
}

#[tokio::test]
async fn tls_noise_before_success_is_valid() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/live/delivery/.+$"))
        .respond_with(sse(
            "data: [{\"type\":\"tlsaLookupError\",\"reason\":\"Bogus TLSA\"}]\n\n\
data: [{\"type\":\"daneVerifyError\",\"reason\":\"no match\"}]\n\n\
data: [{\"type\":\"rcptToSuccess\"}]\n\n\
data: [{\"type\":\"completed\"}]\n\n",
        ))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(server.uri())).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Valid);
}

#[tokio::test]
async fn completed_without_rcpt_is_retry() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/live/delivery/.+$"))
        .respond_with(sse("data: [{\"type\":\"completed\"}]\n\n"))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(server.uri())).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Retry);
}

#[tokio::test]
async fn server_error_is_retry() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/live/delivery/.+$"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(server.uri())).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Retry);
}

#[tokio::test]
async fn sends_basic_auth() {
    let server = MockServer::start().await;
    let expected = format!("Basic {}", B64.encode("verifier:secret"));
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/live/delivery/.+$"))
        .and(header("authorization", expected.as_str()))
        .respond_with(sse("data: [{\"type\":\"rcptToSuccess\"}]\n\n"))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(server.uri())).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Valid);
}

#[tokio::test]
async fn login_check_uses_token_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/token/delivery$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(server.uri())).unwrap();
    assert!(verifier.check_credentials().await.is_ok());
}
