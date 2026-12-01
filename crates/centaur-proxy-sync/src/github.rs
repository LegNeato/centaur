//! Managed credentials for stock HTTPS GitHub clients. Only the trusted proxy
//! receives the broker credential. api-rs authorizes the live topic on each use.
use serde_json::{Value, json};
use url::Url;

#[derive(Clone)]
pub(crate) struct Broker {
    organization: String,
    endpoint: Url,
}

impl Broker {
    pub(crate) fn configured(
        org: Option<&str>,
        api: Option<&str>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(org) = org.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        if org.len() > 39
            || org.starts_with('-')
            || org.ends_with('-')
            || !org.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid CENTAUR_ZULIP_GITHUB_ORG");
        }
        let mut endpoint =
            Url::parse(api.unwrap_or_default()).map_err(|_| "invalid CENTAUR_API_URL")?;
        if !matches!(endpoint.scheme(), "https" | "http")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.path() != "/"
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err("CENTAUR_API_URL must be the api-rs service origin");
        }
        endpoint.set_path("/internal/github/installation-token");
        Ok(Some(Self {
            organization: org.to_owned(),
            endpoint,
        }))
    }

    pub(crate) fn transform(&self, credential: &str) -> Value {
        let entry = |client: &str, prefix: &str, rules: Value| {
            json!({
                "grant": "per_request_client_credentials",
                "require": true,
                "client_id": {"type":"control_plane","value":client},
                "client_secret": {"type":"control_plane","value":credential},
                "token_endpoint": self.endpoint.as_str(),
                "value_prefix": prefix,
                "rules": rules,
            })
        };
        let api = entry(
            "centaur-github-api",
            "Bearer ",
            json!([
                {"host":"api.github.com","methods":["GET","HEAD"],"require_tls":true},
                {"host":"api.github.com","methods":["POST"],"paths":["/graphql"],"require_tls":true},
            ]),
        );
        let owner = &self.organization;
        let git = entry(
            "centaur-github-git",
            "Basic ",
            json!([
                {"host":"github.com","methods":["GET"],"paths":[format!("/{owner}/*/info/refs")],"require_tls":true},
                {"host":"github.com","methods":["POST"],"paths":[format!("/{owner}/*/git-upload-pack")],"require_tls":true},
            ]),
        );
        json!({"name":"oauth_token", "config":{"tokens":[api,git]}})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_fixed_control_plane_and_literal_organization() {
        assert!(Broker::configured(None, None).unwrap().is_none());
        for org in ["*", "../org", "my/org", "me?"] {
            assert!(Broker::configured(Some(org), Some("https://api.internal")).is_err());
        }
        for base in [
            "file:///etc",
            "http://api/u",
            "https://api/?x",
            "https://user@api",
        ] {
            assert!(Broker::configured(Some("example-org"), Some(base)).is_err());
        }
    }

    #[test]
    fn git_upload_pack_and_api_reads_use_live_broker_with_separate_encodings() {
        let broker = Broker::configured(Some("example-org"), Some("http://api.internal:8080"))
            .unwrap()
            .unwrap();
        let config = broker.transform("trusted-credential");
        let entries = config["config"]["tokens"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            assert_eq!(
                entry["token_endpoint"],
                "http://api.internal:8080/internal/github/installation-token"
            );
            assert_eq!(entry["grant"], "per_request_client_credentials");
            assert_eq!(entry["require"], true);
            for rule in entry["rules"].as_array().unwrap() {
                assert_eq!(rule["require_tls"], true);
            }
        }
        assert_eq!(entries[0]["value_prefix"], "Bearer ");
        assert_eq!(entries[0]["rules"][1]["paths"], json!(["/graphql"]));
        assert_eq!(entries[1]["value_prefix"], "Basic ");
        assert_eq!(
            entries[1]["rules"][0]["paths"],
            json!(["/example-org/*/info/refs"])
        );
        assert_eq!(
            entries[1]["rules"][1]["paths"],
            json!(["/example-org/*/git-upload-pack"])
        );
    }
}
