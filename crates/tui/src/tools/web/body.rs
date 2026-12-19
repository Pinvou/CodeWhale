//! Bounded response-body reader shared by search HTTP lanes.
//!
//! Search endpoints are fixed or user-configured third parties. Their
//! wall-clock timeout bounds how long a response may take, not how many bytes
//! it may return: a hostile or misconfigured endpoint streaming gigabytes of
//! HTML/JSON would otherwise buffer in memory via `Response::text()` before
//! any parser can reject it. Read chunks through one shared byte cap and
//! reject an over-cap `Content-Length` up front.

use crate::tools::spec::ToolError;

/// Hard cap for one search response body (HTML/JSON/error page).
pub(crate) const MAX_SEARCH_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Read a response body into raw bytes, failing closed once the body exceeds
/// `max_bytes` or the declared `Content-Length` is oversized. No decoding of
/// any kind happens here: protocol consumers (JSON endpoints) layer their own
/// strict decoding on the returned bytes.
pub(crate) async fn read_bounded_response_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, ToolError> {
    if let Some(declared) = response.content_length()
        && declared > max_bytes as u64
    {
        return Err(too_large(label, max_bytes));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ToolError::execution_failed(format!("Failed to read {label}: {error}")))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(too_large(label, max_bytes));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Read a response body into UTF-8 text, failing closed once the body exceeds
/// `max_bytes` or the declared `Content-Length` is oversized. The lossy
/// fallback is the intended policy for HTML/text consumers only — JSON
/// consumers must take [`read_bounded_response_bytes`] and decode strictly,
/// or invalid provider text could be normalized into accepted, altered data.
pub(crate) async fn read_bounded_response_text(
    response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, ToolError> {
    let body = read_bounded_response_bytes(response, max_bytes, label).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn too_large(label: &str, max_bytes: usize) -> ToolError {
    ToolError::execution_failed(format!(
        "Failed to read {label}: response body exceeded the {max_bytes} byte web response limit"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_response_reader_rejects_declared_oversized_body() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'a'; 32]))
            .mount(&server)
            .await;
        let client = crate::tls::reqwest_client_builder()
            .build()
            .expect("test client");
        let response = client.get(server.uri()).send().await.expect("response");
        let error = read_bounded_response_text(response, 8, "test response")
            .await
            .expect_err("oversized body must be refused");
        let message = error.to_string();
        assert!(message.contains("exceeded the 8 byte"), "{message}");
        assert!(!message.contains("aaaaaaaa"), "{message}");

        let response = client
            .get(server.uri())
            .send()
            .await
            .expect("second response");
        let body = read_bounded_response_text(response, 64, "test response")
            .await
            .expect("in-bound body is read");
        assert_eq!(body.len(), 32);
    }

    async fn start_chunked_server(
        body: Vec<u8>,
        chunk_size: usize,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral listener");
        let address = listener.local_addr().expect("listener address");
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept test connection");
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let read = socket.read(&mut chunk).await.expect("read test request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let mut response = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
            for part in body.chunks(chunk_size.max(1)) {
                response.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
                response.extend_from_slice(part);
                response.extend_from_slice(b"\r\n");
            }
            response.extend_from_slice(b"0\r\n\r\n");
            let _ = socket.write_all(&response).await;
            let _ = socket.shutdown().await;
        });
        (format!("http://{}", address), handle)
    }

    #[tokio::test]
    async fn bounded_response_reader_rejects_chunked_oversized_body_without_content_length() {
        let body = b"LEAKME!!".repeat(4);
        let (url, server) = start_chunked_server(body, 8).await;
        let client = crate::tls::reqwest_client_builder()
            .build()
            .expect("test client");
        let response = client.get(&url).send().await.expect("response");
        assert!(
            response.content_length().is_none(),
            "chunked response must not advertise Content-Length"
        );
        let error = read_bounded_response_text(response, 8, "test response")
            .await
            .expect_err("chunked body over the cap must be refused");
        let message = error.to_string();
        assert!(message.contains("exceeded the 8 byte"), "{message}");
        assert!(message.contains("web response limit"), "{message}");
        assert!(!message.contains("web-search"), "{message}");
        assert!(!message.contains("LEAKME"), "{message}");
        server.await.expect("chunked server task");
    }

    #[tokio::test]
    async fn bounded_response_reader_streams_exact_limit_and_rejects_one_byte_over() {
        let client = crate::tls::reqwest_client_builder()
            .build()
            .expect("test client");

        let (url, server) = start_chunked_server(vec![b'x'; 8], 3).await;
        let response = client.get(&url).send().await.expect("response");
        assert!(response.content_length().is_none());
        let body = read_bounded_response_text(response, 8, "test response")
            .await
            .expect("body at the exact limit is accepted");
        assert_eq!(body, "xxxxxxxx");
        server.await.expect("exact-limit server task");

        let (url, server) = start_chunked_server(vec![b'y'; 9], 4).await;
        let response = client.get(&url).send().await.expect("response");
        assert!(response.content_length().is_none());
        let error = read_bounded_response_text(response, 8, "test response")
            .await
            .expect_err("body one byte over the limit must be refused");
        let message = error.to_string();
        assert!(message.contains("exceeded the 8 byte"), "{message}");
        assert!(!message.contains("yyyy"), "{message}");
        server.await.expect("one-over server task");
    }

    #[tokio::test]
    async fn bounded_byte_reader_keeps_invalid_utf8_for_strict_decoding() {
        let client = crate::tls::reqwest_client_builder()
            .build()
            .expect("test client");

        // Invalid UTF-8 inside a JSON string: the byte reader must return the
        // original bytes untouched so a JSON consumer's strict decoding
        // rejects them — from_utf8_lossy here would normalize the payload
        // into accepted, altered data instead of the invalid-JSON error the
        // provider contract expects.
        let raw = b"{\"answer\": \"\xff\xfe broken\"}".to_vec();
        let (url, server) = start_chunked_server(raw.clone(), 5).await;
        let response = client.get(&url).send().await.expect("response");
        let bytes = read_bounded_response_bytes(response, 1024, "test response")
            .await
            .expect("in-bound invalid-UTF-8 body is returned byte-exact");
        assert_eq!(bytes, raw, "no lossy normalization may touch the bytes");
        assert!(
            serde_json::from_slice::<serde_json::Value>(&bytes).is_err(),
            "strict JSON decoding must reject the invalid-UTF-8 body"
        );
        server.await.expect("invalid-utf8 server task");

        // The text reader keeps its intended lossy policy for HTML/text
        // consumers — same payload, replaced characters, no error.
        let (url, server) = start_chunked_server(raw, 5).await;
        let response = client.get(&url).send().await.expect("response");
        let text = read_bounded_response_text(response, 1024, "test response")
            .await
            .expect("the lossy text policy stays available to text consumers");
        assert!(text.contains('\u{FFFD}'), "lossy replacement applied");
        server.await.expect("lossy text server task");

        // Cap semantics match the text reader exactly.
        let (url, server) = start_chunked_server(vec![b'z'; 9], 4).await;
        let response = client.get(&url).send().await.expect("response");
        let error = read_bounded_response_bytes(response, 8, "test response")
            .await
            .expect_err("byte reader shares the oversized refusal");
        assert!(error.to_string().contains("exceeded the 8 byte"), "{error}");
        server.await.expect("byte-cap server task");
    }
}
