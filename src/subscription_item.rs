//! The `SubscriptionItem` model, the counterpart of `Laravel\Cashier\SubscriptionItem`.

use laravel::model::{BelongsTo, model};
use laravel::time::Timestamp;
use serde_json::{Value, json};

use crate::errors::InvalidArgument;
use crate::stripe::{RequestOptions, segment};
use crate::subscription::{Subscription, unix_field};
use crate::update::ItemChanges;
use crate::{Cashier, text};

/// One price of a subscription, stored in the `subscription_items` table.
#[model]
pub struct SubscriptionItem {
    /// The key.
    pub id: i64,
    /// The key of the subscription the item belongs to.
    pub subscription_id: i64,
    /// The Stripe subscription item ID.
    pub stripe_id: String,
    /// The Stripe product ID.
    pub stripe_product: String,
    /// The Stripe price ID.
    pub stripe_price: String,
    /// The billing meter of a metered price.
    pub meter_id: Option<String>,
    /// The quantity, which metered prices don't have.
    pub quantity: Option<i64>,
    /// The event name of the billing meter of a metered price.
    pub meter_event_name: Option<String>,
    /// When the row was created.
    pub created_at: Option<Timestamp>,
    /// When the row was last updated.
    pub updated_at: Option<Timestamp>,

    /// The subscription the item belongs to.
    #[belongs_to]
    pub subscription: BelongsTo<Subscription>,
}

impl SubscriptionItem {
    /// The item's subscription, loaded from the database with its items.
    pub async fn parent(&self) -> laravel::Result<Subscription> {
        Subscription::query()
            .with(Subscription::items)
            .find_or_fail(self.subscription_id)
            .await
    }

    /// The Stripe subscription item, with the given fields expanded.
    pub async fn as_stripe_subscription_item(&self, expand: &[&str]) -> laravel::Result<Value> {
        Cashier::stripe()
            .get(
                &format!("/v1/subscription_items/{}", segment(&self.stripe_id)),
                json!({ "expand": expand }),
            )
            .await
    }

    /// Update the Stripe subscription item with raw parameters.
    pub async fn update_stripe_subscription_item(&self, options: Value) -> laravel::Result<Value> {
        Cashier::stripe()
            .post(&format!("/v1/subscription_items/{}", segment(&self.stripe_id)), options)
            .await
    }

    /// The start of the item's current billing period.
    pub async fn current_period_start(&self) -> laravel::Result<Option<Timestamp>> {
        let item = self.as_stripe_subscription_item(&[]).await?;
        Ok(unix_field(&item, "current_period_start"))
    }

    /// The end of the item's current billing period.
    pub async fn current_period_end(&self) -> laravel::Result<Option<Timestamp>> {
        let item = self.as_stripe_subscription_item(&[]).await?;
        Ok(unix_field(&item, "current_period_end"))
    }

    /// Whether the item's subscription is on trial.
    pub async fn on_trial(&self) -> laravel::Result<bool> {
        Ok(self.parent().await?.on_trial())
    }

    /// Whether the item's subscription is within its grace period.
    pub async fn on_grace_period(&self) -> laravel::Result<bool> {
        Ok(self.parent().await?.on_grace_period())
    }

    /// Start a change with options, such as a proration behavior.
    pub fn changes(&mut self) -> ItemChanges<'_> {
        ItemChanges::new(self)
    }

    /// Don't prorate the change.
    pub fn no_prorate(&mut self) -> ItemChanges<'_> {
        self.changes().no_prorate()
    }

    /// Prorate the change and invoice the customer immediately.
    pub fn always_invoice(&mut self) -> ItemChanges<'_> {
        self.changes().always_invoice()
    }

    /// Set the item's quantity.
    pub async fn update_quantity(&mut self, quantity: i64) -> laravel::Result<()> {
        self.changes().update_quantity(quantity).await
    }

    /// Increment the item's quantity.
    pub async fn increment_quantity(&mut self, count: i64) -> laravel::Result<()> {
        self.changes().increment_quantity(count).await
    }

    /// Increment the item's quantity and invoice the customer immediately.
    pub async fn increment_and_invoice(&mut self, count: i64) -> laravel::Result<()> {
        self.changes().always_invoice().increment_quantity(count).await
    }

    /// Decrement the item's quantity, to no less than one.
    pub async fn decrement_quantity(&mut self, count: i64) -> laravel::Result<()> {
        self.changes().decrement_quantity(count).await
    }

    /// Swap the item to another price.
    pub async fn swap(&mut self, price: &str) -> laravel::Result<()> {
        self.changes().swap(price, json!({})).await
    }

    /// Swap the item to another price and invoice the customer immediately.
    pub async fn swap_and_invoice(&mut self, price: &str) -> laravel::Result<()> {
        self.changes().always_invoice().swap(price, json!({})).await
    }

    /// Report usage of the item's metered price as a billing meter event, now or at `timestamp`.
    pub async fn report_usage(&mut self, quantity: i64, timestamp: Option<Timestamp>) -> laravel::Result<Value> {
        let stripe = Cashier::stripe();
        let mut event_name = self.meter_event_name.clone();
        let mut meter_id = self.meter_id.clone();

        if event_name.is_none() {
            if meter_id.is_none() {
                meter_id = Some(self.price_meter("report usage").await?);
            }
            let meter_id = meter_id.clone().unwrap_or_default();
            let meter = stripe
                .get(&format!("/v1/billing/meters/{}", segment(&meter_id)), json!({}))
                .await?;
            event_name = text(&meter, "event_name").map(str::to_owned);

            self.update()
                .meter_id(meter_id)
                .meter_event_name(event_name.clone())
                .await?;
        }

        let customer = self.parent().await?.owner_stripe_id().await?;
        let timestamp = timestamp.unwrap_or_else(crate::subscription::now);

        stripe
            .post_v2(
                "/v2/billing/meter_events",
                json!({
                    "event_name": event_name,
                    "payload": {
                        "stripe_customer_id": customer,
                        "value": quantity.to_string(),
                    },
                    "timestamp": timestamp.to_string(),
                    "identifier": laravel::str::uuid().to_string(),
                }),
                &RequestOptions::default(),
            )
            .await
    }

    /// The billing meter's event summaries for the item, over the current billing period unless
    /// `options` says otherwise.
    pub async fn usage_records(&mut self, options: Value) -> laravel::Result<Vec<Value>> {
        let meter_id = match self.meter_id.clone() {
            Some(meter_id) => meter_id,
            None => {
                let meter_id = self.price_meter("get usage records").await?;
                self.update().meter_id(meter_id.clone()).await?;
                meter_id
            }
        };

        let start = self.current_period_start().await?.map_or(1, |start| start.as_second());
        let customer = self.parent().await?.owner_stripe_id().await?;
        let defaults = json!({
            "start_time": start,
            "end_time": crate::subscription::now().as_second(),
            "customer": customer,
        });

        let summaries = Cashier::stripe()
            .get(
                &format!("/v1/billing/meters/{}/event_summaries", segment(&meter_id)),
                crate::stripe::merge(defaults, options),
            )
            .await?;

        Ok(summaries["data"].as_array().cloned().unwrap_or_default())
    }

    async fn price_meter(&self, action: &str) -> laravel::Result<String> {
        let price = Cashier::stripe()
            .get(&format!("/v1/prices/{}", segment(&self.stripe_price)), json!({}))
            .await?;

        match text(&price["recurring"], "meter") {
            Some(meter) => Ok(meter.to_owned()),
            None => Err(InvalidArgument::new(format!(
                "Price must have a meter to {action}. Legacy usage records are no longer supported."
            ))
            .into()),
        }
    }
}
