//! The plugin's settings: the `with` block of its entry in the config.

use serde::Deserialize;
use serde_json::Value;

use crate::PprofError;

#[derive(Debug, PartialEq)]
pub struct With {
    pub place: Place,
    pub seconds: u64,
    /// Default: that of the service the load goes to.
    pub namespace: Option<String>,
    /// The kubectl context of a local run; default the current one.
    pub context: Option<String>,
}

/// Where pprof listens.
#[derive(Debug, PartialEq)]
pub enum Place {
    /// Reachable from this machine; no trailing slash.
    Url(String),
    /// What `kubectl port-forward` takes, and the port.
    Kube { target: String, port: u16 },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    url: Option<String>,
    target: Option<String>,
    port: Option<u16>,
    #[serde(default = "thirty")]
    seconds: u64,
    namespace: Option<String>,
    context: Option<String>,
}

fn thirty() -> u64 {
    30
}

impl With {
    pub fn parse(raw: &Value) -> Result<Self, PprofError> {
        let raw = Raw::deserialize(raw).map_err(|e| PprofError::With(e.to_string()))?;
        let place = match (raw.url, raw.target, raw.port) {
            (Some(url), None, None) if url.starts_with("http://") => Place::Url(url.trim_end_matches('/').to_string()),
            (Some(_), None, None) => return Err(PprofError::With("url must start with http://".into())),
            (None, Some(target), Some(port)) if !target.is_empty() && !target.starts_with('-') => {
                Place::Kube { target, port }
            }
            _ => {
                return Err(PprofError::With(
                    "set target (such as deploy/api) and port, or url for a service on this machine".into(),
                ));
            }
        };
        if raw.seconds == 0 {
            return Err(PprofError::With("seconds must be at least 1".into()));
        }
        Ok(Self { place, seconds: raw.seconds, namespace: raw.namespace, context: raw.context })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_target_with_a_port_or_a_url() {
        let with = With::parse(&json!({ "target": "deploy/api", "port": 6060 })).unwrap();
        assert_eq!(with.place, Place::Kube { target: "deploy/api".into(), port: 6060 });
        assert_eq!(with.seconds, 30);
        let with = With::parse(&json!({ "url": "http://127.0.0.1:6060/", "seconds": 5 })).unwrap();
        assert_eq!((with.place, with.seconds), (Place::Url("http://127.0.0.1:6060".into()), 5));

        for bad in [
            json!(null),
            json!({}),
            json!({ "target": "deploy/api" }),
            json!({ "target": "--all", "port": 1 }),
            json!({ "target": "deploy/api", "port": 1, "url": "http://x" }),
            json!({ "url": "https://x" }),
            json!({ "target": "deploy/api", "port": 1, "seconds": 0 }),
            json!({ "target": "deploy/api", "port": 1, "second": 5 }),
        ] {
            assert!(matches!(With::parse(&bad), Err(PprofError::With(_))), "{bad}");
        }
    }
}
