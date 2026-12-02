//! Invoice lines, the counterpart of `Laravel\Cashier\InvoiceLineItem`.

use laravel::time::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};

use crate::stripe::segment;
use crate::subscription::unix_field;
use crate::tax::{is_rate_details, tax_rate};
use crate::{Cashier, id_of, text};

/// A line of an invoice. It serializes as the Stripe line item itself.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct InvoiceLineItem {
    item: Value,
    #[serde(skip)]
    customer_tax_exempt: Option<String>,
}

/// The way Carbon's `toFormattedDateString` writes a date, such as `Dec 2, 2026`.
pub(crate) fn formatted_date(time: Timestamp) -> String {
    time.strftime("%b %-d, %Y").to_string()
}

/// A percentage the way PHP prints a float: `21`, or `7.5`.
pub(crate) fn percentage(value: f64) -> String {
    let text = format!("{value}");
    text.strip_suffix(".0").map_or(text.clone(), str::to_owned)
}

impl InvoiceLineItem {
    /// Wrap a Stripe invoice line item.
    pub fn new(item: Value) -> Self {
        Self {
            item,
            customer_tax_exempt: None,
        }
    }

    pub(crate) fn of_invoice(invoice: &Value, item: Value) -> Self {
        Self {
            item,
            customer_tax_exempt: text(invoice, "customer_tax_exempt").map(str::to_owned),
        }
    }

    fn format(&self, amount: i64) -> String {
        Cashier::format_amount(amount, text(&self.item, "currency"), None)
    }

    /// The formatted amount.
    pub fn total(&self) -> String {
        self.format(self.raw_total())
    }

    /// The amount.
    pub fn raw_total(&self) -> i64 {
        self.item["amount"].as_i64().unwrap_or_default()
    }

    /// The line's description.
    pub fn description(&self) -> Option<&str> {
        text(&self.item, "description")
    }

    /// The line's quantity.
    pub fn quantity(&self) -> Option<i64> {
        self.item["quantity"].as_i64()
    }

    /// The formatted unit amount without tax: for an inclusive tax, the taxable amount per unit.
    pub fn unit_amount_excluding_tax(&self) -> String {
        let inclusive = self
            .taxes()
            .into_iter()
            .find(|tax| text(tax, "tax_behavior") == Some("inclusive"));

        if let Some(tax) = inclusive {
            let quantity = self.quantity().unwrap_or(1).max(1);
            let taxable = tax["taxable_amount"].as_f64().unwrap_or_default();
            return self.format((taxable / quantity as f64).round() as i64);
        }

        self.format(self.unit_amount().unwrap_or(0))
    }

    /// The unit amount, from the line's pricing.
    pub fn unit_amount(&self) -> Option<i64> {
        let pricing = self.item.get("pricing").filter(|pricing| pricing.is_object())?;
        if let Some(decimal) = pricing.get("unit_amount_decimal").filter(|value| !value.is_null()) {
            return decimal
                .as_str()
                .and_then(|value| value.parse::<f64>().ok())
                .or_else(|| decimal.as_f64())
                .map(|value| value as i64);
        }
        if text(pricing, "type") == Some("inline_price_data") {
            return pricing["inline_price_data"]["unit_amount"].as_i64();
        }
        None
    }

    /// The formatted unit amount, or `$0.00` when the line has none, as in PHP.
    pub fn formatted_unit_amount(&self) -> String {
        match self.unit_amount() {
            Some(amount) if amount != 0 => self.format(amount),
            _ => "$0.00".into(),
        }
    }

    /// Whether the line has both inclusive and exclusive taxes.
    pub async fn has_both_inclusive_and_exclusive_tax(&self) -> bool {
        self.inclusive_tax_percentage().await != 0.0 && self.exclusive_tax_percentage().await != 0.0
    }

    /// The total percentage of the line's inclusive tax rates.
    pub async fn inclusive_tax_percentage(&self) -> f64 {
        self.tax_percentage(true).await
    }

    /// The total percentage of the line's exclusive tax rates.
    pub async fn exclusive_tax_percentage(&self) -> f64 {
        self.tax_percentage(false).await
    }

    async fn tax_percentage(&self, inclusive: bool) -> f64 {
        let mut total = 0.0;
        for tax in self.taxes().iter().filter(|tax| is_rate_details(tax)) {
            if let Some(rate) = tax_rate(&tax["tax_rate_details"]).await
                && rate["inclusive"].as_bool() == Some(inclusive)
            {
                total += rate["percentage"].as_f64().unwrap_or_default();
            }
        }
        total
    }

    /// Whether the line has taxes.
    pub fn has_tax_rates(&self) -> bool {
        self.item["taxes"].as_array().is_some_and(|taxes| !taxes.is_empty())
    }

    /// The line's taxes.
    pub fn taxes(&self) -> Vec<Value> {
        self.item["taxes"].as_array().cloned().unwrap_or_default()
    }

    /// The tax rates of the line's taxes.
    pub async fn tax_rate_details(&self) -> Vec<Value> {
        let mut rates = Vec::new();
        for tax in self.taxes().iter().filter(|tax| is_rate_details(tax)) {
            if let Some(rate) = tax_rate(&tax["tax_rate_details"]).await {
                rates.push(rate);
            }
        }
        rates
    }

    /// The total of the line's tax amounts.
    pub fn total_tax_amount(&self) -> i64 {
        self.taxes().iter().filter_map(|tax| tax["amount"].as_i64()).sum()
    }

    /// The tax behavior of the line's price.
    pub async fn tax_behavior(&self) -> Option<String> {
        self.price()
            .await
            .and_then(|price| text(&price, "tax_behavior").map(str::to_owned))
    }

    /// The start of the line's period, such as `Dec 2, 2026`.
    pub fn start_date(&self) -> Option<String> {
        self.period_start().map(formatted_date)
    }

    /// The end of the line's period, such as `Jan 2, 2027`.
    pub fn end_date(&self) -> Option<String> {
        self.period_end().map(formatted_date)
    }

    /// Whether the line has a billing period.
    pub fn has_period(&self) -> bool {
        self.item["period"].is_object()
    }

    /// The start of the line's period.
    pub fn period_start(&self) -> Option<Timestamp> {
        unix_field(&self.item["period"], "start")
    }

    /// The end of the line's period.
    pub fn period_end(&self) -> Option<Timestamp> {
        unix_field(&self.item["period"], "end")
    }

    /// Whether the line's period starts and ends at the same time.
    pub fn period_start_and_end_are_equal(&self) -> bool {
        self.has_period() && self.item["period"]["start"] == self.item["period"]["end"]
    }

    fn parent_type(&self) -> Option<&str> {
        text(&self.item["parent"], "type")
    }

    /// Whether the line is for a subscription.
    pub fn is_subscription(&self) -> bool {
        matches!(
            self.parent_type(),
            Some("subscription_details" | "subscription_item_details")
        )
    }

    /// Whether the line is for a one-off invoice item.
    pub fn is_invoice_item(&self) -> bool {
        self.parent_type() == Some("invoice_item_details")
    }

    /// The subscription the line belongs to.
    pub fn subscription_id(&self) -> Option<&str> {
        match self.parent_type() {
            Some("subscription_details") => id_of(&self.item["parent"]["subscription_details"]["subscription"]),
            Some("subscription_item_details") => {
                id_of(&self.item["parent"]["subscription_item_details"]["subscription"])
            }
            _ => None,
        }
    }

    /// The subscription item the line belongs to.
    pub fn subscription_item_id(&self) -> Option<&str> {
        match self.parent_type() {
            Some("subscription_item_details") => {
                id_of(&self.item["parent"]["subscription_item_details"]["subscription_item"])
            }
            _ => None,
        }
    }

    /// The invoice item the line belongs to.
    pub fn invoice_item_id(&self) -> Option<&str> {
        match self.parent_type() {
            Some("invoice_item_details") => id_of(&self.item["parent"]["invoice_item_details"]["invoice_item"]),
            _ => None,
        }
    }

    fn parent_details(&self) -> Option<&Value> {
        match self.parent_type() {
            Some("subscription_item_details") => Some(&self.item["parent"]["subscription_item_details"]),
            Some("invoice_item_details") => Some(&self.item["parent"]["invoice_item_details"]),
            _ => None,
        }
    }

    /// Whether the line is a proration.
    pub fn is_proration(&self) -> bool {
        self.parent_details()
            .and_then(|details| details["proration"].as_bool())
            .unwrap_or(false)
    }

    /// The proration details of the line.
    pub fn proration_details(&self) -> Option<&Value> {
        self.parent_details()
            .map(|details| &details["proration_details"])
            .filter(|details| !details.is_null())
    }

    /// The ID of the line's price.
    pub fn price_id(&self) -> Option<&str> {
        let pricing = &self.item["pricing"];
        (text(pricing, "type") == Some("price_details")).then(|| id_of(&pricing["price_details"]["price"]))?
    }

    /// The line's price: the expanded price, or the price loaded from Stripe.
    pub async fn price(&self) -> Option<Value> {
        if self.item["price"].get("id").is_some() {
            return Some(self.item["price"].clone());
        }
        let id = self.price_id()?;
        Cashier::stripe()
            .get(&format!("/v1/prices/{}", segment(id)), json!({}))
            .await
            .ok()
    }

    /// The line's parent: the subscription or invoice item it was created for.
    pub fn parent(&self) -> Option<&Value> {
        self.item.get("parent").filter(|parent| parent.is_object())
    }

    /// Whether the invoice's customer isn't tax exempt.
    pub fn customer_is_not_tax_exempt(&self) -> bool {
        self.customer_tax_exempt.as_deref() == Some("none")
    }

    /// The Stripe line item.
    pub fn as_stripe_invoice_line_item(&self) -> &Value {
        &self.item
    }
}

impl std::ops::Index<&str> for InvoiceLineItem {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        &self.item[key]
    }
}
