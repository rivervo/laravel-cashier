//! A small client for Stripe's REST API, sent through Laravel's HTTP client.
//!
//! Cashier talks to Stripe directly rather than through an SDK. Requests are form-encoded the
//! same way Stripe's PHP SDK encodes them, every request sends the pinned
//! [`STRIPE_VERSION`](crate::STRIPE_VERSION), and responses are `serde_json::Value`s, the
//! counterpart of the SDK's `StripeObject`s.

use std::time::Duration;

use laravel::http::Method;
use laravel::http::client::{self, Backoff};
use serde_json::{Map, Value};

use crate::config::{CashierConfig, config};
use crate::errors::StripeError;

/// Options for a single request, the counterpart of the PHP SDK's request options.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    /// Sent as the `Idempotency-Key` header.
    pub idempotency_key: Option<String>,
    /// Sent as the `Stripe-Account` header, to act on a connected account.
    pub stripe_account: Option<String>,
}

impl RequestOptions {
    /// Read request options from a JSON object with `idempotency_key` and `stripe_account`
    /// keys, the way PHP Cashier accepts them as an array.
    pub fn from_value(value: &Value) -> Self {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);

        Self {
            idempotency_key: text("idempotency_key"),
            stripe_account: text("stripe_account"),
        }
    }
}

/// A Stripe API client, configured from [`CashierConfig`].
///
/// [`Cashier::stripe()`](crate::Cashier::stripe) returns one with the configured secret key.
#[derive(Clone)]
pub struct Stripe {
    api_base: String,
    secret: Option<String>,
    version: String,
    max_network_retries: u32,
    logger: Option<String>,
}

tokio::task_local! {
    /// The network retries of the requests made while handling a webhook.
    static NETWORK_RETRIES: u32;
}

/// Run `future` with `retries` network retries for the Stripe requests it makes, the counterpart
/// of PHP's `Stripe::setMaxNetworkRetries`, scoped to the future rather than to the process.
pub async fn with_network_retries<F: std::future::Future>(retries: u32, future: F) -> F::Output {
    NETWORK_RETRIES.scope(retries, future).await
}

impl std::fmt::Debug for Stripe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Stripe")
            .field("api_base", &self.api_base)
            .field("version", &self.version)
            .field("max_network_retries", &self.max_network_retries)
            .finish_non_exhaustive()
    }
}

impl Stripe {
    /// A client with the configured secret key and API base.
    pub fn new() -> Self {
        Self::from_config(&config())
    }

    /// A client with the given configuration's secret key and API base.
    pub fn from_config(config: &CashierConfig) -> Self {
        Self {
            api_base: config.api_base.trim_end_matches('/').to_owned(),
            secret: config.secret.clone(),
            version: crate::STRIPE_VERSION.to_owned(),
            max_network_retries: NETWORK_RETRIES.try_with(|retries| *retries).unwrap_or(0),
            logger: config.logger.clone().filter(|logger| !logger.is_empty()),
        }
    }

    /// Use another secret key, the counterpart of PHP's `Cashier::stripe(['api_key' => ..])`.
    #[must_use]
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.secret = Some(key.into());
        self
    }

    /// Use another API base URL.
    #[must_use]
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_owned();
        self
    }

    /// Retry requests that fail with a network error, a `409`, a `429`, or a `5xx` status.
    ///
    /// Like Stripe's SDKs, `POST` requests then send an idempotency key so a retry can't apply
    /// twice.
    #[must_use]
    pub fn with_max_network_retries(mut self, retries: u32) -> Self {
        self.max_network_retries = retries;
        self
    }

    /// The base URL requests are sent to.
    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    /// Send a `GET` request, encoding `params` in the query string.
    pub async fn get(&self, path: &str, params: Value) -> laravel::Result<Value> {
        self.request(Method::GET, path, params, &RequestOptions::default())
            .await
    }

    /// Send a `POST` request, encoding `params` as a form body.
    pub async fn post(&self, path: &str, params: Value) -> laravel::Result<Value> {
        self.request(Method::POST, path, params, &RequestOptions::default())
            .await
    }

    /// Send a `DELETE` request.
    pub async fn delete(&self, path: &str, params: Value) -> laravel::Result<Value> {
        self.request(Method::DELETE, path, params, &RequestOptions::default())
            .await
    }

    /// Send a request to the v1 API with request options.
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        params: Value,
        options: &RequestOptions,
    ) -> laravel::Result<Value> {
        let pairs = encode(&params);
        let url = format!("{}{}", self.api_base, path);
        let is_post = method == Method::POST;
        let mut request = client::request(method.clone(), url);

        if is_post {
            request = request.form(pairs);
        } else if !pairs.is_empty() {
            request = request.query(pairs);
        }

        self.send(request, is_post, options).await
    }

    /// Send a `POST` request with a JSON body to Stripe's v2 API, such as
    /// `/v2/billing/meter_events`.
    pub async fn post_v2(&self, path: &str, body: Value, options: &RequestOptions) -> laravel::Result<Value> {
        let url = format!("{}{}", self.api_base, path);
        let request = client::request(Method::POST, url).json(body);

        self.send(request, true, options).await
    }

    async fn send(
        &self,
        mut request: client::PendingRequest,
        is_post: bool,
        options: &RequestOptions,
    ) -> laravel::Result<Value> {
        let Some(secret) = self.secret.as_deref().filter(|secret| !secret.is_empty()) else {
            return Err(laravel::abort_with(
                500,
                "The Stripe secret key isn't configured. Set STRIPE_SECRET in your environment.",
            ));
        };

        request = request
            .token(secret)
            .accept_json()
            .header("stripe-version", &self.version);

        let idempotency_key = options
            .idempotency_key
            .clone()
            .or_else(|| (is_post && self.max_network_retries > 0).then(|| laravel::str::uuid().to_string()));
        if let Some(key) = idempotency_key {
            request = request.header("idempotency-key", key);
        }
        if let Some(account) = &options.stripe_account {
            request = request.header("stripe-account", account);
        }
        if self.max_network_retries > 0 {
            request = request
                .retry(
                    self.max_network_retries + 1,
                    Backoff::exponential(Duration::from_millis(500)),
                )
                .retry_when(|error, _| match error {
                    client::Error::Connection(_) => true,
                    client::Error::Status(response) => {
                        let status = response.status().as_u16();
                        status == 409 || status == 429 || status >= 500
                    }
                    _ => false,
                });
        }

        let response = match request.await {
            Ok(response) => response,
            Err(client::Error::Status(response)) => *response,
            Err(error) => return Err(error.into()),
        };

        let body: Value = if response.text().trim().is_empty() {
            Value::Null
        } else {
            response.json()?
        };

        if response.successful() {
            return Ok(body);
        }

        let error = stripe_error(response.status().as_u16(), body);
        if let Some(channel) = &self.logger {
            tracing::error!(
                target: "laravel_cashier::stripe",
                channel = %channel,
                status = error.status,
                kind = %error.kind,
                code = ?error.code,
                "{}",
                error.message,
            );
        }
        Err(error.into())
    }
}

impl Default for Stripe {
    fn default() -> Self {
        Self::new()
    }
}

fn stripe_error(status: u16, body: Value) -> StripeError {
    let error = body.get("error").cloned().unwrap_or(body);
    let text = |key: &str| error.get(key).and_then(Value::as_str).map(str::to_owned);

    StripeError {
        status,
        kind: text("type").unwrap_or_else(|| "api_error".into()),
        code: text("code"),
        decline_code: text("decline_code"),
        param: text("param"),
        message: text("message").unwrap_or_else(|| format!("The Stripe API responded with status {status}.")),
        raw: error,
    }
}

/// Encode a path segment, such as an object ID, so it can't change the path.
pub(crate) fn segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' if value != "." && value != ".." => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Flatten parameters into form pairs the way Stripe's PHP SDK does: nested objects become
/// `key[child]`, lists become `key[0]`, booleans become `true` and `false`, `null` becomes an
/// empty value (which unsets a field), and empty objects and lists are left out.
pub fn encode(params: &Value) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Value::Object(map) = params {
        flatten_object(map, None, &mut pairs);
    }
    pairs
}

fn flatten_object(map: &Map<String, Value>, parent: Option<&str>, pairs: &mut Vec<(String, String)>) {
    for (key, value) in map {
        let key = match parent {
            Some(parent) => format!("{parent}[{key}]"),
            None => key.clone(),
        };
        flatten_value(value, key, pairs);
    }
}

fn flatten_value(value: &Value, key: String, pairs: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => flatten_object(map, Some(&key), pairs),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                flatten_value(item, format!("{key}[{index}]"), pairs);
            }
        }
        Value::Null => pairs.push((key, String::new())),
        Value::Bool(value) => pairs.push((key, value.to_string())),
        Value::Number(number) => pairs.push((key, number.to_string())),
        Value::String(text) => pairs.push((key, text.clone())),
    }
}

/// Merge `overrides` into `base`, replacing keys that both objects have, like PHP's
/// `array_merge`.
pub(crate) fn merge(mut base: Value, overrides: Value) -> Value {
    if let (Value::Object(base_map), Value::Object(overrides)) = (&mut base, overrides) {
        for (key, value) in overrides {
            base_map.insert(key, value);
        }
    }
    base
}

/// Merge objects recursively, like PHP's `array_merge_recursive` for string keys: nested
/// objects merge, and lists append.
pub(crate) fn merge_recursive(mut base: Value, overrides: Value) -> Value {
    if let (Value::Object(base_map), Value::Object(overrides)) = (&mut base, overrides) {
        for (key, value) in overrides {
            match base_map.remove(&key) {
                Some(existing @ Value::Object(_)) if value.is_object() => {
                    base_map.insert(key, merge_recursive(existing, value));
                }
                Some(Value::Array(mut existing)) => {
                    match value {
                        Value::Array(items) => existing.extend(items),
                        other => existing.push(other),
                    }
                    base_map.insert(key, Value::Array(existing));
                }
                Some(existing) if !existing.is_object() && !value.is_object() => {
                    base_map.insert(key, Value::Array(vec![existing, value]));
                }
                _ => {
                    base_map.insert(key, value);
                }
            }
        }
    }
    base
}

/// An object from `value`, treating `null` as an empty object.
pub(crate) fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parameters_are_flattened_like_the_php_sdk() {
        let pairs = encode(&json!({
            "customer": "cus_123",
            "items": [{ "price": "price_a", "quantity": 2 }, { "price": "price_b" }],
            "expand": ["latest_invoice.confirmation_secret"],
            "off_session": true,
            "metadata": { "type": "default" },
            "description": null,
            "tax_rates": [],
        }));

        assert_eq!(
            pairs,
            vec![
                ("customer".into(), "cus_123".into()),
                ("items[0][price]".into(), "price_a".into()),
                ("items[0][quantity]".into(), "2".into()),
                ("items[1][price]".into(), "price_b".into()),
                ("expand[0]".into(), "latest_invoice.confirmation_secret".into()),
                ("off_session".into(), "true".into()),
                ("metadata[type]".into(), "default".into()),
                ("description".into(), String::new()),
            ]
        );
    }

    #[test]
    fn path_segments_are_encoded() {
        assert_eq!(segment("cus_123"), "cus_123");
        assert_eq!(segment("../admin"), "..%2Fadmin");
        assert_eq!(segment(".."), "%2E%2E");
    }

    #[test]
    fn recursive_merges_combine_nested_objects() {
        let merged = merge_recursive(
            json!({ "mode": "subscription", "subscription_data": { "metadata": { "type": "default" } } }),
            json!({ "subscription_data": { "metadata": { "plan": "pro" } }, "success_url": "https://a" }),
        );

        assert_eq!(
            merged,
            json!({
                "mode": "subscription",
                "subscription_data": { "metadata": { "type": "default", "plan": "pro" } },
                "success_url": "https://a",
            })
        );
    }
}
