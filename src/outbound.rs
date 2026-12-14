//! Structured, payload-free diagnostics for outbound service calls.

use aws_smithy_runtime_api::{
    box_error::BoxError,
    client::{
        interceptors::{
            Intercept,
            context::{
                BeforeSerializationInterceptorContextRef, BeforeTransmitInterceptorContextRef,
                FinalizerInterceptorContextRef,
            },
        },
        orchestrator::Metadata,
        runtime_components::RuntimeComponents,
    },
};
use aws_smithy_types::config_bag::{ConfigBag, Storable, StoreReplace};
use reqwest::RequestBuilder;
use serde::de::DeserializeOwned;
use std::time::Instant;
use tracing::info;
use uuid::Uuid;

/// One logical operation, including retries and response deserialization. The ID
/// links its start and completion even when multiple calls run concurrently.
#[derive(Debug)]
struct CallLog {
    service: String,
    operation: String,
    call_id: Uuid,
    start: Instant,
    completed: bool,
    attempts: Option<u32>,
    attempt_start: Option<Instant>,
}

impl CallLog {
    fn start(service: &str, operation: &str) -> Self {
        let call = Self {
            service: service.to_owned(),
            operation: operation.to_owned(),
            call_id: Uuid::new_v4(),
            start: Instant::now(),
            completed: false,
            attempts: None,
            attempt_start: None,
        };
        info!(service = %call.service, operation = %call.operation, call_id = %call.call_id,
            "Outbound call started");
        call
    }

    fn finish(&mut self, outcome: &str, status: Option<u16>, error_kind: Option<&str>) {
        self.completed = true;
        info!(service = %self.service, operation = %self.operation, call_id = %self.call_id,
            outcome, duration_ms = self.start.elapsed().as_secs_f64() * 1000.0,
            http_status = status, error_kind, attempts = self.attempts, "Outbound call completed");
    }
}

impl Drop for CallLog {
    fn drop(&mut self) {
        if !self.completed {
            self.finish("cancelled", None, Some("cancelled"));
        }
    }
}

impl Storable for CallLog {
    type Storer = StoreReplace<Self>;
}

/// Installed once per AWS service client; observes all operations on that client.
#[derive(Debug)]
pub struct AwsLoggingInterceptor;

impl Intercept for AwsLoggingInterceptor {
    fn name(&self) -> &'static str {
        "OutboundLoggingInterceptor"
    }

    // Client-level before_execution runs before the SDK adds operation metadata.
    // Start here so the initial log can include both the service and operation;
    // this excludes time spent applying the SDK's operation configuration.
    fn read_before_serialization(
        &self,
        _context: &BeforeSerializationInterceptorContextRef<'_>,
        _components: &RuntimeComponents,
        cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let (service, operation) = cfg
            .load::<Metadata>()
            .map(|m| (m.service().to_owned(), m.name().to_owned()))
            .unwrap_or_else(|| ("aws".to_owned(), "unknown".to_owned()));
        let mut call = CallLog::start(&service, &operation);
        call.attempts = Some(0);
        cfg.interceptor_state().store_put(call);
        Ok(())
    }

    fn read_before_attempt(
        &self,
        _context: &BeforeTransmitInterceptorContextRef<'_>,
        _components: &RuntimeComponents,
        cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        if let Some(call) = cfg.get_mut_from_interceptor_state::<CallLog>() {
            *call.attempts.get_or_insert(0) += 1;
            call.attempt_start = Some(Instant::now());
        }
        Ok(())
    }

    fn read_after_attempt(
        &self,
        context: &FinalizerInterceptorContextRef<'_>,
        _components: &RuntimeComponents,
        cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let status = context
            .response()
            .map(|response| response.status().as_u16());
        let (outcome, error_kind) = aws_outcome(context);
        if let Some(call) = cfg.get_mut_from_interceptor_state::<CallLog>()
            && let Some(start) = call.attempt_start.take()
        {
            info!(service = %call.service, operation = %call.operation, call_id = %call.call_id,
                attempt = call.attempts, outcome, duration_ms = start.elapsed().as_secs_f64() * 1000.0,
                http_status = status, error_kind, "Outbound attempt completed");
        }
        Ok(())
    }

    fn read_after_execution(
        &self,
        context: &FinalizerInterceptorContextRef<'_>,
        _components: &RuntimeComponents,
        cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let status = context
            .response()
            .map(|response| response.status().as_u16());
        let (outcome, error_kind) = aws_outcome(context);
        if let Some(call) = cfg.get_mut_from_interceptor_state::<CallLog>() {
            call.finish(outcome, status, error_kind);
        }
        Ok(())
    }
}

fn aws_outcome(
    context: &FinalizerInterceptorContextRef<'_>,
) -> (&'static str, Option<&'static str>) {
    match context.output_or_error() {
        Some(Ok(_)) => ("success", None),
        Some(Err(error)) => {
            let kind = if error.is_timeout_error() {
                "timeout"
            } else if error.is_connector_error() {
                "connection"
            } else if error.is_operation_error() {
                "service"
            } else if error.is_response_error() {
                "response"
            } else {
                "other"
            };
            ("error", Some(kind))
        }
        None => ("error", Some("unknown")),
    }
}

pub fn dynamodb_client(config: &aws_config::SdkConfig) -> aws_sdk_dynamodb::Client {
    aws_sdk_dynamodb::Client::from_conf(
        aws_sdk_dynamodb::config::Builder::from(config)
            .interceptor(AwsLoggingInterceptor)
            .build(),
    )
}

pub fn ses_client(config: &aws_config::SdkConfig) -> aws_sdk_sesv2::Client {
    aws_sdk_sesv2::Client::from_conf(
        aws_sdk_sesv2::config::Builder::from(config)
            .interceptor(AwsLoggingInterceptor)
            .build(),
    )
}

pub fn ssm_client(config: &aws_config::SdkConfig) -> aws_sdk_ssm::Client {
    aws_sdk_ssm::Client::from_conf(
        aws_sdk_ssm::config::Builder::from(config)
            .interceptor(AwsLoggingInterceptor)
            .build(),
    )
}

/// Send and decode an HTTP JSON request without logging URLs, bodies or errors
/// that might contain tokens, secrets, email addresses, or other request data.
pub async fn request_json<T: DeserializeOwned>(
    service: &str,
    operation: &str,
    request: RequestBuilder,
) -> Result<T, reqwest::Error> {
    let mut call = CallLog::start(service, operation);
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            let kind = if error.is_timeout() {
                "timeout"
            } else if error.is_connect() {
                "connection"
            } else {
                "request"
            };
            call.finish("error", None, Some(kind));
            return Err(error);
        }
    };
    let status = response.status().as_u16();
    if let Err(error) = response.error_for_status_ref() {
        call.finish("error", Some(status), Some("http_status"));
        return Err(error);
    }
    match response.json().await {
        Ok(body) => {
            call.finish("success", Some(status), None);
            Ok(body)
        }
        Err(error) => {
            let kind = if error.is_timeout() {
                "timeout"
            } else if error.is_decode() {
                "decode"
            } else {
                "response"
            };
            call.finish("error", Some(status), Some(kind));
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_config::BehaviorVersion;
    use aws_sdk_dynamodb::config::{
        Credentials, Region, SharedCredentialsProvider, retry::RetryConfig,
    };
    use serde_json::{Value, json};
    use std::{
        io,
        io::Write,
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Logs {
        fn events(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap();
            std::str::from_utf8(&bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
        let logs = Logs::default();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(logs.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    // A tiny HTTP server. Connection: close also makes each SDK retry a new accept.
    async fn serve(responses: Vec<(&'static str, &'static str, Duration)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for (status, body, delay) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 8192];
                let _ = socket.read(&mut buffer).await.unwrap();
                tokio::time::sleep(delay).await;
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        url
    }

    fn completed(logs: &Logs) -> Vec<Value> {
        logs.events()
            .into_iter()
            .map(|event| event["fields"].clone())
            .filter(|fields| fields["message"] == "Outbound call completed")
            .collect()
    }

    #[tokio::test]
    async fn http_logs_success_failure_latency_and_no_sensitive_data() {
        let (logs, _guard) = capture();
        let delay = Duration::from_millis(30);
        let url = serve(vec![
            ("200 OK", "{\"ok\":true}", delay),
            ("503 Service Unavailable", "secret-body", Duration::ZERO),
            ("200 OK", "not-json", Duration::ZERO),
        ])
        .await;
        let client = reqwest::Client::new();
        let value: Value = request_json(
            "algolia",
            "search_top_k",
            client.get(format!("{url}/?token=secret-query")),
        )
        .await
        .unwrap();
        assert_eq!(value["ok"], true);
        assert!(
            request_json::<Value>(
                "turnstile",
                "siteverify",
                client.post(&url).body("secret-form")
            )
            .await
            .is_err()
        );
        assert!(
            request_json::<Value>("algolia", "search_by_points", client.get(&url))
                .await
                .is_err()
        );
        let events = logs.events();
        let calls = completed(&logs);
        assert_eq!(events.len(), 6);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["outcome"], "success");
        assert_eq!(calls[0]["http_status"], 200);
        assert!(calls[0]["duration_ms"].as_f64().unwrap() >= 25.0);
        assert_eq!(calls[1]["outcome"], "error");
        assert_eq!(calls[1]["http_status"], 503);
        assert_eq!(calls[1]["error_kind"], "http_status");
        assert_eq!(calls[2]["error_kind"], "decode");
        for pair in events.as_chunks::<2>().0 {
            assert_eq!(pair[0]["fields"]["call_id"], pair[1]["fields"]["call_id"]);
        }
        assert!(!format!("{events:?}").contains("secret"));
    }

    #[tokio::test]
    async fn http_body_time_and_request_timeout_are_recorded() {
        let (logs, _guard) = capture();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 2048];
            assert!(socket.read(&mut buffer).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            socket.write_all(b"{}").await.unwrap();
        });
        let client = reqwest::Client::new();
        request_json::<Value>("algolia", "search_top_k", client.get(url))
            .await
            .unwrap();
        let slow = serve(vec![("200 OK", "{}", Duration::from_millis(200))]).await;
        let result = request_json::<Value>(
            "turnstile",
            "siteverify",
            client.get(slow).timeout(Duration::from_millis(30)),
        )
        .await;
        assert!(result.unwrap_err().is_timeout());
        let calls = completed(&logs);
        assert!(calls[0]["duration_ms"].as_f64().unwrap() >= 35.0);
        assert_eq!(calls[1]["outcome"], "error");
        assert_eq!(calls[1]["error_kind"], "timeout");
    }

    #[tokio::test]
    async fn cancellation_and_connection_failure_are_visible() {
        let (logs, _guard) = capture();
        let url = serve(vec![("200 OK", "{}", Duration::from_millis(200))]).await;
        let client = reqwest::Client::new();
        let result = tokio::time::timeout(
            Duration::from_millis(30),
            request_json::<Value>("algolia", "search_top_k", client.get(url)),
        )
        .await;
        assert!(result.is_err());
        // Bind then close the port so a connection failure is deterministic.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        assert!(
            request_json::<Value>("turnstile", "siteverify", client.get(url))
                .await
                .is_err()
        );
        let calls = completed(&logs);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["outcome"], "cancelled");
        assert_eq!(calls[1]["outcome"], "error");
        assert_eq!(calls[1]["error_kind"], "connection");
    }

    fn aws_config(url: &str, retry: RetryConfig) -> aws_config::SdkConfig {
        aws_config::SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "test-key",
                "secret-key",
                None,
                None,
                "test",
            )))
            .endpoint_url(url)
            .retry_config(retry)
            .build()
    }

    #[tokio::test]
    async fn aws_clients_log_operations_and_service_errors() {
        let (logs, _guard) = capture();
        let url = serve(vec![
            ("200 OK", "{}", Duration::from_millis(20)),
            (
                "400 Bad Request",
                "{\"__type\":\"ValidationException\",\"message\":\"secret-body\"}",
                Duration::ZERO,
            ),
            ("200 OK", "{\"MessageId\":\"id\"}", Duration::ZERO),
            (
                "200 OK",
                "{\"Parameter\":{\"Value\":\"secret-value\"}}",
                Duration::ZERO,
            ),
        ])
        .await;
        let config = aws_config(&url, RetryConfig::disabled());
        let dynamo = dynamodb_client(&config);
        dynamo
            .get_item()
            .table_name("secret-table")
            .send()
            .await
            .unwrap();
        assert!(
            dynamo
                .put_item()
                .table_name("secret-table")
                .send()
                .await
                .is_err()
        );
        ses_client(&config).send_email().send().await.unwrap();
        ssm_client(&config)
            .get_parameter()
            .name("secret-parameter")
            .send()
            .await
            .unwrap();
        let calls = completed(&logs);
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert_eq!(calls[0]["operation"], "GetItem");
        assert_eq!(calls[0]["outcome"], "success");
        assert_eq!(calls[0]["http_status"], 200);
        assert!(calls[0]["duration_ms"].as_f64().unwrap() >= 15.0);
        assert_eq!(calls[1]["operation"], "PutItem");
        assert_eq!(calls[1]["outcome"], "error");
        assert_eq!(calls[1]["http_status"], 400);
        assert_eq!(calls[1]["error_kind"], "service");
        assert_eq!(calls[0]["attempts"], 1);
        assert_eq!(calls[2]["operation"], "SendEmail");
        assert_eq!(calls[3]["operation"], "GetParameter");
        assert_ne!(calls[0]["service"], calls[2]["service"]);
        assert_ne!(calls[2]["service"], calls[3]["service"]);
        assert!(!format!("{:?}", logs.events()).contains("secret"));
    }

    #[tokio::test]
    async fn aws_retries_are_one_timed_logical_operation() {
        let (logs, _guard) = capture();
        let url = serve(vec![
            (
                "500 Internal Server Error",
                "{\"__type\":\"InternalServerError\"}",
                Duration::ZERO,
            ),
            ("200 OK", "{}", Duration::from_millis(20)),
        ])
        .await;
        let retry = RetryConfig::standard()
            .with_max_attempts(2)
            .with_initial_backoff(Duration::from_millis(10));
        let client = dynamodb_client(&aws_config(&url, retry));
        client.get_item().table_name("table").send().await.unwrap();
        let calls = completed(&logs);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["outcome"], "success");
        assert_eq!(calls[0]["http_status"], json!(200));
        assert_eq!(calls[0]["attempts"], 2);
        assert!(calls[0]["duration_ms"].as_f64().unwrap() >= 15.0);
        let attempts: Vec<_> = logs
            .events()
            .into_iter()
            .map(|event| event["fields"].clone())
            .filter(|fields| fields["message"] == "Outbound attempt completed")
            .collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["http_status"], 500);
        assert_eq!(attempts[0]["outcome"], "error");
        assert_eq!(attempts[1]["http_status"], 200);
        assert_eq!(attempts[1]["outcome"], "success");
        assert_eq!(attempts[0]["call_id"], calls[0]["call_id"]);
        assert_eq!(attempts[1]["call_id"], calls[0]["call_id"]);
    }

    #[tokio::test]
    async fn concurrent_calls_keep_their_identity_and_aws_cancellation_is_logged() {
        let (logs, _guard) = capture();
        let slow = serve(vec![("200 OK", "{}", Duration::from_millis(200))]).await;
        let fast = serve(vec![("200 OK", "{}", Duration::from_millis(10))]).await;
        let dynamo = dynamodb_client(&aws_config(&slow, RetryConfig::disabled()));
        let client = reqwest::Client::new();
        let (aws, http) = tokio::join!(
            tokio::time::timeout(
                Duration::from_millis(50),
                dynamo.get_item().table_name("table").send()
            ),
            request_json::<Value>("algolia", "search_by_points", client.get(fast)),
        );
        assert!(aws.is_err());
        assert!(http.is_ok());
        let events = logs.events();
        let starts: Vec<_> = events
            .iter()
            .map(|event| &event["fields"])
            .filter(|fields| fields["message"] == "Outbound call started")
            .collect();
        let calls = completed(&logs);
        assert_eq!(starts.len(), 2);
        assert_eq!(calls.len(), 2);
        assert_ne!(starts[0]["call_id"], starts[1]["call_id"]);
        for start in starts {
            let call = calls
                .iter()
                .find(|call| call["call_id"] == start["call_id"])
                .unwrap();
            assert_eq!(call["operation"], start["operation"]);
            assert_eq!(
                call["outcome"],
                if start["operation"] == "GetItem" {
                    "cancelled"
                } else {
                    "success"
                }
            );
        }
    }
}
