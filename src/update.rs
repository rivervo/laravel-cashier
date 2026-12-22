//! Changing subscriptions and their items in Stripe.
//!
//! PHP Cashier keeps per-call options, such as the proration behavior, on the subscription
//! model itself (`$subscription->noProrate()->swap(..)`). Here the options live on a
//! [`SubscriptionChanges`] or [`ItemChanges`] that borrows the model:
//! `subscription.no_prorate().swap("price_premium").await?`.

use std::collections::HashMap;

use laravel::db::Condition;
use laravel::time::Timestamp;
use serde_json::{Map, Value, json};

use crate::billable::Billable;
use crate::errors::{IncompletePayment, InvalidArgument, InvalidCustomer, StripeError, SubscriptionUpdateFailure};
use crate::invoice::Invoice;
use crate::payment::Payment;
use crate::stripe::{merge, segment};
use crate::subscription::{Subscription, SubscriptionStatus, now, unix_field, uses_flexible_billing};
use crate::subscription_item::SubscriptionItem;
use crate::{Cashier, id_of, text};

pub(crate) const PRORATE: &str = "create_prorations";
pub(crate) const DEFAULT_INCOMPLETE: &str = "default_incomplete";
pub(crate) const PENDING_IF_INCOMPLETE: &str = "pending_if_incomplete";

/// Where a billing cycle is anchored: now, or at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    /// Anchor the billing cycle now.
    Now,
    /// Anchor the billing cycle at a time.
    At(Timestamp),
}

impl From<Timestamp> for Anchor {
    fn from(time: Timestamp) -> Self {
        Self::At(time)
    }
}

impl Anchor {
    fn to_value(self) -> Value {
        match self {
            Self::Now => json!("now"),
            Self::At(time) => json!(time.as_second()),
        }
    }
}

/// Prices to swap a subscription to: price IDs, or price IDs with item options, like PHP's
/// `swap('price_a')`, `swap(['price_a', 'price_b'])`, and
/// `swap(['price_a' => ['quantity' => 5]])`.
#[derive(Debug, Clone, Default)]
pub struct Prices(pub Vec<(String, Value)>);

impl From<&str> for Prices {
    fn from(price: &str) -> Self {
        Self(vec![(price.to_owned(), json!({}))])
    }
}

impl From<String> for Prices {
    fn from(price: String) -> Self {
        Self(vec![(price, json!({}))])
    }
}

impl From<Vec<&str>> for Prices {
    fn from(prices: Vec<&str>) -> Self {
        Self(prices.into_iter().map(|price| (price.to_owned(), json!({}))).collect())
    }
}

impl From<Vec<String>> for Prices {
    fn from(prices: Vec<String>) -> Self {
        Self(prices.into_iter().map(|price| (price, json!({}))).collect())
    }
}

impl From<&[&str]> for Prices {
    fn from(prices: &[&str]) -> Self {
        Self(prices.iter().map(|price| ((*price).to_owned(), json!({}))).collect())
    }
}

impl<const N: usize> From<[&str; N]> for Prices {
    fn from(prices: [&str; N]) -> Self {
        Self(prices.iter().map(|price| ((*price).to_owned(), json!({}))).collect())
    }
}

impl From<Vec<(&str, Value)>> for Prices {
    fn from(prices: Vec<(&str, Value)>) -> Self {
        Self(
            prices
                .into_iter()
                .map(|(price, options)| (price.to_owned(), options))
                .collect(),
        )
    }
}

impl From<Value> for Prices {
    /// A list of price IDs, or an object of price IDs and their options.
    fn from(value: Value) -> Self {
        match value {
            Value::String(price) => Self::from(price),
            Value::Array(prices) => Self(
                prices
                    .into_iter()
                    .filter_map(|price| price.as_str().map(|price| (price.to_owned(), json!({}))))
                    .collect(),
            ),
            Value::Object(prices) => Self(prices.into_iter().collect()),
            _ => Self::default(),
        }
    }
}

/// The billable model's details that changing a subscription needs.
#[derive(Debug, Clone, Default)]
pub(crate) struct OwnerDetails {
    pub stripe_id: Option<String>,
    pub price_tax_rates: HashMap<String, Vec<String>>,
    /// The condition for the owner's subscriptions.
    pub subscriptions: Option<Condition>,
}

impl OwnerDetails {
    pub(crate) fn of<B: Billable>(owner: &B) -> Self {
        Self {
            stripe_id: owner.stripe_id().map(str::to_owned),
            price_tax_rates: owner.price_tax_rates(),
            subscriptions: Some(Subscription::where_owned_by(owner)),
        }
    }

    /// The owner's Stripe customer ID, or [`InvalidCustomer`] when it isn't a customer.
    pub(crate) fn customer(&self) -> laravel::Result<String> {
        self.stripe_id.clone().ok_or_else(|| {
            InvalidCustomer {
                model: "The subscription's owner".into(),
            }
            .into()
        })
    }

    fn price_tax_rates_for(&self, price: &str) -> Value {
        match self.price_tax_rates.get(price) {
            Some(rates) => json!(rates),
            None => Value::Null,
        }
    }
}

/// The options shared by subscription and item changes.
#[derive(Debug, Clone)]
pub(crate) struct Behavior {
    pub proration: String,
    pub payment: String,
    pub confirm_incomplete: bool,
    pub confirmation_options: Value,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            proration: PRORATE.into(),
            payment: DEFAULT_INCOMPLETE.into(),
            confirm_incomplete: true,
            confirmation_options: json!({}),
        }
    }
}

macro_rules! behavior_methods {
    () => {
        /// Don't prorate the change.
        pub fn no_prorate(mut self) -> Self {
            self.behavior.proration = "none".into();
            self
        }

        /// Prorate the change, Stripe's default.
        pub fn prorate(mut self) -> Self {
            self.behavior.proration = PRORATE.into();
            self
        }

        /// Prorate the change and invoice the customer immediately.
        pub fn always_invoice(mut self) -> Self {
            self.behavior.proration = "always_invoice".into();
            self
        }

        /// Set Stripe's `proration_behavior` for the change.
        pub fn set_proration_behavior(mut self, behavior: &str) -> Self {
            self.behavior.proration = behavior.into();
            self
        }

        /// The change's proration behavior.
        pub fn prorate_behavior(&self) -> &str {
            &self.behavior.proration
        }

        /// Leave the subscription incomplete when the change's payment needs action, Stripe's
        /// `default_incomplete` and Cashier's default.
        pub fn default_incomplete(mut self) -> Self {
            self.behavior.payment = DEFAULT_INCOMPLETE.into();
            self
        }

        /// Let the change fail its payment and leave the subscription `past_due`.
        pub fn allow_payment_failures(mut self) -> Self {
            self.behavior.payment = "allow_incomplete".into();
            self
        }

        /// Keep the change pending until its payment succeeds.
        pub fn pending_if_payment_fails(mut self) -> Self {
            self.behavior.payment = PENDING_IF_INCOMPLETE.into();
            self
        }

        /// Fail the change with an error when its payment fails.
        pub fn error_if_payment_fails(mut self) -> Self {
            self.behavior.payment = "error_if_incomplete".into();
            self
        }

        /// Set Stripe's `payment_behavior` for the change.
        pub fn set_payment_behavior(mut self, behavior: &str) -> Self {
            self.behavior.payment = behavior.into();
            self
        }

        /// The change's payment behavior.
        pub fn payment_behavior(&self) -> &str {
            &self.behavior.payment
        }

        /// Don't try to confirm an incomplete payment after the change.
        pub fn ignore_incomplete_payments(mut self) -> Self {
            self.behavior.confirm_incomplete = false;
            self
        }

        /// Options for confirming an incomplete payment after the change, such as a
        /// `return_url`.
        pub fn with_payment_confirmation_options(mut self, options: Value) -> Self {
            self.behavior.confirmation_options = options;
            self
        }
    };
}

/// A change to a subscription, with options such as its proration behavior.
///
/// Start one from the subscription, such as with
/// [`Subscription::no_prorate`] or [`Subscription::changes`].
#[derive(Debug)]
#[must_use = "a change does nothing until one of its actions is awaited"]
pub struct SubscriptionChanges<'a> {
    subscription: &'a mut Subscription,
    behavior: Behavior,
    promotion_code: Option<String>,
    billing_cycle_anchor: Option<Anchor>,
    billing_thresholds: Option<Value>,
    skip_trial: bool,
}

impl<'a> SubscriptionChanges<'a> {
    pub(crate) fn new(subscription: &'a mut Subscription) -> Self {
        Self {
            subscription,
            behavior: Behavior::default(),
            promotion_code: None,
            billing_cycle_anchor: None,
            billing_thresholds: None,
            skip_trial: false,
        }
    }

    behavior_methods!();

    /// Apply a promotion code with the swap.
    pub fn with_promotion_code(mut self, promotion_code: &str) -> Self {
        self.promotion_code = Some(promotion_code.into());
        self
    }

    /// Anchor the billing cycle with the swap.
    pub fn anchor_billing_cycle_on(mut self, anchor: impl Into<Anchor>) -> Self {
        self.billing_cycle_anchor = Some(anchor.into());
        self
    }

    /// Set billing thresholds with the swap.
    pub fn with_billing_thresholds(mut self, thresholds: Value) -> Self {
        self.billing_thresholds = Some(thresholds);
        self
    }

    /// Forget the subscription's trial: a swap ends it now, and the change stores the empty
    /// trial.
    pub fn skip_trial(mut self) -> Self {
        self.skip_trial = true;
        self
    }

    fn on_trial(&self) -> bool {
        !self.skip_trial && self.subscription.on_trial()
    }

    fn trial_ends_at(&self) -> Option<Timestamp> {
        if self.skip_trial {
            None
        } else {
            self.subscription.trial_ends_at
        }
    }

    fn stripe(&self) -> crate::stripe::Stripe {
        Cashier::stripe()
    }

    fn path(&self) -> String {
        format!("/v1/subscriptions/{}", segment(&self.subscription.stripe_id))
    }

    /// Save the status and the trial the change may have skipped.
    async fn save_status(&mut self, status: Option<&str>, ends_at: Option<Option<Timestamp>>) -> laravel::Result<()> {
        let trial_ends_at = self.trial_ends_at();
        let mut update = self.subscription.update().trial_ends_at(trial_ends_at);
        if let Some(status) = status {
            update = update.stripe_status(status.to_owned());
        }
        if let Some(ends_at) = ends_at {
            update = update.ends_at(ends_at);
        }
        update.await
    }

    /// Swap the subscription to new prices.
    pub async fn swap(self, prices: impl Into<Prices>) -> laravel::Result<()> {
        self.swap_with(prices, json!({})).await
    }

    /// Swap the subscription to new prices, with extra parameters for Stripe's update.
    pub async fn swap_with(self, prices: impl Into<Prices>, options: Value) -> laravel::Result<()> {
        let prices = prices.into();
        if prices.0.is_empty() {
            return Err(InvalidArgument::new("Please provide at least one price when swapping.").into());
        }
        self.subscription.guard_against_incomplete()?;

        let owner = crate::provider::owner_details(self.subscription.id).await?;
        let items = self
            .merge_items_that_should_be_deleted(self.parse_swap_prices(&prices, &owner))
            .await?;
        let payload = self.swap_options(items, options);

        let stripe_subscription = self.stripe().post(&self.path(), payload).await?;
        let items = stripe_subscription["items"]["data"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let single = items.len() == 1;
        let first = items.first().cloned().unwrap_or(Value::Null);

        let trial_ends_at = self.trial_ends_at();
        self.subscription
            .update()
            .stripe_status(text(&stripe_subscription, "status").unwrap_or_default().to_owned())
            .stripe_price(if single {
                text(&first["price"], "id").map(str::to_owned)
            } else {
                None
            })
            .quantity(if single { first["quantity"].as_i64() } else { None })
            .ends_at(None::<Timestamp>)
            .trial_ends_at(trial_ends_at)
            .await?;

        sync_items(self.subscription, &items, true).await?;
        self.subscription.load_items().await?;

        handle_payment_failure(self.subscription, &self.behavior, None).await
    }

    fn parse_swap_prices(&self, prices: &Prices, owner: &OwnerDetails) -> Vec<(String, Value)> {
        let single_price_swap = self.subscription.has_single_price() && prices.0.len() == 1;

        prices
            .0
            .iter()
            .map(|(price, options)| {
                let mut payload = Map::new();
                payload.insert("tax_rates".into(), owner.price_tax_rates_for(price));
                if options.get("price_data").is_none() {
                    payload.insert("price".into(), json!(price));
                }
                if single_price_swap && let Some(quantity) = self.subscription.quantity {
                    payload.insert("quantity".into(), json!(quantity));
                }
                (price.clone(), merge(Value::Object(payload), options.clone()))
            })
            .collect()
    }

    async fn merge_items_that_should_be_deleted(
        &self,
        mut items: Vec<(String, Value)>,
    ) -> laravel::Result<Vec<(String, Value)>> {
        let stripe_subscription = self.subscription.as_stripe_subscription(&[]).await?;
        let flexible = uses_flexible_billing(&stripe_subscription);

        for stripe_item in stripe_subscription["items"]["data"].as_array().into_iter().flatten() {
            let price = &stripe_item["price"];
            let price_id = text(price, "id").unwrap_or_default().to_owned();
            let item_id = json!(text(stripe_item, "id").unwrap_or_default());

            match items.iter_mut().find(|(price, _)| *price == price_id) {
                Some((_, item)) => {
                    if let Value::Object(item) = item {
                        item.entry("id").or_insert(item_id);
                    }
                }
                None => {
                    let mut item = Map::new();
                    item.insert("deleted".into(), json!(true));
                    if price["recurring"]["usage_type"].as_str() == Some("metered") && !flexible {
                        item.insert("clear_usage".into(), json!(true));
                    }
                    item.insert("id".into(), item_id);
                    items.push((price_id, Value::Object(item)));
                }
            }
        }

        Ok(items)
    }

    fn swap_options(&self, items: Vec<(String, Value)>, options: Value) -> Value {
        let mut payload = Map::new();
        payload.insert(
            "items".into(),
            Value::Array(items.into_iter().map(|(_, item)| item).collect()),
        );
        payload.insert("payment_behavior".into(), json!(self.behavior.payment));
        payload.insert("proration_behavior".into(), json!(self.behavior.proration));
        payload.insert("expand".into(), json!(["latest_invoice.confirmation_secret"]));

        if let Some(promotion_code) = &self.promotion_code {
            payload.insert("discounts".into(), json!([{ "promotion_code": promotion_code }]));
        }
        if self.behavior.payment != PENDING_IF_INCOMPLETE {
            payload.insert("cancel_at_period_end".into(), json!(false));
        }

        let mut payload = merge(Value::Object(payload), options);
        let map = payload.as_object_mut().expect("the payload is an object");

        if let Some(anchor) = self.billing_cycle_anchor {
            map.insert("billing_cycle_anchor".into(), anchor.to_value());
        }
        if let Some(thresholds) = &self.billing_thresholds {
            map.insert("billing_thresholds".into(), thresholds.clone());
        }
        map.insert(
            "trial_end".into(),
            match (self.on_trial(), self.subscription.trial_ends_at) {
                (true, Some(ends)) => json!(ends.as_second()),
                _ => json!("now"),
            },
        );

        payload
    }

    /// Preview the invoice for swapping to `prices`.
    pub async fn preview_invoice(self, prices: impl Into<Prices>, options: Value) -> laravel::Result<Option<Invoice>> {
        let prices = prices.into();
        if prices.0.is_empty() {
            return Err(InvalidArgument::new("Please provide at least one price when swapping.").into());
        }
        self.subscription.guard_against_incomplete()?;

        let owner = crate::provider::owner_details(self.subscription.id).await?;
        let items = self
            .merge_items_that_should_be_deleted(self.parse_swap_prices(&prices, &owner))
            .await?;
        let swap = self.swap_options(items, json!({}));

        let mut details = Map::new();
        for key in [
            "billing_cycle_anchor",
            "cancel_at_period_end",
            "items",
            "proration_behavior",
            "trial_end",
        ] {
            if let Some(value) = swap.get(key) {
                details.insert(key.into(), value.clone());
            }
        }

        let preview = json!({
            "subscription": self.subscription.stripe_id,
            "subscription_details": details,
        });

        if self.subscription.canceled() {
            return Ok(None);
        }
        let customer = owner.stripe_id.unwrap_or_default();
        crate::invoice::upcoming_invoice(&customer, owner.subscriptions, merge(preview, options)).await
    }

    /// Set the quantity of a single-price subscription.
    pub async fn update_quantity(self, quantity: i64) -> laravel::Result<()> {
        self.subscription.guard_against_incomplete()?;
        self.subscription.guard_against_multiple_prices()?;

        let stripe_subscription = self
            .stripe()
            .post(
                &self.path(),
                json!({
                    "payment_behavior": self.behavior.payment,
                    "proration_behavior": self.behavior.proration,
                    "quantity": quantity,
                    "expand": ["latest_invoice.confirmation_secret"],
                }),
            )
            .await?;

        let new_quantity = stripe_subscription["quantity"].as_i64();
        self.subscription
            .update()
            .stripe_status(text(&stripe_subscription, "status").unwrap_or_default().to_owned())
            .quantity(new_quantity)
            .await?;

        let mut item = SubscriptionItem::query()
            .filter(SubscriptionItem::subscription_id.eq(self.subscription.id))
            .first_or_fail()
            .await?;
        item.update().quantity(new_quantity).await?;
        self.subscription.load_items().await?;

        handle_payment_failure(self.subscription, &self.behavior, None).await
    }

    /// Set the quantity of one price of the subscription.
    pub async fn update_quantity_for(self, price: &str, quantity: i64) -> laravel::Result<()> {
        self.subscription.guard_against_incomplete()?;
        let mut item = self.subscription.find_item_or_fail(price).await?;
        let behavior = self.behavior.clone();
        ItemChanges::with_behavior(&mut item, behavior)
            .update_quantity(quantity)
            .await?;
        self.subscription.refresh().await?;
        self.subscription.load_items().await
    }

    /// Increment the quantity of a single-price subscription.
    pub async fn increment_quantity(self, count: i64) -> laravel::Result<()> {
        self.subscription.guard_against_incomplete()?;
        self.subscription.guard_against_multiple_prices()?;
        let quantity = self.subscription.quantity.unwrap_or(0) + count;
        self.update_quantity(quantity).await
    }

    /// Increment the quantity of one price of the subscription.
    pub async fn increment_quantity_for(self, price: &str, count: i64) -> laravel::Result<()> {
        self.subscription.guard_against_incomplete()?;
        let mut item = self.subscription.find_item_or_fail(price).await?;
        let behavior = self.behavior.clone();
        ItemChanges::with_behavior(&mut item, behavior)
            .increment_quantity(count)
            .await?;
        self.subscription.refresh().await?;
        self.subscription.load_items().await
    }

    /// Decrement the quantity of a single-price subscription, to no less than one.
    pub async fn decrement_quantity(self, count: i64) -> laravel::Result<()> {
        self.subscription.guard_against_incomplete()?;
        self.subscription.guard_against_multiple_prices()?;
        let quantity = (self.subscription.quantity.unwrap_or(0) - count).max(1);
        self.update_quantity(quantity).await
    }

    /// Decrement the quantity of one price of the subscription, to no less than one.
    pub async fn decrement_quantity_for(self, price: &str, count: i64) -> laravel::Result<()> {
        self.subscription.guard_against_incomplete()?;
        let mut item = self.subscription.find_item_or_fail(price).await?;
        let behavior = self.behavior.clone();
        ItemChanges::with_behavior(&mut item, behavior)
            .decrement_quantity(count)
            .await?;
        self.subscription.refresh().await?;
        self.subscription.load_items().await
    }

    /// Add a price to the subscription, with `None` as the quantity of a metered price and extra
    /// parameters for Stripe.
    pub async fn add_price(self, price: &str, quantity: Option<i64>, options: Value) -> laravel::Result<()> {
        self.subscription.guard_against_incomplete()?;

        if self.subscription.items.iter().any(|item| item.stripe_price == price) {
            return Err(SubscriptionUpdateFailure::duplicate_price(&self.subscription.stripe_id, price).into());
        }

        let stripe = self.stripe();
        let stripe_price = stripe.get(&format!("/v1/prices/{}", segment(price)), json!({})).await?;
        let (meter_id, meter_event_name) = meter_of(&stripe_price).await?;
        let owner = crate::provider::owner_details(self.subscription.id).await?;

        let mut payload = Map::new();
        payload.insert("subscription".into(), json!(self.subscription.stripe_id));
        payload.insert("price".into(), json!(price));
        if let Some(quantity) = quantity {
            payload.insert("quantity".into(), json!(quantity));
        }
        if let Some(rates) = owner.price_tax_rates.get(price).filter(|rates| !rates.is_empty()) {
            payload.insert("tax_rates".into(), json!(rates));
        }
        payload.insert("payment_behavior".into(), json!(self.behavior.payment));
        payload.insert("proration_behavior".into(), json!(self.behavior.proration));

        let stripe_item = stripe
            .post("/v1/subscription_items", merge(Value::Object(payload), options))
            .await?;

        crate::sync::create_item(self.subscription.id, &stripe_item, meter_id, meter_event_name).await?;

        let stripe_subscription = self.subscription.as_stripe_subscription(&[]).await?;
        let status = text(&stripe_subscription, "status").unwrap_or_default().to_owned();
        let single = self.subscription.has_single_price();
        let mut update = self.subscription.update().stripe_status(status);
        if single {
            update = update.stripe_price(None::<String>).quantity(None::<i64>);
        }
        update.await?;
        self.subscription.load_items().await?;

        handle_payment_failure(self.subscription, &self.behavior, None).await
    }

    /// Remove a price from a subscription with several prices.
    pub async fn remove_price(self, price: &str) -> laravel::Result<()> {
        if self.subscription.has_single_price() {
            return Err(SubscriptionUpdateFailure::cannot_delete_last_price(&self.subscription.stripe_id).into());
        }

        let item = self.subscription.find_item_or_fail(price).await?;
        let stripe_item = item.as_stripe_subscription_item(&[]).await?;
        let metered = stripe_item["price"]["recurring"]["usage_type"].as_str() == Some("metered");

        let mut params = Map::new();
        if metered && !self.subscription.uses_flexible_billing().await? {
            params.insert("clear_usage".into(), json!(true));
        }
        params.insert("proration_behavior".into(), json!(self.behavior.proration));

        self.stripe()
            .delete(
                &format!("/v1/subscription_items/{}", segment(&item.stripe_id)),
                Value::Object(params),
            )
            .await?;

        SubscriptionItem::query()
            .filter(
                SubscriptionItem::subscription_id.eq(self.subscription.id) & SubscriptionItem::stripe_price.eq(price),
            )
            .delete()
            .await?;

        let remaining = SubscriptionItem::query()
            .filter(SubscriptionItem::subscription_id.eq(self.subscription.id))
            .get()
            .await?;
        if remaining.len() < 2
            && let Some(item) = remaining.first()
        {
            self.subscription
                .update()
                .stripe_price(item.stripe_price.clone())
                .quantity(item.quantity)
                .await?;
        }

        self.subscription.load_items().await
    }

    /// Cancel the subscription at the end of the billing period, or when the trial ends, with
    /// extra parameters for Stripe.
    pub async fn cancel(mut self, options: Value) -> laravel::Result<()> {
        let stripe_subscription = self
            .stripe()
            .post(&self.path(), merge(options, json!({ "cancel_at_period_end": true })))
            .await?;

        let ends_at = if self.on_trial() {
            self.trial_ends_at()
        } else {
            match crate::subscription::period_end_from_stripe(&stripe_subscription) {
                Some(end) => Some(end),
                None => self.subscription.current_period_end().await?,
            }
        };

        let status = text(&stripe_subscription, "status").map(str::to_owned);
        self.save_status(status.as_deref(), Some(ends_at)).await
    }

    /// Cancel the subscription at a given time, with extra parameters for Stripe.
    pub async fn cancel_at(mut self, ends_at: Timestamp, options: Value) -> laravel::Result<()> {
        let stripe_subscription = self
            .stripe()
            .post(
                &self.path(),
                merge(
                    options,
                    json!({
                        "cancel_at": ends_at.as_second(),
                        "proration_behavior": self.behavior.proration,
                    }),
                ),
            )
            .await?;

        let status = text(&stripe_subscription, "status").map(str::to_owned);
        let ends_at = unix_field(&stripe_subscription, "cancel_at");
        self.save_status(status.as_deref(), Some(ends_at)).await
    }

    /// Cancel the subscription immediately, with extra parameters for Stripe.
    pub async fn cancel_now(self, options: Value) -> laravel::Result<()> {
        let prorate = self.behavior.proration == PRORATE;
        self.stripe()
            .delete(&self.path(), merge(options, json!({ "prorate": prorate })))
            .await?;

        self.mark_as_canceled().await
    }

    /// Cancel the subscription immediately and invoice pending usage and prorations.
    pub async fn cancel_now_and_invoice(self, options: Value) -> laravel::Result<()> {
        let prorate = self.behavior.proration == PRORATE;
        self.stripe()
            .delete(
                &self.path(),
                merge(options, json!({ "invoice_now": true, "prorate": prorate })),
            )
            .await?;

        self.mark_as_canceled().await
    }

    /// Mark the subscription as canceled now, without telling Stripe.
    pub async fn mark_as_canceled(mut self) -> laravel::Result<()> {
        self.save_status(Some(SubscriptionStatus::CANCELED), Some(Some(now())))
            .await
    }

    /// Resume a canceled subscription within its grace period.
    pub async fn resume(mut self) -> laravel::Result<()> {
        if !self.subscription.on_grace_period() {
            return Err(InvalidArgument::new("Unable to resume subscription that is not within grace period.").into());
        }

        let trial_end = match (self.on_trial(), self.subscription.trial_ends_at) {
            (true, Some(ends)) => json!(ends.as_second()),
            _ => json!("now"),
        };
        let stripe_subscription = self
            .stripe()
            .post(
                &self.path(),
                json!({ "cancel_at_period_end": false, "trial_end": trial_end }),
            )
            .await?;

        let status = text(&stripe_subscription, "status").map(str::to_owned);
        self.save_status(status.as_deref(), Some(None)).await
    }

    /// End the trial now.
    pub async fn end_trial(self) -> laravel::Result<()> {
        if self.subscription.trial_ends_at.is_none() {
            return Ok(());
        }

        self.stripe()
            .post(
                &self.path(),
                json!({ "trial_end": "now", "proration_behavior": self.behavior.proration }),
            )
            .await?;

        self.subscription.update().trial_ends_at(None::<Timestamp>).await
    }

    /// Extend the trial to a future time.
    pub async fn extend_trial(self, until: Timestamp) -> laravel::Result<()> {
        if until <= now() {
            return Err(InvalidArgument::new("Extending a subscription's trial requires a date in the future.").into());
        }

        self.stripe()
            .post(
                &self.path(),
                json!({ "trial_end": until.as_second(), "proration_behavior": self.behavior.proration }),
            )
            .await?;

        self.subscription.update().trial_ends_at(until).await
    }

    /// Copy the owner's tax rates to the Stripe subscription and its items.
    pub async fn sync_tax_rates<B: Billable>(self, owner: &B) -> laravel::Result<()> {
        let tax_rates = owner.tax_rates();
        self.stripe()
            .post(
                &self.path(),
                json!({
                    "default_tax_rates": if tax_rates.is_empty() { Value::Null } else { json!(tax_rates) },
                    "proration_behavior": self.behavior.proration,
                }),
            )
            .await?;

        let price_tax_rates = owner.price_tax_rates();
        for item in self.subscription.items.iter() {
            let rates = price_tax_rates
                .get(&item.stripe_price)
                .filter(|rates| !rates.is_empty())
                .map_or(Value::Null, |rates| json!(rates));
            item.update_stripe_subscription_item(json!({
                "tax_rates": rates,
                "proration_behavior": self.behavior.proration,
            }))
            .await?;
        }

        Ok(())
    }
}

/// A change to a subscription item, with options such as its proration behavior.
#[derive(Debug)]
#[must_use = "a change does nothing until one of its actions is awaited"]
pub struct ItemChanges<'a> {
    item: &'a mut SubscriptionItem,
    behavior: Behavior,
}

impl<'a> ItemChanges<'a> {
    pub(crate) fn new(item: &'a mut SubscriptionItem) -> Self {
        Self::with_behavior(item, Behavior::default())
    }

    pub(crate) fn with_behavior(item: &'a mut SubscriptionItem, behavior: Behavior) -> Self {
        Self { item, behavior }
    }

    behavior_methods!();

    /// Set the item's quantity.
    pub async fn update_quantity(self, quantity: i64) -> laravel::Result<()> {
        let mut subscription = self.item.parent().await?;
        subscription.guard_against_incomplete()?;

        let stripe_item = self
            .item
            .update_stripe_subscription_item(json!({
                "payment_behavior": self.behavior.payment,
                "proration_behavior": self.behavior.proration,
                "quantity": quantity,
            }))
            .await?;

        let new_quantity = stripe_item["quantity"].as_i64();
        self.item.update().quantity(new_quantity).await?;

        let stripe_subscription = subscription.as_stripe_subscription(&[]).await?;
        let status = text(&stripe_subscription, "status").unwrap_or_default().to_owned();
        let single = subscription.has_single_price();
        let mut update = subscription.update().stripe_status(status);
        if single {
            update = update.quantity(new_quantity);
        }
        update.await?;
        subscription.load_items().await?;

        handle_payment_failure(&mut subscription, &self.behavior, None).await
    }

    /// Increment the item's quantity.
    pub async fn increment_quantity(self, count: i64) -> laravel::Result<()> {
        let quantity = self.item.quantity.unwrap_or(0) + count;
        self.update_quantity(quantity).await
    }

    /// Decrement the item's quantity, to no less than one.
    pub async fn decrement_quantity(self, count: i64) -> laravel::Result<()> {
        let quantity = (self.item.quantity.unwrap_or(0) - count).max(1);
        self.update_quantity(quantity).await
    }

    /// Swap the item to another price, with extra parameters for Stripe.
    pub async fn swap(self, price: &str, options: Value) -> laravel::Result<()> {
        let mut subscription = self.item.parent().await?;
        subscription.guard_against_incomplete()?;

        let stripe = Cashier::stripe();
        let stripe_price = stripe.get(&format!("/v1/prices/{}", segment(price)), json!({})).await?;
        let (meter_id, meter_event_name) = meter_of(&stripe_price).await?;
        let owner = crate::provider::owner_details(subscription.id).await?;

        let mut payload = Map::new();
        payload.insert("price".into(), json!(price));
        if let Some(quantity) = self.item.quantity {
            payload.insert("quantity".into(), json!(quantity));
        }
        payload.insert("payment_behavior".into(), json!(self.behavior.payment));
        payload.insert("proration_behavior".into(), json!(self.behavior.proration));
        if let Some(rates) = owner.price_tax_rates.get(price) {
            payload.insert("tax_rates".into(), json!(rates));
        }

        let stripe_item = self
            .item
            .update_stripe_subscription_item(merge(Value::Object(payload), options))
            .await?;

        let new_quantity = stripe_item["quantity"].as_i64();
        self.item
            .update()
            .stripe_product(id_of(&stripe_item["price"]["product"]).unwrap_or_default().to_owned())
            .stripe_price(text(&stripe_item["price"], "id").unwrap_or_default().to_owned())
            .meter_id(meter_id)
            .quantity(new_quantity)
            .meter_event_name(meter_event_name)
            .await?;

        let stripe_subscription = subscription.as_stripe_subscription(&[]).await?;
        let status = text(&stripe_subscription, "status").unwrap_or_default().to_owned();
        let single = subscription.has_single_price();
        let mut update = subscription.update().stripe_status(status);
        if single {
            update = update.stripe_price(price.to_owned()).quantity(new_quantity);
        }
        update.await?;
        subscription.load_items().await?;

        handle_payment_failure(&mut subscription, &self.behavior, None).await
    }
}

/// The billing meter of a price, and the meter's event name.
pub(crate) async fn meter_of(price: &Value) -> laravel::Result<(Option<String>, Option<String>)> {
    let Some(meter_id) = text(&price["recurring"], "meter") else {
        return Ok((None, None));
    };

    let meter = Cashier::stripe()
        .get(&format!("/v1/billing/meters/{}", segment(meter_id)), json!({}))
        .await?;

    Ok((Some(meter_id.to_owned()), text(&meter, "event_name").map(str::to_owned)))
}

/// Create or update the local items for Stripe subscription items, and with `prune`, delete the
/// local items Stripe no longer has.
pub(crate) async fn sync_items(subscription: &Subscription, items: &[Value], prune: bool) -> laravel::Result<()> {
    let mut ids = Vec::new();

    for item in items {
        let (meter_id, meter_event_name) = meter_of(&item["price"]).await?;
        crate::sync::update_or_create_item(subscription.id, item, meter_id, meter_event_name, true).await?;
        ids.push(text(item, "id").unwrap_or_default().to_owned());
    }

    if prune {
        SubscriptionItem::query()
            .filter(SubscriptionItem::subscription_id.eq(subscription.id) & SubscriptionItem::stripe_id.is_not_in(ids))
            .delete()
            .await?;
    }

    Ok(())
}

/// Confirm a subscription's incomplete payment when it needs confirming, or return
/// [`IncompletePayment`] when it needs the customer to act.
pub(crate) async fn handle_payment_failure(
    subscription: &mut Subscription,
    behavior: &Behavior,
    payment_method: Option<&str>,
) -> laravel::Result<()> {
    if !behavior.confirm_incomplete || !subscription.has_incomplete_payment() {
        return Ok(());
    }

    let Some(payment) = subscription.latest_payment().await? else {
        return Ok(());
    };
    let Err(incomplete) = payment.validate() else {
        return Ok(());
    };

    if !incomplete.payment.requires_confirmation() {
        return Err(incomplete.into());
    }

    let mut options = behavior.confirmation_options.clone();
    if let Some(payment_method) = payment_method {
        options = merge(options, json!({ "payment_method": payment_method }));
    }

    let payment_intent = match incomplete.payment.confirm(options).await {
        Ok(intent) => intent,
        Err(error)
            if error
                .downcast_ref::<StripeError>()
                .is_some_and(StripeError::is_card_error) =>
        {
            incomplete.payment.as_stripe_payment_intent().clone()
        }
        Err(error) => return Err(error),
    };

    let stripe_subscription = subscription.as_stripe_subscription(&[]).await?;
    let status = text(&stripe_subscription, "status").unwrap_or_default().to_owned();
    subscription.update().stripe_status(status).await?;

    if subscription.has_incomplete_payment() {
        Payment::new(payment_intent)
            .validate()
            .map_err(|error: IncompletePayment| -> laravel::Error { error.into() })?;
    }

    Ok(())
}
