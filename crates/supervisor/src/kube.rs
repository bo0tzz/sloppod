//! Where the session's Kubernetes clients reach the API server (ADR 11 and 17, 2026-12-10): `~/.kube/config` while it
//! holds a `kube` grant, and the in-cluster path in every pod, for tools that only read that. Neither is a credential:
//! the token is a placeholder its kube listener replaces, and the CA is the runtime's, which the pod trusts already.

use std::path::{Path, PathBuf};

use sloppod_protocol::link::KubeConfig;

/// The token every file holds; the kube listener puts the session's own in its place, outside the pod.
pub const PLACEHOLDER: &str = "sloppod-placeholder-the-listener-replaces";

/// Where in-cluster clients look, an `emptyDir` the pod mounts for the supervisor to fill.
pub const IN_CLUSTER: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The first line of a kubeconfig the supervisor wrote, by which it knows one it may replace or remove.
const MARKER: &str =
    "# Written by sloppod: the session's Kubernetes access through its kube listener.";

pub fn kubeconfig_path(home: &Path) -> PathBuf {
    home.join(".kube").join("config")
}

/// The tool fragment that comes with the capability (ADR 12): kubectl in mise's global config, which `mise install`
/// installs (through the tool store where there is one). A suggestion, not a gate: the access works with any client.
pub fn tool_fragment_path(home: &Path) -> PathBuf {
    home.join(".config")
        .join("mise")
        .join("conf.d")
        .join("sloppod-kube.toml")
}

const FRAGMENT_MARKER: &str = "# Written by sloppod with the session's Kubernetes access.";
const TOOL_FRAGMENT: &str = concat!(
    "# Written by sloppod with the session's Kubernetes access.",
    "\n[tools]\nkubectl = \"latest\"\n"
);

/// Whether the file at `path` is sloppod's to write or remove: missing, or starting with `marker`.
fn ours(path: &Path, marker: &str) -> std::io::Result<bool> {
    match std::fs::read_to_string(path) {
        Ok(existing) => Ok(existing.starts_with(marker)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

/// A kubeconfig for `config`, trusting the CA at `ca`. Its strings are written as JSON strings, which YAML reads as
/// strings whatever they hold: a namespace `true` or `123` stays one.
pub fn kubeconfig(config: &KubeConfig, ca: &Path) -> String {
    let quote = |s: &str| serde_json::Value::from(s).to_string();
    let namespace = config
        .namespace
        .as_ref()
        .map(|ns| format!("\n    namespace: {}", quote(ns)))
        .unwrap_or_default();
    format!(
        "{MARKER}\napiVersion: v1\nkind: Config\nclusters:\n- name: sloppod\n  cluster:\n    server: {}\n    \
         certificate-authority: {}\nusers:\n- name: sloppod\n  user:\n    token: {PLACEHOLDER}\ncontexts:\n- name: \
         sloppod\n  context:\n    cluster: sloppod\n    user: sloppod{namespace}\ncurrent-context: sloppod\n",
        quote(&config.server),
        quote(&ca.display().to_string()),
    )
}

/// Writes `~/.kube/config` for `config`, or removes the one sloppod wrote when the session has no access now. A file
/// that isn't sloppod's is left alone.
pub fn write_kubeconfig(home: &Path, config: Option<&KubeConfig>, ca: &Path) -> anyhow::Result<()> {
    let path = kubeconfig_path(home);
    if !ours(&path, MARKER)? {
        tracing::info!(path = %path.display(), "leaving a kubeconfig that isn't sloppod's");
        return Ok(());
    }
    let fragment = tool_fragment_path(home);
    match config {
        Some(config) => {
            std::fs::create_dir_all(path.parent().expect("a parent"))?;
            std::fs::write(&path, kubeconfig(config, ca))?;
        }
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        },
    }
    if !ours(&fragment, FRAGMENT_MARKER)? {
        tracing::info!(path = %fragment.display(), "leaving a mise config that isn't sloppod's");
        return Ok(());
    }
    match config.filter(|c| c.live) {
        Some(_) => {
            std::fs::create_dir_all(fragment.parent().expect("a parent"))?;
            std::fs::write(&fragment, TOOL_FRAGMENT)?;
        }
        None => match std::fs::remove_file(&fragment) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        },
    }
    Ok(())
}

/// Fills the in-cluster path, where the pod mounts it: the runtime's CA as `ca.crt`, the placeholder as `token`, and
/// the namespace.
pub fn write_in_cluster(dir: &Path, ca_pem: &str, namespace: Option<&str>) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    std::fs::write(dir.join("ca.crt"), ca_pem)?;
    std::fs::write(dir.join("token"), PLACEHOLDER)?;
    write_in_cluster_namespace(dir, namespace)
}

/// The in-cluster namespace file, rewritten as the session's grants change: the first grant's namespace, or `default`.
pub fn write_in_cluster_namespace(dir: &Path, namespace: Option<&str>) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    std::fs::write(dir.join("namespace"), namespace.unwrap_or("default"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mise_config_of_the_user_s_own_at_the_fragment_s_path_is_left_alone() {
        assert!(TOOL_FRAGMENT.starts_with(FRAGMENT_MARKER));
        let home = std::env::temp_dir().join(format!("kube-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let fragment = tool_fragment_path(&home);
        std::fs::create_dir_all(fragment.parent().unwrap()).unwrap();
        std::fs::write(&fragment, "[tools]\nhelm = \"3\"\n").unwrap();
        let config = KubeConfig {
            server: "https://kubernetes.default.svc.cluster.local".into(),
            namespace: None,
            live: true,
        };
        write_kubeconfig(&home, Some(&config), Path::new("/ca")).unwrap();
        assert!(kubeconfig_path(&home).exists());
        assert_eq!(
            std::fs::read_to_string(&fragment).unwrap(),
            "[tools]\nhelm = \"3\"\n"
        );
        write_kubeconfig(&home, None, Path::new("/ca")).unwrap();
        assert!(fragment.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_namespace_that_looks_like_a_number_stays_a_string() {
        for ns in ["123", "true", "null"] {
            let config = KubeConfig {
                server: "https://kubernetes.default.svc.cluster.local".into(),
                namespace: Some(ns.into()),
                live: true,
            };
            let parsed: serde_json::Value =
                serde_norway::from_str(&kubeconfig(&config, Path::new("/w/ca.crt"))).unwrap();
            assert_eq!(parsed["contexts"][0]["context"]["namespace"], ns);
            assert_eq!(
                parsed["clusters"][0]["cluster"]["certificate-authority"],
                "/w/ca.crt"
            );
        }
    }

    #[test]
    fn writes_and_removes_only_its_own_kubeconfig() {
        let home = std::env::temp_dir().join(format!("kube-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let config = KubeConfig {
            server: "https://kubernetes.default.svc.cluster.local".into(),
            namespace: Some("app".into()),
            live: true,
        };
        write_kubeconfig(&home, Some(&config), Path::new("/w/.sloppod/ca.crt")).unwrap();
        let written = std::fs::read_to_string(kubeconfig_path(&home)).unwrap();
        assert!(written.contains("server: \"https://kubernetes.default.svc.cluster.local\""));
        assert!(written.contains("certificate-authority: \"/w/.sloppod/ca.crt\""));
        assert!(written.contains(&format!("token: {PLACEHOLDER}")));
        assert!(written.contains("namespace: \"app\""));
        assert!(
            std::fs::read_to_string(tool_fragment_path(&home))
                .unwrap()
                .contains("kubectl")
        );
        // Without a grant the file stays, for one made through another replica, but kubectl doesn't come with it.
        let idle = KubeConfig {
            live: false,
            ..config.clone()
        };
        write_kubeconfig(&home, Some(&idle), Path::new("/w/.sloppod/ca.crt")).unwrap();
        assert!(kubeconfig_path(&home).exists());
        assert!(!tool_fragment_path(&home).exists());
        write_kubeconfig(&home, None, Path::new("/ca")).unwrap();
        assert!(!kubeconfig_path(&home).exists());
        assert!(!tool_fragment_path(&home).exists());
        std::fs::write(kubeconfig_path(&home), "apiVersion: v1\n").unwrap();
        write_kubeconfig(&home, Some(&config), Path::new("/ca")).unwrap();
        assert_eq!(
            std::fs::read_to_string(kubeconfig_path(&home)).unwrap(),
            "apiVersion: v1\n"
        );
        let dir = home.join("sa");
        std::fs::create_dir_all(&dir).unwrap();
        write_in_cluster(&dir, "CA", None).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("token")).unwrap(),
            PLACEHOLDER
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("namespace")).unwrap(),
            "default"
        );
        write_in_cluster_namespace(&dir, Some("app")).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("namespace")).unwrap(),
            "app"
        );
        write_in_cluster_namespace(&dir, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("namespace")).unwrap(),
            "default"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
}
