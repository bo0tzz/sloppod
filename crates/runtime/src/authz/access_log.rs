//! The part of Envoy's access-log service (`envoy.service.accesslog.v3`) the listeners' access log speaks, declared by
//! hand as `ext_authz` is, for the same reason. Only the fields read are here, with their numbers from
//! `envoy/service/accesslog/v3/als.proto`, `envoy/data/accesslog/v3/accesslog.proto` and the messages they use
//! (`envoy/config/core/v3`, `google/protobuf`).

use std::convert::Infallible;
use std::sync::Arc;
use std::task::{Context, Poll};

use tonic::codegen::{BoxFuture, Service, http};
use tonic::server::{ClientStreamingService, Grpc, NamedService};
use tonic::{Request, Response, Status, Streaming};

pub use super::ext_authz::{Address, ProtoStruct};

#[derive(Clone, PartialEq, prost::Message)]
pub struct StreamAccessLogsMessage {
    #[prost(oneof = "LogEntries", tags = "2")]
    pub log_entries: Option<LogEntries>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum LogEntries {
    #[prost(message, tag = "2")]
    HttpLogs(HttpAccessLogEntries),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HttpAccessLogEntries {
    #[prost(message, repeated, tag = "1")]
    pub log_entry: Vec<HttpAccessLogEntry>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HttpAccessLogEntry {
    #[prost(message, optional, tag = "1")]
    pub common_properties: Option<AccessLogCommon>,
    #[prost(message, optional, tag = "3")]
    pub request: Option<HttpRequestProperties>,
    #[prost(message, optional, tag = "4")]
    pub response: Option<HttpResponseProperties>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AccessLogCommon {
    /// From the start of the request, as every `time_to_*` is.
    #[prost(message, optional, tag = "7")]
    pub time_to_first_upstream_tx_byte: Option<ProtoDuration>,
    #[prost(message, optional, tag = "9")]
    pub time_to_first_upstream_rx_byte: Option<ProtoDuration>,
    #[prost(message, optional, tag = "12")]
    pub time_to_last_downstream_tx_byte: Option<ProtoDuration>,
    #[prost(message, optional, tag = "13")]
    pub upstream_remote_address: Option<Address>,
    #[prost(message, optional, tag = "14")]
    pub upstream_local_address: Option<Address>,
    #[prost(message, optional, tag = "16")]
    pub response_flags: Option<ResponseFlags>,
    #[prost(message, optional, tag = "17")]
    pub metadata: Option<Metadata>,
    #[prost(message, optional, tag = "23")]
    pub duration: Option<ProtoDuration>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ResponseFlags {
    #[prost(message, optional, tag = "13")]
    pub unauthorized_details: Option<Unauthorized>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Unauthorized {
    #[prost(int32, tag = "1")]
    pub reason: i32,
}

/// `config.core.v3.Metadata`: the request's dynamic metadata, by filter.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Metadata {
    #[prost(map = "string, message", tag = "1")]
    pub filter_metadata: std::collections::HashMap<String, ProtoStruct>,
}

/// `google.protobuf.Duration`.
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct ProtoDuration {
    #[prost(int64, tag = "1")]
    pub seconds: i64,
    #[prost(int32, tag = "2")]
    pub nanos: i32,
}

impl ProtoDuration {
    pub fn seconds(&self) -> f64 {
        self.seconds as f64 + f64::from(self.nanos) / 1e9
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HttpRequestProperties {
    #[prost(uint64, tag = "11")]
    pub request_headers_bytes: u64,
    #[prost(uint64, tag = "12")]
    pub request_body_bytes: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HttpResponseProperties {
    /// `google.protobuf.UInt32Value`: absent when no response was sent.
    #[prost(message, optional, tag = "1")]
    pub response_code: Option<UInt32Value>,
    #[prost(uint64, tag = "2")]
    pub response_headers_bytes: u64,
    #[prost(uint64, tag = "3")]
    pub response_body_bytes: u64,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct UInt32Value {
    #[prost(uint32, tag = "1")]
    pub value: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct StreamAccessLogsResponse {}

#[tonic::async_trait]
pub trait AccessLogService: Send + Sync + 'static {
    async fn stream_access_logs(
        &self,
        request: Request<Streaming<StreamAccessLogsMessage>>,
    ) -> Result<Response<StreamAccessLogsResponse>, Status>;
}

/// The `envoy.service.accesslog.v3.AccessLogService` gRPC service, as tonic's code generation would write it.
pub struct AccessLogServiceServer<T>(Arc<T>);

impl<T> AccessLogServiceServer<T> {
    pub fn new(inner: T) -> Self {
        AccessLogServiceServer(Arc::new(inner))
    }
}

impl<T> Clone for AccessLogServiceServer<T> {
    fn clone(&self) -> Self {
        AccessLogServiceServer(self.0.clone())
    }
}

impl<T> NamedService for AccessLogServiceServer<T> {
    const NAME: &'static str = "envoy.service.accesslog.v3.AccessLogService";
}

struct StreamAccessLogs<T>(Arc<T>);

impl<T: AccessLogService> ClientStreamingService<StreamAccessLogsMessage> for StreamAccessLogs<T> {
    type Response = StreamAccessLogsResponse;
    type Future = BoxFuture<Response<StreamAccessLogsResponse>, Status>;

    fn call(&mut self, request: Request<Streaming<StreamAccessLogsMessage>>) -> Self::Future {
        let inner = self.0.clone();
        Box::pin(async move { inner.stream_access_logs(request).await })
    }
}

impl<T: AccessLogService> Service<http::Request<tonic::body::Body>> for AccessLogServiceServer<T> {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let inner = self.0.clone();
        if request.uri().path() == "/envoy.service.accesslog.v3.AccessLogService/StreamAccessLogs" {
            Box::pin(async move {
                let mut grpc = Grpc::new(tonic_prost::ProstCodec::default());
                Ok(grpc
                    .client_streaming(StreamAccessLogs(inner), request)
                    .await)
            })
        } else {
            Box::pin(async { Ok(Status::unimplemented("").into_http()) })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tonic::transport::{Endpoint, Server, server::TcpIncoming};

    use super::*;

    /// Counts the entries it's sent.
    #[derive(Default)]
    struct Count(Mutex<usize>);

    #[tonic::async_trait]
    impl AccessLogService for Arc<Count> {
        async fn stream_access_logs(
            &self,
            request: Request<Streaming<StreamAccessLogsMessage>>,
        ) -> Result<Response<StreamAccessLogsResponse>, Status> {
            let mut stream = request.into_inner();
            while let Some(message) = stream.message().await? {
                if let Some(LogEntries::HttpLogs(logs)) = message.log_entries {
                    *self.0.lock().unwrap() += logs.log_entry.len();
                }
            }
            Ok(Response::new(StreamAccessLogsResponse {}))
        }
    }

    #[tokio::test]
    async fn serves_a_stream_of_entries() {
        let count = Arc::new(Count::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(AccessLogServiceServer::new(count.clone()))
                .serve_with_incoming(TcpIncoming::from(listener)),
        );
        let channel = Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = tonic::client::Grpc::new(channel);
        client.ready().await.unwrap();
        let message = |entries: usize| StreamAccessLogsMessage {
            log_entries: Some(LogEntries::HttpLogs(HttpAccessLogEntries {
                log_entry: vec![HttpAccessLogEntry::default(); entries],
            })),
        };
        client
            .client_streaming(
                Request::new(futures::stream::iter([message(2), message(3)])),
                http::uri::PathAndQuery::from_static(
                    "/envoy.service.accesslog.v3.AccessLogService/StreamAccessLogs",
                ),
                tonic_prost::ProstCodec::<StreamAccessLogsMessage, StreamAccessLogsResponse>::default(),
            )
            .await
            .unwrap();
        assert_eq!(*count.0.lock().unwrap(), 5);
    }
}
