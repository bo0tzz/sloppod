//! The `namespace` capability (ADR 13, 2026-12-22): a namespace of the session's own for its workloads, with the
//! quota its grant carries. Its access is a binding of the chart's namespace level, made and judged as a `kube` grant's
//! is (`kube_access`); this is what's its own: the quota, the grant's params, and the objects the namespace is made of.

use serde_json::{Value, json};
use sloppod_contracts::{Grant, capability};

/// Every session namespace's name starts so; the chart's admission policies hold the runtime to such names.
pub const PREFIX: &str = "sloppod-s-";

/// The level a `namespace` grant binds, named so in its params: not one of `kube.levels`, so no `kube` grant names it.
pub const LEVEL: &str = "namespace";

/// The label that names a namespace's session, which the chart's admission policy requires.
pub const SESSION_LABEL: &str = "sloppod.dev/session";

/// The session's namespace: its whole id, since a UUIDv7's first digits are its creation time (ADR 13).
pub fn name(session: &str) -> String {
    format!("{PREFIX}{session}")
}

/// The quota's parts, in the order they're shown.
const PARTS: [&str; 4] = ["cpu", "memory", "storage", "pods"];

/// A namespace's quota: each part as given (a Kubernetes quantity, `pods` a count) and its value, to compare.
#[derive(Debug, Clone, PartialEq)]
pub struct Quota {
    given: [String; 4],
    values: [f64; 4],
}

/// A Kubernetes quantity's value, in its unit: `500m` is 0.5, `4Gi` is 4 × 2³⁰, `2` is 2.
pub fn quantity(text: &str) -> Option<f64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    if number.is_empty() || number.starts_with('.') || number.ends_with('.') {
        return None;
    }
    let number: f64 = number.parse().ok()?;
    let scale = match suffix {
        "" => 1.0,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "Ki" => 1024f64,
        "Mi" => 1024f64.powi(2),
        "Gi" => 1024f64.powi(3),
        "Ti" => 1024f64.powi(4),
        "Pi" => 1024f64.powi(5),
        _ => return None,
    };
    Some(number * scale)
}

impl Quota {
    /// A quota from `cpu=2,memory=4Gi,storage=10Gi,pods=10`, as the chart gives it; every part named.
    pub fn from_spec(spec: &str) -> Result<Quota, String> {
        let mut object = serde_json::Map::new();
        for pair in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| format!("`{pair}` isn't `part=amount`"))?;
            object.insert(key.trim().to_owned(), json!(value.trim()));
        }
        for part in PARTS {
            if !object.contains_key(part) {
                return Err(format!("the quota `{spec}` doesn't name `{part}`"));
            }
        }
        Quota::parse(&Value::Object(object), None)
    }

    /// The quota `value` asks for, `{cpu?, memory?, storage?, pods?}`, with what it leaves out from `defaults`.
    pub fn parse(value: &Value, defaults: Option<&Quota>) -> Result<Quota, String> {
        let object = match value {
            Value::Null => serde_json::Map::new(),
            Value::Object(object) => object.clone(),
            _ => return Err("`quota` is {cpu, memory, storage, pods}".into()),
        };
        if let Some(other) = object.keys().find(|k| !PARTS.contains(&k.as_str())) {
            return Err(format!(
                "`quota` has `cpu`, `memory`, `storage` and `pods`, not `{other}`"
            ));
        }
        let mut given: [String; 4] = Default::default();
        let mut values = [0.0; 4];
        for (i, part) in PARTS.iter().enumerate() {
            let text = match (object.get(*part), defaults) {
                (Some(Value::String(text)), _) => text.trim().to_owned(),
                (Some(Value::Number(n)), _) => n.to_string(),
                (Some(_), _) => {
                    return Err(format!(
                        "`quota.{part}` is a Kubernetes quantity, e.g. \"2\", \"500m\" or \"4Gi\""
                    ));
                }
                (None, Some(defaults)) => defaults.given[i].clone(),
                (None, None) => return Err(format!("`quota.{part}` is missing")),
            };
            let value = quantity(&text).filter(|v| *v > 0.0).ok_or_else(|| {
                format!("`quota.{part}` is a Kubernetes quantity above none, e.g. \"2\", \"500m\" or \"4Gi\", not {text:?}")
            })?;
            if *part == "pods" && value.fract() != 0.0 {
                return Err(format!("`quota.pods` is a whole number, not {text:?}"));
            }
            given[i] = text;
            values[i] = value;
        }
        Ok(Quota { given, values })
    }

    /// The first part of this quota above `max`'s, if one is.
    pub fn over<'a>(&self, max: &'a Quota) -> Option<(&'static str, &'a str)> {
        (0..PARTS.len())
            .find(|&i| self.values[i] > max.values[i])
            .map(|i| (PARTS[i], max.given[i].as_str()))
    }

    pub fn get(&self, part: &str) -> &str {
        PARTS
            .iter()
            .position(|p| *p == part)
            .map_or("", |i| self.given[i].as_str())
    }

    pub fn to_json(&self) -> Value {
        Value::Object(
            PARTS
                .iter()
                .zip(&self.given)
                .map(|(part, given)| ((*part).to_owned(), json!(given)))
                .collect(),
        )
    }

    /// In words: "2 CPUs, 4Gi of memory, 10Gi of storage and 10 pods".
    pub fn words(&self) -> String {
        format!(
            "{} CPU, {} of memory, {} of storage and {} pods",
            self.given[0], self.given[1], self.given[2], self.given[3]
        )
    }

    /// The ResourceQuota's `hard` for it (ADR 13): requests and limits of CPU and memory, volume claims' storage and
    /// containers' own disks each at `storage`, and the pods.
    pub fn hard(&self) -> Value {
        json!({
            "requests.cpu": self.get("cpu"),
            "limits.cpu": self.get("cpu"),
            "requests.memory": self.get("memory"),
            "limits.memory": self.get("memory"),
            "requests.storage": self.get("storage"),
            "limits.ephemeral-storage": self.get("storage"),
            "pods": self.get("pods"),
        })
    }
}

/// The operator's settings for the capability, from chart values (`namespace.*`).
#[derive(Debug, Clone)]
pub struct Settings {
    /// The ClusterRole the namespace level binds.
    pub cluster_role: String,
    /// The quota a grant gets when it names none, and the most it may ask for.
    pub default: Quota,
    pub max: Quota,
    /// Each container's default request and limit, as the LimitRange gives them: `cpu`, `memory`,
    /// `ephemeral-storage`.
    pub default_request: Value,
    pub default_limit: Value,
}

/// `cpu=100m,memory=128Mi` as a container's resources, each part a quantity.
pub fn resources(spec: &str) -> Result<Value, String> {
    let mut object = serde_json::Map::new();
    for pair in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("`{pair}` isn't `resource=amount`"))?;
        if quantity(value).is_none() {
            return Err(format!("`{value}` isn't a Kubernetes quantity"));
        }
        object.insert(key.trim().to_owned(), json!(value.trim()));
    }
    Ok(Value::Object(object))
}

/// The `namespace` grant `params` ask for, checked and as it's stored: the session's namespace, the quota asked for
/// (for the parts it leaves out, those of the quota `held` now, or else the default's) within the deployment's maximum,
/// and the binding it's made of.
pub fn check(
    settings: Option<&Settings>,
    session: &str,
    params: &Value,
    held: Option<&Value>,
) -> Result<Grant, String> {
    let Some(settings) = settings else {
        return Err("a namespace of the session's own isn't offered on this deployment".into());
    };
    if let Some(other) = params
        .as_object()
        .and_then(|o| o.keys().find(|k| *k != "quota" && *k != "checked"))
    {
        return Err(format!(
            "a `namespace` grant's params are {{quota}}, not `{other}`"
        ));
    }
    let base = held.and_then(quota);
    let quota = Quota::parse(
        &params["quota"],
        Some(base.as_ref().unwrap_or(&settings.default)),
    )?;
    if let Some((part, max)) = quota.over(&settings.max) {
        return Err(format!(
            "`quota.{part}` is at most {max} on this deployment"
        ));
    }
    let namespace = name(session);
    Ok(Grant::new(
        capability::NAMESPACE,
        json!({
            "namespace": namespace,
            "quota": quota.to_json(),
            "level": LEVEL,
            "cluster_role": settings.cluster_role,
            "namespaces": [namespace],
            "own": true,
        }),
    ))
}

/// Whether a stored `namespace` grant's quota is within the deployment's default, which a standing approval may cover
/// (ADR 13); one above it, or one that can't be read, waits for a person.
pub fn within_default(settings: Option<&Settings>, params: &Value) -> bool {
    match (settings, Quota::parse(&params["quota"], None)) {
        (Some(settings), Ok(quota)) => quota.over(&settings.default).is_none(),
        _ => false,
    }
}

/// A stored `namespace` grant's quota.
pub fn quota(params: &Value) -> Option<Quota> {
    Quota::parse(&params["quota"], None).ok()
}

/// A `namespace` grant in words, for its owner and its agent.
pub fn describe(params: &Value) -> String {
    let namespace = params["namespace"].as_str().unwrap_or("?");
    let quota = quota(params).map_or_else(|| "?".to_owned(), |q| q.words());
    format!(
        "A namespace of its own, {namespace}, for workloads such as a throwaway database: pods, Services, Jobs, volume \
         claims and the like, through kubectl (`~/.kube/config`, whose namespace it is) with no token in the pod; at \
         most {quota} in all, and containers that set no resources get small defaults. Its pods reach only each other \
         and cluster DNS; this session reaches them by their Services' names. No NetworkPolicy, Ingress, or Service \
         other than ClusterIP. Pods must meet PodSecurity `restricted`, so plain `kubectl run` is refused: give each \
         container a securityContext with `runAsNonRoot` and a non-root `runAsUser`, `allowPrivilegeEscalation: false`, \
         `capabilities: {{drop: [ALL]}}` and `seccompProfile: {{type: RuntimeDefault}}` (images that must start as root \
         won't run). Ask for more or less with `request_grant` (`namespace`, {{\"quota\": {{...}}}}); \
         parking keeps it, and it goes when the grant does."
    )
}

/// The namespace itself (ADR 13): labelled with its session, PodSecurity `restricted` enforced and warned (ADR 13, 2026-12-22).
pub fn namespace_object(session: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Namespace",
        "metadata": {
            "name": name(session),
            "labels": {
                SESSION_LABEL: session,
                "pod-security.kubernetes.io/enforce": "restricted",
                "pod-security.kubernetes.io/warn": "restricted",
            },
        },
    })
}

/// The namespace's ResourceQuota for `quota`.
pub fn quota_object(session: &str, quota: &Quota) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "ResourceQuota",
        "metadata": {"name": "sloppod", "namespace": name(session)},
        "spec": {"hard": quota.hard()},
    })
}

/// The namespace's LimitRange: each container's defaults, so a pod that sets none isn't refused by the quota.
pub fn limit_range_object(session: &str, settings: &Settings) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "LimitRange",
        "metadata": {"name": "sloppod", "namespace": name(session)},
        "spec": {"limits": [{
            "type": "Container",
            "defaultRequest": settings.default_request,
            "default": settings.default_limit,
        }]},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            cluster_role: "sloppod-namespace".into(),
            default: Quota::from_spec("cpu=2,memory=4Gi,storage=10Gi,pods=10").unwrap(),
            max: Quota::from_spec("cpu=8,memory=16Gi,storage=50Gi,pods=50").unwrap(),
            default_request: resources("cpu=100m,memory=128Mi").unwrap(),
            default_limit: resources("cpu=500m,memory=512Mi").unwrap(),
        }
    }

    #[test]
    fn quantities_read_as_kubernetes_writes_them() {
        assert_eq!(quantity("500m"), Some(0.5));
        assert_eq!(quantity("2"), Some(2.0));
        assert_eq!(quantity("1.5Gi"), Some(1.5 * 1024f64.powi(3)));
        assert_eq!(quantity("4G"), Some(4e9));
        for bad in ["", "Gi", "4 Gi", "4gb", "-1", ".5", "4."] {
            assert_eq!(quantity(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_grant_takes_the_default_for_what_it_leaves_out_and_stays_within_the_max() {
        let s = settings();
        let grant = check(Some(&s), "abc", &json!({"quota": {"memory": "8Gi"}}), None).unwrap();
        assert_eq!(grant.capability, "namespace");
        assert_eq!(grant.params["namespace"], "sloppod-s-abc");
        assert_eq!(grant.params["namespaces"], json!(["sloppod-s-abc"]));
        assert_eq!(
            grant.params["quota"],
            json!({"cpu": "2", "memory": "8Gi", "storage": "10Gi", "pods": "10"})
        );
        assert!(!within_default(Some(&s), &grant.params));
        let plain = check(Some(&s), "abc", &json!({}), None).unwrap();
        assert!(within_default(Some(&s), &plain.params));
        assert!(within_default(
            Some(&s),
            &check(Some(&s), "abc", &json!({"quota": {"cpu": "500m"}}), None)
                .unwrap()
                .params
        ));
        let over = check(Some(&s), "abc", &json!({"quota": {"memory": "17Gi"}}), None).unwrap_err();
        assert!(
            over.contains("quota.memory") && over.contains("16Gi"),
            "{over}"
        );
        assert!(check(Some(&s), "abc", &json!({"quota": {"disk": "1Gi"}}), None).is_err());
        assert!(check(Some(&s), "abc", &json!({"quota": {"pods": "1.5"}}), None).is_err());
        assert!(check(Some(&s), "abc", &json!({"quota": {"cpu": "0"}}), None).is_err());
        assert!(check(Some(&s), "abc", &json!({"level": "admin"}), None).is_err());
        assert!(check(None, "abc", &json!({}), None).is_err());
        // Asked again with one part, it keeps the others it holds.
        let raised = check(
            Some(&s),
            "abc",
            &json!({"quota": {"pods": "20"}}),
            Some(&grant.params),
        )
        .unwrap();
        assert_eq!(
            raised.params["quota"],
            json!({"cpu": "2", "memory": "8Gi", "storage": "10Gi", "pods": "20"})
        );
    }

    #[test]
    fn the_quota_bounds_requests_limits_claims_and_pods() {
        let quota = Quota::from_spec("cpu=2,memory=4Gi,storage=10Gi,pods=10").unwrap();
        assert_eq!(
            quota_object("abc", &quota)["spec"]["hard"],
            json!({
                "requests.cpu": "2", "limits.cpu": "2", "requests.memory": "4Gi", "limits.memory": "4Gi",
                "requests.storage": "10Gi", "limits.ephemeral-storage": "10Gi", "pods": "10",
            })
        );
        assert!(Quota::from_spec("cpu=2,memory=4Gi").is_err());
        let ns = namespace_object("abc");
        assert_eq!(
            ns["metadata"]["labels"]["pod-security.kubernetes.io/enforce"],
            "restricted"
        );
        assert_eq!(ns["metadata"]["labels"][SESSION_LABEL], "abc");
    }
}
