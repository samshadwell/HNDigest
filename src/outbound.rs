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

#[cfg(test)]
mod tests;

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
