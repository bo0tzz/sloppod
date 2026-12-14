//! Which runtime replica the pod talks to (ADR 38). The link connects to the Service, and goes where a `Redirect` sends
//! it; once linked, the pod's other traffic to the runtime (the local proxy, transcript fetches, streams dialled back)
//! goes to the replica the link is on, where its session lives, and to the Service again while the link is down.

use std::sync::{Arc, RwLock};

/// How many redirects in a row are followed at once, before the link has been answered; after that, the link tries the
/// Service again after a pause, so two replicas that each think the other owns the session don't spin.
const REDIRECTS_AT_ONCE: u32 = 3;

/// The runtime as the pod reaches it: the Service, and the replica the link is on while there is one.
#[derive(Clone)]
pub struct Runtime {
    service: String,
    linked: Arc<RwLock<Option<String>>>,
}

impl Runtime {
    pub fn new(service: &str) -> Self {
        Self {
            service: service.trim_end_matches('/').to_owned(),
            linked: Arc::default(),
        }
    }

    /// The Service, where every link starts.
    pub fn service(&self) -> &str {
        &self.service
    }

    /// Where the pod's traffic goes now: the replica the link is on, else the Service.
    pub fn url(&self) -> String {
        self.linked
            .read()
            .expect("runtime lock")
            .clone()
            .unwrap_or_else(|| self.service.clone())
    }

    /// The link was answered by the replica at `address`; `None` from one that doesn't say, whose traffic goes through
    /// the Service.
    pub fn link(&self, address: Option<&str>) {
        let address = address.and_then(|a| match checked(a) {
            Ok(address) => Some(address),
            Err(e) => {
                tracing::warn!(address = a, error = %e, "the runtime replica's address; using the Service");
                None
            }
        });
        *self.linked.write().expect("runtime lock") = address;
    }

    /// The link is down.
    pub fn unlink(&self) {
        *self.linked.write().expect("runtime lock") = None;
    }
}

/// A replica's address as the runtime gives it: an `http` or `https` URL of a host, without a path.
pub fn checked(address: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(address)?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https"),
        "not http or https"
    );
    anyhow::ensure!(url.host().is_some(), "no host");
    anyhow::ensure!(
        url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
        "it has a path"
    );
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "it has credentials"
    );
    Ok(address.trim_end_matches('/').to_owned())
}

/// Where a stream the runtime asked for is dialled back (ADR 38): to `to`, the replica that holds the request for it, or
/// to where the pod's traffic goes now when the runtime names none, or something that's no replica's address.
pub fn dial_back_to(to: Option<&str>, runtime: &Runtime) -> String {
    match to.map(checked) {
        Some(Ok(to)) => to,
        Some(Err(e)) => {
            tracing::warn!(to, error = %e, "a stream's dial-back address; dialling the linked replica");
            runtime.url()
        }
        None => runtime.url(),
    }
}

/// Follows redirects: at once, up to [`REDIRECTS_AT_ONCE`] in a row before a link is answered.
#[derive(Default)]
pub struct Redirects {
    in_a_row: u32,
}

impl Redirects {
    /// A link was redirected to `address`: where the next link goes at once, or `None` when it's to try the Service
    /// after the usual pause, as the address is no good or there were too many in a row.
    pub fn redirected(&mut self, address: &str) -> Option<String> {
        self.in_a_row += 1;
        if self.in_a_row > REDIRECTS_AT_ONCE {
            tracing::warn!(
                redirects = self.in_a_row,
                "redirected again and again; trying the Service after a pause"
            );
            self.in_a_row = 0;
            return None;
        }
        match checked(address) {
            Ok(address) => Some(address),
            Err(e) => {
                tracing::warn!(address, error = %e, "redirected to an address that's no good; trying the Service");
                None
            }
        }
    }

    /// A link was answered with a launch or an attach.
    pub fn linked(&mut self) {
        self.in_a_row = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_goes_to_the_linked_replica_and_to_the_service_while_unlinked() {
        let runtime = Runtime::new("http://sloppod.ns.svc:8081/");
        assert_eq!(runtime.url(), "http://sloppod.ns.svc:8081");
        runtime.link(Some("http://10.0.0.5:8081"));
        assert_eq!(runtime.url(), "http://10.0.0.5:8081");
        // Shared with the tasks that send the pod's traffic.
        let proxy = runtime.clone();
        runtime.unlink();
        assert_eq!(proxy.url(), "http://sloppod.ns.svc:8081");
        // A replica that doesn't say where it is, or says something that's no address, is reached through the Service.
        runtime.link(None);
        assert_eq!(runtime.url(), "http://sloppod.ns.svc:8081");
        runtime.link(Some("http://10.0.0.5:8081/mcp"));
        assert_eq!(runtime.url(), "http://sloppod.ns.svc:8081");
    }

    #[test]
    fn a_stream_is_dialled_back_where_the_runtime_says() {
        let runtime = Runtime::new("http://sloppod.ns.svc:8081");
        runtime.link(Some("http://10.0.0.5:8081"));
        assert_eq!(
            dial_back_to(Some("http://10.0.0.6:8081/"), &runtime),
            "http://10.0.0.6:8081"
        );
        assert_eq!(dial_back_to(None, &runtime), "http://10.0.0.5:8081");
        assert_eq!(
            dial_back_to(Some("http://10.0.0.6:8081/streams"), &runtime),
            "http://10.0.0.5:8081"
        );
    }

    #[test]
    fn only_a_replicas_address_is_taken() {
        assert_eq!(
            checked("http://[fd00::5]:8081/").unwrap(),
            "http://[fd00::5]:8081"
        );
        assert!(checked("https://10.0.0.5").is_ok());
        for bad in [
            "10.0.0.5:8081",
            "file:///etc/passwd",
            "http://10.0.0.5:8081/elsewhere",
            "http://10.0.0.5:8081/?x=1",
            "http://user:pass@10.0.0.5:8081",
            "",
        ] {
            assert!(checked(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn redirects_are_followed_at_once_a_few_times_in_a_row() {
        let mut redirects = Redirects::default();
        for _ in 0..REDIRECTS_AT_ONCE {
            assert_eq!(
                redirects.redirected("http://10.0.0.5:8081").as_deref(),
                Some("http://10.0.0.5:8081")
            );
        }
        assert_eq!(redirects.redirected("http://10.0.0.5:8081"), None);
        // After the pause, it starts counting again.
        assert!(redirects.redirected("http://10.0.0.5:8081").is_some());
        // A link that's answered starts the count again too.
        for _ in 1..REDIRECTS_AT_ONCE {
            redirects.redirected("http://10.0.0.6:8081");
        }
        redirects.linked();
        assert!(redirects.redirected("http://10.0.0.5:8081").is_some());
        assert_eq!(redirects.redirected("not an address"), None);
    }
}
