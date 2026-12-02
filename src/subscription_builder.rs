//! Building new subscriptions, the counterpart of `Laravel\Cashier\SubscriptionBuilder`.

use laravel::model::create;
use laravel::time::{SignedDuration, Timestamp};
use serde_json::{Map, Value, json};

use crate::billable::Billable;
use crate::checkout::{Checkout, CheckoutBuilder, tax_address};
use crate::errors::InvalidArgument;
use crate::invoice::automatic_tax;
use crate::stripe::{merge, merge_recursive};
use crate::subscription::{Subscription, now};
use crate::update::{Behavior, DEFAULT_INCOMPLETE, PRORATE, handle_payment_failure, meter_of};
use crate::{Cashier, text};

/// Builds a new subscription for a billable model.
///
/// Start one with [`Billable::new_subscription`], then [`create`](Self::create) it, or start it
/// through Stripe Checkout with [`checkout`](Self::checkout).
#[derive(Debug)]
#[must_use = "a subscription builder does nothing until `create`, `add`, or `checkout` is awaited"]
pub struct SubscriptionBuilder<'a, B: Billable> {
    owner: &'a mut B,
    kind: String,
    items: Vec<(Option<String>, Value)>,
    trial_expires: Option<Timestamp>,
    skip_trial: bool,
    billing_cycle_anchor: Option<i64>,
    billing_thresholds: Option<Value>,
    metadata: Map<String, Value>,
    coupon: Option<String>,
    promotion_code: Option<String>,
    allow_promotion_codes: bool,
    customer_ip_address: Option<String>,
    estimation_billing_address: Option<Value>,
    collect_tax_ids: bool,
    behavior: Behavior,
}

impl<'a, B: Billable> SubscriptionBuilder<'a, B> {
    /// A builder for a subscription of type `kind`, such as `default`, with `prices`.
    pub fn new(owner: &'a mut B, kind: &str, prices: &[&str]) -> Self {
        let mut builder = Self {
            owner,
            kind: kind.to_owned(),
            items: Vec::new(),
            trial_expires: None,
            skip_trial: false,
            billing_cycle_anchor: None,
            billing_thresholds: None,
            metadata: Map::new(),
            coupon: None,
            promotion_code: None,
            allow_promotion_codes: false,
            customer_ip_address: None,
            estimation_billing_address: None,
            collect_tax_ids: false,
            behavior: Behavior::default(),
        };
        for price in prices {
            builder = builder.price(price);
        }
        builder
    }

    /// Add a price with a quantity of one.
    pub fn price(self, price: &str) -> Self {
        self.price_with_quantity(price, Some(1))
    }

    /// Add a price with a quantity, or with `None` for a metered price.
    pub fn price_with_quantity(self, price: &str, quantity: Option<i64>) -> Self {
        self.price_item(json!({ "price": price }), quantity)
    }

    /// Add a metered price, which has no quantity.
    pub fn metered_price(self, price: &str) -> Self {
        self.price_with_quantity(price, None)
    }

    /// Add a subscription item with its own parameters, such as `price_data`.
    pub fn price_item(mut self, item: Value, quantity: Option<i64>) -> Self {
        let mut options = crate::stripe::object(item);
        let quantity = options.get("quantity").and_then(Value::as_i64).or(quantity);
        if let Some(quantity) = quantity {
            options.insert("quantity".into(), json!(quantity));
        }

        let price = options.get("price").and_then(Value::as_str).map(str::to_owned);
        if let Some(price) = &price
            && let Some(rates) = self
                .owner
                .price_tax_rates()
                .get(price)
                .filter(|rates| !rates.is_empty())
        {
            options.insert("tax_rates".into(), json!(rates));
        }

        let options = Value::Object(options);
        match &price {
            Some(price) => match self
                .items
                .iter_mut()
                .find(|(key, _)| key.as_deref() == Some(price.as_str()))
            {
                Some((_, existing)) => *existing = options,
                None => self.items.push((Some(price.clone()), options)),
            },
            None => self.items.push((None, options)),
        }
        self
    }

    /// Set the quantity of the subscription's only price.
    pub fn quantity(self, quantity: i64) -> laravel::Result<Self> {
        if self.items.is_empty() {
            return Err(InvalidArgument::new("No price specified for quantity update.").into());
        }
        if self.items.len() > 1 {
            return Err(
                InvalidArgument::new("Price is required when creating subscriptions with multiple prices.").into(),
            );
        }
        let price = self.items[0].1["price"].as_str().unwrap_or_default().to_owned();
        Ok(self.price_with_quantity(&price, Some(quantity)))
    }

    /// Set the quantity of one price.
    pub fn quantity_for(self, quantity: Option<i64>, price: &str) -> Self {
        self.price_with_quantity(price, quantity)
    }

    /// Start with a trial of `days` days.
    pub fn trial_days(mut self, days: i64) -> Self {
        self.trial_expires = Some(now() + SignedDuration::from_hours(days * 24));
        self
    }

    /// Start with a trial that ends at `until`.
    pub fn trial_until(mut self, until: Timestamp) -> Self {
        self.trial_expires = Some(until);
        self
    }

    /// Start without a trial, even if the price has one.
    pub fn skip_trial(mut self) -> Self {
        self.skip_trial = true;
        self
    }

    /// Anchor the billing cycle at a time.
    pub fn anchor_billing_cycle_on(mut self, anchor: Timestamp) -> Self {
        self.billing_cycle_anchor = Some(anchor.as_second());
        self
    }

    /// Set billing thresholds.
    pub fn with_billing_thresholds(mut self, thresholds: Value) -> Self {
        self.billing_thresholds = Some(thresholds);
        self
    }

    /// Set the subscription's metadata.
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = crate::stripe::object(metadata);
        self
    }

    /// Apply a coupon.
    pub fn with_coupon(mut self, coupon: impl Into<String>) -> Self {
        self.coupon = Some(coupon.into());
        self
    }

    /// Apply a promotion code.
    pub fn with_promotion_code(mut self, promotion_code: impl Into<String>) -> Self {
        self.promotion_code = Some(promotion_code.into());
        self
    }

    /// Let the customer enter promotion codes, when subscribing through Checkout.
    pub fn allow_promotion_codes(mut self) -> Self {
        self.allow_promotion_codes = true;
        self
    }

    /// Estimate taxes from the customer's IP address.
    pub fn with_tax_ip_address(mut self, ip_address: impl Into<String>) -> Self {
        self.customer_ip_address = Some(ip_address.into());
        self
    }

    /// Estimate taxes from the customer's address.
    pub fn with_tax_address(mut self, country: &str, postal_code: Option<&str>, state: Option<&str>) -> Self {
        self.estimation_billing_address = Some(tax_address(country, postal_code, state));
        self
    }

    /// Collect the customer's tax ID, when subscribing through Checkout.
    pub fn collect_tax_ids(mut self) -> Self {
        self.collect_tax_ids = true;
        self
    }

    /// Don't prorate when anchoring the billing cycle.
    pub fn no_prorate(mut self) -> Self {
        self.behavior.proration = "none".into();
        self
    }

    /// Prorate, Stripe's default.
    pub fn prorate(mut self) -> Self {
        self.behavior.proration = PRORATE.into();
        self
    }

    /// Prorate and invoice immediately.
    pub fn always_invoice(mut self) -> Self {
        self.behavior.proration = "always_invoice".into();
        self
    }

    /// Set Stripe's `proration_behavior`.
    pub fn set_proration_behavior(mut self, behavior: &str) -> Self {
        self.behavior.proration = behavior.into();
        self
    }

    /// Leave the subscription incomplete when its first payment needs action, the default.
    pub fn default_incomplete(mut self) -> Self {
        self.behavior.payment = DEFAULT_INCOMPLETE.into();
        self
    }

    /// Create the subscription even when its first payment fails.
    pub fn allow_payment_failures(mut self) -> Self {
        self.behavior.payment = "allow_incomplete".into();
        self
    }

    /// Keep updates pending until their payment succeeds.
    pub fn pending_if_payment_fails(mut self) -> Self {
        self.behavior.payment = "pending_if_incomplete".into();
        self
    }

    /// Fail with an error when the first payment fails.
    pub fn error_if_payment_fails(mut self) -> Self {
        self.behavior.payment = "error_if_incomplete".into();
        self
    }

    /// Set Stripe's `payment_behavior`.
    pub fn set_payment_behavior(mut self, behavior: &str) -> Self {
        self.behavior.payment = behavior.into();
        self
    }

    /// Don't try to confirm an incomplete first payment.
    pub fn ignore_incomplete_payments(mut self) -> Self {
        self.behavior.confirm_incomplete = false;
        self
    }

    /// Options for confirming an incomplete first payment, such as a `return_url`.
    pub fn with_payment_confirmation_options(mut self, options: Value) -> Self {
        self.behavior.confirmation_options = options;
        self
    }

    /// The subscription items, as they're sent to Stripe.
    pub fn items(&self) -> Vec<Value> {
        self.items.iter().map(|(_, item)| item.clone()).collect()
    }

    /// Create the subscription without a new payment method, such as for a customer who has a
    /// default payment method or a trial.
    pub async fn add(self) -> laravel::Result<Subscription> {
        self.create_with(None, json!({}), json!({})).await
    }

    /// Create the subscription, making `payment_method` the customer's default payment method.
    pub async fn create(self, payment_method: &str) -> laravel::Result<Subscription> {
        self.create_with(Some(payment_method), json!({}), json!({})).await
    }

    /// Create the subscription, with an optional payment method, options for creating the
    /// customer, and extra parameters for Stripe's subscription.
    pub async fn create_with(
        self,
        payment_method: Option<&str>,
        customer_options: Value,
        subscription_options: Value,
    ) -> laravel::Result<Subscription> {
        if self.items.is_empty() {
            return Err(InvalidArgument::new("At least one price is required when starting subscriptions.").into());
        }

        let customer = self.owner.create_or_get_stripe_customer(customer_options).await?;
        if let Some(payment_method) = payment_method {
            self.owner.update_default_payment_method(payment_method).await?;
        }

        let payload = merge(
            merge(json!({ "customer": text(&customer, "id") }), self.build_payload()),
            subscription_options,
        );
        let stripe_subscription = Cashier::stripe().post("/v1/subscriptions", payload).await?;

        let mut subscription = self.create_subscription(&stripe_subscription).await?;
        handle_payment_failure(&mut subscription, &self.behavior, payment_method).await?;
        Ok(subscription)
    }

    /// Create the subscription and email the customer an invoice for each period, due in 30
    /// days unless `subscription_options` says otherwise.
    pub async fn create_and_send_invoice(
        self,
        customer_options: Value,
        subscription_options: Value,
    ) -> laravel::Result<Subscription> {
        let options = merge(
            merge(json!({ "days_until_due": 30 }), subscription_options),
            json!({ "collection_method": "send_invoice" }),
        );
        self.create_with(None, customer_options, options).await
    }

    async fn create_subscription(&self, stripe_subscription: &Value) -> laravel::Result<Subscription> {
        let stripe_id = text(stripe_subscription, "id").unwrap_or_default().to_owned();

        if let Some(existing) = Subscription::query()
            .filter(Subscription::user_id.eq(self.owner.billable_key()) & Subscription::stripe_id.eq(&stripe_id))
            .with(Subscription::items)
            .first()
            .await?
        {
            return Ok(existing);
        }

        let items = stripe_subscription["items"]["data"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let single = items.len() == 1;
        let first = items.first().cloned().unwrap_or(Value::Null);

        let user_id = self.owner.billable_key();
        let r#type = self.kind.clone();
        let stripe_status = text(stripe_subscription, "status").unwrap_or_default().to_owned();
        let stripe_price = if single {
            text(&first["price"], "id").map(str::to_owned)
        } else {
            None
        };
        let quantity = if single { first["quantity"].as_i64() } else { None };
        let trial_ends_at = if self.skip_trial { None } else { self.trial_expires };

        let mut subscription = create!(Subscription {
            user_id,
            r#type,
            stripe_id,
            stripe_status,
            stripe_price,
            quantity,
            trial_ends_at,
            ends_at: None::<Timestamp>,
        })
        .await?;

        for item in &items {
            let (meter_id, meter_event_name) = meter_of(&item["price"]).await?;
            crate::sync::create_item(subscription.id, item, meter_id, meter_event_name).await?;
        }

        subscription.load_items().await?;
        Ok(subscription)
    }

    fn trial_end_for_payload(&self) -> Option<Value> {
        if self.skip_trial {
            return Some(json!("now"));
        }
        self.trial_expires.map(|trial| json!(trial.as_second()))
    }

    fn tax_rates_for_payload(&self) -> Option<Value> {
        let rates = self.owner.tax_rates();
        (!rates.is_empty()).then(|| json!(rates))
    }

    /// The parameters for Stripe's create subscription request.
    pub fn build_payload(&self) -> Value {
        let mut payload = Map::new();
        if let Some(tax) = automatic_tax(
            self.customer_ip_address.as_deref(),
            self.estimation_billing_address.as_ref(),
        ) {
            payload.insert("automatic_tax".into(), tax);
        }
        if let Some(anchor) = self.billing_cycle_anchor {
            payload.insert("billing_cycle_anchor".into(), json!(anchor));
        }
        payload.insert("billing_mode".into(), json!({ "type": "classic" }));
        if let Some(thresholds) = &self.billing_thresholds {
            payload.insert("billing_thresholds".into(), thresholds.clone());
        }
        payload.insert("expand".into(), json!(["latest_invoice.confirmation_secret"]));
        if !self.metadata.is_empty() {
            payload.insert("metadata".into(), Value::Object(self.metadata.clone()));
        }
        payload.insert("items".into(), Value::Array(self.items()));
        payload.insert("payment_behavior".into(), json!(self.behavior.payment));
        payload.insert("proration_behavior".into(), json!(self.behavior.proration));
        if let Some(trial_end) = self.trial_end_for_payload() {
            payload.insert("trial_end".into(), trial_end);
        }
        payload.insert("off_session".into(), json!(true));

        let mut discounts = Vec::new();
        if let Some(coupon) = &self.coupon {
            discounts.push(json!({ "coupon": coupon }));
        }
        if let Some(code) = &self.promotion_code {
            discounts.push(json!({ "promotion_code": code }));
        }
        if !discounts.is_empty() {
            payload.insert("discounts".into(), Value::Array(discounts));
        }
        if let Some(rates) = self.tax_rates_for_payload() {
            payload.insert("default_tax_rates".into(), rates);
        }

        Value::Object(payload)
    }

    /// Start the subscription through Stripe Checkout, with extra session parameters and the
    /// options for creating the customer.
    pub async fn checkout(self, session_options: Value, customer_options: Value) -> laravel::Result<Checkout> {
        if self.items.is_empty() {
            return Err(InvalidArgument::new("At least one price is required when starting subscriptions.").into());
        }

        let trial_end = if !self.skip_trial
            && let Some(trial) = self.trial_expires
        {
            // Checkout sessions are open for 24 hours and Stripe needs the trial to end at least
            // 48 hours in the future, plus a few seconds for the request.
            let minimum = now() + SignedDuration::from_hours(48) + SignedDuration::from_secs(10);
            Some(if trial > minimum { trial } else { minimum })
        } else {
            None
        };
        let billing_cycle_anchor = if trial_end.is_none() {
            self.billing_cycle_anchor
        } else {
            None
        };

        let has_billing_mode = session_options["subscription_data"].get("billing_mode").is_some();

        let mut subscription_data = Map::new();
        if !has_billing_mode {
            subscription_data.insert("billing_mode".into(), json!({ "type": "classic" }));
        }
        if let Some(rates) = self.tax_rates_for_payload() {
            subscription_data.insert("default_tax_rates".into(), rates);
        }
        if let Some(trial_end) = trial_end {
            subscription_data.insert("trial_end".into(), json!(trial_end.as_second()));
        }
        if let Some(anchor) = billing_cycle_anchor {
            subscription_data.insert("billing_cycle_anchor".into(), json!(anchor));
            subscription_data.insert("proration_behavior".into(), json!(self.behavior.proration));
        }
        let mut metadata = self.metadata.clone();
        metadata.insert("name".into(), json!(self.kind));
        metadata.insert("type".into(), json!(self.kind));
        subscription_data.insert("metadata".into(), Value::Object(metadata));

        let payload = json!({
            "line_items": self.items(),
            "mode": "subscription",
            "subscription_data": subscription_data,
        });

        let mut builder = CheckoutBuilder::customer(self.owner);
        builder.coupon = self.coupon;
        builder.promotion_code = self.promotion_code;
        builder.allow_promotion_codes = self.allow_promotion_codes;
        builder.customer_ip_address = self.customer_ip_address;
        builder.estimation_billing_address = self.estimation_billing_address;
        builder.collect_tax_ids = self.collect_tax_ids;

        builder
            .create(Value::Null, merge_recursive(payload, session_options), customer_options)
            .await
    }
}
