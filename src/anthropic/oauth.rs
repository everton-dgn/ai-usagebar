//! OAuth token refresh — POST `https://platform.claude.com/v1/oauth/token`.
//!
//! Mirrors claudebar:425-489. Notable details:
//! - `client_id` is the public Claude CLI ID (not a secret).
//! - Beta header `anthropic-beta: oauth-2025-04-20` is required.
//! - `User-Agent: claude-cli/1.0` matches the CLI; some endpoints gate on it.
//! - `expires_in` may arrive as an integral float; we accept either form.
//! - The server sometimes returns a rotated `refresh_token`, sometimes not —
//!   callers fall back to the old one when absent.

use serde::{Deserialize, Serialize};

use crate::error::AppError;

pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const BETA_HEADER: &str = "oauth-2025-04-20";
pub const USER_AGENT: &str = "claude-cli/1.0";

/// Refresh-window — refresh if the token expires within this many seconds.
/// claudebar:99 `REFRESH_BUFFER=300`.
pub const REFRESH_BUFFER_SECS: i64 = 300;

#[derive(Debug, Serialize)]
struct RefreshRequest<'a> {
    grant_type: &'a str,
    client_id: &'a str,
    refresh_token: &'a str,
}

#[derive(Debug, Deserialize)]
pub struct RefreshResponse {
    #[serde(deserialize_with = "crate::serde_helpers::de_nonempty_string")]
    pub access_token: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::de_opt_nonempty_string"
    )]
    pub refresh_token: Option<String>,
    #[serde(deserialize_with = "de_expires_in")]
    pub expires_in: u64,
}

fn de_expires_in<'de, D>(d: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Number(n) => {
            const MAX_SAFE_EXPIRES_IN: u64 = (i64::MAX as u64) / 2_000;
            if let Some(u) = n.as_u64().filter(|u| *u <= MAX_SAFE_EXPIRES_IN) {
                Ok(u)
            } else if let Some(f) = n.as_f64()
                && f.is_finite()
                && f.fract() == 0.0
                && (0.0..=MAX_SAFE_EXPIRES_IN as f64).contains(&f)
            {
                Ok(f as u64)
            } else {
                Err(serde::de::Error::custom(
                    "expires_in must be a non-negative integer in range",
                ))
            }
        }
        _ => Err(serde::de::Error::custom("expires_in must be a number")),
    }
}

/// Why a refresh failed. `GrantRefused` is the OAuth `invalid_grant` answer:
/// this refresh token will not work again. Everything else (throttling, a 5xx,
/// a malformed request, a proxy page) says nothing about the token itself.
#[derive(Debug)]
pub enum RefreshError {
    GrantRefused(AppError),
    Other(AppError),
}

impl RefreshError {
    pub fn grant_refused(&self) -> bool {
        matches!(self, Self::GrantRefused(_))
    }

    pub fn into_app_error(self) -> AppError {
        match self {
            Self::GrantRefused(e) | Self::Other(e) => e,
        }
    }
}

impl From<AppError> for RefreshError {
    fn from(e: AppError) -> Self {
        Self::Other(e)
    }
}

/// Try to refresh the access token. The `endpoint` arg is parameterized for
/// tests (defaults to [`TOKEN_URL`] in production).
pub async fn refresh(
    client: &reqwest::Client,
    endpoint: &str,
    refresh_token: &str,
) -> Result<RefreshResponse, RefreshError> {
    let req = RefreshRequest {
        grant_type: "refresh_token",
        client_id: CLIENT_ID,
        refresh_token,
    };

    let resp = client
        .post(endpoint)
        .header("Content-Type", "application/json")
        .header("anthropic-beta", BETA_HEADER)
        .header("User-Agent", USER_AGENT)
        .json(&req)
        .send()
        .await
        .map_err(AppError::from)?;

    let status = resp.status();
    let body = crate::vendor::read_body_capped(resp, crate::vendor::MAX_BODY_BYTES).await?;
    let body = String::from_utf8_lossy(&body).into_owned();

    if !status.is_success() {
        let msg = error_code(&body).unwrap_or_else(|| {
            if status.as_u16() < 500 {
                "Refresh failed".into()
            } else {
                "Invalid refresh response".into()
            }
        });
        let error = AppError::Http {
            status: status.as_u16(),
            body: msg,
        };
        return Err(if refuses_grant(status.as_u16(), &body) {
            RefreshError::GrantRefused(error)
        } else {
            RefreshError::Other(error)
        });
    }

    serde_json::from_str(&body)
        .map_err(|e| AppError::Schema(format!("token refresh response: {}", at_fault(&e))).into())
}

/// What is wrong with an answer, without quoting any of it.
pub fn at_fault(error: &serde_json::Error) -> String {
    let what = match error.classify() {
        serde_json::error::Category::Data => "unexpected format",
        _ => "not valid JSON",
    };
    format!("{what} at line {} column {}", error.line(), error.column())
}

/// RFC 6749 §5.2: a refused refresh token is `invalid_grant`, sent as 400
/// (401 is tolerated for servers that fold it into client authentication).
fn refuses_grant(status: u16, body: &str) -> bool {
    matches!(status, 400 | 401)
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(|code| code == "invalid_grant"))
            .unwrap_or(false)
}

/// The code in a token endpoint's refusal, such as `invalid_grant`.
///
/// WHY: the rest of the answer is prose of the server's choosing. It can name
/// the account or carry an authorization address, and what a refresh reports
/// reaches the popover.
pub fn error_code(body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = body.get("error")?;
    let named = |key| error.get(key).and_then(serde_json::Value::as_str);
    let code = error
        .as_str()
        .or_else(|| named("code"))
        .or_else(|| named("type"))?;
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    (1..=64)
        .contains(&code.len())
        .then_some(code)
        .filter(|code| code.bytes().all(plain))
        .map(str::to_owned)
}

/// Whether a token endpoint that answered `status` with `code` refused the
/// login itself, so that only a new sign-in helps. Any other failure says
/// nothing about it.
pub fn ends_the_session(status: u16, code: &str) -> bool {
    match status {
        401 | 403 => true,
        400 => code == "invalid_grant" || code.starts_with("refresh_token_"),
        _ => false,
    }
}

/// Extract a human-readable error message from a non-2xx usage body.
///
/// Tolerates three shapes claudebar handles at lines 467-472.
pub fn parse_error_body(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if let Some(s) = v.get("error_description").and_then(|x| x.as_str()) {
        return Some(s.to_string());
    }
    if let Some(s) = v
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|x| x.as_str())
    {
        return Some(s.to_string());
    }
    if let Some(s) = v.get("error").and_then(|x| x.as_str()) {
        return Some(s.to_string());
    }
    None
}

/// True when the token expires within the refresh buffer (or has already).
pub fn needs_refresh(expires_at_secs: i64, now_secs: i64) -> bool {
    expires_at_secs < now_secs + REFRESH_BUFFER_SECS
}

/// True when we actually hold a refresh token to refresh *with*. (See the
/// caller in `fetch_snapshot` for why an empty one must skip the refresh.)
pub fn can_refresh(refresh_token: &str) -> bool {
    !refresh_token.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_refresh_when_within_buffer() {
        let now = 1_000_000;
        // Expires in 100s → within 300s buffer → refresh.
        assert!(needs_refresh(now + 100, now));
        // Expires in 1000s → outside buffer → no refresh.
        assert!(!needs_refresh(now + 1000, now));
        // Already expired → refresh.
        assert!(needs_refresh(now - 1, now));
    }

    #[test]
    fn can_refresh_false_for_empty_or_blank_token() {
        assert!(!can_refresh(""));
        assert!(!can_refresh("   "));
        assert!(can_refresh("sk-ant-ort01-real-token"));
    }

    #[test]
    fn parse_error_body_oauth_style() {
        let s = r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#;
        assert_eq!(
            parse_error_body(s).as_deref(),
            Some("Refresh token expired")
        );
    }

    #[test]
    fn parse_error_body_anthropic_object() {
        let s = r#"{"error":{"type":"authentication_error","message":"Token invalid"}}"#;
        assert_eq!(parse_error_body(s).as_deref(), Some("Token invalid"));
    }

    #[test]
    fn parse_error_body_bare_string() {
        let s = r#"{"error":"Something went wrong"}"#;
        assert_eq!(parse_error_body(s).as_deref(), Some("Something went wrong"));
    }

    #[test]
    fn parse_error_body_unrecognized_shape_returns_none() {
        let s = r#"{"unknown":"shape"}"#;
        assert!(parse_error_body(s).is_none());
    }

    #[test]
    fn parse_error_body_invalid_json_returns_none() {
        assert!(parse_error_body("not json").is_none());
    }

    #[test]
    fn malformed_expires_in_is_not_truncated_or_saturated() {
        for value in [
            "3600.5",
            "-1",
            "1e300",
            "18446744073709551615",
            "true",
            r#""3600""#,
        ] {
            let body = format!(r#"{{"access_token":"new","expires_in":{value}}}"#);
            assert!(
                serde_json::from_str::<RefreshResponse>(&body).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn empty_refresh_tokens_are_schema_drift_not_credentials_to_persist() {
        for body in [
            r#"{"access_token":"","expires_in":3600}"#,
            r#"{"access_token":"new","refresh_token":"   ","expires_in":3600}"#,
        ] {
            assert!(
                serde_json::from_str::<RefreshResponse>(body).is_err(),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn refresh_success_parses_response() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/v1/oauth/token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"access_token":"new-at","refresh_token":"new-rt","expires_in":3600}"#)
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let resp = refresh(
            &client,
            &format!("{}/v1/oauth/token", server.url()),
            "old-rt",
        )
        .await
        .unwrap();
        assert_eq!(resp.access_token, "new-at");
        assert_eq!(resp.refresh_token.as_deref(), Some("new-rt"));
        assert_eq!(resp.expires_in, 3600);
        m.assert_async().await;
    }

    #[tokio::test]
    async fn refresh_accepts_float_expires_in() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/v1/oauth/token")
            .with_status(200)
            .with_body(r#"{"access_token":"new","expires_in":3600.0}"#)
            .create_async()
            .await;
        let client = reqwest::Client::new();
        let resp = refresh(&client, &format!("{}/v1/oauth/token", server.url()), "x")
            .await
            .unwrap();
        assert_eq!(resp.expires_in, 3600);
        assert!(resp.refresh_token.is_none());
    }

    #[tokio::test]
    async fn malformed_success_does_not_echo_tokens_in_the_error() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/v1/oauth/token")
            .with_status(200)
            .with_body(
                r#"{"access_token":"sensitive-access-token","refresh_token":"sensitive-refresh-token","expires_in":"invalid"}"#,
            )
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let error = refresh(&client, &format!("{}/v1/oauth/token", server.url()), "old")
            .await
            .unwrap_err()
            .into_app_error()
            .to_string();

        assert!(error.contains("token refresh response"));
        assert!(!error.contains("sensitive-access-token"));
        assert!(!error.contains("sensitive-refresh-token"));
    }

    #[tokio::test]
    async fn a_refusal_carries_the_code_and_none_of_the_prose() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/v1/oauth/token")
            .with_status(400)
            .with_body(
                r#"{"error":"invalid_grant","error_description":"Go to https://auth.test/x"}"#,
            )
            .create_async()
            .await;
        let client = reqwest::Client::new();
        let err = refresh(&client, &format!("{}/v1/oauth/token", server.url()), "x")
            .await
            .unwrap_err();
        assert!(err.grant_refused());
        match err.into_app_error() {
            AppError::Http { status, body } => {
                assert_eq!(status, 400);
                assert_eq!(body, "invalid_grant");
            }
            other => panic!("expected Http error, got {other:?}"),
        }
    }

    #[test]
    fn a_refusal_is_known_by_its_code() {
        let long = format!(r#"{{"error":"{}"}}"#, "a".repeat(65));
        for (body, code) in [
            (r#"{"error":"invalid_grant"}"#, Some("invalid_grant")),
            (
                r#"{"error":{"type":"invalid_request_error","code":"refresh_token_reused"}}"#,
                Some("refresh_token_reused"),
            ),
            (
                r#"{"error":{"type":"authentication_error","code":null}}"#,
                Some("authentication_error"),
            ),
            (r#"{"error":{"message":"me@home.test"}}"#, None),
            (r#"{"error":"Something went wrong"}"#, None),
            (r#"{"error":""}"#, None),
            (&long, None),
            ("<html>", None),
        ] {
            assert_eq!(error_code(body).as_deref(), code, "{body}");
        }
    }

    #[test]
    fn only_invalid_grant_refuses_the_grant() {
        let refused = r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#;
        assert!(refuses_grant(400, refused));
        assert!(refuses_grant(401, refused));
        // Same body, but throttling or an upstream failure is not a verdict
        // on the token.
        assert!(!refuses_grant(429, refused));
        assert!(!refuses_grant(503, refused));
        assert!(!refuses_grant(
            400,
            r#"{"error":"invalid_request","error_description":"Invalid request format"}"#
        ));
        assert!(!refuses_grant(403, "<html>Forbidden</html>"));
        assert!(!refuses_grant(
            400,
            r#"{"error":{"message":"invalid_grant"}}"#
        ));
    }
}
