//! Local HTTP tests: verify request shape, auth headers and response parsing
//! without any external provider.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

use mappamente_ai::{
    AiError, ChatMessage, ChatRequest, MAX_RESPONSE_BYTES, Protocol, ProviderClient,
    ProviderSettings,
};
use serde_json::{Value, json};

struct RequestCapture {
    request_line: String,
    headers: String,
    body: Value,
}

fn mock_server(
    response_status: &str,
    response_body: Value,
) -> (String, thread::JoinHandle<RequestCapture>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let status = response_status.to_owned();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());

        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let request_line = request_line.trim().to_owned();

        let mut headers = String::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap();
            }
            headers.push_str(&line.to_ascii_lowercase());
        }

        let mut body = vec![0u8; content_length];
        if !body.is_empty() {
            reader.read_exact(&mut body).unwrap();
        }
        let body: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };

        let response = response_body.to_string();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
        stream.flush().unwrap();

        RequestCapture {
            request_line,
            headers,
            body,
        }
    });
    (format!("http://{address}"), handle)
}

/// Minimal server with full control over headers and body bytes. Request
/// parsing is still done so the client can send its normal JSON body.
fn mock_raw_server(
    status: &str,
    extra_headers: &str,
    body: Vec<u8>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let status = status.to_owned();
    let extra_headers = extra_headers.to_owned();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap();
            }
        }
        if content_length > 0 {
            let mut request_body = vec![0u8; content_length];
            reader.read_exact(&mut request_body).unwrap();
        }

        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_headers}Connection: close\r\n\r\n"
        )
        .unwrap();
        let _ = stream.write_all(&body);
        let _ = stream.flush();
    });
    (format!("http://{address}"), handle)
}

fn openai_content_body(total_bytes: usize) -> Vec<u8> {
    let fixed = r#"{"choices":[{"message":{"content":""}}]}"#.len();
    assert!(total_bytes > fixed);
    format!(
        r#"{{"choices":[{{"message":{{"content":"{}"}}}}]}}"#,
        "x".repeat(total_bytes - fixed)
    )
    .into_bytes()
}

fn settings(base_url: String, protocol: Protocol) -> ProviderSettings {
    ProviderSettings {
        id: "test".to_owned(),
        name: "Test provider".to_owned(),
        protocol,
        base_url,
        model: "test-model".to_owned(),
        api_key: Some("test-key".to_owned()),
        session_id: None,
        key_env: "TEST_API_KEY".to_owned(),
        needs_key: true,
    }
}

fn request(settings: ProviderSettings) -> ChatRequest {
    ChatRequest {
        settings,
        system: "system prompt".to_owned(),
        messages: vec![ChatMessage::user("hello")],
    }
}

#[test]
fn openai_compatible_request_and_response() {
    let (base, server) = mock_server(
        "200 OK",
        json!({"choices":[{"message":{"content":"{\"reply\":\"ok\",\"actions\":[]}"}}],"usage":{"prompt_tokens":5,"completion_tokens":2}}),
    );
    let client = ProviderClient::new().unwrap();
    let response = client
        .send(&request(settings(
            base.clone() + "/v1",
            Protocol::OpenAiCompatible,
        )))
        .unwrap();

    assert_eq!(response.text, "{\"reply\":\"ok\",\"actions\":[]}");
    assert_eq!(response.usage.input, Some(5));
    assert_eq!(response.usage.output, Some(2));

    let capture = server.join().unwrap();
    assert!(
        capture.request_line.contains("/v1/chat/completions"),
        "{}",
        capture.request_line
    );
    assert!(capture.headers.contains("authorization: bearer test-key"));
    assert_eq!(capture.body["model"], "test-model");
    assert_eq!(capture.body["messages"][0]["role"], "system");
    assert_eq!(capture.body["messages"][1]["content"], "hello");
}

#[test]
fn anthropic_request_and_response() {
    let (base, server) = mock_server(
        "200 OK",
        json!({"content":[{"type":"text","text":"hello"}],"usage":{"input_tokens":4,"output_tokens":1}}),
    );
    let client = ProviderClient::new().unwrap();
    let response = client
        .send(&request(settings(base, Protocol::Anthropic)))
        .unwrap();

    assert_eq!(response.text, "hello");
    assert_eq!(response.usage.input, Some(4));

    let capture = server.join().unwrap();
    assert!(
        capture.request_line.contains("/v1/messages"),
        "{}",
        capture.request_line
    );
    assert!(capture.headers.contains("x-api-key: test-key"));
    assert!(capture.headers.contains("anthropic-version: 2023-06-01"));
    assert_eq!(capture.body["system"], "system prompt");
    assert_eq!(capture.body["messages"][0]["role"], "user");
    assert!(capture.body["max_tokens"].as_u64().is_some());
}

#[test]
fn http_errors_are_reported_with_the_provider_message() {
    let (base, server) = mock_server("401 Unauthorized", json!({"error":{"message":"bad key"}}));
    let client = ProviderClient::new().unwrap();
    let error = client
        .send(&request(settings(base + "/v1", Protocol::OpenAiCompatible)))
        .unwrap_err();
    assert!(error.to_string().contains("401"));
    assert!(error.to_string().contains("bad key"));
    let capture = server.join().unwrap();
    assert!(capture.headers.contains("authorization: bearer test-key"));
}

#[test]
fn fetches_the_model_list_with_the_key() {
    let (base, server) = mock_server(
        "200 OK",
        json!({"data":[{"id":"m2","name":"Model 2"},{"id":"m1"}]}),
    );
    let client = ProviderClient::new().unwrap();
    let models = client
        .models(&settings(base + "/v1", Protocol::OpenAiCompatible))
        .unwrap();
    let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(ids, ["m1", "m2"]);

    let capture = server.join().unwrap();
    assert!(
        capture.request_line.starts_with("GET "),
        "{}",
        capture.request_line
    );
    assert!(capture.request_line.contains("/v1/models"));
    assert!(capture.headers.contains("authorization: bearer test-key"));
}

#[test]
fn opencode_go_request_sends_the_session_header() {
    let (base, server) = mock_server("200 OK", json!({"choices":[{"message":{"content":"ok"}}]}));
    let client = ProviderClient::new().unwrap();
    let mut provider = settings(base + "/v1", Protocol::OpenAiCompatible);
    provider.id = "opencode-go".to_owned();
    provider.session_id = Some("ses_test123".to_owned());
    assert_eq!(client.send(&request(provider)).unwrap().text, "ok");

    let capture = server.join().unwrap();
    assert!(capture.headers.contains("x-opencode-session: ses_test123"));
    assert!(capture.headers.contains("authorization: bearer test-key"));
}

#[test]
fn console_payment_errors_point_go_subscribers_to_the_go_provider() {
    let (base, server) = mock_server(
        "402 Payment Required",
        json!({"error":{"message":"Insufficient account funds"}}),
    );
    let client = ProviderClient::new().unwrap();
    let mut provider = settings(base + "/v1", Protocol::OpenAiCompatible);
    provider.id = "opencode".to_owned();
    let error = client.send(&request(provider)).unwrap_err().to_string();
    assert!(error.contains("Insufficient account funds"));
    assert!(error.contains("OpenCode Go"));
    server.join().unwrap();
}

#[test]
fn opencode_local_request_and_response() {
    let (base, server) = mock_server("200 OK", json!({"data":{"text":"hello"}}));
    let client = ProviderClient::new().unwrap();
    let mut provider = settings(base, Protocol::OpenCodeServer);
    provider.needs_key = false;
    provider.model = "opencode/gpt-5".to_owned();
    provider.api_key = Some("password".to_owned());
    let response = client.send(&request(provider)).unwrap();
    assert_eq!(response.text, "hello");

    let capture = server.join().unwrap();
    assert!(
        capture
            .request_line
            .contains("/api/experimental/generate/text"),
        "{}",
        capture.request_line
    );
    assert!(capture.headers.contains("authorization: basic "));
    assert_eq!(capture.body["model"]["providerID"], "opencode");
    assert_eq!(capture.body["model"]["id"], "gpt-5");
    assert!(
        capture.body["prompt"]
            .as_str()
            .unwrap()
            .contains("User: hello")
    );
}

#[test]
fn accepts_a_valid_response_below_the_limit() {
    let prefix_len = r#"{"choices":[{"message":{"content":""}}]}"#.len();
    let body = openai_content_body(1_024);
    let (base, server) = mock_raw_server("200 OK", "", body);
    let client = ProviderClient::new().unwrap();
    let response = client
        .send(&request(settings(base, Protocol::OpenAiCompatible)))
        .unwrap();
    assert_eq!(response.text.len(), 1_024 - prefix_len);
    server.join().unwrap();
}

#[test]
fn accepts_a_response_exactly_at_the_limit() {
    let prefix_len = r#"{"choices":[{"message":{"content":""}}]}"#.len();
    let body = openai_content_body(MAX_RESPONSE_BYTES);
    let (base, server) = mock_raw_server("200 OK", "", body);
    let client = ProviderClient::new().unwrap();
    let response = client
        .send(&request(settings(base, Protocol::OpenAiCompatible)))
        .unwrap();
    assert_eq!(response.text.len(), MAX_RESPONSE_BYTES - prefix_len);
    server.join().unwrap();
}

#[test]
fn rejects_a_response_over_the_limit_without_content_length() {
    let body = openai_content_body(MAX_RESPONSE_BYTES + 1);
    let (base, server) = mock_raw_server("200 OK", "", body);
    let client = ProviderClient::new().unwrap();
    let error = client
        .send(&request(settings(base, Protocol::OpenAiCompatible)))
        .unwrap_err();
    assert!(matches!(
        error,
        AiError::ResponseTooLarge {
            limit: MAX_RESPONSE_BYTES
        }
    ));
    server.join().unwrap();
}

#[test]
fn rejects_a_body_larger_than_a_false_small_content_length() {
    let body = openai_content_body(2_048);
    let (base, server) = mock_raw_server("200 OK", "Content-Length: 1024\r\n", body);
    let client = ProviderClient::new().unwrap();
    let error = client
        .send(&request(settings(base, Protocol::OpenAiCompatible)))
        .unwrap_err();
    assert!(!matches!(
        error,
        AiError::ResponseTooLarge {
            limit: MAX_RESPONSE_BYTES
        }
    ));
    server.join().unwrap();
}

#[test]
fn rejects_an_empty_response() {
    let (base, server) = mock_raw_server("200 OK", "", Vec::new());
    let client = ProviderClient::new().unwrap();
    let error = client
        .send(&request(settings(base, Protocol::OpenAiCompatible)))
        .unwrap_err();
    assert!(matches!(error, AiError::InvalidResponse(_)));
    server.join().unwrap();
}

#[test]
fn rejects_an_interrupted_response() {
    let (base, server) = mock_raw_server("200 OK", "Content-Length: 2048\r\n", b"partial".to_vec());
    let client = ProviderClient::new().unwrap();
    let error = client
        .send(&request(settings(base, Protocol::OpenAiCompatible)))
        .unwrap_err();
    assert!(matches!(
        error,
        AiError::Network(_) | AiError::InvalidResponse(_)
    ));
    server.join().unwrap();
}
