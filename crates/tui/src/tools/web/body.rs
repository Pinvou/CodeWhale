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
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn too_large(label: &str, max_bytes: usize) -> ToolError {
    ToolError::execution_failed(format!(
        "Failed to read {label}: response body exceeded the {max_bytes} byte web-search limit"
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
}
