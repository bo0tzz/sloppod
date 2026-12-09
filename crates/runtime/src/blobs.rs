//! The blob store's S3 implementation (ADR 34), and the check at startup that the runtime can write to the bucket it's
//! given. The rest of the runtime only sees `dyn BlobStore`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use futures::TryStreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};
use sloppod_contracts::blob::{BlobEntry, BlobKey, BlobStore};
use sloppod_contracts::{Error, Manifest, Result};
use uuid::Uuid;

use crate::config::BlobsS3;

/// How long each step of the startup check may take before the runtime gives up on the bucket: 60s in all, within the
/// chart's startup probe.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const DELETE_TIMEOUT: Duration = Duration::from_secs(10);

/// An S3-compatible bucket.
pub struct S3(Arc<dyn ObjectStore>);

impl S3 {
    pub fn new(config: &BlobsS3) -> anyhow::Result<Self> {
        let store = builder(config)?
            .build()
            .with_context(|| format!("setting up the bucket {}", config.bucket))?;
        Ok(Self(Arc::new(store)))
    }
}

fn builder(config: &BlobsS3) -> anyhow::Result<AmazonS3Builder> {
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(&config.bucket)
        .with_region(&config.region)
        .with_virtual_hosted_style_request(!config.path_style);
    if let Some(endpoint) = config.endpoint.as_deref().filter(|e| !e.is_empty()) {
        builder = builder
            .with_endpoint(bucket_endpoint(
                endpoint,
                &config.bucket,
                config.path_style,
            )?)
            .with_allow_http(endpoint.starts_with("http://"));
    }
    let given = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
    match (
        given(&config.access_key_id),
        given(&config.secret_access_key),
    ) {
        (Some(id), Some(secret)) => {
            builder = builder
                .with_access_key_id(id)
                .with_secret_access_key(secret);
        }
        (None, None) => {}
        _ => anyhow::bail!(
            "the bucket's access key id and secret access key go together: one is set without the other"
        ),
    }
    Ok(builder)
}

/// The endpoint object_store wants: as given for path-style requests, which name the bucket in the path, and with the
/// bucket as the host's first label otherwise, which object_store expects the endpoint to have already.
fn bucket_endpoint(endpoint: &str, bucket: &str, path_style: bool) -> anyhow::Result<String> {
    let mut url = url::Url::parse(endpoint)
        .with_context(|| format!("the bucket's endpoint isn't a URL: {endpoint}"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "the bucket's endpoint isn't an http or https URL: {endpoint}"
    );
    if !path_style {
        let host = format!("{bucket}.{}", url.host_str().unwrap_or_default());
        url.set_host(Some(&host))
            .with_context(|| format!("naming the bucket {bucket} in the endpoint's host"))?;
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn path(key: &BlobKey) -> Result<Path> {
    Path::parse(key.as_str()).map_err(|e| Error::new(format!("blob key {key}: {e}")))
}

fn failed(what: &str, key: &BlobKey, e: object_store::Error) -> Error {
    Error::new(format!("{what} {key}: {e}"))
}

#[async_trait]
impl BlobStore for S3 {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("s3")
    }

    async fn put(&self, key: &BlobKey, bytes: Vec<u8>) -> Result<()> {
        self.0
            .put(&path(key)?, bytes.into())
            .await
            .map_err(|e| failed("writing", key, e))?;
        Ok(())
    }

    async fn get(&self, key: &BlobKey) -> Result<Option<Vec<u8>>> {
        let read = match self.0.get(&path(key)?).await {
            Ok(read) => read,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(failed("reading", key, e)),
        };
        let bytes = read.bytes().await.map_err(|e| failed("reading", key, e))?;
        Ok(Some(bytes.into()))
    }

    async fn delete(&self, key: &BlobKey) -> Result<()> {
        match self.0.delete(&path(key)?).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(failed("deleting", key, e)),
        }
    }

    async fn list(&self, prefix: &BlobKey) -> Result<Vec<BlobEntry>> {
        let found: Vec<_> = self
            .0
            .list(Some(&path(prefix)?))
            .try_collect()
            .await
            .map_err(|e| failed("listing", prefix, e))?;
        // The bucket is the runtime's alone (docs/deploy.md); anything there under a name that isn't a key isn't its.
        let mut entries: Vec<_> = found
            .into_iter()
            .filter_map(|meta| {
                let key = BlobKey::parse(meta.location.as_ref()).ok()?;
                key.is_under(prefix).then_some(BlobEntry {
                    key,
                    size: meta.size,
                })
            })
            .collect();
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(entries)
    }
}

/// Writes, reads back and deletes a blob of its own, so a runtime whose bucket is missing, unreachable or read-only
/// says so as it starts rather than when a session first shows a file. The blob is deleted whatever the write and the read
/// did, so a runtime that restarts on a failed check doesn't leave one behind each time.
pub async fn check(store: &dyn BlobStore) -> anyhow::Result<()> {
    let key = BlobKey::parse(&format!("health/{}", Uuid::new_v4()))?;
    let written = b"sloppod".to_vec();
    let read = async {
        // A write that failed or timed out may still have gone through, so it's cleaned up after too.
        if let Err(error) = within(WRITE_TIMEOUT, "writing", store.put(&key, written.clone())).await
        {
            let _ = within(DELETE_TIMEOUT, "deleting", store.delete(&key)).await;
            return Err(error);
        }
        let read = within(READ_TIMEOUT, "reading back", store.get(&key)).await;
        let deleted = within(DELETE_TIMEOUT, "deleting", store.delete(&key)).await;
        let read = read?;
        anyhow::ensure!(
            read.as_ref() == Some(&written),
            "a blob written to the store read back as {}",
            if read.is_some() {
                "something else"
            } else {
                "missing"
            }
        );
        deleted
    };
    read.await.with_context(|| {
        format!(
            "checking the blob store ({}) can be written to",
            store.manifest().name
        )
    })
}

async fn within<T>(
    limit: Duration,
    what: &str,
    step: impl Future<Output = Result<T>>,
) -> anyhow::Result<T> {
    Ok(tokio::time::timeout(limit, step)
        .await
        .map_err(|_| anyhow::anyhow!("{what} a blob took over {limit:?}"))??)
}

#[cfg(test)]
mod tests {
    use object_store::aws::AmazonS3ConfigKey;
    use object_store::memory::InMemory;

    use super::*;

    fn config(endpoint: Option<&str>, path_style: bool) -> BlobsS3 {
        BlobsS3 {
            endpoint: endpoint.map(str::to_owned),
            bucket: "sloppod".into(),
            region: "garage".into(),
            path_style,
            access_key_id: Some("GKexample".into()),
            secret_access_key: Some("secret".into()),
        }
    }

    #[tokio::test]
    async fn the_s3_store_keeps_the_contract() {
        let store = S3(Arc::new(InMemory::new()));
        sloppod_contracts::blob::conformance(&store).await;
        check(&store).await.unwrap();
        assert_eq!(
            store
                .list(&BlobKey::parse("health").unwrap())
                .await
                .unwrap(),
            [],
            "the check cleans up after itself"
        );
    }

    #[tokio::test]
    async fn keys_are_the_objects_names_and_others_objects_are_left_out() {
        let inner = Arc::new(InMemory::new());
        let store = S3(inner.clone());
        let session = Uuid::new_v4();
        let key = BlobKey::shown(session, Uuid::new_v4());
        store.put(&key, b"x".to_vec()).await.unwrap();
        assert!(inner.head(&Path::from(key.as_str())).await.is_ok());
        assert_eq!(Path::parse(key.as_str()).unwrap().as_ref(), key.as_str());

        let foreign = Path::from(format!("shown/{session}/a+b"));
        inner.put(&foreign, b"y".to_vec().into()).await.unwrap();
        let listed = store.list(&BlobKey::shown_by(session)).await.unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].key, key);
    }

    #[test]
    fn a_path_style_endpoint_is_taken_as_given() {
        let builder = builder(&config(Some("http://garage.sloppod.svc:3900/"), true)).unwrap();
        let value = |key| builder.get_config_value(&key);
        assert_eq!(
            value(AmazonS3ConfigKey::Endpoint).as_deref(),
            Some("http://garage.sloppod.svc:3900")
        );
        assert_eq!(value(AmazonS3ConfigKey::Bucket).as_deref(), Some("sloppod"));
        assert_eq!(value(AmazonS3ConfigKey::Region).as_deref(), Some("garage"));
        assert_eq!(
            value(AmazonS3ConfigKey::VirtualHostedStyleRequest).as_deref(),
            Some("false")
        );
        assert_eq!(
            value(AmazonS3ConfigKey::AccessKeyId).as_deref(),
            Some("GKexample")
        );
        assert!(S3::new(&config(Some("http://garage.sloppod.svc:3900"), true)).is_ok());
    }

    #[test]
    fn a_virtual_hosted_endpoint_names_the_bucket_in_its_host() {
        let builder = builder(&config(Some("https://s3.example.com"), false)).unwrap();
        assert_eq!(
            builder
                .get_config_value(&AmazonS3ConfigKey::Endpoint)
                .as_deref(),
            Some("https://sloppod.s3.example.com")
        );
        assert_eq!(
            builder
                .get_config_value(&AmazonS3ConfigKey::VirtualHostedStyleRequest)
                .as_deref(),
            Some("true")
        );
    }

    #[test]
    fn without_an_endpoint_it_is_aws() {
        let aws = builder(&config(None, false)).unwrap();
        assert_eq!(aws.get_config_value(&AmazonS3ConfigKey::Endpoint), None);
        assert!(S3::new(&config(None, false)).is_ok());
        let empty = builder(&config(Some(""), true)).unwrap();
        assert_eq!(
            empty.get_config_value(&AmazonS3ConfigKey::Endpoint),
            None,
            "an empty endpoint is none"
        );
    }

    #[test]
    fn an_endpoint_has_to_be_an_http_url() {
        for wrong in ["garage:3900", "ftp://garage", "not a url"] {
            assert!(builder(&config(Some(wrong), true)).is_err(), "{wrong}");
        }
    }

    #[tokio::test]
    async fn a_store_that_cannot_be_written_fails_the_check() {
        struct ReadOnly;
        #[async_trait]
        impl BlobStore for ReadOnly {
            fn manifest(&self) -> Manifest {
                Manifest::builtin("read-only")
            }
            async fn put(&self, _: &BlobKey, _: Vec<u8>) -> Result<()> {
                Err(Error::new("AccessDenied"))
            }
            async fn get(&self, _: &BlobKey) -> Result<Option<Vec<u8>>> {
                Ok(None)
            }
            async fn delete(&self, _: &BlobKey) -> Result<()> {
                Ok(())
            }
            async fn list(&self, _: &BlobKey) -> Result<Vec<BlobEntry>> {
                Ok(Vec::new())
            }
        }
        let error = format!("{:#}", check(&ReadOnly).await.unwrap_err());
        assert!(
            error.contains("read-only") && error.contains("AccessDenied"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_failed_read_still_deletes_what_the_check_wrote() {
        #[derive(Default)]
        struct WriteOnly(sloppod_contracts::blob::Memory);
        #[async_trait]
        impl BlobStore for WriteOnly {
            fn manifest(&self) -> Manifest {
                Manifest::builtin("write-only")
            }
            async fn put(&self, key: &BlobKey, bytes: Vec<u8>) -> Result<()> {
                self.0.put(key, bytes).await
            }
            async fn get(&self, _: &BlobKey) -> Result<Option<Vec<u8>>> {
                Err(Error::new("AccessDenied"))
            }
            async fn delete(&self, key: &BlobKey) -> Result<()> {
                self.0.delete(key).await
            }
            async fn list(&self, prefix: &BlobKey) -> Result<Vec<BlobEntry>> {
                self.0.list(prefix).await
            }
        }
        let store = WriteOnly::default();
        let error = format!("{:#}", check(&store).await.unwrap_err());
        assert!(error.contains("AccessDenied"), "{error}");
        assert_eq!(
            store
                .0
                .list(&BlobKey::parse("health").unwrap())
                .await
                .unwrap(),
            [],
            "the check's blob is gone"
        );
    }

    #[test]
    fn an_access_key_needs_both_halves() {
        let mut id_only = config(None, true);
        id_only.secret_access_key = None;
        let mut secret_only = config(None, true);
        secret_only.access_key_id = Some(String::new());
        for half in [id_only, secret_only] {
            let error = builder(&half).unwrap_err().to_string();
            assert!(error.contains("go together"), "{error}");
        }
        let mut neither = config(None, true);
        (neither.access_key_id, neither.secret_access_key) = (None, None);
        assert!(builder(&neither).is_ok(), "the provider's own credentials");
    }

    #[tokio::test]
    async fn a_write_that_failed_after_going_through_is_cleaned_up() {
        #[derive(Default)]
        struct LateWrites(sloppod_contracts::blob::Memory);
        #[async_trait]
        impl BlobStore for LateWrites {
            fn manifest(&self) -> Manifest {
                Manifest::builtin("late")
            }
            async fn put(&self, key: &BlobKey, bytes: Vec<u8>) -> Result<()> {
                self.0.put(key, bytes).await?;
                Err(Error::new("connection reset"))
            }
            async fn get(&self, key: &BlobKey) -> Result<Option<Vec<u8>>> {
                self.0.get(key).await
            }
            async fn delete(&self, key: &BlobKey) -> Result<()> {
                self.0.delete(key).await
            }
            async fn list(&self, prefix: &BlobKey) -> Result<Vec<BlobEntry>> {
                self.0.list(prefix).await
            }
        }
        let store = LateWrites::default();
        let error = format!("{:#}", check(&store).await.unwrap_err());
        assert!(error.contains("connection reset"), "{error}");
        assert_eq!(
            store
                .0
                .list(&BlobKey::parse("health").unwrap())
                .await
                .unwrap(),
            []
        );
    }
}
