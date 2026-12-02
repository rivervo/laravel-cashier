//! Invoice taxes, the counterpart of `Laravel\Cashier\Tax`.

use serde_json::{Value, json};

use crate::stripe::segment;
use crate::{Cashier, text};

/// One tax amount of an invoice, with its tax rate when Stripe Tax didn't calculate it.
#[derive(Debug, Clone)]
pub struct Tax {
    amount: i64,
    currency: String,
    tax_rate: Option<Value>,
}

impl Tax {
    /// A tax amount in `currency`, with its Stripe tax rate.
    pub fn new(amount: i64, currency: impl Into<String>, tax_rate: Option<Value>) -> Self {
        Self {
            amount,
            currency: currency.into(),
            tax_rate,
        }
    }

    /// The tax's currency.
    pub fn currency(&self) -> &str {
        &self.currency
    }

    /// The formatted amount.
    pub fn amount(&self) -> String {
        Cashier::format_amount(self.amount, Some(&self.currency), None)
    }

    /// The amount in the currency's smallest unit.
    pub fn raw_amount(&self) -> i64 {
        self.amount
    }

    /// Whether the tax rate is included in the prices.
    pub fn is_inclusive(&self) -> bool {
        self.tax_rate
            .as_ref()
            .and_then(|rate| rate["inclusive"].as_bool())
            .unwrap_or(false)
    }

    /// The Stripe tax rate.
    pub fn tax_rate(&self) -> Option<&Value> {
        self.tax_rate.as_ref()
    }

    /// A field of the tax rate, such as `display_name`, `jurisdiction`, or `percentage`, like
    /// PHP's `$tax->display_name`.
    pub fn field(&self, key: &str) -> Option<&Value> {
        self.tax_rate
            .as_ref()
            .and_then(|rate| rate.get(key))
            .filter(|value| !value.is_null())
    }
}

/// The tax rate of a `tax_rate_details` object: the expanded rate, or the rate loaded from
/// Stripe. A rate that can't be loaded is `None`, as in PHP.
pub(crate) async fn tax_rate(details: &Value) -> Option<Value> {
    match &details["tax_rate"] {
        rate @ Value::Object(_) if rate.get("id").is_some() => Some(rate.clone()),
        Value::String(id) => Cashier::stripe()
            .get(&format!("/v1/tax_rates/{}", segment(id)), json!({}))
            .await
            .ok(),
        _ => None,
    }
}

/// Whether a tax entry is a `tax_rate_details` tax.
pub(crate) fn is_rate_details(tax: &Value) -> bool {
    text(tax, "type") == Some("tax_rate_details") && tax["tax_rate_details"].is_object()
}
