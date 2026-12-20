//! One-shot HTTP fetching of schemas and specs.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, LOCATION};
use serde_json::Value;

use crate::ImportError;

/// How to reach the source: extra headers, a bearer token's env var, and
/// whether to skip TLS certificate checks.
#[derive(Debug, Clone, Default)]
pub struct FetchOpts {
    pub headers: Vec<(String, String)>,
    pub bearer_env: Option<String>,
    pub insecure: bool,
}

pub struct Fetcher {
    /// For GETs: follows a redirect only within the origin the user named.
    client: reqwest::Client,
    /// For POSTs: never follows redirects, since following a 301/302 turns
    /// the POST into a GET.
    post_client: reqwest::Client,
    headers: HeaderMap,
}

impl Fetcher {
    /// Fails before any request when `bearer_env` names an unset variable.
    pub fn new(opts: &FetchOpts) -> Result<Fetcher, ImportError> {
        let mut headers = HeaderMap::new();
        for (k, v) in &opts.headers {
            // Name only in the error: the value may be a credential.
            let name =
                HeaderName::from_bytes(k.as_bytes()).map_err(|_| ImportError::Header(k.clone()))?;
            let mut value = HeaderValue::from_str(v).map_err(|_| ImportError::Header(k.clone()))?;
            value.set_sensitive(true);
            headers.append(name, value);
        }
        if let Some(var) = &opts.bearer_env {
            let token = std::env::var(var)
                .ok()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| ImportError::MissingEnv(var.clone()))?;
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| ImportError::Header("Authorization".into()))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        let builder = || {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .danger_accept_invalid_certs(opts.insecure)
        };
        let http = |source: reqwest::Error| ImportError::Http { url: "http client".into(), source };
        let client = builder().redirect(same_origin_only()).build().map_err(http)?;
        let post_client = builder().redirect(reqwest::redirect::Policy::none()).build().map_err(http)?;
        Ok(Fetcher { client, post_client, headers })
    }

    /// POSTs `body` as JSON and returns the JSON reply. A non-2xx reply is
    /// still returned when it carries GraphQL `errors` (servers refuse
    /// introspection that way); any other non-2xx is its status.
    pub async fn post_json(&self, url: &str, body: &Value) -> Result<Value, ImportError> {
        let req = self
            .post_client
            .post(url)
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
        let (code, _, bytes) = self.send(url, req).await?;
        let ok = (200..300).contains(&code);
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) if ok || v.get("errors").is_some() => Ok(v),
            Ok(_) => Err(ImportError::Status { url: shown(url), code }),
            Err(e) if ok => Err(ImportError::Decode {
                what: shown(url),
                message: format!("response is not JSON: {e}"),
            }),
            Err(_) => Err(ImportError::Status { url: shown(url), code }),
        }
    }

    /// GETs `url` as text, with the URL that served it: `url`, or where a
    /// redirect within its origin led. A non-2xx reply is its status.
    pub async fn get_text(&self, url: &str) -> Result<(String, reqwest::Url), ImportError> {
        let req = self.client.get(url).headers(self.headers.clone());
        let (code, served_from, bytes) = self.send(url, req).await?;
        if !(200..300).contains(&code) {
            return Err(ImportError::Status { url: shown(url), code });
        }
        let text = String::from_utf8(bytes).map_err(|e| ImportError::Decode {
            what: shown(url),
            message: format!("response is not UTF-8: {e}"),
        })?;
        Ok((text, served_from))
    }

    /// The reply's status, the URL that sent it, and its body. A redirect
    /// the client did not follow is an error naming where it leads.
    async fn send(
        &self,
        url: &str,
        req: reqwest::RequestBuilder,
    ) -> Result<(u16, reqwest::Url, Vec<u8>), ImportError> {
        // reqwest's message repeats the URL, query string included.
        let http = |source: reqwest::Error| ImportError::Http { url: shown(url), source: source.without_url() };
        let resp = req.send().await.map_err(http)?;
        let code = resp.status().as_u16();
        let from = resp.url().clone();
        let location = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok());
        if let (300..=399, Some(l)) = (code, location) {
            // Absolute, so a relative Location still names a usable URL.
            let location = from.join(l).map_or_else(|_| l.to_string(), |u| u.to_string());
            return Err(ImportError::Redirect { url: shown(url), location: shown(&location) });
        }
        let bytes = resp.bytes().await.map_err(http)?;
        Ok((code, from, bytes.to_vec()))
    }
}

/// `url` as an error may print it: no `user:password@`, query or fragment.
fn shown(url: &str) -> String {
    crate::scrub(url, false)
}

/// Follows a redirect only to the origin (scheme, host, port) of the URL the
/// user named, so the `-H` headers and the bearer token are never sent
/// anywhere else. A redirect to another origin is left as the reply.
fn same_origin_only() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        if previous.len() > 10 {
            return attempt.error("too many redirects");
        }
        match previous.first() {
            Some(first) if first.origin() == attempt.url().origin() => attempt.follow(),
            _ => attempt.stop(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_bearer_env_fails_before_any_request() {
        std::env::remove_var("REDLINER_IMPORT_T3_UNSET");
        let opts = FetchOpts {
            headers: vec![],
            bearer_env: Some("REDLINER_IMPORT_T3_UNSET".into()),
            insecure: false,
        };
        assert!(matches!(
            Fetcher::new(&opts),
            Err(ImportError::MissingEnv(v)) if v == "REDLINER_IMPORT_T3_UNSET"
        ));
    }
}
