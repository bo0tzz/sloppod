//! Endpoint models (#461): the providers registered for them, and the model answers streaming through the runtime.
//! Proxying sessions' requests to them stays in the runtime.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use sloppod_contracts::{
    Grant, ModelProvider, ModelTarget, OfferedModel, SessionContext, capability,
};
use tokio::sync::Notify;

/// How an endpoint's model is named wherever a model is chosen: `endpoint:<location>:<model>`, the location naming the
/// endpoint in its provider's terms (an endpoint credential's id, a LiteLLM proxy).
pub const ID_PREFIX: &str = "endpoint:";

/// One of an endpoint's models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointModel {
    pub location: String,
    pub model: String,
}

impl EndpointModel {
    /// The model a value names, if it's an endpoint's. A location never has a `:`; a model's name may.
    pub fn parse(value: &str) -> Option<Self> {
        let (location, model) = value.strip_prefix(ID_PREFIX)?.split_once(':')?;
        if location.is_empty() || model.is_empty() {
            return None;
        }
        Some(Self {
            location: location.to_owned(),
            model: model.to_owned(),
        })
    }

    /// How it's named wherever a model is chosen.
    pub fn id(&self) -> String {
        format!("{ID_PREFIX}{}:{}", self.location, self.model)
    }
}

/// The model providers registered (ADR 7): the owner's own endpoints, and the LiteLLM operator's proxies where the
/// deployment watches them. Everything the core does with endpoint models goes through here, by location.
#[derive(Default)]
pub struct Providers(Vec<Arc<dyn ModelProvider>>);

impl Providers {
    pub fn register(&mut self, provider: Arc<dyn ModelProvider>) {
        self.0.push(provider);
    }

    fn of_location(&self, location: &str) -> Option<&Arc<dyn ModelProvider>> {
        self.0.iter().find(|p| p.owns(location))
    }

    /// The location a session's endpoint grant names. A grant made before grants carried one names the endpoint
    /// credential it's for.
    pub fn location(grant: &Grant) -> Option<String> {
        grant.param("location").map(str::to_owned).or_else(|| {
            sloppod_accounts::credentials::accounts(grant)?
                .first()
                .map(|id| (*id).to_owned())
        })
    }

    fn of_grant(&self, grant: &Grant) -> Option<&Arc<dyn ModelProvider>> {
        self.of_location(&Self::location(grant)?)
    }

    /// The models every provider offers the owner. A provider that fails to say is left out, and logged.
    pub async fn offered(&self, owner: &str) -> Vec<OfferedModel> {
        let mut offered = Vec::new();
        for provider in &self.0 {
            match provider.models(owner).await {
                Ok(models) => offered.extend(models),
                Err(e) => {
                    tracing::warn!(provider = %provider.manifest().name, error = %e.0, "listing an endpoint provider's models")
                }
            }
        }
        offered
    }

    /// The context window of the endpoint model `value` (its id) in tokens, when its provider knows it: a LiteLLM
    /// model's `maxInputTokens`, or the one given with an endpoint credential.
    pub async fn context_window(&self, owner: &str, value: &str) -> Option<u64> {
        self.offered(owner)
            .await
            .into_iter()
            .find(|m| m.value == value)
            .and_then(|m| m.info["maxInputTokens"].as_u64())
    }

    /// Which endpoint model `value` is: one named by its id, which has to be offered to the owner, or by its bare
    /// name when exactly one endpoint offered to them serves a model of that name. `None` for any other value, which
    /// is a model of the agent's own; an error, for the user or agent, for one that can't be used.
    pub async fn resolve(&self, owner: &str, value: &str) -> Result<Option<EndpointModel>, String> {
        let offered = self.offered(owner).await;
        if let Some(wanted) = EndpointModel::parse(value) {
            return if offered.iter().any(|m| m.value == value) {
                Ok(Some(wanted))
            } else {
                Err(format!(
                    "{} isn't a model of an endpoint you have (any more)",
                    wanted.model
                ))
            };
        }
        if value.starts_with(ID_PREFIX) {
            return Err(format!("{value} isn't an endpoint model's id"));
        }
        let matching: Vec<EndpointModel> = offered
            .iter()
            .filter(|m| m.model == value)
            .filter_map(|m| EndpointModel::parse(&m.value))
            .collect();
        match matching.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            _ => Err(format!(
                "more than one of your endpoints serves {value}; name it by its id (endpoint:<endpoint>:{value})"
            )),
        }
    }

    /// The `endpoint` grant a session of the owner's on `model` gets (#461).
    pub async fn grant(
        &self,
        owner: &str,
        model: &EndpointModel,
    ) -> anyhow::Result<Result<Grant, String>> {
        let Some(provider) = self.of_location(&model.location) else {
            return Ok(Err(format!(
                "{} isn't an endpoint you have",
                model.location
            )));
        };
        Ok(provider
            .grant(owner, &model.location, &model.model)
            .await
            .map_err(|e| anyhow::anyhow!(e.0))?
            .map(|mut params| {
                params["location"] = json!(model.location);
                Grant::new(capability::ENDPOINT, params)
            }))
    }

    /// Makes ready what the session's endpoint grant needs, e.g. a key minted for it.
    pub async fn provision(&self, session: &SessionContext) -> anyhow::Result<()> {
        for grant in session
            .grants
            .iter()
            .filter(|g| g.capability == capability::ENDPOINT)
        {
            if let Some(provider) = self.of_grant(grant) {
                provider
                    .provision(session, grant)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.0))?;
            }
        }
        Ok(())
    }

    /// Removes what provisioning made for these grants of a session's. Every grant is tried; the first failure is
    /// returned, so a purge tries again, and the sweep is the backstop for the rest.
    pub async fn release(&self, session_id: &str, grants: &[Grant]) -> anyhow::Result<()> {
        let mut failed = None;
        for grant in grants
            .iter()
            .filter(|g| g.capability == capability::ENDPOINT)
        {
            if let Some(provider) = self.of_grant(grant)
                && let Err(e) = provider.release(session_id, grant).await
            {
                tracing::warn!(session = session_id, error = %e.0, "releasing a session's endpoint key");
                failed.get_or_insert(anyhow::anyhow!(e.0));
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Has every provider remove what it made for sessions that don't hold it any more (`keep`: each endpoint grant
    /// still held, by session id).
    pub async fn sweep(&self, keep: &[(String, Grant)]) {
        for provider in &self.0 {
            if let Err(e) = provider.sweep(keep).await {
                tracing::warn!(provider = %provider.manifest().name, error = %e.0, "sweeping endpoint keys no session holds");
            }
        }
    }

    /// Where the session's model requests go, and with which key.
    pub async fn target(&self, session: &SessionContext) -> anyhow::Result<Option<ModelTarget>> {
        let Some(grant) = session
            .grants
            .iter()
            .find(|g| g.capability == capability::ENDPOINT)
        else {
            return Ok(None);
        };
        let Some(provider) = self.of_grant(grant) else {
            return Ok(None);
        };
        provider
            .target(session, grant)
            .await
            .map_err(|e| anyhow::anyhow!(e.0))
    }
}

/// The model inference streams in flight through the runtime, so a runtime that's stopping can let them finish.
#[derive(Default)]
pub struct Streams {
    open: AtomicUsize,
    draining: AtomicBool,
    closed: Notify,
}

/// One stream in flight, counted until it's dropped: when the answer has been sent, or the session went away.
pub struct InFlight(Arc<Streams>);

impl Drop for InFlight {
    fn drop(&mut self) {
        if self.0.open.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.closed.notify_waiters();
        }
    }
}

impl Streams {
    /// Counts a new stream, unless the runtime is stopping: then the request is refused, and the agent tries it
    /// again, against the runtime that comes up next.
    pub fn enter(self: &Arc<Self>) -> Option<InFlight> {
        if self.draining.load(Ordering::SeqCst) {
            return None;
        }
        self.open.fetch_add(1, Ordering::SeqCst);
        Some(InFlight(self.clone()))
    }

    pub fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Stops taking new streams and waits for those in flight to finish, for up to `bound`. Says how many were
    /// still open when it gave up waiting.
    pub async fn drain(&self, bound: Duration) -> usize {
        self.draining.store(true, Ordering::SeqCst);
        let finished = async {
            loop {
                let closed = self.closed.notified();
                if self.open() == 0 {
                    return;
                }
                closed.await;
            }
        };
        let _ = tokio::time::timeout(bound, finished).await;
        self.open()
    }
}
