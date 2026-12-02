//! Payments, the counterpart of `Laravel\Cashier\Payment`.

use serde::Serialize;
use serde_json::{Value, json};

use crate::billable::Billable;
use crate::errors::IncompletePayment;
use crate::stripe::segment;
use crate::{Cashier, text};

/// A Stripe PaymentIntent.
///
/// It serializes as the PaymentIntent itself, like PHP's `toArray` and `toJson`.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Payment {
    payment_intent: Value,
}

impl Payment {
    /// Wrap a Stripe PaymentIntent.
    pub fn new(payment_intent: Value) -> Self {
        Self { payment_intent }
    }

    /// The PaymentIntent's ID.
    pub fn id(&self) -> &str {
        text(&self.payment_intent, "id").unwrap_or_default()
    }

    /// The PaymentIntent's status.
    pub fn status(&self) -> &str {
        text(&self.payment_intent, "status").unwrap_or_default()
    }

    /// The formatted amount, such as `$10.00`.
    pub fn amount(&self) -> String {
        Cashier::format_amount(self.raw_amount(), text(&self.payment_intent, "currency"), None)
    }

    /// The amount in the currency's smallest unit.
    pub fn raw_amount(&self) -> i64 {
        self.payment_intent["amount"].as_i64().unwrap_or_default()
    }

    /// The client secret, for confirming the payment with Stripe.js.
    pub fn client_secret(&self) -> Option<&str> {
        text(&self.payment_intent, "client_secret")
    }

    /// Whether the payment needs a new payment method.
    pub fn requires_payment_method(&self) -> bool {
        self.status() == "requires_payment_method"
    }

    /// Whether the payment needs the customer to act, such as for 3D Secure.
    pub fn requires_action(&self) -> bool {
        self.status() == "requires_action"
    }

    /// Whether the payment needs to be confirmed.
    pub fn requires_confirmation(&self) -> bool {
        self.status() == "requires_confirmation"
    }

    /// Whether the payment is authorized and waits to be captured.
    pub fn requires_capture(&self) -> bool {
        self.status() == "requires_capture"
    }

    /// Whether the payment was canceled.
    pub fn is_canceled(&self) -> bool {
        self.status() == "canceled"
    }

    /// Whether the payment succeeded.
    pub fn is_succeeded(&self) -> bool {
        self.status() == "succeeded"
    }

    /// Whether the payment is processing.
    pub fn is_processing(&self) -> bool {
        self.status() == "processing"
    }

    /// Return [`IncompletePayment`] when the payment needs a payment method, an action, or a
    /// confirmation.
    pub fn validate(&self) -> Result<(), IncompletePayment> {
        if self.requires_payment_method() {
            Err(IncompletePayment::payment_method_required(self.clone()))
        } else if self.requires_action() {
            Err(IncompletePayment::requires_action(self.clone()))
        } else if self.requires_confirmation() {
            Err(IncompletePayment::requires_confirmation(self.clone()))
        } else {
            Ok(())
        }
    }

    /// Capture an authorized payment.
    pub async fn capture(&mut self, options: Value) -> laravel::Result<&Value> {
        self.payment_intent = self.action("capture", options).await?;
        Ok(&self.payment_intent)
    }

    /// Cancel the payment.
    pub async fn cancel(&mut self, options: Value) -> laravel::Result<&Value> {
        self.payment_intent = self.action("cancel", options).await?;
        Ok(&self.payment_intent)
    }

    /// Confirm the payment, returning the confirmed PaymentIntent.
    pub async fn confirm(&self, options: Value) -> laravel::Result<Value> {
        self.action("confirm", options).await
    }

    async fn action(&self, action: &str, options: Value) -> laravel::Result<Value> {
        Cashier::stripe()
            .post(&format!("/v1/payment_intents/{}/{action}", segment(self.id())), options)
            .await
    }

    /// The billable model the payment belongs to.
    pub async fn customer<B: Billable>(&self) -> laravel::Result<Option<B>> {
        Cashier::find_billable::<B>(crate::id_of(&self.payment_intent["customer"])).await
    }

    /// The Stripe PaymentIntent.
    pub fn as_stripe_payment_intent(&self) -> &Value {
        &self.payment_intent
    }

    /// Reload the PaymentIntent from Stripe, with the given fields expanded.
    pub async fn refresh(&mut self, expand: &[&str]) -> laravel::Result<()> {
        self.payment_intent = Cashier::stripe()
            .get(
                &format!("/v1/payment_intents/{}", segment(self.id())),
                json!({ "expand": expand }),
            )
            .await?;
        Ok(())
    }
}

impl std::ops::Index<&str> for Payment {
    type Output = Value;

    /// A field of the PaymentIntent, like PHP's `$payment->status`.
    fn index(&self, key: &str) -> &Value {
        &self.payment_intent[key]
    }
}
