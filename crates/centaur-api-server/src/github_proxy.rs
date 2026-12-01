//! GitHub installation access for member-only, organization-public Zulip channels.
//!
//! The sandbox receives GitHub responses. Only api-rs opens the rotating token
//! volume. A request is bound to the live sandbox, its topic, and its principal.
use std::{sync::OnceLock, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, Method, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use centaur_console_db::find_principal;
use centaur_session_core::destination::{ChatDestination, ZulipDestination};
use centaur_zulip::ChannelId;
use serde_json::Value;
use url::Url;

use crate::{ApiError, console::sandbox::SandboxContext, routes::AppState};

const PREFIX: &str = "/api/github";
const TOKEN_FILE: &str = "/var/run/centaur/github/token";

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/api/github/{*path}", get(forward).post(forward))
}

fn denied() -> ApiError {
    ApiError::Forbidden("GitHub access requires an eligible internal Zulip channel".into())
}

/// Resolve identity from the authenticated proxy binding, never from a channel
/// or principal supplied in the request. A warm, unclaimed sandbox fails here.
async fn authorize(state: &AppState, context: &SandboxContext) -> Result<(), ApiError> {
    let runtime = state.runtime()?;
    let Some(proxy) = context.proxy.as_ref() else {
        return Err(denied());
    };
    let keys = runtime
        .thread_keys_for_sandbox(&context.claims.sandbox_id)
        .await?;
    let [key] = keys.as_slice() else {
        return Err(denied());
    };
    let Some(ChatDestination::Zulip(ZulipDestination::Topic(topic))) = key.chat_destination()
    else {
        return Err(denied());
    };
    let session = runtime.session(key).await?;
    if session.iron_control_principal.as_deref() != Some(context.claims.sub.as_str())
        || session.sandbox_id.as_deref() != Some(context.claims.sandbox_id.as_str())
    {
        return Err(denied());
    }
    let principal = find_principal(
        &state.console_session_db()?,
        proxy.principal_id.ok_or_else(denied)?,
    )
    .await?
    .ok_or_else(denied)?;
    let channel = topic.channel_id();
    if principal.kind != "zulip_channel"
        || principal.foreign_id.as_deref() != Some(&format!("zulip-channel-{channel}"))
        || principal.labels["zulip_channel_id"].as_str() != Some(&channel.to_string())
    {
        return Err(denied());
    }
    let eligible = crate::zulip_proxy::client()?
        .internal_github_channel(ChannelId(channel))
        .await
        .map_err(|_| ApiError::ServiceUnavailable("Could not verify the Zulip audience".into()))?;
    if !eligible {
        return Err(denied());
    }
    runtime.mark_github_accessed(key).await?;
    Ok(())
}

fn repo_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn forbidden_route() -> ApiError {
    ApiError::Forbidden("GitHub permits repository reads and filing issues or pull requests".into())
}

/// Only GitHub's two creation endpoints may carry a mutation. Match the
/// undecoded, complete path, and construct the origin ourselves.
fn target(org: &str, method: &Method, uri: &Uri) -> Result<Url, ApiError> {
    let path = uri
        .path()
        .strip_prefix(PREFIX)
        .ok_or_else(forbidden_route)?;
    let parts: Vec<_> = path
        .strip_prefix('/')
        .ok_or_else(forbidden_route)?
        .split('/')
        .collect();
    let local_repo = matches!(parts.as_slice(), ["repos", owner, repo, ..] if owner.eq_ignore_ascii_case(org) && repo_name(repo));
    let search = matches!(
        parts.as_slice(),
        ["search", "code" | "issues" | "repositories" | "commits"]
    );
    let safe = if method == Method::POST {
        local_repo
            && uri.query().is_none()
            && matches!(parts.as_slice(), [_, _, _, "issues" | "pulls"])
    } else {
        (method == Method::GET || method == Method::HEAD)
            && (local_repo
                || search
                || matches!(parts.as_slice(), ["orgs", owner, "repos"] if owner.eq_ignore_ascii_case(org)))
    };
    let lower = path.to_ascii_lowercase();
    if !safe
        || path.contains('\\')
        || parts
            .iter()
            .any(|p| p.is_empty() || matches!(*p, "." | ".."))
        || ["%2e", "%2f", "%5c", "%25"]
            .iter()
            .any(|s| lower.contains(s))
    {
        return Err(forbidden_route());
    }

    let mut url =
        Url::parse(&format!("https://api.github.com{path}")).map_err(|_| forbidden_route())?;
    let mut query = url.query_pairs_mut();
    let mut has_search = false;
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        if k.eq_ignore_ascii_case("_method") {
            return Err(forbidden_route());
        }
        if search && k == "q" {
            if has_search || v.is_empty() {
                return Err(forbidden_route());
            }
            has_search = true;
            query.append_pair("q", &format!("{v} org:{org}"));
        } else {
            query.append_pair(&k, &v);
        }
    }
    drop(query);
    if search && !has_search {
        return Err(forbidden_route());
    }
    if uri.query().is_none() {
        url.set_query(None);
    }
    Ok(url)
}

async fn forward(
    State(state): State<AppState>,
    context: SandboxContext,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let org = std::env::var("CENTAUR_ZULIP_GITHUB_ORG")
        .ok()
        .filter(|s| repo_name(s))
        .ok_or_else(|| ApiError::ServiceUnavailable("GitHub channel access is disabled".into()))?;
    let url = target(&org, &method, &uri)?;
    let payload = if method == Method::POST {
        Some(creation_body(url.path(), &body)?)
    } else if body.is_empty() {
        None
    } else {
        return Err(forbidden_route());
    };
    authorize(&state, &context).await?;
    let token = tokio::fs::read_to_string(TOKEN_FILE).await.map_err(|_| {
        ApiError::ServiceUnavailable("GitHub installation token is unavailable".into())
    })?;
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    let client = HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(90))
            .build()
            .expect("the GitHub client configuration is valid")
    });
    let mut request = client
        .request(method, url)
        .bearer_auth(token.trim())
        .header(header::USER_AGENT, "centaur-github")
        .header("x-github-api-version", "2022-11-28")
        .header(
            header::ACCEPT,
            headers
                .get(header::ACCEPT)
                .and_then(|s| s.to_str().ok())
                .unwrap_or("application/vnd.github+json"),
        );
    if let Some(json) = payload {
        request = request.json(&json);
    }
    let upstream = request
        .send()
        .await
        .map_err(|_| ApiError::ServiceUnavailable("GitHub request failed".into()))?;
    // Redirects (including signed archive URLs) do not cross the gateway.
    if upstream.status().is_redirection() {
        return Err(ApiError::Unprocessable(
            "This GitHub endpoint redirects outside the API".into(),
        ));
    }
    let status = upstream.status();
    let mut response_headers = HeaderMap::new();
    for key in [
        "retry-after",
        "x-ratelimit-remaining",
        "x-ratelimit-reset",
        "x-github-request-id",
    ] {
        if let Some(v) = upstream.headers().get(key) {
            response_headers.insert(key, v.clone());
        }
    }
    response_headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response_headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    let json = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|s| s.to_str().ok())
        .is_some_and(|s| {
            s.starts_with("application/json") || s.starts_with("application/vnd.github+json")
        });
    response_headers.insert(
        header::CONTENT_TYPE,
        if json {
            "application/json"
        } else {
            "application/octet-stream"
        }
        .parse()
        .unwrap(),
    );
    Ok((
        status,
        response_headers,
        Body::from_stream(upstream.bytes_stream()),
    )
        .into_response())
}

fn creation_body(path: &str, data: &[u8]) -> Result<Value, ApiError> {
    let bad = || {
        ApiError::BadRequest("A new issue requires title; a new PR requires title, head and base. Both accept body, and PRs accept draft and head_repo.".into())
    };
    let mut payload: Value = serde_json::from_slice(data).map_err(|_| bad())?;
    let obj = payload.as_object_mut().ok_or_else(bad)?;
    let pull = path.ends_with("/pulls");
    for (k, v) in obj.iter() {
        let allowed = match k.as_str() {
            "title" | "body" => v.is_string(),
            "base" | "head" | "head_repo" => pull && v.is_string(),
            "draft" => pull && v.is_boolean(),
            "maintainer_can_modify" => pull && v.as_bool() == Some(false),
            _ => false,
        };
        if !allowed {
            return Err(bad());
        }
    }
    for &k in if pull {
        &["title", "head", "base"][..]
    } else {
        &["title"][..]
    } {
        if obj
            .get(k)
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
        {
            return Err(bad());
        }
    }
    if pull {
        obj.insert("maintainer_can_modify".into(), Value::Bool(false));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_use_the_fixed_github_origin_and_organization() {
        for path in [
            "/repos/vectorware-inc/monorepo",
            "/repos/vectorware-inc/monorepo/contents/src/file.rs?ref=main",
            "/repos/vectorware-inc/monorepo/actions/runs?per_page=5",
            "/orgs/vectorware-inc/repos",
        ] {
            let uri = format!("/api/github{path}").parse().unwrap();
            let url = target("vectorware-inc", &Method::GET, &uri).unwrap();
            assert_eq!(url.as_str(), format!("https://api.github.com{path}"));
        }
        let uri = "/api/github/search/issues?q=is%3Aopen".parse().unwrap();
        let url = target("vectorware-inc", &Method::GET, &uri).unwrap();
        assert_eq!(
            url.query_pairs().next().unwrap().1,
            "is:open org:vectorware-inc"
        );
        for path in [
            "/repos/outside/repo",
            "/repos/vectorware-inc/repo/%2e%2e/secrets",
            "/repos/vectorware-inc/repo/..%252f..",
            "/orgs/other/repos",
            "/search/issues?q=a&q=b",
            "/search/issues?page=1",
        ] {
            let uri = format!("/api/github{path}").parse().unwrap();
            assert!(
                target("vectorware-inc", &Method::GET, &uri).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn filing_preserves_issue_text_and_the_existing_head_branch() {
        let issue = serde_json::json!({"title": "title", "body": "description"});
        let body = serde_json::to_vec(&issue).unwrap();
        assert_eq!(
            creation_body("/repos/owner/repo/issues", &body).unwrap(),
            issue
        );
        let pull = br#"{"title":"t","head":"contributor:existing","base":"main","draft":true}"#;
        let payload = creation_body("/repos/owner/repo/pulls", pull).unwrap();
        assert_eq!(payload["head"], "contributor:existing");
        assert_eq!(payload["maintainer_can_modify"], false);
        for body in [
            br#"{"title":"missing branches"}"#.as_slice(),
            br#"{"title":"t","head":"existing","base":"main","maintainer_can_modify":true}"#,
        ] {
            assert!(creation_body("/repos/owner/repo/pulls", body).is_err());
        }
    }

    #[test]
    fn restricts_writes_to_filing_against_organization_repositories() {
        for route in ["issues", "pulls"] {
            let u = format!("/api/github/repos/VectorWare-inc/repo/{route}")
                .parse()
                .unwrap();
            assert!(target("vectorware-inc", &Method::POST, &u).is_ok());
        }
        for path in [
            "/graphql",
            "/repos/other/repo/issues",
            "/repos/vectorware-inc/repo/git/refs",
            "/repos/vectorware-inc/repo/pulls/1/merge",
            "/repos/vectorware-inc/repo/pulls/1/reviews",
            "/repos/vectorware-inc/repo/issues/1/comments",
            "/repos/vectorware-inc/repo/issues?_method=delete",
            "/repos/vectorware-inc/repo%2f..%2fother/issues",
            "/repos/vectorware-inc/repo/pulls/",
        ] {
            let u = format!("/api/github{path}").parse().unwrap();
            assert!(
                target("vectorware-inc", &Method::POST, &u).is_err(),
                "{path}"
            );
        }
        let u = "/api/github/repos/vectorware-inc/repo/pulls"
            .parse()
            .unwrap();
        assert!(target("vectorware-inc", &Method::DELETE, &u).is_err());
        assert!(
            creation_body(
                "/repos/o/r/pulls",
                br#"{"title":"t","head":"topic","base":"main"}"#
            )
            .is_ok()
        );
        assert!(
            creation_body("/repos/o/r/issues", br#"{"title":"t","_method":"DELETE"}"#).is_err()
        );
    }
}
