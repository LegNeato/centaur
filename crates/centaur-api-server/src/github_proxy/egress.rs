//! Exchange a trusted iron-proxy credential for one authenticated GitHub read.
//! Sandbox API tokens use another audience and cannot obtain installation tokens.
use axum::{
    Form, Json,
    extract::{State, rejection::FormRejection},
    http::header,
    response::IntoResponse,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::json;

use crate::{
    ApiError, AppState,
    api_jwt::jwt_signing_secret,
    auth::SANDBOX_TOKEN_ISSUER,
    console::sandbox::{
        SandboxBinding, SandboxClaims, SandboxJwtConfig, bound_proxy, verify_sandbox_token,
    },
};

pub(crate) const PATH: &str = "/internal/github/installation-token";
const AUDIENCE: &str = "centaur-github-egress";
const READ_TOKEN: &str = "/var/run/centaur/github/read-token";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Exchange {
    grant_type: String,
    client_id: String,
    client_secret: String,
}

enum Client {
    Api,
    Git,
}

fn denied() -> ApiError {
    ApiError::Forbidden("GitHub egress credential denied".into())
}

impl Exchange {
    fn verify(&self, signing_secret: String) -> Result<(Client, SandboxClaims), ApiError> {
        if self.grant_type != "client_credentials" {
            return Err(denied());
        }
        let client = match self.client_id.as_str() {
            "centaur-github-api" => Client::Api,
            "centaur-github-git" => Client::Git,
            _ => return Err(denied()),
        };
        let config = SandboxJwtConfig::new(signing_secret, AUDIENCE, SANDBOX_TOKEN_ISSUER)
            .ok_or_else(denied)?;
        let claims = verify_sandbox_token(&self.client_secret, &config).ok_or_else(denied)?;
        if !claims.binding.is_empty() || claims.proxy_id.is_empty() || claims.sandbox_id.is_empty()
        {
            return Err(denied());
        }
        Ok((client, claims))
    }
}

/// The trusted proxy uses the result only for a matched GitHub HTTPS request.
/// An ordinary sandbox caller has no client secret for this audience.
pub(crate) async fn exchange(
    State(state): State<AppState>,
    request: Result<Form<Exchange>, FormRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Form(request) = request.map_err(|_| denied())?;
    let (client, claims) = request.verify(jwt_signing_secret().ok_or_else(denied)?)?;
    let proxy = bound_proxy(&state.console_session_db()?, &claims)
        .await?
        .ok_or_else(denied)?;
    let binding = SandboxBinding {
        proxy: Some(proxy),
        claims,
    };
    super::authorize(&state, &binding).await?;

    let secret = tokio::fs::read_to_string(READ_TOKEN).await.map_err(|_| {
        ApiError::ServiceUnavailable("GitHub read installation token is unavailable".into())
    })?;
    let token = secret.trim();
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(ApiError::ServiceUnavailable(
            "Invalid GitHub read installation token".into(),
        ));
    }
    let token = match client {
        Client::Api => token.to_owned(),
        Client::Git => STANDARD.encode(format!("x-access-token:{token}")),
    };
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(json!({"token_type":"Bearer","expires_in":1,"access_token":token})),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

    #[test]
    fn exchange_requires_an_unexpired_proxy_credential_with_its_own_audience() {
        let now = chrono::Utc::now().timestamp();
        for (aud, binding, proxy, expiry, signing_key, accepted) in [
            (AUDIENCE, "", "prx_test", now + 300, "test-key", true),
            (AUDIENCE, "", "prx_test", now - 1, "test-key", false),
            (
                "centaur-sandbox",
                "",
                "prx_test",
                now + 300,
                "test-key",
                false,
            ),
            (AUDIENCE, "codemode", "", now + 300, "test-key", false),
            (AUDIENCE, "", "", now + 300, "test-key", false),
            (AUDIENCE, "", "prx_test", now + 300, "another-key", false),
        ] {
            let jwt = encode(
                &Header::new(Algorithm::HS256),
                &json!({
                    "iss":SANDBOX_TOKEN_ISSUER,"aud":aud,"exp":expiry,"iat":now,
                    "sub":"prn_test","sandbox_id":"sandbox-test","proxy_id":proxy,"binding":binding,
                }),
                &EncodingKey::from_secret(signing_key.as_bytes()),
            )
            .unwrap();
            for client_id in ["centaur-github-api", "centaur-github-git", "other"] {
                let request = Exchange {
                    grant_type: "client_credentials".into(),
                    client_id: client_id.into(),
                    client_secret: jwt.clone(),
                };
                assert_eq!(
                    request.verify("test-key".into()).is_ok(),
                    accepted && client_id != "other"
                );
            }
        }
    }
}
