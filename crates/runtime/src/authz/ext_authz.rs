//! The part of Envoy's `ext_authz` v3 API the authorizer speaks, declared by hand: the envoy-types crate compiles
//! every Envoy proto, which took 1.5 GB of rustc on its own. Protobuf decoding skips fields a message doesn't
//! declare, so only the fields read or written are here, with their numbers from `envoy/service/auth/v3` and the
//! messages it uses (`envoy/config/core/v3`, `envoy/type/v3`, `google/rpc`).

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::task::{Context, Poll};

use tonic::codegen::{BoxFuture, Service, http};
use tonic::server::{Grpc, NamedService, UnaryService};
use tonic::{Request, Response, Status};

#[derive(Clone, PartialEq, prost::Message)]
pub struct CheckRequest {
    #[prost(message, optional, tag = "1")]
    pub attributes: Option<AttributeContext>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AttributeContext {
    #[prost(message, optional, tag = "2")]
    pub destination: Option<Peer>,
    #[prost(message, optional, tag = "4")]
    pub request: Option<AttributeRequest>,
    #[prost(map = "string, string", tag = "10")]
    pub context_extensions: HashMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Peer {
    #[prost(message, optional, tag = "1")]
    pub address: Option<Address>,
}

/// `config.core.v3.Address`, whose `oneof` is read only for a socket address: a pipe or internal address decodes as
/// none.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Address {
    #[prost(message, optional, tag = "1")]
    pub socket_address: Option<SocketAddress>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SocketAddress {
    #[prost(string, tag = "2")]
    pub address: String,
    /// The `port_specifier` oneof's `port_value`.
    #[prost(uint32, tag = "3")]
    pub port_value: u32,
}

/// `AttributeContext.Request`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct AttributeRequest {
    #[prost(message, optional, tag = "2")]
    pub http: Option<HttpRequest>,
}

/// `AttributeContext.HttpRequest`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct HttpRequest {
    #[prost(string, tag = "2")]
    pub method: String,
    #[prost(map = "string, string", tag = "3")]
    pub headers: HashMap<String, String>,
    #[prost(string, tag = "4")]
    pub path: String,
    #[prost(string, tag = "5")]
    pub host: String,
    #[prost(string, tag = "11")]
    pub body: String,
    #[prost(bytes = "vec", tag = "12")]
    pub raw_body: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CheckResponse {
    #[prost(message, optional, tag = "1")]
    pub status: Option<RpcStatus>,
    #[prost(oneof = "HttpResponse", tags = "2, 3")]
    pub http_response: Option<HttpResponse>,
    /// Set on the request as the filter's dynamic metadata, which its access log carries.
    #[prost(message, optional, tag = "4")]
    pub dynamic_metadata: Option<ProtoStruct>,
}

/// `google.protobuf.Struct`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoStruct {
    #[prost(map = "string, message", tag = "1")]
    pub fields: HashMap<String, ProtoValue>,
}

impl ProtoStruct {
    pub fn strings<'a>(fields: impl IntoIterator<Item = (&'a str, String)>) -> Self {
        ProtoStruct {
            fields: fields
                .into_iter()
                .map(|(key, value)| {
                    let kind = Some(ProtoValueKind::StringValue(value));
                    (key.to_owned(), ProtoValue { kind })
                })
                .collect(),
        }
    }

    /// The string field `key`, if it's one.
    pub fn string(&self, key: &str) -> Option<&str> {
        match self.fields.get(key)?.kind.as_ref()? {
            ProtoValueKind::StringValue(value) => Some(value),
        }
    }
}

/// `google.protobuf.Value`, whose `kind` is read only for a string: the others decode as none.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ProtoValue {
    #[prost(oneof = "ProtoValueKind", tags = "3")]
    pub kind: Option<ProtoValueKind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum ProtoValueKind {
    #[prost(string, tag = "3")]
    StringValue(String),
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum HttpResponse {
    #[prost(message, tag = "2")]
    Denied(DeniedHttpResponse),
    #[prost(message, tag = "3")]
    Ok(OkHttpResponse),
}

/// `google.rpc.Status`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct RpcStatus {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub message: String,
}

impl From<Status> for RpcStatus {
    fn from(status: Status) -> Self {
        RpcStatus {
            code: status.code().into(),
            message: status.message().into(),
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DeniedHttpResponse {
    #[prost(message, optional, tag = "1")]
    pub status: Option<HttpStatus>,
    #[prost(message, repeated, tag = "2")]
    pub headers: Vec<HeaderValueOption>,
    #[prost(string, tag = "3")]
    pub body: String,
}

/// `type.v3.HttpStatus`, whose `StatusCode` enum numbers each status by its HTTP code.
#[derive(Clone, PartialEq, prost::Message)]
pub struct HttpStatus {
    #[prost(int32, tag = "1")]
    pub code: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct OkHttpResponse {
    #[prost(message, repeated, tag = "2")]
    pub headers: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "5")]
    pub headers_to_remove: Vec<String>,
    /// Added to the upstream's response, on its way back to the client.
    #[prost(message, repeated, tag = "6")]
    pub response_headers_to_add: Vec<HeaderValueOption>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HeaderValueOption {
    #[prost(message, optional, tag = "1")]
    pub header: Option<HeaderValue>,
    #[prost(int32, tag = "3")]
    pub append_action: i32,
}

/// `HeaderValueOption.HeaderAppendAction`'s values.
pub const APPEND_IF_EXISTS_OR_ADD: i32 = 0;
pub const OVERWRITE_IF_EXISTS_OR_ADD: i32 = 2;

impl HeaderValueOption {
    pub fn new(key: impl Into<String>, value: impl Into<String>, append_action: i32) -> Self {
        HeaderValueOption {
            header: Some(HeaderValue {
                key: key.into(),
                value: value.into(),
            }),
            append_action,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HeaderValue {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[tonic::async_trait]
pub trait Authorization: Send + Sync + 'static {
    async fn check(
        &self,
        request: Request<CheckRequest>,
    ) -> Result<Response<CheckResponse>, Status>;
}

/// The `envoy.service.auth.v3.Authorization` gRPC service, as tonic's code generation would write it.
pub struct AuthorizationServer<T>(Arc<T>);

impl<T> AuthorizationServer<T> {
    pub fn new(inner: T) -> Self {
        AuthorizationServer(Arc::new(inner))
    }
}

impl<T> Clone for AuthorizationServer<T> {
    fn clone(&self) -> Self {
        AuthorizationServer(self.0.clone())
    }
}

impl<T> NamedService for AuthorizationServer<T> {
    const NAME: &'static str = "envoy.service.auth.v3.Authorization";
}

struct Check<T>(Arc<T>);

impl<T: Authorization> UnaryService<CheckRequest> for Check<T> {
    type Response = CheckResponse;
    type Future = BoxFuture<Response<CheckResponse>, Status>;

    fn call(&mut self, request: Request<CheckRequest>) -> Self::Future {
        let inner = self.0.clone();
        Box::pin(async move { inner.check(request).await })
    }
}

impl<T: Authorization> Service<http::Request<tonic::body::Body>> for AuthorizationServer<T> {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let inner = self.0.clone();
        if request.uri().path() == "/envoy.service.auth.v3.Authorization/Check" {
            Box::pin(async move {
                let mut grpc = Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc.unary(Check(inner), request).await)
            })
        } else {
            Box::pin(async { Ok(Status::unimplemented("").into_http()) })
        }
    }
}

#[cfg(test)]
mod tests {
    use tonic::transport::{Endpoint, Server, server::TcpIncoming};

    use super::*;

    struct Echo;

    #[tonic::async_trait]
    impl Authorization for Echo {
        async fn check(
            &self,
            request: Request<CheckRequest>,
        ) -> Result<Response<CheckResponse>, Status> {
            let host = request
                .into_inner()
                .attributes
                .and_then(|a| a.request)
                .and_then(|r| r.http)
                .map(|h| h.host)
                .unwrap_or_default();
            Ok(Response::new(CheckResponse {
                status: Some(Status::ok(host).into()),
                ..Default::default()
            }))
        }
    }

    async fn call(path: &'static str) -> Result<Response<CheckResponse>, Status> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(AuthorizationServer::new(Echo))
                .serve_with_incoming(TcpIncoming::from(listener)),
        );
        let channel = Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = tonic::client::Grpc::new(channel);
        client.ready().await.unwrap();
        let request = CheckRequest {
            attributes: Some(AttributeContext {
                request: Some(AttributeRequest {
                    http: Some(HttpRequest {
                        host: "example.com".into(),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            }),
        };
        client
            .unary(
                Request::new(request),
                http::uri::PathAndQuery::from_static(path),
                tonic_prost::ProstCodec::<CheckRequest, CheckResponse>::default(),
            )
            .await
    }

    #[tokio::test]
    async fn serves_check() {
        let response = call("/envoy.service.auth.v3.Authorization/Check")
            .await
            .unwrap();
        assert_eq!(response.into_inner().status.unwrap().message, "example.com");
    }

    #[tokio::test]
    async fn refuses_other_methods() {
        let status = call("/envoy.service.auth.v3.Authorization/Other")
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unimplemented);
    }
}
