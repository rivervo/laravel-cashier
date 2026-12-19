//! The `Subscription` model, the counterpart of `Laravel\Cashier\Subscription`.

use laravel::db::{Condition, Values, col};
use laravel::model::{Created, HasMany, Model, model};
use laravel::time::Timestamp;
use serde_json::{Value, json};

use crate::billable::{Billable, table};
use crate::errors::{IncompletePayment, InvalidArgument, StripeError};
use crate::invoice::Invoice;
use crate::payment::Payment;
use crate::promotion::Discount;
use crate::stripe::segment;
use crate::subscription_item::SubscriptionItem;
use crate::update::SubscriptionChanges;
use crate::{Cashier, config, id_of, text};

/// The statuses Stripe gives subscriptions.
pub struct SubscriptionStatus;

impl SubscriptionStatus {
    /// `active`
    pub const ACTIVE: &'static str = "active";
    /// `canceled`
    pub const CANCELED: &'static str = "canceled";
    /// `incomplete`
    pub const INCOMPLETE: &'static str = "incomplete";
    /// `incomplete_expired`
    pub const INCOMPLETE_EXPIRED: &'static str = "incomplete_expired";
    /// `past_due`
    pub const PAST_DUE: &'static str = "past_due";
    /// `paused`
    pub const PAUSED: &'static str = "paused";
    /// `trialing`
    pub const TRIALING: &'static str = "trialing";
    /// `unpaid`
    pub const UNPAID: &'static str = "unpaid";
}

/// A customer's subscription, stored in the `subscriptions` table.
///
/// Cashier loads a subscription's [`items`](Self::items) whenever it returns one, like PHP's
/// `$with = ['items']`. Methods that read the items, such as [`has_price`](Self::has_price),
/// need them loaded.
///
/// The key of the billable model that owns the subscription is in the
/// [`FOREIGN_KEY`](Billable::FOREIGN_KEY) column, `user_id` by default. Its name and type depend
/// on the billable model, so it isn't a field: load the owner with [`owner`](Self::owner), and an
/// owner's subscriptions with [`Billable::subscriptions`].
#[model]
pub struct Subscription {
    /// The key.
    pub id: i64,
    /// The subscription's type, such as `default`.
    #[column("type")]
    pub r#type: String,
    /// The Stripe subscription ID.
    pub stripe_id: String,
    /// The Stripe status, such as `active` or `past_due`.
    pub stripe_status: String,
    /// The price, when the subscription has a single price.
    pub stripe_price: Option<String>,
    /// The quantity, when the subscription has a single price.
    pub quantity: Option<i64>,
    /// When the trial ends.
    pub trial_ends_at: Option<Timestamp>,
    /// When the subscription ends, once it's canceled.
    pub ends_at: Option<Timestamp>,
    /// When the row was created.
    pub created_at: Option<Timestamp>,
    /// When the row was last updated.
    pub updated_at: Option<Timestamp>,

    /// The subscription's items, one per price.
    #[has_many]
    pub items: HasMany<SubscriptionItem>,
}

pub(crate) fn now() -> Timestamp {
    laravel::now().timestamp()
}

pub(crate) fn from_unix(seconds: i64) -> Option<Timestamp> {
    Timestamp::from_second(seconds).ok()
}

pub(crate) fn unix_field(object: &Value, key: &str) -> Option<Timestamp> {
    object.get(key).and_then(Value::as_i64).and_then(from_unix)
}

/// The latest `current_period_end` across a Stripe subscription's items, falling back to the
/// subscription-level field from older Stripe API versions.
pub(crate) fn period_end_from_stripe(subscription: &Value) -> Option<Timestamp> {
    subscription["items"]["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| unix_field(item, "current_period_end"))
        .max()
        .or_else(|| unix_field(subscription, "current_period_end"))
}

/// Status checks and scopes.
impl Subscription {
    /// Whether the subscription has several prices.
    pub fn has_multiple_prices(&self) -> bool {
        self.stripe_price.is_none()
    }

    /// Whether the subscription has a single price.
    pub fn has_single_price(&self) -> bool {
        !self.has_multiple_prices()
    }

    /// Whether one of the subscription's items is for `product`.
    pub fn has_product(&self, product: &str) -> bool {
        self.items.iter().any(|item| item.stripe_product == product)
    }

    /// Whether the subscription has `price`.
    pub fn has_price(&self, price: &str) -> bool {
        if self.has_multiple_prices() {
            return self.items.iter().any(|item| item.stripe_price == price);
        }

        self.stripe_price.as_deref() == Some(price)
    }

    /// Whether the subscription is active, on trial, or within its grace period.
    pub fn valid(&self) -> bool {
        self.active() || self.on_trial() || self.on_grace_period()
    }

    /// Whether the subscription's first payment is incomplete.
    pub fn incomplete(&self) -> bool {
        self.stripe_status == SubscriptionStatus::INCOMPLETE
    }

    /// Whether the subscription's latest payment failed.
    pub fn past_due(&self) -> bool {
        self.stripe_status == SubscriptionStatus::PAST_DUE
    }

    /// Whether the subscription is active.
    pub fn active(&self) -> bool {
        let config = config::config();

        !self.ended()
            && (!config.deactivate_incomplete || self.stripe_status != SubscriptionStatus::INCOMPLETE)
            && self.stripe_status != SubscriptionStatus::INCOMPLETE_EXPIRED
            && (!config.deactivate_past_due || self.stripe_status != SubscriptionStatus::PAST_DUE)
            && self.stripe_status != SubscriptionStatus::UNPAID
    }

    /// Whether the subscription renews: it isn't on trial and isn't canceled.
    pub fn recurring(&self) -> bool {
        !self.on_trial() && !self.canceled()
    }

    /// Whether the subscription is canceled, even if it's within its grace period.
    pub fn canceled(&self) -> bool {
        self.ends_at.is_some()
    }

    /// Whether the subscription is canceled and its grace period is over.
    pub fn ended(&self) -> bool {
        self.canceled() && !self.on_grace_period()
    }

    /// Whether the subscription is on trial.
    pub fn on_trial(&self) -> bool {
        self.trial_ends_at.is_some_and(|ends| ends > now())
    }

    /// Whether the subscription's trial has ended.
    pub fn has_expired_trial(&self) -> bool {
        self.trial_ends_at.is_some_and(|ends| ends < now())
    }

    /// Whether the subscription is canceled but hasn't ended yet.
    pub fn on_grace_period(&self) -> bool {
        self.ends_at.is_some_and(|ends| ends > now())
    }

    /// Whether the subscription's latest payment is incomplete or failed.
    pub fn has_incomplete_payment(&self) -> bool {
        self.past_due() || self.incomplete()
    }

    /// The condition for active subscriptions, PHP's `active` scope.
    pub fn where_active() -> Condition {
        let config = config::config();
        let mut condition = (Subscription::ends_at.is_null() | Subscription::where_on_grace_period())
            & Subscription::stripe_status.ne(SubscriptionStatus::INCOMPLETE_EXPIRED)
            & Subscription::stripe_status.ne(SubscriptionStatus::UNPAID);

        if config.deactivate_past_due {
            condition &= Subscription::stripe_status.ne(SubscriptionStatus::PAST_DUE);
        }
        if config.deactivate_incomplete {
            condition &= Subscription::stripe_status.ne(SubscriptionStatus::INCOMPLETE);
        }

        condition
    }

    /// The condition for incomplete subscriptions.
    pub fn where_incomplete() -> Condition {
        Subscription::stripe_status.eq(SubscriptionStatus::INCOMPLETE)
    }

    /// The condition for past due subscriptions.
    pub fn where_past_due() -> Condition {
        Subscription::stripe_status.eq(SubscriptionStatus::PAST_DUE)
    }

    /// The condition for subscriptions that renew.
    pub fn where_recurring() -> Condition {
        Subscription::where_not_on_trial() & Subscription::where_not_canceled()
    }

    /// The condition for canceled subscriptions.
    pub fn where_canceled() -> Condition {
        Subscription::ends_at.is_not_null()
    }

    /// The condition for subscriptions that aren't canceled.
    pub fn where_not_canceled() -> Condition {
        Subscription::ends_at.is_null()
    }

    /// The condition for subscriptions that have ended.
    pub fn where_ended() -> Condition {
        Subscription::where_canceled() & Subscription::where_not_on_grace_period()
    }

    /// The condition for subscriptions on trial.
    pub fn where_on_trial() -> Condition {
        Subscription::trial_ends_at.is_not_null() & Subscription::trial_ends_at.gt(now())
    }

    /// The condition for subscriptions whose trial has ended.
    pub fn where_expired_trial() -> Condition {
        Subscription::trial_ends_at.is_not_null() & Subscription::trial_ends_at.lt(now())
    }

    /// The condition for subscriptions that aren't on trial.
    pub fn where_not_on_trial() -> Condition {
        Subscription::trial_ends_at.is_null() | Subscription::trial_ends_at.le(now())
    }

    /// The condition for subscriptions within their grace period.
    pub fn where_on_grace_period() -> Condition {
        Subscription::ends_at.is_not_null() & Subscription::ends_at.gt(now())
    }

    /// The condition for subscriptions that aren't within a grace period.
    pub fn where_not_on_grace_period() -> Condition {
        Subscription::ends_at.is_null() | Subscription::ends_at.le(now())
    }
}

/// The billable model that owns the subscription.
impl Subscription {
    /// The condition for the subscriptions of `owner`, PHP's `$owner->subscriptions()`.
    pub(crate) fn where_owned_by<B: Billable>(owner: &B) -> Condition {
        col(format!("{}.{}", Subscription::META.table, B::FOREIGN_KEY)).eq(owner.billable_key())
    }
}

/// A subscription to insert for its owner with [`create_for`](Self::create_for).
pub(crate) struct NewSubscription {
    pub r#type: String,
    pub stripe_id: String,
    pub stripe_status: String,
    pub stripe_price: Option<String>,
    pub quantity: Option<i64>,
    pub trial_ends_at: Option<Timestamp>,
    pub ends_at: Option<Timestamp>,
}

impl NewSubscription {
    /// Insert the subscription with `owner`'s key in the owner's
    /// [`FOREIGN_KEY`](Billable::FOREIGN_KEY) column, then dispatch `Created` as `create!` does.
    ///
    /// `create!` only writes the model's fields, and the owner's column isn't one.
    pub(crate) async fn create_for<B: Billable>(self, owner: &B) -> laravel::Result<Subscription> {
        let stamp = now();
        let values = Values::new()
            .set(B::FOREIGN_KEY, owner.billable_key())
            .set(Subscription::r#type.name(), self.r#type)
            .set(Subscription::stripe_id.name(), self.stripe_id)
            .set(Subscription::stripe_status.name(), self.stripe_status)
            .set(Subscription::stripe_price.name(), self.stripe_price)
            .set(Subscription::quantity.name(), self.quantity)
            .set(Subscription::trial_ends_at.name(), self.trial_ends_at)
            .set(Subscription::ends_at.name(), self.ends_at)
            .set(Subscription::created_at.name(), stamp)
            .set(Subscription::updated_at.name(), stamp);
        let id = table::<Subscription>()
            .insert_get_id(values, Subscription::META.key.name())
            .await?;

        let subscription = Subscription::find_or_fail(id).await?;
        laravel::event::dispatch(Created {
            model: subscription.clone(),
        })
        .await?;
        Ok(subscription)
    }
}

/// Reading the subscription from Stripe.
impl Subscription {
    /// The Stripe subscription, with the given fields expanded.
    pub async fn as_stripe_subscription(&self, expand: &[&str]) -> laravel::Result<Value> {
        Cashier::stripe()
            .get(
                &format!("/v1/subscriptions/{}", segment(&self.stripe_id)),
                json!({ "expand": expand }),
            )
            .await
    }

    /// Update the Stripe subscription with raw parameters.
    pub async fn update_stripe_subscription(&self, options: Value) -> laravel::Result<Value> {
        Cashier::stripe()
            .post(&format!("/v1/subscriptions/{}", segment(&self.stripe_id)), options)
            .await
    }

    /// The billable model that owns the subscription.
    pub async fn owner<B: Billable>(&self) -> laravel::Result<B> {
        crate::billable::find_owner::<B>(self.id).await?.ok_or_else(|| {
            laravel::abort_with(
                404,
                format!("The owner of subscription `{}` doesn't exist.", self.stripe_id),
            )
        })
    }

    /// The Stripe customer ID of the subscription's owner.
    pub(crate) async fn owner_stripe_id(&self) -> laravel::Result<String> {
        crate::provider::owner_details(self.id).await?.customer()
    }

    /// Reload the subscription's items from the database.
    pub async fn load_items(&mut self) -> laravel::Result<()> {
        self.load(Subscription::items).await
    }

    /// The item for `price`, or a `404` error.
    pub async fn find_item_or_fail(&self, price: &str) -> laravel::Result<SubscriptionItem> {
        SubscriptionItem::query()
            .filter(SubscriptionItem::subscription_id.eq(self.id) & SubscriptionItem::stripe_price.eq(price))
            .first_or_fail()
            .await
    }

    /// Whether the subscription has a pending update in Stripe.
    pub async fn pending(&self) -> laravel::Result<bool> {
        let subscription = self.as_stripe_subscription(&[]).await?;

        Ok(!subscription.get("pending_update").is_none_or(Value::is_null))
    }

    /// The start of the current billing period: the earliest start of the items' periods.
    pub async fn current_period_start(&self) -> laravel::Result<Option<Timestamp>> {
        let mut earliest: Option<Timestamp> = None;
        for item in self.items.iter() {
            if let Some(start) = item.current_period_start().await? {
                earliest = Some(earliest.map_or(start, |earliest| earliest.min(start)));
            }
        }
        Ok(earliest)
    }

    /// The end of the current billing period: the latest end of the items' periods.
    pub async fn current_period_end(&self) -> laravel::Result<Option<Timestamp>> {
        let mut latest: Option<Timestamp> = None;
        for item in self.items.iter() {
            if let Some(end) = item.current_period_end().await? {
                latest = Some(latest.map_or(end, |latest| latest.max(end)));
            }
        }
        Ok(latest)
    }

    /// Whether the subscription uses Stripe's flexible billing mode.
    pub async fn uses_flexible_billing(&self) -> laravel::Result<bool> {
        let subscription = self.as_stripe_subscription(&[]).await?;
        Ok(uses_flexible_billing(&subscription))
    }

    /// The subscription's latest invoice.
    pub async fn latest_invoice(&self, expand: &[&str]) -> laravel::Result<Option<Invoice>> {
        let mut fields = vec!["latest_invoice"];
        fields.extend_from_slice(expand);
        let subscription = self.as_stripe_subscription(&fields).await?;

        match subscription.get("latest_invoice") {
            Some(invoice @ Value::Object(_)) => {
                let customer = id_of(&subscription["customer"]).unwrap_or_default().to_owned();
                Ok(Some(Invoice::new(customer, invoice.clone())?))
            }
            _ => Ok(None),
        }
    }

    /// The payment for the subscription's latest invoice.
    pub async fn latest_payment(&self) -> laravel::Result<Option<Payment>> {
        let subscription = self.as_stripe_subscription(&["latest_invoice.payments"]).await?;
        let payments = subscription["latest_invoice"]["payments"]["data"].as_array();

        let Some(latest) = payments.and_then(|payments| payments.last()) else {
            return Ok(None);
        };
        let Some(payment_intent) = id_of(&latest["payment"]["payment_intent"]) else {
            return Ok(None);
        };

        let intent = Cashier::stripe()
            .get(&format!("/v1/payment_intents/{}", segment(payment_intent)), json!({}))
            .await?;
        Ok(Some(Payment::new(intent)))
    }

    /// Validate the subscription's latest payment, returning [`IncompletePayment`] when it needs
    /// the customer to act.
    pub async fn validate_latest_payment(&self) -> laravel::Result<()> {
        if let Some(payment) = self.latest_payment().await? {
            payment.validate()?;
        }
        Ok(())
    }

    /// The subscription's first discount.
    pub async fn discount(&self) -> laravel::Result<Option<Discount>> {
        Ok(self.discounts().await?.into_iter().next())
    }

    /// The subscription's discounts.
    pub async fn discounts(&self) -> laravel::Result<Vec<Discount>> {
        let subscription = self.as_stripe_subscription(&["discounts.promotion_code"]).await?;

        Ok(subscription["discounts"]
            .as_array()
            .map(|discounts| discounts.iter().cloned().map(Discount::new).collect())
            .unwrap_or_default())
    }

    /// Apply a coupon to the subscription.
    pub async fn apply_coupon(&self, coupon: &str) -> laravel::Result<()> {
        self.update_stripe_subscription(json!({ "discounts": [{ "coupon": coupon }] }))
            .await?;
        Ok(())
    }

    /// Apply a promotion code to the subscription.
    pub async fn apply_promotion_code(&self, promotion_code: &str) -> laravel::Result<()> {
        self.update_stripe_subscription(json!({ "discounts": [{ "promotion_code": promotion_code }] }))
            .await?;
        Ok(())
    }

    /// The upcoming invoice for the subscription, or `None` when it's canceled.
    pub async fn upcoming_invoice(&self, options: Value) -> laravel::Result<Option<Invoice>> {
        if self.canceled() {
            return Ok(None);
        }

        let owner = crate::provider::owner_details(self.id).await?;
        let customer = owner.customer()?;
        let parameters = crate::stripe::merge(json!({ "subscription": self.stripe_id }), options);
        crate::invoice::upcoming_invoice(&customer, owner.subscriptions, parameters).await
    }

    /// The subscription's invoices, only paid ones unless `include_pending`.
    pub async fn invoices(&self, include_pending: bool, parameters: Value) -> laravel::Result<Vec<Invoice>> {
        let customer = self.owner_stripe_id().await?;
        let parameters = crate::stripe::merge(parameters, json!({ "subscription": self.stripe_id }));
        crate::invoice::list_invoices(&customer, include_pending, parameters).await
    }

    /// The subscription's invoices, including pending ones.
    pub async fn invoices_including_pending(&self, parameters: Value) -> laravel::Result<Vec<Invoice>> {
        self.invoices(true, parameters).await
    }

    /// Return an error when the subscription's first payment is incomplete.
    pub fn guard_against_incomplete(&self) -> laravel::Result<()> {
        if self.incomplete() {
            return Err(crate::errors::SubscriptionUpdateFailure::incomplete_subscription(&self.stripe_id).into());
        }
        Ok(())
    }

    /// Return an error when the subscription has several prices.
    pub fn guard_against_multiple_prices(&self) -> laravel::Result<()> {
        if self.has_multiple_prices() {
            return Err(InvalidArgument::new(
                "This method requires a price argument since the subscription has multiple prices.",
            )
            .into());
        }
        Ok(())
    }

    /// Forget the trial for the change that follows, such as
    /// `subscription.skip_trial().swap("price_premium")`. The change stores the empty trial.
    pub fn skip_trial(&mut self) -> SubscriptionChanges<'_> {
        self.changes().skip_trial()
    }

    /// Mark the subscription as canceled now, without telling Stripe.
    pub async fn mark_as_canceled(&mut self) -> laravel::Result<()> {
        self.changes().mark_as_canceled().await
    }

    /// Copy the Stripe subscription's status into the database.
    pub async fn sync_stripe_status(&mut self) -> laravel::Result<()> {
        let subscription = self.as_stripe_subscription(&[]).await?;
        let status = text(&subscription, "status").unwrap_or_default().to_owned();
        self.update().stripe_status(status).await
    }
}

/// Changing the subscription, with the default proration and payment behavior. To change them,
/// start with one of [`SubscriptionChanges`]'s options, such as
/// [`no_prorate`](Self::no_prorate).
impl Subscription {
    /// Start a change with options, such as a proration behavior.
    pub fn changes(&mut self) -> SubscriptionChanges<'_> {
        SubscriptionChanges::new(self)
    }

    /// Don't prorate the change.
    pub fn no_prorate(&mut self) -> SubscriptionChanges<'_> {
        self.changes().no_prorate()
    }

    /// Prorate the change, Stripe's default.
    pub fn prorate(&mut self) -> SubscriptionChanges<'_> {
        self.changes().prorate()
    }

    /// Prorate the change and invoice the customer immediately.
    pub fn always_invoice(&mut self) -> SubscriptionChanges<'_> {
        self.changes().always_invoice()
    }

    /// Set Stripe's `proration_behavior` for the change.
    pub fn set_proration_behavior(&mut self, behavior: &str) -> SubscriptionChanges<'_> {
        self.changes().set_proration_behavior(behavior)
    }

    /// Let the change fail its payment and leave the subscription `past_due`.
    pub fn allow_payment_failures(&mut self) -> SubscriptionChanges<'_> {
        self.changes().allow_payment_failures()
    }

    /// Keep the change pending until its payment succeeds.
    pub fn pending_if_payment_fails(&mut self) -> SubscriptionChanges<'_> {
        self.changes().pending_if_payment_fails()
    }

    /// Fail the change with an error when its payment fails.
    pub fn error_if_payment_fails(&mut self) -> SubscriptionChanges<'_> {
        self.changes().error_if_payment_fails()
    }

    /// Apply a promotion code with the swap.
    pub fn with_promotion_code(&mut self, promotion_code: &str) -> SubscriptionChanges<'_> {
        self.changes().with_promotion_code(promotion_code)
    }

    /// Anchor the billing cycle with the swap, to a time or to `now`.
    pub fn anchor_billing_cycle_on(&mut self, anchor: impl Into<crate::update::Anchor>) -> SubscriptionChanges<'_> {
        self.changes().anchor_billing_cycle_on(anchor)
    }

    /// Set billing thresholds with the swap.
    pub fn with_billing_thresholds(&mut self, thresholds: Value) -> SubscriptionChanges<'_> {
        self.changes().with_billing_thresholds(thresholds)
    }

    /// Don't try to confirm an incomplete payment after the change.
    pub fn ignore_incomplete_payments(&mut self) -> SubscriptionChanges<'_> {
        self.changes().ignore_incomplete_payments()
    }

    /// Swap the subscription to new prices.
    pub async fn swap(&mut self, prices: impl Into<crate::update::Prices>) -> laravel::Result<()> {
        self.changes().swap(prices).await
    }

    /// Swap the subscription to new prices and invoice the customer immediately.
    pub async fn swap_and_invoice(&mut self, prices: impl Into<crate::update::Prices>) -> laravel::Result<()> {
        self.changes().always_invoice().swap(prices).await
    }

    /// Set the quantity of a single-price subscription.
    pub async fn update_quantity(&mut self, quantity: i64) -> laravel::Result<()> {
        self.changes().update_quantity(quantity).await
    }

    /// Increment the quantity of a single-price subscription.
    pub async fn increment_quantity(&mut self, count: i64) -> laravel::Result<()> {
        self.changes().increment_quantity(count).await
    }

    /// Increment the quantity and invoice the customer immediately.
    pub async fn increment_and_invoice(&mut self, count: i64) -> laravel::Result<()> {
        self.changes().always_invoice().increment_quantity(count).await
    }

    /// Decrement the quantity of a single-price subscription, to no less than one.
    pub async fn decrement_quantity(&mut self, count: i64) -> laravel::Result<()> {
        self.changes().decrement_quantity(count).await
    }

    /// Add a price to the subscription.
    pub async fn add_price(&mut self, price: &str) -> laravel::Result<()> {
        self.changes().add_price(price, Some(1), json!({})).await
    }

    /// Add a price and invoice the customer immediately.
    pub async fn add_price_and_invoice(&mut self, price: &str) -> laravel::Result<()> {
        self.changes()
            .always_invoice()
            .add_price(price, Some(1), json!({}))
            .await
    }

    /// Add a metered price, which has no quantity.
    pub async fn add_metered_price(&mut self, price: &str) -> laravel::Result<()> {
        self.changes().add_price(price, None, json!({})).await
    }

    /// Remove a price from a subscription with several prices.
    pub async fn remove_price(&mut self, price: &str) -> laravel::Result<()> {
        self.changes().remove_price(price).await
    }

    /// Cancel the subscription at the end of the billing period, or when the trial ends.
    pub async fn cancel(&mut self) -> laravel::Result<()> {
        self.changes().cancel(json!({})).await
    }

    /// Cancel the subscription at a given time.
    pub async fn cancel_at(&mut self, ends_at: Timestamp) -> laravel::Result<()> {
        self.changes().cancel_at(ends_at, json!({})).await
    }

    /// Cancel the subscription immediately.
    pub async fn cancel_now(&mut self) -> laravel::Result<()> {
        self.changes().cancel_now(json!({})).await
    }

    /// Cancel the subscription immediately and invoice pending usage and prorations.
    pub async fn cancel_now_and_invoice(&mut self) -> laravel::Result<()> {
        self.changes().cancel_now_and_invoice(json!({})).await
    }

    /// Resume a canceled subscription within its grace period.
    pub async fn resume(&mut self) -> laravel::Result<()> {
        self.changes().resume().await
    }

    /// End the trial now.
    pub async fn end_trial(&mut self) -> laravel::Result<()> {
        self.changes().end_trial().await
    }

    /// Extend the trial to a future time.
    pub async fn extend_trial(&mut self, until: Timestamp) -> laravel::Result<()> {
        self.changes().extend_trial(until).await
    }

    /// Invoice the subscription's pending items now.
    pub async fn invoice(&mut self, options: Value) -> laravel::Result<Invoice> {
        let customer = self.owner_stripe_id().await?;
        let options = crate::stripe::merge(options, json!({ "subscription": self.stripe_id }));

        match crate::invoice::invoice_customer(&customer, options).await {
            Ok(invoice) => Ok(invoice),
            Err(error) => {
                if error.downcast_ref::<IncompletePayment>().is_some() {
                    let subscription = self.as_stripe_subscription(&[]).await?;
                    let status = text(&subscription, "status").unwrap_or_default().to_owned();
                    self.update().stripe_status(status).await?;
                }
                Err(error)
            }
        }
    }

    /// Preview the invoice for swapping to `prices`.
    pub async fn preview_invoice(
        &mut self,
        prices: impl Into<crate::update::Prices>,
        options: Value,
    ) -> laravel::Result<Option<Invoice>> {
        self.changes().preview_invoice(prices, options).await
    }

    /// Copy the owner's tax rates to the Stripe subscription and its items.
    pub async fn sync_tax_rates<B: Billable>(&mut self, owner: &B) -> laravel::Result<()> {
        self.changes().sync_tax_rates(owner).await
    }

    /// Report usage of a metered single-price subscription.
    pub async fn report_usage(&self, quantity: i64, timestamp: Option<Timestamp>) -> laravel::Result<Value> {
        self.guard_against_multiple_prices()?;
        let price = self.stripe_price.clone().unwrap_or_default();
        self.report_usage_for(&price, quantity, timestamp).await
    }

    /// Report usage of a metered price.
    pub async fn report_usage_for(
        &self,
        price: &str,
        quantity: i64,
        timestamp: Option<Timestamp>,
    ) -> laravel::Result<Value> {
        let mut item = self.find_item_or_fail(price).await?;
        item.report_usage(quantity, timestamp).await
    }

    /// The usage summaries of a metered single-price subscription.
    pub async fn usage_records(&self, options: Value) -> laravel::Result<Vec<Value>> {
        self.guard_against_multiple_prices()?;
        let price = self.stripe_price.clone().unwrap_or_default();
        self.usage_records_for(&price, options).await
    }

    /// The usage summaries of a metered price.
    pub async fn usage_records_for(&self, price: &str, options: Value) -> laravel::Result<Vec<Value>> {
        let mut item = self.find_item_or_fail(price).await?;
        item.usage_records(options).await
    }
}

pub(crate) fn uses_flexible_billing(subscription: &Value) -> bool {
    subscription["billing_mode"]["type"].as_str() == Some("flexible")
}

/// Whether a Stripe error means the request was invalid, such as a missing resource.
pub(crate) fn is_invalid_request(error: &laravel::Error) -> bool {
    error
        .downcast_ref::<StripeError>()
        .is_some_and(StripeError::is_invalid_request)
}
