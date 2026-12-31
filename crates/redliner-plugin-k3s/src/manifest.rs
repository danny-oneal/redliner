//! What the manifests hold, read before anything is built.

use serde::Deserialize;
use serde_json::Value;

use crate::with::{Via, With};
use crate::K3sError;

/// The workloads `kubectl rollout status` can wait for.
const ROLLOUTS: [&str; 3] = ["Deployment", "StatefulSet", "DaemonSet"];

/// The objects of the manifests, as `kubectl apply --dry-run=client` resolved
/// them for the run's namespace.
pub struct Manifests(Vec<Value>);

impl Manifests {
    /// `kubectl` prints a List, or a lone object as it is.
    pub fn parse(json: &[u8]) -> Result<Self, K3sError> {
        let mut root: Value = serde_json::from_slice(json).map_err(K3sError::Shape)?;
        Ok(Self(match root.get_mut("items").map(Value::take) {
            Some(Value::Array(items)) => items,
            _ => vec![root],
        }))
    }

    /// Refuses what would fail or outlive the run, and returns warnings.
    /// `local`: the load comes from this machine, not from a pod.
    pub fn check(&self, with: &With, local: bool) -> Result<Vec<String>, K3sError> {
        let (mut errs, mut warnings) = (Vec::new(), Vec::new());
        for o in &self.0 {
            // `kubectl` sets it on everything that lives in a namespace.
            if o["metadata"]["namespace"].as_str().is_none() {
                errs.push(format!(
                    "{} is cluster-wide: it would affect the whole cluster and outlive the run",
                    title(o)
                ));
            }
        }

        let mut selector = &Value::Null;
        match self.0.iter().find(|o| o["kind"] == "Service" && name(o) == with.service) {
            None => errs.push(format!("no Service named {} in the manifests", with.service)),
            Some(s) => {
                let ports = s["spec"]["ports"].as_array().map(Vec::as_slice).unwrap_or_default();
                if !ports.iter().any(|p| p["port"] == with.port) {
                    errs.push(format!("Service {} has no port {}", with.service, with.port));
                }
                if local && s["spec"]["clusterIP"] == "None" {
                    errs.push(format!(
                        "Service {} is headless, so it has no address for a local run; use `redliner kube`",
                        with.service
                    ));
                }
                selector = &s["spec"]["selector"];
            }
        }

        let mut used = Vec::new();
        for o in &self.0 {
            let Some(pod) = pod_template(o) else { continue };
            let containers = || containers(pod, "containers");
            for c in containers().chain(self::containers(pod, "initContainers")) {
                let image = c["image"].as_str().unwrap_or_default();
                used.push(short(image));
                let imported = with.images.iter().any(|i| i.via == Via::Import && short(&i.name) == short(image));
                if imported && c["imagePullPolicy"] == "Always" {
                    errs.push(format!(
                        "{} sets imagePullPolicy: Always for {image}, which is only on the node; remove it or use via: push",
                        title(o)
                    ));
                }
            }
            if !selects(selector, &pod["metadata"]["labels"]) {
                continue;
            }
            if !ROLLOUTS.iter().any(|k| o["kind"] == *k) && !is_lasting_pod(o) {
                warnings.push(format!("{} is not waited for, so the load may start before the app is up", title(o)));
            }
            if containers().all(|c| c["readinessProbe"].is_null()) {
                warnings.push(format!(
                    "{} has no readinessProbe, so the load may start before the app listens",
                    title(o)
                ));
            }
        }
        for image in with.images.iter().filter(|i| !used.contains(&short(&i.name))) {
            warnings.push(format!("no manifest uses the image {}", image.name));
        }
        if errs.is_empty() { Ok(warnings) } else { Err(K3sError::Manifests(errs)) }
    }

    /// What to wait for with `kubectl rollout status`, e.g. `deployment/api`.
    pub fn rollouts(&self) -> Vec<String> {
        self.named(|o| ROLLOUTS.iter().any(|k| o["kind"] == *k))
    }

    pub fn jobs(&self) -> Vec<String> {
        self.named(|o| o["kind"] == "Job")
    }

    /// The Pods of their own that have to become ready.
    pub fn pods(&self) -> Vec<String> {
        self.named(is_lasting_pod)
    }

    fn named(&self, wanted: impl Fn(&Value) -> bool) -> Vec<String> {
        let id = |o: &Value| format!("{}/{}", o["kind"].as_str().unwrap_or_default().to_ascii_lowercase(), name(o));
        self.0.iter().filter(|o| wanted(o)).map(id).collect()
    }
}

/// A Pod that is meant to stay up, unlike a one-shot one.
fn is_lasting_pod(o: &Value) -> bool {
    let restart = &o["spec"]["restartPolicy"];
    o["kind"] == "Pod" && (restart.is_null() || restart == "Always")
}

fn name(o: &Value) -> &str {
    o["metadata"]["name"].as_str().unwrap_or_default()
}

fn title(o: &Value) -> String {
    format!("{} {}", o["kind"].as_str().unwrap_or_default(), name(o))
}

/// The pod a workload runs: an object with `metadata` and `spec`.
fn pod_template(o: &Value) -> Option<&Value> {
    let pod = match o["kind"].as_str()? {
        "Pod" => o,
        "CronJob" => &o["spec"]["jobTemplate"]["spec"]["template"],
        _ => &o["spec"]["template"],
    };
    pod["spec"]["containers"].is_array().then_some(pod)
}

fn containers<'a>(pod: &'a Value, list: &str) -> impl Iterator<Item = &'a Value> {
    pod["spec"][list].as_array().into_iter().flatten()
}

/// Whether a Service's selector picks pods with these labels.
fn selects(selector: &Value, labels: &Value) -> bool {
    selector.as_object().is_some_and(|s| !s.is_empty() && s.iter().all(|(k, v)| labels[k.as_str()] == *v))
}

/// An image name without the parts Docker Hub names may leave out.
fn short(image: &str) -> &str {
    let image = image.strip_prefix("docker.io/").unwrap_or(image);
    image.strip_prefix("library/").unwrap_or(image)
}

/// Where a Job got to, from `kubectl get job -o json`.
#[derive(Debug, PartialEq)]
pub enum JobState {
    Running,
    Complete,
    Failed(String),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Condition {
    #[serde(rename = "type")]
    kind: String,
    status: String,
    message: String,
}

impl JobState {
    pub fn parse(json: &[u8]) -> Result<Self, K3sError> {
        let mut job: Value = serde_json::from_slice(json).map_err(K3sError::Shape)?;
        let conditions = match job["status"]["conditions"].take() {
            Value::Null => Vec::new(),
            list => Vec::<Condition>::deserialize(list).map_err(K3sError::Shape)?,
        };
        for c in conditions.into_iter().filter(|c| c.status == "True") {
            match c.kind.as_str() {
                "Complete" => return Ok(Self::Complete),
                "Failed" => return Ok(Self::Failed(c.message)),
                _ => {}
            }
        }
        Ok(Self::Running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_lone_object_is_a_list_of_one() {
        let lone = json!({ "kind": "StatefulSet", "metadata": { "name": "db" } });
        assert_eq!(Manifests::parse(lone.to_string().as_bytes()).unwrap().rollouts(), ["statefulset/db"]);
        let none = json!({ "kind": "List", "items": [] });
        assert!(Manifests::parse(none.to_string().as_bytes()).unwrap().rollouts().is_empty());
    }

    #[test]
    fn docker_hub_names_match_their_short_form() {
        assert_eq!(short("docker.io/library/api:1"), "api:1");
        assert_eq!(short("docker.io/me/api:1"), "me/api:1");
        assert_eq!(short("reg:5000/library/api:1"), "reg:5000/library/api:1");
    }

    #[test]
    fn a_selector_needs_every_label() {
        let labels = json!({ "app": "api", "v": "1" });
        assert!(selects(&json!({ "app": "api" }), &labels));
        assert!(!selects(&json!({ "app": "api", "tier": "web" }), &labels));
        assert!(!selects(&json!({}), &labels) && !selects(&Value::Null, &labels));
    }

    #[test]
    fn a_job_without_a_true_condition_is_running() {
        assert_eq!(JobState::parse(br#"{"status":{}}"#).unwrap(), JobState::Running);
        let suspended = br#"{"status":{"conditions":[{"type":"Complete","status":"False"}]}}"#;
        assert_eq!(JobState::parse(suspended).unwrap(), JobState::Running);
    }
}
