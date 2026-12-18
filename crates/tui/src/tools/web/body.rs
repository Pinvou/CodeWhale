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

/// Read a response body into UTF-8 text, failing closed once the body exceeds
/// `max_bytes` or the declared `Content-Length` is oversized.
pub(crate) async fn read_bounded_response_text(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, ToolError> {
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
    Ok(match String::from_utf8(body) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    })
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
}
