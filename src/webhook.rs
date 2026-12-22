//! Stripe webhooks: signature verification, the `WebhookReceived` and `WebhookHandled` events,
//! and keeping subscriptions and customers in sync, like PHP Cashier's `WebhookController`.
//!
//! To react to other events, listen for [`WebhookReceived`] or [`WebhookHandled`] and read
//! `event.payload["type"]`.

use std::sync::Arc;

use hmac::{Hmac, KeyInit, Mac};
use laravel::container::Inject;
use laravel::event::Event;
use laravel::http::{IntoResponse, Request, Response, StatusCode};
use laravel::time::Timestamp;
use serde_json::{Value, json};
use sha2::Sha256;

use crate::billable::{Billable, ColumnChanges, save_columns};
use crate::config::config;
use crate::errors::SignatureVerificationError;
use crate::payment::Payment;
use crate::stripe::segment;
use crate::subscription::{NewSubscription, Subscription, SubscriptionStatus, now, unix_field};
use crate::subscription_item::SubscriptionItem;
use crate::{Cashier, id_of, text};

/// The events `cashier:webhook` subscribes a new endpoint to: the events Cashier handles.
pub const DEFAULT_EVENTS: [&str; 8] = [
    "customer.subscription.created",
    "customer.subscription.updated",
    "customer.subscription.deleted",
    "customer.updated",
    "customer.deleted",
    "payment_method.automatically_updated",
    "invoice.payment_action_required",
    "invoice.payment_succeeded",
];

/// [`DEFAULT_EVENTS`] as owned strings, the default of
/// [`CashierConfig::webhook_events`](crate::CashierConfig::webhook_events).
pub fn default_events() -> Vec<String> {
    DEFAULT_EVENTS.iter().map(|event| (*event).to_owned()).collect()
}

/// Dispatched for every webhook Stripe sends, before Cashier handles it.
#[derive(Debug, Clone, Event)]
pub struct WebhookReceived {
    /// The webhook's JSON payload: a Stripe event.
    pub payload: Value,
}

/// Dispatched after Cashier handles a webhook of one of the [`DEFAULT_EVENTS`].
#[derive(Debug, Clone, Event)]
pub struct WebhookHandled {
    /// The webhook's JSON payload: a Stripe event.
    pub payload: Value,
}

/// How a webhook was handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Cashier handled the event and responds with `Webhook Handled`.
    Handled,
    /// Cashier handled the event and responds with an empty body, as PHP Cashier does after
    /// deleting an `incomplete_expired` subscription.
    HandledEmpty,
    /// Cashier doesn't handle the event and responds with an empty body.
    Missing,
}

type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;
type Process = Arc<dyn Fn(Value) -> BoxFuture<laravel::Result<Outcome>> + Send + Sync>;

/// A handler of a webhook event, registered with
/// [`CashierServiceProvider::handle_webhook`](crate::CashierServiceProvider::handle_webhook).
pub type WebhookHandler = Arc<dyn Fn(Value) -> BoxFuture<laravel::Result<()>> + Send + Sync>;

/// Sends the payment confirmation notification to a billable model.
pub(crate) type PaymentNotifier<B> = Arc<dyn Fn(B, Payment) -> BoxFuture<laravel::Result<()>> + Send + Sync>;

/// How the provider extends Cashier's webhook handling, the counterpart of extending PHP's
/// `WebhookController`.
pub(crate) struct WebhookOptions<B> {
    pub handlers: Vec<(String, WebhookHandler)>,
    pub subscription_type: Option<fn(&Value) -> String>,
    pub notifier: Option<PaymentNotifier<B>>,
}

impl<B> Clone for WebhookOptions<B> {
    fn clone(&self) -> Self {
        Self {
            handlers: self.handlers.clone(),
            subscription_type: self.subscription_type,
            notifier: self.notifier.clone(),
        }
    }
}

impl<B> Default for WebhookOptions<B> {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
            subscription_type: None,
            notifier: None,
        }
    }
}

impl<B> WebhookOptions<B> {
    fn subscription_type(&self, payload: &Value) -> String {
        let data = &payload["data"]["object"];
        text(&data["metadata"], "type")
            .or_else(|| text(&data["metadata"], "name"))
            .map(str::to_owned)
            .unwrap_or_else(|| match self.subscription_type {
                Some(resolve) => resolve(payload),
                None => "default".to_owned(),
            })
    }
}

/// The webhook processing for the billable model the provider was registered with.
#[doc(hidden)]
pub struct WebhookProcessor(Process);

/// The network retries of the Stripe requests made while handling a webhook, like PHP's
/// `setMaxNetworkRetries(3)` in the webhook controller.
pub const WEBHOOK_NETWORK_RETRIES: u32 = 3;

pub(crate) fn processor<B: Billable>(options: WebhookOptions<B>) -> WebhookProcessor {
    let options = Arc::new(options);
    WebhookProcessor(Arc::new(move |payload| {
        let options = Arc::clone(&options);
        Box::pin(async move { process::<B>(payload, &options).await })
    }))
}

/// `POST /stripe/webhook`: handle a Stripe webhook.
///
/// When `STRIPE_WEBHOOK_SECRET` is set, the request must carry a valid `Stripe-Signature`
/// header, or Cashier responds with `403`.
pub async fn handle_webhook(processor: Inject<WebhookProcessor>, request: Request) -> laravel::Result<Response> {
    let config = config();
    let payload = request.content().map(|body| body.to_vec()).unwrap_or_default();

    if let Some(secret) = config.webhook_secret.as_deref().filter(|secret| !secret.is_empty()) {
        verify_header(
            &payload,
            request.header("stripe-signature"),
            secret,
            config.webhook_tolerance,
            now().as_second(),
        )
        .map_err(|error| laravel::abort_with(403, error.0))?;
    }

    let payload: Value =
        serde_json::from_slice(&payload).map_err(|_| laravel::abort_with(400, "The webhook payload isn't JSON."))?;

    Ok(match (processor.0)(payload).await? {
        Outcome::Handled => (StatusCode::OK, "Webhook Handled").into_response(),
        Outcome::HandledEmpty | Outcome::Missing => StatusCode::OK.into_response(),
    })
}

/// Verify a `Stripe-Signature` header the way Stripe's SDKs do: the header's `t` timestamp and
/// one of its `v1` signatures must match an HMAC-SHA256 of `{t}.{payload}` with the secret, and
/// with a positive `tolerance`, the timestamp must be within that many seconds of `now`.
pub fn verify_header(
    payload: &[u8],
    header: Option<&str>,
    secret: &str,
    tolerance: i64,
    now: i64,
) -> Result<(), SignatureVerificationError> {
    let header = header.unwrap_or_default();
    let mut timestamp = None;
    let mut signatures = Vec::new();

    for item in header.split(',') {
        let mut parts = item.trim().splitn(2, '=');
        match (parts.next(), parts.next()) {
            (Some("t"), Some(value)) => timestamp = value.parse::<i64>().ok(),
            (Some("v1"), Some(value)) => signatures.push(value),
            _ => {}
        }
    }

    let Some(timestamp) = timestamp else {
        return Err(SignatureVerificationError(
            "Unable to extract timestamp and signatures from header".into(),
        ));
    };
    if signatures.is_empty() {
        return Err(SignatureVerificationError(
            "No signatures found with expected scheme".into(),
        ));
    }

    let found = signatures.iter().any(|signature| {
        let Ok(signature) = hex::decode(signature) else {
            return false;
        };
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
        mac.update(timestamp.to_string().as_bytes());
        mac.update(b".");
        mac.update(payload);
        mac.verify_slice(&signature).is_ok()
    });
    if !found {
        return Err(SignatureVerificationError(
            "No signatures found matching the expected signature for payload".into(),
        ));
    }

    if tolerance > 0 && (now - timestamp).abs() > tolerance {
        return Err(SignatureVerificationError(
            "Timestamp outside the tolerance zone".into(),
        ));
    }

    Ok(())
}

/// The `Stripe-Signature` header for a payload, as Stripe signs webhooks. Useful in tests.
pub fn signature_header(payload: &[u8], secret: &str, timestamp: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(payload);
    format!("t={timestamp},v1={}", hex::encode(mac.finalize().into_bytes()))
}

/// Handle a webhook payload for the billable model `B`, dispatching the events.
pub(crate) async fn process<B: Billable>(payload: Value, options: &WebhookOptions<B>) -> laravel::Result<Outcome> {
    let kind = text(&payload, "type").unwrap_or_default().to_owned();

    WebhookReceived {
        payload: payload.clone(),
    }
    .dispatch()
    .await?;

    let custom = options
        .handlers
        .iter()
        .find(|(event, _)| *event == kind)
        .map(|(_, handler)| Arc::clone(handler));

    let outcome = crate::stripe::with_network_retries(WEBHOOK_NETWORK_RETRIES, async {
        if let Some(handler) = custom {
            handler(payload.clone()).await?;
            return Ok(Some(Outcome::Handled));
        }
        handle::<B>(&kind, &payload, options).await
    })
    .await?;

    let Some(outcome) = outcome else {
        return Ok(Outcome::Missing);
    };

    WebhookHandled { payload }.dispatch().await?;

    Ok(outcome)
}

async fn handle<B: Billable>(
    kind: &str,
    payload: &Value,
    options: &WebhookOptions<B>,
) -> laravel::Result<Option<Outcome>> {
    let payload = payload.clone();
    Ok(Some(match kind {
        "customer.subscription.created" => subscription_created::<B>(&payload, options).await?,
        "customer.subscription.updated" => subscription_updated::<B>(&payload, options).await?,
        "customer.subscription.deleted" => subscription_deleted::<B>(&payload).await?,
        "customer.updated" => customer_updated::<B>(&payload).await?,
        "customer.deleted" => customer_deleted::<B>(&payload).await?,
        "payment_method.automatically_updated" => payment_method_automatically_updated::<B>(&payload).await?,
        "invoice.payment_action_required" => invoice_payment_action_required::<B>(&payload, options).await?,
        "invoice.payment_succeeded" => invoice_payment_succeeded::<B>(&payload).await?,
        _ => return Ok(None),
    }))
}

async fn user<B: Billable>(stripe_id: Option<&str>) -> laravel::Result<Option<B>> {
    Cashier::find_billable::<B>(stripe_id).await
}

fn single_price(data: &Value) -> (Option<String>, Option<i64>) {
    let items = data["items"]["data"].as_array().cloned().unwrap_or_default();
    if items.len() != 1 {
        return (None, None);
    }
    (
        text(&items[0]["price"], "id").map(str::to_owned),
        items[0]["quantity"].as_i64(),
    )
}

async fn subscription_created<B: Billable>(payload: &Value, options: &WebhookOptions<B>) -> laravel::Result<Outcome> {
    let data = &payload["data"]["object"];
    let Some(mut user) = user::<B>(id_of(&data["customer"])).await? else {
        return Ok(Outcome::Handled);
    };

    let stripe_id = text(data, "id").unwrap_or_default().to_owned();
    let exists = Subscription::query()
        .filter(Subscription::where_owned_by(&user) & Subscription::stripe_id.eq(&stripe_id))
        .exists()
        .await?;

    if !exists {
        let trial_ends_at = unix_field(data, "trial_end");
        let (stripe_price, quantity) = single_price(data);
        let stripe_status = text(data, "status").unwrap_or_default().to_owned();
        let r#type = options.subscription_type(payload);

        let subscription = match Subscription::query()
            .filter(Subscription::where_owned_by(&user) & Subscription::stripe_id.eq(&stripe_id))
            .first()
            .await?
        {
            Some(mut subscription) => {
                subscription
                    .update()
                    .r#type(r#type)
                    .stripe_status(stripe_status)
                    .stripe_price(stripe_price)
                    .quantity(quantity)
                    .trial_ends_at(trial_ends_at)
                    .ends_at(None::<Timestamp>)
                    .await?;
                subscription
            }
            None => {
                NewSubscription {
                    r#type,
                    stripe_id,
                    stripe_status,
                    stripe_price,
                    quantity,
                    trial_ends_at,
                    ends_at: None,
                }
                .create_for(&user)
                .await?
            }
        };

        for item in data["items"]["data"].as_array().into_iter().flatten() {
            crate::sync::update_or_create_item(subscription.id, item, None, None, false).await?;
        }
    }

    if user.billing_columns().trial_ends_at.is_some() {
        save_columns(
            &mut user,
            ColumnChanges {
                trial_ends_at: Some(None),
                ..ColumnChanges::default()
            },
        )
        .await?;
    }

    Ok(Outcome::Handled)
}

async fn subscription_updated<B: Billable>(payload: &Value, options: &WebhookOptions<B>) -> laravel::Result<Outcome> {
    let data = &payload["data"]["object"];
    let Some(user) = user::<B>(id_of(&data["customer"])).await? else {
        return Ok(Outcome::Handled);
    };

    let stripe_id = text(data, "id").unwrap_or_default().to_owned();
    let existing = Subscription::query()
        .filter(Subscription::where_owned_by(&user) & Subscription::stripe_id.eq(&stripe_id))
        .with(Subscription::items)
        .first()
        .await?;

    if text(data, "status") == Some(SubscriptionStatus::INCOMPLETE_EXPIRED) {
        if let Some(subscription) = existing {
            SubscriptionItem::query()
                .filter(SubscriptionItem::subscription_id.eq(subscription.id))
                .delete()
                .await?;
            subscription.delete().await?;
        }
        return Ok(Outcome::HandledEmpty);
    }

    let r#type = existing.as_ref().map_or_else(
        || options.subscription_type(payload),
        |subscription| subscription.r#type.clone(),
    );
    let (stripe_price, quantity) = single_price(data);

    let mut trial_ends_at = existing.as_ref().and_then(|subscription| subscription.trial_ends_at);
    if let Some(trial_end) = data.get("trial_end") {
        trial_ends_at = trial_end.as_i64().and_then(crate::subscription::from_unix);
    }

    let ends_at = if data["cancel_at_period_end"].as_bool().unwrap_or(false) {
        let on_trial = trial_ends_at.is_some_and(|ends| ends > now());
        if on_trial {
            trial_ends_at
        } else {
            match crate::subscription::period_end_from_stripe(data) {
                Some(end) => Some(end),
                None => match &existing {
                    Some(subscription) => subscription.current_period_end().await?,
                    None => None,
                },
            }
        }
    } else if let Some(at) = data["cancel_at"].as_i64().or_else(|| data["canceled_at"].as_i64()) {
        crate::subscription::from_unix(at)
    } else {
        None
    };

    let status = text(data, "status").map(str::to_owned);

    let subscription = match existing {
        Some(mut subscription) => {
            let mut update = subscription
                .update()
                .r#type(r#type)
                .stripe_price(stripe_price)
                .quantity(quantity)
                .trial_ends_at(trial_ends_at)
                .ends_at(ends_at);
            if let Some(status) = status {
                update = update.stripe_status(status);
            }
            update.await?;
            subscription
        }
        None => {
            let stripe_status = status.unwrap_or_default();
            NewSubscription {
                r#type,
                stripe_id,
                stripe_status,
                stripe_price,
                quantity,
                trial_ends_at,
                ends_at,
            }
            .create_for(&user)
            .await?
        }
    };

    if let Some(items) = data["items"]["data"].as_array() {
        let mut ids = Vec::new();
        for item in items {
            crate::sync::update_or_create_item(subscription.id, item, None, None, false).await?;
            ids.push(text(item, "id").unwrap_or_default().to_owned());
        }
        SubscriptionItem::query()
            .filter(SubscriptionItem::subscription_id.eq(subscription.id) & SubscriptionItem::stripe_id.is_not_in(ids))
            .delete()
            .await?;
    }

    Ok(Outcome::Handled)
}

async fn cancel_subscriptions(subscriptions: Vec<Subscription>) -> laravel::Result<()> {
    for mut subscription in subscriptions {
        subscription.skip_trial().mark_as_canceled().await?;
    }
    Ok(())
}

async fn subscription_deleted<B: Billable>(payload: &Value) -> laravel::Result<Outcome> {
    let data = &payload["data"]["object"];
    if let Some(user) = user::<B>(id_of(&data["customer"])).await? {
        let subscriptions = Subscription::query()
            .filter(
                Subscription::where_owned_by(&user) & Subscription::stripe_id.eq(text(data, "id").unwrap_or_default()),
            )
            .get()
            .await?;
        cancel_subscriptions(subscriptions).await?;
    }
    Ok(Outcome::Handled)
}

async fn customer_updated<B: Billable>(payload: &Value) -> laravel::Result<Outcome> {
    if let Some(mut user) = user::<B>(text(&payload["data"]["object"], "id")).await? {
        user.update_default_payment_method_from_stripe().await?;
    }
    Ok(Outcome::Handled)
}

async fn customer_deleted<B: Billable>(payload: &Value) -> laravel::Result<Outcome> {
    if let Some(mut user) = user::<B>(text(&payload["data"]["object"], "id")).await? {
        let subscriptions = Subscription::query()
            .filter(Subscription::where_owned_by(&user))
            .get()
            .await?;
        cancel_subscriptions(subscriptions).await?;

        save_columns(
            &mut user,
            ColumnChanges {
                stripe_id: Some(None),
                trial_ends_at: Some(None),
                pm_type: Some(None),
                pm_last_four: Some(None),
            },
        )
        .await?;
    }
    Ok(Outcome::Handled)
}

async fn payment_method_automatically_updated<B: Billable>(payload: &Value) -> laravel::Result<Outcome> {
    if let Some(mut user) = user::<B>(id_of(&payload["data"]["object"]["customer"])).await? {
        user.update_default_payment_method_from_stripe().await?;
    }
    Ok(Outcome::Handled)
}

/// Whether a value counts as true, the way PHP's truthiness reads Stripe metadata.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::String(text) => !text.is_empty() && text != "0",
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Null => false,
    }
}

fn invoice_is_on_session_checkout(payload: &Value) -> bool {
    let invoice = &payload["data"]["object"];
    truthy(&invoice["metadata"]["is_on_session_checkout"])
        || truthy(&invoice["parent"]["subscription_details"]["metadata"]["is_on_session_checkout"])
}

async fn invoice_payment_action_required<B: Billable>(
    payload: &Value,
    options: &WebhookOptions<B>,
) -> laravel::Result<Outcome> {
    let Some(notifier) = options
        .notifier
        .as_ref()
        .filter(|_| config().sends_payment_notifications())
    else {
        return Ok(Outcome::Handled);
    };
    if invoice_is_on_session_checkout(payload) {
        return Ok(Outcome::Handled);
    }

    let invoice = &payload["data"]["object"];
    let Some(user) = user::<B>(id_of(&invoice["customer"])).await? else {
        return Ok(Outcome::Handled);
    };

    let stripe = Cashier::stripe();
    let invoice = stripe
        .get(
            &format!("/v1/invoices/{}", segment(text(invoice, "id").unwrap_or_default())),
            json!({ "expand": ["payments"] }),
        )
        .await?;
    let latest = invoice["payments"]["data"]
        .as_array()
        .and_then(|payments| payments.last());
    if let Some(payment_intent) = latest.and_then(|payment| id_of(&payment["payment"]["payment_intent"])) {
        let intent = stripe
            .get(&format!("/v1/payment_intents/{}", segment(payment_intent)), json!({}))
            .await?;
        notifier(user, Payment::new(intent)).await?;
    }

    Ok(Outcome::Handled)
}

async fn invoice_payment_succeeded<B: Billable>(payload: &Value) -> laravel::Result<Outcome> {
    if !invoice_is_on_session_checkout(payload) {
        return Ok(Outcome::Handled);
    }

    let invoice = &payload["data"]["object"];
    let Some(subscription) = id_of(&invoice["parent"]["subscription_details"]["subscription"]) else {
        return Ok(Outcome::Handled);
    };

    if user::<B>(id_of(&invoice["customer"])).await?.is_some() {
        Cashier::stripe()
            .post(
                &format!("/v1/subscriptions/{}", segment(subscription)),
                json!({ "metadata": { "is_on_session_checkout": "" } }),
            )
            .await?;
    }

    Ok(Outcome::Handled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_are_verified_like_stripes_sdks() {
        let payload = br#"{"id":"evt_1","type":"customer.updated"}"#;
        let header = signature_header(payload, "whsec_test", 1_700_000_000);

        assert!(verify_header(payload, Some(&header), "whsec_test", 300, 1_700_000_100).is_ok());
        assert!(verify_header(payload, Some(&header), "whsec_test", 0, 1_800_000_000).is_ok());

        let error = verify_header(payload, Some(&header), "whsec_other", 300, 1_700_000_000).unwrap_err();
        assert_eq!(
            error.0,
            "No signatures found matching the expected signature for payload"
        );

        let error = verify_header(payload, Some(&header), "whsec_test", 300, 1_700_000_301).unwrap_err();
        assert_eq!(error.0, "Timestamp outside the tolerance zone");

        let error = verify_header(payload, None, "whsec_test", 300, 1_700_000_000).unwrap_err();
        assert_eq!(error.0, "Unable to extract timestamp and signatures from header");

        let error = verify_header(payload, Some("t=1700000000,v0=abc"), "whsec_test", 300, 1_700_000_000).unwrap_err();
        assert_eq!(error.0, "No signatures found with expected scheme");
    }

    #[test]
    fn on_session_checkout_flags_are_read_like_php() {
        assert!(invoice_is_on_session_checkout(
            &json!({ "data": { "object": { "metadata": { "is_on_session_checkout": "true" } } } })
        ));
        assert!(invoice_is_on_session_checkout(&json!({ "data": { "object": {
            "parent": { "subscription_details": { "metadata": { "is_on_session_checkout": "1" } } },
        } } })));
        assert!(!invoice_is_on_session_checkout(
            &json!({ "data": { "object": { "metadata": { "is_on_session_checkout": "" } } } })
        ));
    }
}
