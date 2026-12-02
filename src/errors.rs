//! The errors Cashier returns, mirroring PHP Cashier's exceptions.
//!
//! Every Cashier method returns [`laravel::Result`]. To handle one of these errors, such as an
//! [`IncompletePayment`] that needs the customer to confirm a payment, downcast it:
//!
//! ```no_run
//! # async fn example(error: laravel::Error) {
//! use laravel_cashier::IncompletePayment;
//!
//! if let Some(incomplete) = error.downcast_ref::<IncompletePayment>() {
//!     let payment_intent = incomplete.payment.id();
//! }
//! # }
//! ```

use serde_json::Value;

use crate::payment::Payment;

/// An error that the Stripe API returned.
///
/// Stripe's PHP SDK throws one exception class per error type. Here the type is
/// [`kind`](Self::kind), such as `card_error` or `invalid_request_error`.
#[derive(Debug, Clone, thiserror::Error)]
#[error("Stripe API error ({status}): {message}")]
pub struct StripeError {
    /// The HTTP status of the response.
    pub status: u16,
    /// The error's type, such as `card_error`, `invalid_request_error`, or `api_error`.
    pub kind: String,
    /// The error's code, such as `resource_missing` or `card_declined`.
    pub code: Option<String>,
    /// The card issuer's reason for a decline.
    pub decline_code: Option<String>,
    /// The request parameter the error relates to.
    pub param: Option<String>,
    /// The human-readable message.
    pub message: String,
    /// The response's whole `error` object.
    pub raw: Value,
}

impl StripeError {
    /// Whether the error is an `invalid_request_error`, such as a missing resource.
    pub fn is_invalid_request(&self) -> bool {
        self.kind == "invalid_request_error"
    }

    /// Whether the error is a `card_error`, such as a declined card.
    pub fn is_card_error(&self) -> bool {
        self.kind == "card_error"
    }

    /// The PaymentIntent the error relates to, if Stripe returned one.
    pub fn payment_intent(&self) -> Option<&Value> {
        self.raw.get("payment_intent").filter(|value| value.is_object())
    }
}

/// A payment that needs the customer to act, such as to confirm it with 3D Secure.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct IncompletePayment {
    /// The payment that is incomplete.
    pub payment: Payment,
    /// Why the payment is incomplete.
    pub message: String,
}

impl IncompletePayment {
    pub(crate) fn payment_method_required(payment: Payment) -> Self {
        Self {
            payment,
            message: "The payment attempt failed because of an invalid payment method.".into(),
        }
    }

    pub(crate) fn requires_action(payment: Payment) -> Self {
        Self {
            payment,
            message: "The payment attempt failed because additional action is required before it can be completed."
                .into(),
        }
    }

    pub(crate) fn requires_confirmation(payment: Payment) -> Self {
        Self {
            payment,
            message: "The payment attempt failed because it needs to be confirmed before it can be completed.".into(),
        }
    }
}

/// The billable model isn't a Stripe customer yet.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{model} is not a Stripe customer yet. See the create_as_stripe_customer method.")]
pub struct InvalidCustomer {
    /// The model's name.
    pub model: String,
}

/// The billable model is already a Stripe customer.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{model} is already a Stripe customer with ID {stripe_id}.")]
pub struct CustomerAlreadyCreated {
    /// The model's name.
    pub model: String,
    /// The model's Stripe customer ID.
    pub stripe_id: String,
}

/// A payment method belongs to another customer.
#[derive(Debug, Clone, thiserror::Error)]
#[error("The payment method `{payment_method}`'s customer `{customer}` does not belong to this customer `{owner}`.")]
pub struct InvalidPaymentMethod {
    /// The payment method's ID.
    pub payment_method: String,
    /// The customer the payment method belongs to.
    pub customer: String,
    /// The billable model's Stripe customer ID.
    pub owner: String,
}

/// An invoice belongs to another customer.
#[derive(Debug, Clone, thiserror::Error)]
#[error("The invoice `{invoice}` does not belong to this customer `{owner}`.")]
pub struct InvalidInvoice {
    /// The invoice's ID.
    pub invoice: String,
    /// The billable model's Stripe customer ID.
    pub owner: String,
}

/// A customer balance transaction belongs to another customer.
#[derive(Debug, Clone, thiserror::Error)]
#[error("The transaction `{transaction}` does not belong to customer `{owner}`.")]
pub struct InvalidCustomerBalanceTransaction {
    /// The transaction's ID.
    pub transaction: String,
    /// The billable model's Stripe customer ID.
    pub owner: String,
}

/// A subscription can't be updated as asked.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct SubscriptionUpdateFailure(pub String);

impl SubscriptionUpdateFailure {
    pub(crate) fn incomplete_subscription(stripe_id: &str) -> Self {
        Self(format!(
            "The subscription \"{stripe_id}\" cannot be updated because its payment is incomplete."
        ))
    }

    pub(crate) fn duplicate_price(stripe_id: &str, price: &str) -> Self {
        Self(format!(
            "The price \"{price}\" is already attached to subscription \"{stripe_id}\"."
        ))
    }

    pub(crate) fn cannot_delete_last_price(stripe_id: &str) -> Self {
        Self(format!(
            "The price on subscription \"{stripe_id}\" cannot be removed because it is the last one."
        ))
    }
}

/// An argument that Cashier can't use, the counterpart of PHP's `InvalidArgumentException` and
/// `LogicException`.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct InvalidArgument(pub String);

impl InvalidArgument {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// A webhook request whose `Stripe-Signature` header doesn't match its payload.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct SignatureVerificationError(pub String);
