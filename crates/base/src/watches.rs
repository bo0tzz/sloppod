//! Watching an operator's resources, for the extensions that read them (the LiteLLM operator's models, ToolHive's MCP
//! servers): a missing operator is said once and looked for again every 10 minutes, so installing it later needs no
//! restart.

use std::time::Duration;

use futures::StreamExt;
use kube::api::{Api, ApiResource, DynamicObject};
use kube::runtime::reflector::{self, Store};
use kube::runtime::{WatchStreamExt, watcher};

/// An operator, as its absence is told.
pub struct Operator {
    pub name: &'static str,
    /// What there's none of without it, e.g. `LiteLLM models`.
    pub offers: &'static str,
}

/// How long a watch whose resources aren't there waits before looking again: the operator may be installed later.
pub const LOOK_AGAIN: Duration = Duration::from_secs(600);

/// What listing a kind of resource says about watching it.
#[derive(Debug, PartialEq)]
pub enum Found {
    /// It's there: watch it.
    Yes,
    /// Not installed (404) or not allowed (403): look again later, quietly.
    Absent(String),
    /// Something else went wrong; the watch's own retries cover it.
    Error,
}

/// Why the operator's resources can't be had at all, if that's what an error says: they aren't installed (404), or the
/// runtime may not read them (403).
pub fn absent(e: &kube::Error, operator: &Operator) -> Option<String> {
    let Operator { name, offers } = operator;
    match e {
        kube::Error::Api(e) if e.code == 404 => Some(format!("{name} CRDs not found; no {offers}")),
        kube::Error::Api(e) if e.code == 403 => Some(format!(
            "not allowed to read the {name}'s resources; no {offers}"
        )),
        _ => None,
    }
}

pub fn found(
    listed: &kube::Result<kube::core::ObjectList<DynamicObject>>,
    operator: &Operator,
) -> Found {
    match listed {
        Ok(_) => Found::Yes,
        Err(e) => absent(e, operator).map_or(Found::Error, Found::Absent),
    }
}

/// Watches one kind of the operator's resources in one namespace. Where the operator isn't installed (or the runtime
/// may not read its resources there), it says so once, at info, and looks again every 10 minutes, quietly.
pub fn watch(
    api: Api<DynamicObject>,
    kind: &ApiResource,
    what: &'static str,
    operator: &'static Operator,
) -> Store<DynamicObject> {
    let writer = reflector::store::Writer::new(kind.clone());
    let store = writer.as_reader();
    tokio::spawn(async move {
        let mut told = false;
        loop {
            match found(
                &api.list(&kube::api::ListParams::default().limit(1)).await,
                operator,
            ) {
                Found::Yes | Found::Error => break,
                Found::Absent(why) => {
                    if !told {
                        tracing::info!(what, "{why}");
                        told = true;
                    }
                    tokio::time::sleep(LOOK_AGAIN).await;
                }
            }
        }
        if told {
            tracing::info!(what, "{} resources found; watching them", operator.name);
        }
        let stream = reflector::reflector(writer, watcher(api, watcher::Config::default()))
            .default_backoff()
            .applied_objects();
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            if let Err(e) = event {
                tracing::warn!(error = %e, what, "{} watch", operator.name);
            }
        }
    });
    store
}
