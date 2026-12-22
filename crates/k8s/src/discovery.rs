use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::{Pod, Service};
use kube::{Api, Client, api::ListParams};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tracing;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodInfo {
    pub name: String,
    pub namespace: String,
    pub labels: BTreeMap<String, String>,
    pub container_names: Vec<String>,
    pub is_ready: bool,
    pub pod_ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceInfo {
    pub name: String,
    pub cluster_ip: Option<String>,
    pub ports: Vec<u16>,
    pub selector: BTreeMap<String, String>,
}

/// Diverge pod label constants used for strict preview-only fencing.
pub const DIVERGE_ENV_LABEL: &str = "divergedev.com/environment";
pub const DIVERGE_ROLE_LABEL: &str = "divergedev.com/role";
pub const DIVERGE_SERVICE_LABEL: &str = "divergedev.com/service";
pub const DIVERGE_PREVIEW_ROLE: &str = "preview";

/// Build the strict Kubernetes label selector matching only Diverge preview pods
/// for the given environment name.
pub fn diverge_preview_label_selector(env_name: &str) -> String {
    format!(
        "{}={},{}={}",
        DIVERGE_ENV_LABEL, env_name, DIVERGE_ROLE_LABEL, DIVERGE_PREVIEW_ROLE
    )
}

async fn discover_pods_with_params(
    client: &Client,
    namespace: &str,
    params: &ListParams,
) -> Result<Vec<PodInfo>> {
    let api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pods = api.list(params).await.context("Failed to list pods")?;

    let mut pod_infos = Vec::new();
    for pod in pods {
        let meta = pod.metadata;
        let name = meta.name.unwrap_or_else(|| "unknown".to_string());
        let namespace = meta.namespace.unwrap_or_else(|| namespace.to_string());
        let labels = meta.labels.unwrap_or_default();

        let mut container_names = Vec::new();
        if let Some(spec) = &pod.spec {
            for c in &spec.containers {
                container_names.push(c.name.clone());
            }
        }

        let mut is_ready = false;
        let mut pod_ip = None;
        if let Some(status) = &pod.status {
            pod_ip = status.pod_ip.clone();
            if let Some(conditions) = &status.conditions {
                is_ready = conditions
                    .iter()
                    .any(|c| c.type_ == "Ready" && c.status == "True");
            }
        }

        pod_infos.push(PodInfo {
            name,
            namespace,
            labels,
            container_names,
            is_ready,
            pod_ip,
        });
    }

    Ok(pod_infos)
}

pub async fn discover_pods(client: &Client, namespace: &str) -> Result<Vec<PodInfo>> {
    discover_pods_with_params(client, namespace, &ListParams::default()).await
}

/// Discover pods in a namespace matching a Kubernetes label selector.
pub async fn discover_pods_by_label_selector(
    client: &Client,
    namespace: &str,
    label_selector: &str,
) -> Result<Vec<PodInfo>> {
    let params = ListParams::default().labels(label_selector);
    discover_pods_with_params(client, namespace, &params).await
}

/// Double-check in-memory that every pod strictly belongs to the given Diverge
/// preview environment and (when service labels are present) the requested services.
///
/// Fails closed: if `service_names` is non-empty and any returned preview pod carries
/// `divergedev.com/service`, or when `service_names` is non-empty and pods lack
/// `divergedev.com/service`, they are excluded — failing closed with an empty
/// `Vec` so changed-service scoping never broadens silently.
pub fn filter_diverge_preview_pods(
    pods: Vec<PodInfo>,
    env_name: &str,
    service_names: &[String],
) -> Vec<PodInfo> {
    let preview_pods: Vec<PodInfo> = pods
        .into_iter()
        .filter(|pod| {
            pod.labels.get(DIVERGE_ENV_LABEL).map(String::as_str) == Some(env_name)
                && pod.labels.get(DIVERGE_ROLE_LABEL).map(String::as_str)
                    == Some(DIVERGE_PREVIEW_ROLE)
        })
        .collect();

    if service_names.is_empty() {
        return preview_pods;
    }

    preview_pods
        .into_iter()
        .filter(|pod| {
            pod.labels
                .get(DIVERGE_SERVICE_LABEL)
                .is_some_and(|svc| service_names.iter().any(|s| s == svc))
        })
        .collect()
}

/// Discover strictly Diverge preview pods for `env_name` in `namespace`.
///
/// Always queries Kubernetes with `divergedev.com/environment=<env_name>,divergedev.com/role=preview`
/// and double-checks returned pods in-memory via [`filter_diverge_preview_pods`].
/// Never matches baseline `Service/<name>` selectors and never falls back to all pods.
pub async fn discover_diverge_preview_pods(
    client: &Client,
    namespace: &str,
    env_name: &str,
    service_names: &[String],
) -> Result<Vec<PodInfo>> {
    let selector = diverge_preview_label_selector(env_name);
    let pods = discover_pods_by_label_selector(client, namespace, &selector).await?;
    let filtered = filter_diverge_preview_pods(pods, env_name, service_names);

    tracing::info!(
        namespace = namespace,
        selector = selector.as_str(),
        services = ?service_names,
        pods = filtered.len(),
        "Discovered Diverge preview pods"
    );

    Ok(filtered)
}

pub async fn discover_services(client: &Client, namespace: &str) -> Result<Vec<ServiceInfo>> {
    let api: Api<Service> = Api::namespaced(client.clone(), namespace);
    let services = api
        .list(&ListParams::default())
        .await
        .context("Failed to list services")?;

    let mut service_infos = Vec::new();
    for svc in services {
        let meta = svc.metadata;
        let name = meta.name.unwrap_or_else(|| "unknown".to_string());

        let mut cluster_ip = None;
        let mut ports = Vec::new();
        let mut selector = BTreeMap::new();

        if let Some(spec) = svc.spec {
            cluster_ip = spec.cluster_ip;
            selector = spec.selector.unwrap_or_default();
            if let Some(p_list) = spec.ports {
                for p in p_list {
                    ports.push(p.port as u16);
                }
            }
        }

        service_infos.push(ServiceInfo {
            name,
            cluster_ip,
            ports,
            selector,
        });
    }

    Ok(service_infos)
}

/// Discover pods that belong to specific services by matching their label selectors.
///
/// This enables Diverge blast-radius targeting: only discover pods belonging to
/// the changed services, not all pods in the namespace.
pub async fn discover_pods_for_services(
    client: &Client,
    namespace: &str,
    service_names: &[String],
) -> Result<Vec<PodInfo>> {
    if service_names.is_empty() {
        return discover_pods(client, namespace).await;
    }

    // First, discover all services and their label selectors
    let all_services = discover_services(client, namespace).await?;

    // Filter to only the target services
    let target_selectors: Vec<&BTreeMap<String, String>> = all_services
        .iter()
        .filter(|s| service_names.contains(&s.name))
        .filter(|s| !s.selector.is_empty())
        .map(|s| &s.selector)
        .collect();

    if target_selectors.is_empty() {
        tracing::warn!(
            services = ?service_names,
            "No matching service selectors found, falling back to all pods"
        );
        return discover_pods(client, namespace).await;
    }

    // Discover all pods and filter by matching ANY service selector
    let all_pods = discover_pods(client, namespace).await?;
    let filtered: Vec<PodInfo> = all_pods
        .into_iter()
        .filter(|pod| {
            target_selectors
                .iter()
                .any(|selector| selector.iter().all(|(k, v)| pod.labels.get(k) == Some(v)))
        })
        .collect();

    tracing::info!(
        services = ?service_names,
        pods = filtered.len(),
        "Discovered pods for target services"
    );

    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pod(name: &str, labels: &[(&str, &str)]) -> PodInfo {
        PodInfo {
            name: name.to_string(),
            namespace: "azra".to_string(),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            container_names: vec!["app".to_string()],
            is_ready: true,
            pod_ip: Some("10.0.0.1".to_string()),
        }
    }

    #[test]
    fn test_diverge_preview_label_selector() {
        assert_eq!(
            diverge_preview_label_selector("pr-123"),
            "divergedev.com/environment=pr-123,divergedev.com/role=preview"
        );
    }

    #[test]
    fn test_filter_diverge_preview_pods_excludes_baseline_other_env_and_unrelated() {
        let pods = vec![
            make_pod(
                "api-preview-pr-123",
                &[
                    ("app", "api"),
                    ("divergedev.com/environment", "pr-123"),
                    ("divergedev.com/role", "preview"),
                    ("divergedev.com/service", "api"),
                ],
            ),
            make_pod("api-baseline", &[("app", "api")]),
            make_pod(
                "api-baseline-labeled",
                &[
                    ("app", "api"),
                    ("divergedev.com/environment", "pr-123"),
                    ("divergedev.com/role", "baseline"),
                    ("divergedev.com/service", "api"),
                ],
            ),
            make_pod(
                "api-preview-pr-456",
                &[
                    ("app", "api"),
                    ("divergedev.com/environment", "pr-456"),
                    ("divergedev.com/role", "preview"),
                    ("divergedev.com/service", "api"),
                ],
            ),
            make_pod(
                "shell-bff-session-store-0",
                &[("app", "shell-bff-session-store")],
            ),
            make_pod(
                "worker-missing-role",
                &[("divergedev.com/environment", "pr-123")],
            ),
        ];

        let filtered = filter_diverge_preview_pods(pods, "pr-123", &[]);
        let names: Vec<&str> = filtered.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["api-preview-pr-123"]);
    }

    #[test]
    fn test_filter_diverge_preview_pods_filters_by_service_and_fails_closed() {
        let pods = vec![
            make_pod(
                "api-preview",
                &[
                    ("divergedev.com/environment", "pr-123"),
                    ("divergedev.com/role", "preview"),
                    ("divergedev.com/service", "api"),
                ],
            ),
            make_pod(
                "web-preview",
                &[
                    ("divergedev.com/environment", "pr-123"),
                    ("divergedev.com/role", "preview"),
                    ("divergedev.com/service", "web"),
                ],
            ),
            make_pod(
                "shell-bff-session-store-0",
                &[("app", "shell-bff-session-store")],
            ),
        ];

        let matched = filter_diverge_preview_pods(pods.clone(), "pr-123", &["api".to_string()]);
        assert_eq!(
            matched.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec!["api-preview"]
        );

        let unmatched = filter_diverge_preview_pods(pods, "pr-123", &["billing".to_string()]);
        assert!(unmatched.is_empty());
    }

    #[test]
    fn test_filter_diverge_preview_pods_without_service_labels_fails_closed_when_scoped() {
        let pods = vec![
            make_pod(
                "legacy-preview-pod",
                &[
                    ("divergedev.com/environment", "pr-123"),
                    ("divergedev.com/role", "preview"),
                ],
            ),
            make_pod(
                "legacy-other-env-pod",
                &[
                    ("divergedev.com/environment", "pr-999"),
                    ("divergedev.com/role", "preview"),
                ],
            ),
            make_pod("shell-bff-session-store-0", &[]),
        ];

        // Scoped to a service: fail closed when pods lack divergedev.com/service.
        assert!(
            filter_diverge_preview_pods(pods.clone(), "pr-123", &["api".to_string()]).is_empty()
        );

        // Unscoped (empty service list): still returns preview pods for the env only.
        let filtered = filter_diverge_preview_pods(pods, "pr-123", &[]);
        let names: Vec<&str> = filtered.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["legacy-preview-pod"]);
    }

    #[test]
    fn test_filter_diverge_preview_pods_zero_match_returns_empty() {
        let pods = vec![
            make_pod("api-baseline", &[("app", "api")]),
            make_pod(
                "shell-bff-session-store-0",
                &[("app", "shell-bff-session-store")],
            ),
        ];

        assert!(filter_diverge_preview_pods(pods, "pr-123", &[]).is_empty());
        assert!(filter_diverge_preview_pods(vec![], "pr-123", &["api".to_string()]).is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_discover_pods() {
        let client = Client::try_default().await.unwrap();
        let pods = discover_pods(&client, "default").await.unwrap();
        println!("Pods: {:?}", pods);
    }
}
