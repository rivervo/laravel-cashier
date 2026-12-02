//! Invoice payments, the counterpart of `Laravel\Cashier\InvoicePayment`.

use serde::Serialize;
use serde_json::Value;

use crate::{Cashier, text};

/// A payment of an invoice. It serializes as the Stripe invoice payment itself.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct InvoicePayment {
    payment: Value,
}

impl InvoicePayment {
    /// Wrap a Stripe invoice payment.
    pub fn new(payment: Value) -> Self {
        Self { payment }
    }

    /// The formatted amount.
    pub fn amount(&self) -> String {
        Cashier::format_amount(self.raw_amount(), Some(self.currency()), None)
    }

    /// The amount paid, or else the amount requested.
    pub fn raw_amount(&self) -> i64 {
        self.payment["amount_paid"]
            .as_i64()
            .or_else(|| self.payment["amount_requested"].as_i64())
            .unwrap_or_default()
    }

    /// The payment's currency.
    pub fn currency(&self) -> &str {
        text(&self.payment, "currency").unwrap_or_default()
    }

    /// The payment's status.
    pub fn status(&self) -> &str {
        text(&self.payment, "status").unwrap_or_default()
    }

    /// Whether the payment is paid.
    pub fn is_completed(&self) -> bool {
        self.status() == "paid"
    }

    /// The Stripe invoice payment.
    pub fn as_stripe_invoice_payment(&self) -> &Value {
        &self.payment
    }
}

impl std::ops::Index<&str> for InvoicePayment {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        &self.payment[key]
    }
}
