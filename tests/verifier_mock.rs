use resend_relay::{
    config::VerifierConfig,
    verifier::{Verdict, Verifier},
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config(url: String, valid_path: &str, invalid_path: Option<&str>) -> VerifierConfig {
    VerifierConfig {
        url,
        method: "POST".to_string(),
        username: Some("verifier".to_string()),
        password: "secret".to_string(),
        timeout_secs: 5,
        concurrency: 1,
        max_attempts: 3,
        valid_path: valid_path.to_string(),
        invalid_path: invalid_path.map(str::to_string),
        valid_status: None,
        invalid_status: None,
    }
}

#[tokio::test]
async fn maps_true_to_valid() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/verify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "valid": true })))
        .mount(&server)
        .await;

    let verifier =
        Verifier::new(&config(format!("{}/verify", server.uri()), "valid", None)).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Valid);
}

#[tokio::test]
async fn maps_false_to_invalid() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/verify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "valid": false })))
        .mount(&server)
        .await;

    let verifier =
        Verifier::new(&config(format!("{}/verify", server.uri()), "valid", None)).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Invalid);
}

#[tokio::test]
async fn nested_path_string_is_valid() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/verify"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "status": "valid" } })),
        )
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(
        format!("{}/verify", server.uri()),
        "data.status",
        None,
    ))
    .unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Valid);
}

#[tokio::test]
async fn invalid_flag_marks_invalid() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/verify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "not_found": true })))
        .mount(&server)
        .await;

    let verifier = Verifier::new(&config(
        format!("{}/verify", server.uri()),
        "valid",
        Some("not_found"),
    ))
    .unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Invalid);
}

#[tokio::test]
async fn server_error_is_retry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/verify"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let verifier =
        Verifier::new(&config(format!("{}/verify", server.uri()), "valid", None)).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Retry);
}

#[tokio::test]
async fn unmapped_response_is_retry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/verify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "unexpected": true })))
        .mount(&server)
        .await;

    let verifier =
        Verifier::new(&config(format!("{}/verify", server.uri()), "valid", None)).unwrap();
    assert_eq!(verifier.check("user@example.com").await, Verdict::Retry);
}
