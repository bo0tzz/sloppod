//! The runtime's CA, trusted by session pods, and the listener certificate it issues (ADR 11).

use std::collections::BTreeMap;

use anyhow::Context;
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, PostParams};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

pub struct Ca {
    pub cert_pem: String,
    key: KeyPair,
}

fn ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, "sloppod egress CA");
    name.push(DnType::OrganizationName, "sloppod");
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = rcgen::date_time_ymd(2026, 1, 1);
    params.not_after = rcgen::date_time_ymd(2036, 1, 1);
    params
}

impl Ca {
    /// Loads the CA from its Secret, creating both on first start. Replicas starting together (ADR 38) may both try to
    /// create it: the one that loses reads the winner's.
    pub async fn load_or_create(
        client: kube::Client,
        namespace: &str,
        name: &str,
    ) -> anyhow::Result<Self> {
        let secrets: Api<Secret> = Api::namespaced(client, namespace);
        if let Some(ca) = Self::load(&secrets, name).await? {
            return Ok(ca);
        }
        let (ca, secret) = Self::generate(name)?;
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(ca),
            Err(kube::Error::Api(e)) if e.code == 409 => Self::load(&secrets, name)
                .await?
                .with_context(|| format!("CA secret {name} already exists, but can't be read")),
            Err(e) => Err(e.into()),
        }
    }

    async fn load(secrets: &Api<Secret>, name: &str) -> anyhow::Result<Option<Self>> {
        if let Some(secret) = secrets.get_opt(name).await? {
            let data = secret.data.unwrap_or_default();
            let field = |k: &str| -> anyhow::Result<String> {
                let bytes = data
                    .get(k)
                    .with_context(|| format!("CA secret {name} lacks {k}"))?;
                Ok(String::from_utf8(bytes.0.clone())?)
            };
            let key = KeyPair::from_pem(&field("tls.key")?)?;
            return Ok(Some(Self {
                cert_pem: field("tls.crt")?,
                key,
            }));
        }
        Ok(None)
    }

    /// A new CA, and the Secret that keeps it.
    fn generate(name: &str) -> anyhow::Result<(Self, Secret)> {
        let key = KeyPair::generate()?;
        let cert = ca_params().self_signed(&key)?;
        let ca = Self {
            cert_pem: cert.pem(),
            key,
        };
        let secret = Secret {
            metadata: kube::api::ObjectMeta {
                name: Some(name.to_owned()),
                ..Default::default()
            },
            type_: Some("kubernetes.io/tls".into()),
            data: Some(BTreeMap::from([
                (
                    "tls.crt".into(),
                    ByteString(ca.cert_pem.clone().into_bytes()),
                ),
                (
                    "tls.key".into(),
                    ByteString(ca.key.serialize_pem().into_bytes()),
                ),
            ])),
            ..Default::default()
        };
        Ok((ca, secret))
    }

    /// A server certificate for the given hosts, as (cert PEM, key PEM).
    pub fn issue(&self, hosts: &[String]) -> anyhow::Result<(String, String)> {
        let issuer = Issuer::new(ca_params(), &self.key);
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(hosts.to_vec())?;
        params
            .distinguished_name
            .push(DnType::CommonName, "sloppod egress");
        // Clients here are Node, git and curl, which don't enforce the browser limit on leaf lifetimes.
        params.not_before = rcgen::date_time_ymd(2026, 1, 1);
        params.not_after = rcgen::date_time_ymd(2036, 1, 1);
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let cert = params.signed_by(&key, &issuer)?;
        Ok((cert.pem(), key.serialize_pem()))
    }

    /// A certificate for one end of the peer link between the runtime's replicas (ADR 38), as (cert PEM, key PEM): for
    /// `name` (`sloppod_protocol::peer::SERVER_NAME`), good for both serving and dialling, so each replica proves
    /// itself to the other. Only the runtime holds the CA's key, so only its replicas can have one.
    pub fn issue_peer(&self, name: &str) -> anyhow::Result<(String, String)> {
        let issuer = Issuer::new(ca_params(), &self.key);
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![name.to_owned()])?;
        params
            .distinguished_name
            .push(DnType::CommonName, "sloppod runtime peer");
        // Made anew each start, and only ever seen by the other replicas.
        params.not_before = rcgen::date_time_ymd(2026, 1, 1);
        params.not_after = rcgen::date_time_ymd(2036, 1, 1);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let cert = params.signed_by(&key, &issuer)?;
        Ok((cert.pem(), key.serialize_pem()))
    }

    /// A CA of its own, kept nowhere, for tests.
    pub fn ephemeral() -> anyhow::Result<Self> {
        Ok(Self::generate("test")?.0)
    }
}
