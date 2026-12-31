//! The plugin's settings: the `with` block of its entry in the config.

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::K3sError;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct With {
    /// Built and loaded before the manifests are applied.
    #[serde(default)]
    pub images: Vec<Image>,
    /// Files or directories for `kubectl apply -f`.
    pub manifests: Vec<String>,
    /// The Service to load, and its port.
    pub service: String,
    pub port: u16,
    /// Appended to the URL: a GraphQL endpoint's path.
    #[serde(default)]
    pub path: String,
    #[serde(default = "five_minutes")]
    ready_timeout: String,
    /// The kubectl context of a local run; default the current one.
    #[serde(default)]
    pub context: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    /// Exactly as the manifests name it.
    pub name: String,
    /// Docker's build context.
    pub build: String,
    #[serde(default)]
    pub dockerfile: Option<String>,
    #[serde(default)]
    pub via: Via,
}

/// How an image gets from Docker to the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    /// Into the K3s on this machine.
    #[default]
    Import,
    /// Through the registry in the image's name.
    Push,
}

fn five_minutes() -> String {
    "5m".into()
}

impl With {
    pub fn parse(raw: &Value) -> Result<Self, K3sError> {
        let with = Self::deserialize(raw).map_err(|e| K3sError::With(e.to_string()))?;
        let mut errs = Vec::new();
        if with.manifests.is_empty() {
            errs.push("manifests must name at least one file".to_string());
        }
        if !with.path.is_empty() && !with.path.starts_with('/') {
            errs.push("path must start with /".into());
        }
        if parse_duration(&with.ready_timeout).is_none() {
            errs.push(format!("ready_timeout {:?} is not a duration such as 5m or 1m30s", with.ready_timeout));
        }
        for image in with.images.iter().filter(|i| i.via == Via::Import) {
            if matches!(tag(&image.name), None | Some("latest")) {
                errs.push(format!(
                    "image {} needs a tag other than latest: Kubernetes would try to pull it instead of \
                     using the imported one",
                    image.name
                ));
            }
        }
        if errs.is_empty() { Ok(with) } else { Err(K3sError::With(errs.join("; "))) }
    }

    pub fn ready_timeout(&self) -> Duration {
        // `parse` has checked it.
        parse_duration(&self.ready_timeout).unwrap_or_default()
    }

    pub fn imports(&self) -> bool {
        self.images.iter().any(|i| i.via == Via::Import)
    }
}

/// The tag of an image name; a registry's port is not one.
fn tag(image: &str) -> Option<&str> {
    let name = image.rsplit('/').next().unwrap_or(image);
    name.split_once(':').map(|(_, tag)| tag)
}

/// Whole hours, minutes and seconds, e.g. `5m` or `1h30m`; never zero.
fn parse_duration(s: &str) -> Option<Duration> {
    let (mut total, mut number) = (0u64, String::new());
    for c in s.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        let n: u64 = std::mem::take(&mut number).parse().ok()?;
        total = total.checked_add(n.checked_mul(unit)?)?;
    }
    (number.is_empty() && total > 0).then(|| Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (s, secs) in [("5m", 300), ("1h30m", 5400), ("1m30s", 90), ("45s", 45)] {
            assert_eq!(parse_duration(s), Some(Duration::from_secs(secs)), "{s}");
        }
        for s in ["", "5", "0s", "m", "5 m", "1.5m", "99999999999999999999h", "9999999999999999999h"] {
            assert_eq!(parse_duration(s), None, "{s}");
        }
    }

    #[test]
    fn tags() {
        for (image, expected) in [
            ("api", None),
            ("api:bench", Some("bench")),
            ("reg:5000/api", None),
            ("reg:5000/team/api:1", Some("1")),
        ] {
            assert_eq!(tag(image), expected, "{image}");
        }
    }
}
