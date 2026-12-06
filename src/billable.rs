//! The `Billable` trait, the counterpart of PHP Cashier's `Billable` trait and its concerns.

use std::collections::HashMap;
use std::future::Future;

use laravel::db::{self, Builder, Values, col};
use laravel::http::Redirect;
use laravel::model::Model;
use laravel::time::Timestamp;
use serde_json::{Map, Value, json};

use crate::balance::CustomerBalanceTransaction;
use crate::checkout::{Checkout, CheckoutBuilder, LineItems};
use crate::errors::{CustomerAlreadyCreated, InvalidArgument, InvalidCustomer, InvalidInvoice};
use crate::invoice::{self, Invoice};
use crate::invoice_payment::InvoicePayment;
use crate::pagination::InvoiceCursorPaginator;
use crate::payment::Payment;
use crate::payment_method::PaymentMethod;
use crate::promotion::{Discount, PromotionCode};
use crate::stripe::{RequestOptions, Stripe, merge, segment};
use crate::subscription::{Subscription, SubscriptionStatus, is_invalid_request, now};
use crate::subscription_builder::SubscriptionBuilder;
use crate::update::Prices;
use crate::{Cashier, config, id_of, text};

/// The billable columns of a model, as [`BillableColumns::billing_columns`] reads them.
#[derive(Debug, Clone, Copy, Default)]
pub struct BillingColumns<'a> {
    /// The `stripe_id` column.
    pub stripe_id: Option<&'a str>,
    /// The `pm_type` column.
    pub pm_type: Option<&'a str>,
    /// The `pm_last_four` column.
    pub pm_last_four: Option<&'a str>,
    /// The `trial_ends_at` column.
    pub trial_ends_at: Option<Timestamp>,
}

/// The billable columns of a model, for Cashier to change in memory after writing them.
#[derive(Debug)]
pub struct BillingColumnsMut<'a> {
    /// The `stripe_id` column.
    pub stripe_id: &'a mut Option<String>,
    /// The `pm_type` column.
    pub pm_type: &'a mut Option<String>,
    /// The `pm_last_four` column.
    pub pm_last_four: &'a mut Option<String>,
    /// The `trial_ends_at` column.
    pub trial_ends_at: &'a mut Option<Timestamp>,
}

/// The type of a billable model's key, such as `i64`, `String`, `Uuid`, or `Ulid`.
pub type BillableKey<B> = <B as Model>::Key;

/// How a billable model's fields map to the columns Cashier uses.
///
/// [`billable!`](crate::billable!) implements this trait for a model with the standard
/// `id`, `name`, `email`, `stripe_id`, `pm_type`, `pm_last_four`, and `trial_ends_at` fields.
/// Implement it by hand when your model names them differently.
pub trait BillableColumns: Model {
    /// The model's key, which the `subscriptions` table's [`FOREIGN_KEY`](Billable::FOREIGN_KEY)
    /// column holds.
    fn billable_key(&self) -> BillableKey<Self>;

    /// The customer's name, which Cashier sends to Stripe by default.
    fn billable_name(&self) -> Option<String>;

    /// The customer's email address, which Cashier sends to Stripe by default.
    fn billable_email(&self) -> Option<String>;

    /// The billable columns.
    fn billing_columns(&self) -> BillingColumns<'_>;

    /// The billable columns, to change.
    fn billing_columns_mut(&mut self) -> BillingColumnsMut<'_>;
}

/// Text that [`billable!`](crate::billable!) reads a name or email address from: a `String`, an
/// `Option<String>`, or a `&str`.
pub trait BillableText {
    /// The text, if there is some.
    fn billable_text(&self) -> Option<String>;
}

impl BillableText for String {
    fn billable_text(&self) -> Option<String> {
        Some(self.clone())
    }
}

impl BillableText for Option<String> {
    fn billable_text(&self) -> Option<String> {
        self.clone()
    }
}

impl BillableText for &str {
    fn billable_text(&self) -> Option<String> {
        Some((*self).to_owned())
    }
}

/// The subscriptions a coupon or promotion code applies to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SubscriptionTarget {
    /// The `default` subscription, or else the first active one. PHP's `null`.
    #[default]
    Primary,
    /// Every active subscription. PHP's `'*'`.
    All,
    /// The active subscriptions of the given types.
    Types(Vec<String>),
}

/// The customer's default payment method.
#[derive(Debug, Clone)]
pub enum DefaultPaymentMethod {
    /// A payment method from the PaymentMethods API.
    PaymentMethod(PaymentMethod),
    /// A legacy source, such as a card created with the Sources API.
    Source(Value),
}

/// Find the billable model with a Stripe customer ID.
pub(crate) async fn find_by_stripe_id<B: Model>(stripe_id: &str) -> laravel::Result<Option<B>> {
    table::<B>().filter(col("stripe_id").eq(stripe_id)).first::<B>().await
}

/// Find the billable model with a key.
pub(crate) async fn find_by_key<B: Model>(key: B::Key) -> laravel::Result<Option<B>> {
    table::<B>().filter(col(B::META.key.name()).eq(key)).first::<B>().await
}

/// Find the billable model that owns the subscription with the key `subscription`.
pub(crate) async fn find_owner<B: Billable>(subscription: i64) -> laravel::Result<Option<B>> {
    let key = table::<Subscription>()
        .filter(col(Subscription::META.key.name()).eq(subscription))
        .value::<B::Key>(B::FOREIGN_KEY)
        .await?;
    match key {
        Some(key) => find_by_key::<B>(key).await,
        None => Ok(None),
    }
}

/// A query of a model's table on the model's connection.
pub(crate) fn table<M: Model>() -> Builder {
    let table = db::table(M::META.table);
    match M::META.connection {
        Some(connection) => table.connection(connection),
        None => table,
    }
}

/// The changes to write to a billable model's columns.
#[derive(Debug, Default)]
pub(crate) struct ColumnChanges {
    pub stripe_id: Option<Option<String>>,
    pub pm_type: Option<Option<String>>,
    pub pm_last_four: Option<Option<String>>,
    pub trial_ends_at: Option<Option<Timestamp>>,
}

impl ColumnChanges {
    fn payment_method(pm_type: Option<String>, pm_last_four: Option<String>) -> Self {
        Self {
            pm_type: Some(pm_type),
            pm_last_four: Some(pm_last_four),
            ..Self::default()
        }
    }
}

/// Write column changes to the database and the model, setting `updated_at` like Eloquent's
/// `save`.
pub(crate) async fn save_columns<B: BillableColumns>(model: &mut B, changes: ColumnChanges) -> laravel::Result<()> {
    let mut values = Values::new();
    let mut changed = false;
    if let Some(stripe_id) = &changes.stripe_id {
        values = values.set("stripe_id", stripe_id.clone());
        changed = true;
    }
    if let Some(pm_type) = &changes.pm_type {
        values = values.set("pm_type", pm_type.clone());
        changed = true;
    }
    if let Some(pm_last_four) = &changes.pm_last_four {
        values = values.set("pm_last_four", pm_last_four.clone());
        changed = true;
    }
    if let Some(trial_ends_at) = &changes.trial_ends_at {
        values = values.set("trial_ends_at", *trial_ends_at);
        changed = true;
    }
    if !changed {
        return Ok(());
    }

    let stamp = now();
    if let Some(updated_at) = &B::META.updated_at {
        values = values.set(updated_at.name, stamp);
    }

    table::<B>()
        .filter(col(B::META.key.name()).eq(model.billable_key()))
        .update(values)
        .await?;

    if let Some(updated_at) = &B::META.updated_at {
        (updated_at.set)(model, stamp);
    }
    let columns = model.billing_columns_mut();
    if let Some(stripe_id) = changes.stripe_id {
        *columns.stripe_id = stripe_id;
    }
    if let Some(pm_type) = changes.pm_type {
        *columns.pm_type = pm_type;
    }
    if let Some(pm_last_four) = changes.pm_last_four {
        *columns.pm_last_four = pm_last_four;
    }
    if let Some(trial_ends_at) = changes.trial_ends_at {
        *columns.trial_ends_at = trial_ends_at;
    }
    Ok(())
}

/// The `pm_type` and `pm_last_four` of a payment method.
fn payment_method_details(payment_method: &Value) -> ColumnChanges {
    let kind = text(payment_method, "type").unwrap_or_default();
    if kind == "card" {
        return ColumnChanges::payment_method(
            text(&payment_method["card"], "brand").map(str::to_owned),
            text(&payment_method["card"], "last4").map(str::to_owned),
        );
    }

    ColumnChanges::payment_method(
        Some(kind.to_owned()),
        text(&payment_method[kind], "last4").map(str::to_owned),
    )
}

/// The `pm_type` and `pm_last_four` of a legacy source.
fn source_details(source: &Value) -> ColumnChanges {
    match text(source, "object") {
        Some("card") => ColumnChanges::payment_method(
            text(source, "brand").map(str::to_owned),
            text(source, "last4").map(str::to_owned),
        ),
        Some("bank_account") => {
            ColumnChanges::payment_method(Some("Bank Account".into()), text(source, "last4").map(str::to_owned))
        }
        Some("source") => ColumnChanges::payment_method(
            text(&source["card"], "brand")
                .or_else(|| text(source, "type"))
                .map(str::to_owned),
            text(&source["card"], "last4").map(str::to_owned),
        ),
        _ => ColumnChanges::default(),
    }
}

fn customer_path(id: &str) -> String {
    format!("/v1/customers/{}", segment(id))
}

fn list(value: &Value) -> Vec<Value> {
    value["data"].as_array().cloned().unwrap_or_default()
}

/// A model that is a Stripe customer: PHP Cashier's `Billable` trait.
///
/// Implement it with [`billable!`](crate::billable!). Every method has a default; override the
/// `stripe_*` methods, [`preferred_currency`](Self::preferred_currency),
/// [`tax_rates`](Self::tax_rates), and [`price_tax_rates`](Self::price_tax_rates) to customize
/// what Cashier sends to Stripe.
pub trait Billable: BillableColumns {
    /// The column of the `subscriptions` table that holds the model's key, the counterpart of
    /// PHP's `getForeignKey()`, such as `tenant_id` for a `Tenant` model.
    ///
    /// It's `user_id` whatever the model is called, the column Cashier's migrations create.
    /// The column has the type of the model's key, so a `String` or `Ulid` key needs a text
    /// column.
    const FOREIGN_KEY: &'static str = "user_id";

    // Customizing the customer...

    /// The name to send to Stripe.
    fn stripe_name(&self) -> Option<String> {
        self.billable_name()
    }

    /// The email address to send to Stripe.
    fn stripe_email(&self) -> Option<String> {
        self.billable_email()
    }

    /// The phone number to send to Stripe.
    fn stripe_phone(&self) -> Option<String> {
        None
    }

    /// The address to send to Stripe, such as
    /// `{"city": "Little Rock", "country": "US", "line1": "1 Main St."}`.
    fn stripe_address(&self) -> Option<Value> {
        None
    }

    /// The preferred locales to send to Stripe, such as `["en"]`.
    fn stripe_preferred_locales(&self) -> Vec<String> {
        Vec::new()
    }

    /// The metadata to send to Stripe.
    fn stripe_metadata(&self) -> Map<String, Value> {
        Map::new()
    }

    /// The currency of the customer's charges, the configured currency by default.
    fn preferred_currency(&self) -> String {
        config::config().currency
    }

    /// The tax rates that apply to the customer's subscriptions.
    fn tax_rates(&self) -> Vec<String> {
        Vec::new()
    }

    /// The tax rates that apply to individual prices of the customer's subscriptions.
    fn price_tax_rates(&self) -> HashMap<String, Vec<String>> {
        HashMap::new()
    }

    // The customer...

    /// A Stripe client.
    fn stripe() -> Stripe {
        Cashier::stripe()
    }

    /// The model's Stripe customer ID.
    fn stripe_id(&self) -> Option<&str> {
        self.billing_columns().stripe_id.filter(|id| !id.is_empty())
    }

    /// Whether the model is a Stripe customer.
    fn has_stripe_id(&self) -> bool {
        self.stripe_id().is_some()
    }

    /// Return [`InvalidCustomer`] when the model isn't a Stripe customer.
    fn assert_customer_exists(&self) -> laravel::Result<&str> {
        self.stripe_id().ok_or_else(|| {
            InvalidCustomer {
                model: Self::META.name.to_owned(),
            }
            .into()
        })
    }

    /// Create the model's Stripe customer.
    fn create_as_stripe_customer(&mut self, options: Value) -> impl Future<Output = laravel::Result<Value>> + Send {
        self.create_as_stripe_customer_with(options, RequestOptions::default())
    }

    /// Create the model's Stripe customer, with request options such as an idempotency key.
    fn create_as_stripe_customer_with(
        &mut self,
        options: Value,
        request_options: RequestOptions,
    ) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            if let Some(stripe_id) = self.stripe_id() {
                return Err(CustomerAlreadyCreated {
                    model: Self::META.name.to_owned(),
                    stripe_id: stripe_id.to_owned(),
                }
                .into());
            }

            let mut options = crate::stripe::object(options);
            if !options.contains_key("name")
                && let Some(name) = self.stripe_name().filter(|name| !name.is_empty())
            {
                options.insert("name".into(), json!(name));
            }
            if !options.contains_key("email")
                && let Some(email) = self.stripe_email().filter(|email| !email.is_empty())
            {
                options.insert("email".into(), json!(email));
            }
            if !options.contains_key("phone")
                && let Some(phone) = self.stripe_phone().filter(|phone| !phone.is_empty())
            {
                options.insert("phone".into(), json!(phone));
            }
            if !options.contains_key("address")
                && let Some(address) = self.stripe_address().filter(|address| !is_empty(address))
            {
                options.insert("address".into(), address);
            }
            if !options.contains_key("preferred_locales") {
                let locales = self.stripe_preferred_locales();
                if !locales.is_empty() {
                    options.insert("preferred_locales".into(), json!(locales));
                }
            }
            if !options.contains_key("metadata") {
                let metadata = self.stripe_metadata();
                if !metadata.is_empty() {
                    options.insert("metadata".into(), Value::Object(metadata));
                }
            }

            let customer = Self::stripe()
                .request(
                    laravel::http::Method::POST,
                    "/v1/customers",
                    Value::Object(options),
                    &request_options,
                )
                .await?;

            let stripe_id = text(&customer, "id").map(str::to_owned);
            save_columns(
                self,
                ColumnChanges {
                    stripe_id: Some(stripe_id),
                    ..ColumnChanges::default()
                },
            )
            .await?;

            Ok(customer)
        }
    }

    /// Update the model's Stripe customer.
    fn update_stripe_customer(&self, options: Value) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            Self::stripe().post(&customer_path(stripe_id), options).await
        }
    }

    /// The model's Stripe customer, created first if it doesn't exist. An `expand` key in
    /// `options` expands fields of an existing customer.
    fn create_or_get_stripe_customer(&mut self, options: Value) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            if self.has_stripe_id() {
                let expand: Vec<String> = options["expand"]
                    .as_array()
                    .map(|fields| {
                        fields
                            .iter()
                            .filter_map(|field| field.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let expand: Vec<&str> = expand.iter().map(String::as_str).collect();
                return self.as_stripe_customer(&expand).await;
            }

            self.create_as_stripe_customer(options).await
        }
    }

    /// Update the model's Stripe customer, or create it.
    fn update_or_create_stripe_customer(
        &mut self,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            if self.has_stripe_id() {
                return self.update_stripe_customer(options).await;
            }
            self.create_as_stripe_customer(options).await
        }
    }

    /// Sync the model's details to its Stripe customer, or create it.
    fn sync_or_create_stripe_customer(
        &mut self,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            if self.has_stripe_id() {
                return self.sync_stripe_customer_details().await;
            }
            self.create_as_stripe_customer(options).await
        }
    }

    /// The model's Stripe customer, with the given fields expanded.
    fn as_stripe_customer(&self, expand: &[&str]) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            Self::stripe()
                .get(&customer_path(stripe_id), json!({ "expand": expand }))
                .await
        }
    }

    /// Send the model's name, email address, phone, address, locales, and metadata to its
    /// Stripe customer.
    fn sync_stripe_customer_details(&self) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            self.update_stripe_customer(json!({
                "name": self.stripe_name(),
                "email": self.stripe_email(),
                "phone": self.stripe_phone(),
                "address": self.stripe_address().unwrap_or_else(|| json!({})),
                "preferred_locales": self.stripe_preferred_locales(),
                "metadata": self.stripe_metadata(),
            }))
            .await
        }
    }

    // Balances...

    /// The formatted balance, such as `-$10.00` for a credit.
    fn balance(&self) -> impl Future<Output = laravel::Result<String>> + Send {
        async move {
            let balance = self.raw_balance().await?;
            Ok(Cashier::format_amount(balance, Some(&self.preferred_currency()), None))
        }
    }

    /// The balance in the currency's smallest unit.
    fn raw_balance(&self) -> impl Future<Output = laravel::Result<i64>> + Send {
        async move {
            if !self.has_stripe_id() {
                return Ok(0);
            }
            let customer = self.as_stripe_customer(&[]).await?;
            Ok(customer["balance"].as_i64().unwrap_or_default())
        }
    }

    /// The customer's balance transactions.
    fn balance_transactions(
        &self,
        limit: i64,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Vec<CustomerBalanceTransaction>>> + Send {
        async move {
            let Some(stripe_id) = self.stripe_id() else {
                return Ok(Vec::new());
            };
            let transactions = Self::stripe()
                .get(
                    &format!("{}/balance_transactions", customer_path(stripe_id)),
                    merge(json!({ "limit": limit }), options),
                )
                .await?;
            list(&transactions)
                .into_iter()
                .map(|transaction| CustomerBalanceTransaction::new(stripe_id, transaction))
                .collect()
        }
    }

    /// Credit the customer's balance.
    fn credit_balance(
        &self,
        amount: i64,
        description: Option<&str>,
        options: Value,
    ) -> impl Future<Output = laravel::Result<CustomerBalanceTransaction>> + Send {
        self.apply_balance(-amount, description, options)
    }

    /// Debit the customer's balance.
    fn debit_balance(
        &self,
        amount: i64,
        description: Option<&str>,
        options: Value,
    ) -> impl Future<Output = laravel::Result<CustomerBalanceTransaction>> + Send {
        self.apply_balance(amount, description, options)
    }

    /// Add a balance transaction: negative amounts credit, positive amounts debit.
    fn apply_balance(
        &self,
        amount: i64,
        description: Option<&str>,
        options: Value,
    ) -> impl Future<Output = laravel::Result<CustomerBalanceTransaction>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            let mut params = Map::new();
            if amount != 0 {
                params.insert("amount".into(), json!(amount));
            }
            params.insert("currency".into(), json!(self.preferred_currency()));
            if let Some(description) = description.filter(|description| !description.is_empty()) {
                params.insert("description".into(), json!(description));
            }

            let transaction = Self::stripe()
                .post(
                    &format!("{}/balance_transactions", customer_path(stripe_id)),
                    merge(Value::Object(params), options),
                )
                .await?;
            CustomerBalanceTransaction::new(stripe_id, transaction)
        }
    }

    // Billing portal...

    /// A Stripe billing portal URL for the customer, returning to `return_url` or the
    /// application's URL.
    fn billing_portal_url(
        &self,
        return_url: Option<&str>,
        options: Value,
    ) -> impl Future<Output = laravel::Result<String>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            let return_url = return_url.map_or_else(
                || laravel::config().app.url.to_string().trim_end_matches('/').to_owned(),
                str::to_owned,
            );
            let session = Self::stripe()
                .post(
                    "/v1/billing_portal/sessions",
                    merge(json!({ "customer": stripe_id, "return_url": return_url }), options),
                )
                .await?;
            Ok(text(&session, "url").unwrap_or_default().to_owned())
        }
    }

    /// A redirect to the Stripe billing portal.
    fn redirect_to_billing_portal(
        &self,
        return_url: Option<&str>,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Redirect>> + Send {
        async move { Ok(Redirect::to(self.billing_portal_url(return_url, options).await?)) }
    }

    // Tax IDs and exemptions...

    /// The customer's tax IDs.
    fn tax_ids(&self, options: Value) -> impl Future<Output = laravel::Result<Vec<Value>>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            let ids = Self::stripe()
                .get(&format!("{}/tax_ids", customer_path(stripe_id)), options)
                .await?;
            Ok(list(&ids))
        }
    }

    /// One of the customer's tax IDs.
    fn find_tax_id(&self, id: &str) -> impl Future<Output = laravel::Result<Option<Value>>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            match Self::stripe()
                .get(
                    &format!("{}/tax_ids/{}", customer_path(stripe_id), segment(id)),
                    json!({}),
                )
                .await
            {
                Ok(tax_id) => Ok(Some(tax_id)),
                Err(error) if is_invalid_request(&error) => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Add a tax ID, such as `("eu_vat", "BE0123456789")`.
    fn create_tax_id(&self, kind: &str, value: &str) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            Self::stripe()
                .post(
                    &format!("{}/tax_ids", customer_path(stripe_id)),
                    json!({ "type": kind, "value": value }),
                )
                .await
        }
    }

    /// Delete a tax ID.
    fn delete_tax_id(&self, id: &str) -> impl Future<Output = laravel::Result<()>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            match Self::stripe()
                .delete(
                    &format!("{}/tax_ids/{}", customer_path(stripe_id), segment(id)),
                    json!({}),
                )
                .await
            {
                Ok(_) => Ok(()),
                Err(error) if is_invalid_request(&error) => Ok(()),
                Err(error) => Err(error),
            }
        }
    }

    /// Whether the customer isn't tax exempt.
    fn is_not_tax_exempt(&self) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move { Ok(text(&self.as_stripe_customer(&[]).await?, "tax_exempt") == Some("none")) }
    }

    /// Whether the customer is tax exempt.
    fn is_tax_exempt(&self) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move { Ok(text(&self.as_stripe_customer(&[]).await?, "tax_exempt") == Some("exempt")) }
    }

    /// Whether a reverse charge applies to the customer.
    fn reverse_charge_applies(&self) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move { Ok(text(&self.as_stripe_customer(&[]).await?, "tax_exempt") == Some("reverse")) }
    }

    // Coupons and promotion codes...

    /// Find a promotion code by the code customers enter.
    fn find_promotion_code(
        &self,
        code: &str,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Option<PromotionCode>>> + Send {
        async move {
            let codes = Self::stripe()
                .get(
                    "/v1/promotion_codes",
                    merge(json!({ "code": code, "limit": 1 }), options),
                )
                .await?;
            Ok(list(&codes).into_iter().next().map(PromotionCode::new))
        }
    }

    /// Find an active promotion code by the code customers enter.
    fn find_active_promotion_code(
        &self,
        code: &str,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Option<PromotionCode>>> + Send {
        async move {
            self.find_promotion_code(code, merge(options, json!({ "active": true })))
                .await
        }
    }

    /// The discount of the `default` subscription, or else of the first active subscription.
    fn discount(&self) -> impl Future<Output = laravel::Result<Option<Discount>>> + Send {
        async move {
            let subscriptions = self.target_subscriptions(SubscriptionTarget::Primary).await?;
            match subscriptions.first() {
                Some(subscription) => subscription.discount().await,
                None => Ok(None),
            }
        }
    }

    /// The discounts of every subscription.
    fn discounts(&self) -> impl Future<Output = laravel::Result<Vec<Discount>>> + Send {
        async move {
            let mut discounts = Vec::new();
            for subscription in self.subscriptions().get().await? {
                discounts.extend(subscription.discounts().await?);
            }
            Ok(discounts)
        }
    }

    /// Apply a coupon to subscriptions.
    fn apply_coupon(
        &self,
        coupon: &str,
        target: SubscriptionTarget,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        async move {
            self.assert_customer_exists()?;
            for subscription in self.target_subscriptions(target).await? {
                subscription
                    .update_stripe_subscription(json!({ "discounts": [{ "coupon": coupon }] }))
                    .await?;
            }
            Ok(())
        }
    }

    /// Apply a promotion code to subscriptions.
    fn apply_promotion_code(
        &self,
        promotion_code: &str,
        target: SubscriptionTarget,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        async move {
            self.assert_customer_exists()?;
            for subscription in self.target_subscriptions(target).await? {
                subscription
                    .update_stripe_subscription(json!({ "discounts": [{ "promotion_code": promotion_code }] }))
                    .await?;
            }
            Ok(())
        }
    }

    /// Apply a coupon to every active subscription.
    fn apply_coupon_to_all_subscriptions(&self, coupon: &str) -> impl Future<Output = laravel::Result<()>> + Send {
        self.apply_coupon(coupon, SubscriptionTarget::All)
    }

    /// Apply a promotion code to every active subscription.
    fn apply_promotion_code_to_all_subscriptions(
        &self,
        promotion_code: &str,
    ) -> impl Future<Output = laravel::Result<()>> + Send {
        self.apply_promotion_code(promotion_code, SubscriptionTarget::All)
    }

    /// The subscriptions a coupon or promotion code applies to.
    fn target_subscriptions(
        &self,
        target: SubscriptionTarget,
    ) -> impl Future<Output = laravel::Result<Vec<Subscription>>> + Send {
        async move {
            let active = Subscription::stripe_status.eq(SubscriptionStatus::ACTIVE);
            match target {
                SubscriptionTarget::Primary => {
                    if let Some(subscription) = self.subscription("default").await? {
                        return Ok(vec![subscription]);
                    }
                    Ok(self.subscriptions().filter(active).first().await?.into_iter().collect())
                }
                SubscriptionTarget::All => self.subscriptions().filter(active).get().await,
                SubscriptionTarget::Types(types) => {
                    self.subscriptions()
                        .filter(Subscription::r#type.is_in(types) & active)
                        .get()
                        .await
                }
            }
        }
    }

    // Payment methods...

    /// Create a SetupIntent for collecting a payment method.
    fn create_setup_intent(&self, options: Value) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            let mut options = crate::stripe::object(options);
            if let Some(stripe_id) = self.stripe_id() {
                options.insert("customer".into(), json!(stripe_id));
            }
            Self::stripe().post("/v1/setup_intents", Value::Object(options)).await
        }
    }

    /// Retrieve a SetupIntent.
    fn find_setup_intent(&self, id: &str, params: Value) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            Self::stripe()
                .get(&format!("/v1/setup_intents/{}", segment(id)), params)
                .await
        }
    }

    /// Whether the model has a default payment method, from its `pm_type` column.
    fn has_default_payment_method(&self) -> bool {
        self.billing_columns().pm_type.is_some_and(|kind| !kind.is_empty())
    }

    /// Whether the customer has a payment method, of `kind` if given.
    fn has_payment_method(&self, kind: Option<&str>) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move { Ok(!self.payment_methods(kind, json!({})).await?.is_empty()) }
    }

    /// The customer's payment methods, of `kind` if given.
    fn payment_methods(
        &self,
        kind: Option<&str>,
        parameters: Value,
    ) -> impl Future<Output = laravel::Result<Vec<PaymentMethod>>> + Send {
        async move {
            let Some(stripe_id) = self.stripe_id() else {
                return Ok(Vec::new());
            };

            let mut params = merge(json!({ "limit": 24 }), parameters);
            if let Some(map) = params.as_object_mut() {
                map.insert("customer".into(), json!(stripe_id));
                if let Some(kind) = kind {
                    map.insert("type".into(), json!(kind));
                }
            }

            let methods = Self::stripe().get("/v1/payment_methods", params).await?;
            list(&methods)
                .into_iter()
                .map(|method| PaymentMethod::new(stripe_id, method))
                .collect()
        }
    }

    /// Attach a payment method to the customer.
    fn add_payment_method(&self, payment_method: &str) -> impl Future<Output = laravel::Result<PaymentMethod>> + Send {
        async move {
            self.assert_customer_exists()?;
            let method = resolve_payment_method(payment_method).await?;
            attach_payment_method(self, method).await
        }
    }

    /// Detach a payment method from the customer, clearing the `pm_*` columns when it was the
    /// default.
    fn delete_payment_method(&mut self, payment_method: &str) -> impl Future<Output = laravel::Result<()>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?.to_owned();
            let method = resolve_payment_method(payment_method).await?;

            if id_of(&method["customer"]) != Some(stripe_id.as_str()) {
                return Ok(());
            }

            let customer = self.as_stripe_customer(&[]).await?;
            let default = id_of(&customer["invoice_settings"]["default_payment_method"]).map(str::to_owned);
            let id = text(&method, "id").unwrap_or_default().to_owned();

            Self::stripe()
                .post(&format!("/v1/payment_methods/{}/detach", segment(&id)), json!({}))
                .await?;

            if default.as_deref() == Some(id.as_str()) {
                save_columns(self, ColumnChanges::payment_method(None, None)).await?;
            }
            Ok(())
        }
    }

    /// The customer's default payment method.
    fn default_payment_method(&self) -> impl Future<Output = laravel::Result<Option<DefaultPaymentMethod>>> + Send {
        async move {
            let Some(stripe_id) = self.stripe_id() else {
                return Ok(None);
            };

            let customer = self
                .as_stripe_customer(&["default_source", "invoice_settings.default_payment_method"])
                .await?;

            let method = &customer["invoice_settings"]["default_payment_method"];
            if method.is_object() {
                return Ok(Some(DefaultPaymentMethod::PaymentMethod(PaymentMethod::new(
                    stripe_id,
                    method.clone(),
                )?)));
            }

            let source = &customer["default_source"];
            Ok(source.is_object().then(|| DefaultPaymentMethod::Source(source.clone())))
        }
    }

    /// Make a payment method the customer's default, attaching it first if needed.
    fn update_default_payment_method(
        &mut self,
        payment_method: &str,
    ) -> impl Future<Output = laravel::Result<PaymentMethod>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?.to_owned();
            let customer = self.as_stripe_customer(&[]).await?;
            let method = resolve_payment_method(payment_method).await?;
            let id = text(&method, "id").unwrap_or_default().to_owned();

            if id_of(&customer["invoice_settings"]["default_payment_method"]) == Some(id.as_str()) {
                return PaymentMethod::new(&stripe_id, method);
            }

            let method = attach_payment_method(self, method).await?;
            self.update_stripe_customer(json!({
                "invoice_settings": { "default_payment_method": method.id() },
            }))
            .await?;

            save_columns(self, payment_method_details(method.as_stripe_payment_method())).await?;
            Ok(method)
        }
    }

    /// Copy the customer's default payment method from Stripe into the `pm_*` columns.
    fn update_default_payment_method_from_stripe(&mut self) -> impl Future<Output = laravel::Result<()>> + Send {
        async move {
            let changes = match self.default_payment_method().await? {
                Some(DefaultPaymentMethod::PaymentMethod(method)) => {
                    payment_method_details(method.as_stripe_payment_method())
                }
                Some(DefaultPaymentMethod::Source(source)) => source_details(&source),
                None => ColumnChanges::payment_method(None, None),
            };
            save_columns(self, changes).await
        }
    }

    /// Detach every payment method, of `kind` if given.
    fn delete_payment_methods(&mut self, kind: Option<&str>) -> impl Future<Output = laravel::Result<()>> + Send {
        async move {
            for method in self.payment_methods(kind, json!({})).await? {
                self.delete_payment_method(method.id()).await?;
            }
            self.update_default_payment_method_from_stripe().await
        }
    }

    /// Find one of the customer's payment methods.
    fn find_payment_method(
        &self,
        payment_method: &str,
    ) -> impl Future<Output = laravel::Result<Option<PaymentMethod>>> + Send {
        async move {
            let Ok(method) = resolve_payment_method(payment_method).await else {
                return Ok(None);
            };
            let owner = self.stripe_id().unwrap_or_default();
            PaymentMethod::new(owner, method).map(Some)
        }
    }

    // Subscriptions...

    /// Start building a subscription of type `kind`, such as `default`, with `prices`.
    fn new_subscription(&mut self, kind: &str, prices: impl Into<Prices>) -> SubscriptionBuilder<'_, Self> {
        let prices = prices.into();
        let mut builder = SubscriptionBuilder::new(self, kind, &[]);
        for (price, options) in prices.0 {
            builder = if options.as_object().is_none_or(Map::is_empty) {
                builder.price(&price)
            } else {
                builder.price_item(merge(json!({ "price": price }), options), Some(1))
            };
        }
        builder
    }

    /// A query for the model's subscriptions, newest first, with their items.
    fn subscriptions(&self) -> Builder<Subscription> {
        Subscription::query()
            .filter(Subscription::where_owned_by(self))
            .with(Subscription::items)
            .order_by(Subscription::created_at.desc())
    }

    /// The subscription of type `kind`, such as `default`.
    fn subscription(&self, kind: &str) -> impl Future<Output = laravel::Result<Option<Subscription>>> + Send {
        async move { self.subscriptions().filter(Subscription::r#type.eq(kind)).first().await }
    }

    /// Whether the model is on a generic trial, or its `default` subscription is on trial.
    fn on_trial(&self) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            if self.on_generic_trial() {
                return Ok(true);
            }
            self.on_trial_for("default", None).await
        }
    }

    /// Whether the subscription of type `kind` is on trial, for `price` if given.
    fn on_trial_for(&self, kind: &str, price: Option<&str>) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(match self.subscription(kind).await? {
                Some(subscription) if subscription.on_trial() => {
                    price.is_none_or(|price| subscription.has_price(price))
                }
                _ => false,
            })
        }
    }

    /// Whether the model's generic trial or its `default` subscription's trial has ended.
    fn has_expired_trial(&self) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            if self.has_expired_generic_trial() {
                return Ok(true);
            }
            self.has_expired_trial_for("default", None).await
        }
    }

    /// Whether the trial of the subscription of type `kind` has ended, for `price` if given.
    fn has_expired_trial_for(
        &self,
        kind: &str,
        price: Option<&str>,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(match self.subscription(kind).await? {
                Some(subscription) if subscription.has_expired_trial() => {
                    price.is_none_or(|price| subscription.has_price(price))
                }
                _ => false,
            })
        }
    }

    /// Whether the model is on a trial without a subscription, from its `trial_ends_at` column.
    fn on_generic_trial(&self) -> bool {
        self.billing_columns().trial_ends_at.is_some_and(|ends| ends > now())
    }

    /// Whether the model's generic trial has ended.
    fn has_expired_generic_trial(&self) -> bool {
        self.billing_columns().trial_ends_at.is_some_and(|ends| ends < now())
    }

    /// When the model's generic trial ends, or else its `default` subscription's trial.
    fn trial_ends_at(&self) -> impl Future<Output = laravel::Result<Option<Timestamp>>> + Send {
        async move {
            if self.on_generic_trial() {
                return Ok(self.billing_columns().trial_ends_at);
            }
            self.trial_ends_at_for("default").await
        }
    }

    /// When the trial of the subscription of type `kind` ends, or else the generic trial.
    fn trial_ends_at_for(&self, kind: &str) -> impl Future<Output = laravel::Result<Option<Timestamp>>> + Send {
        async move {
            Ok(match self.subscription(kind).await? {
                Some(subscription) => subscription.trial_ends_at,
                None => self.billing_columns().trial_ends_at,
            })
        }
    }

    /// Whether the model has a valid subscription of type `kind`.
    fn subscribed(&self, kind: &str) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(self
                .subscription(kind)
                .await?
                .is_some_and(|subscription| subscription.valid()))
        }
    }

    /// Whether the subscription of type `kind` has an incomplete payment.
    fn has_incomplete_payment(&self, kind: &str) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(self
                .subscription(kind)
                .await?
                .is_some_and(|subscription| subscription.has_incomplete_payment()))
        }
    }

    /// Whether the valid subscription of type `kind` has one of `products`.
    fn subscribed_to_product(
        &self,
        products: &[&str],
        kind: &str,
    ) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(match self.subscription(kind).await? {
                Some(subscription) if subscription.valid() => {
                    products.iter().any(|product| subscription.has_product(product))
                }
                _ => false,
            })
        }
    }

    /// Whether the valid subscription of type `kind` has one of `prices`.
    fn subscribed_to_price(&self, prices: &[&str], kind: &str) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(match self.subscription(kind).await? {
                Some(subscription) if subscription.valid() => prices.iter().any(|price| subscription.has_price(price)),
                _ => false,
            })
        }
    }

    /// Whether any valid subscription has `product`.
    fn on_product(&self, product: &str) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(self
                .subscriptions()
                .get()
                .await?
                .iter()
                .any(|subscription| subscription.valid() && subscription.has_product(product)))
        }
    }

    /// Whether any valid subscription has `price`.
    fn on_price(&self, price: &str) -> impl Future<Output = laravel::Result<bool>> + Send {
        async move {
            Ok(self
                .subscriptions()
                .get()
                .await?
                .iter()
                .any(|subscription| subscription.valid() && subscription.has_price(price)))
        }
    }

    // Charges...

    /// Charge a payment method now, returning [`IncompletePayment`](crate::IncompletePayment)
    /// when the payment needs the customer to act.
    fn charge(
        &self,
        amount: i64,
        payment_method: &str,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Payment>> + Send {
        async move {
            let options = merge(
                merge(json!({ "confirmation_method": "automatic", "confirm": true }), options),
                json!({ "payment_method": payment_method }),
            );
            let payment = self.create_payment(amount, options).await?;
            payment.validate()?;
            Ok(payment)
        }
    }

    /// Create a PaymentIntent with Stripe's automatic payment methods.
    fn pay(&self, amount: i64, options: Value) -> impl Future<Output = laravel::Result<Payment>> + Send {
        async move {
            let mut options = crate::stripe::object(options);
            options.insert("automatic_payment_methods".into(), json!({ "enabled": true }));
            options.remove("payment_method_types");
            self.create_payment(amount, Value::Object(options)).await
        }
    }

    /// Create a PaymentIntent for the given payment method types.
    fn pay_with(
        &self,
        amount: i64,
        payment_methods: &[&str],
        options: Value,
    ) -> impl Future<Output = laravel::Result<Payment>> + Send {
        async move {
            let mut options = crate::stripe::object(options);
            options.insert("payment_method_types".into(), json!(payment_methods));
            options.remove("automatic_payment_methods");
            self.create_payment(amount, Value::Object(options)).await
        }
    }

    /// Create a PaymentIntent.
    fn create_payment(&self, amount: i64, options: Value) -> impl Future<Output = laravel::Result<Payment>> + Send {
        async move {
            let mut options = crate::stripe::object(merge(json!({ "currency": self.preferred_currency() }), options));
            options.insert("amount".into(), json!(amount));
            if let Some(stripe_id) = self.stripe_id() {
                options.insert("customer".into(), json!(stripe_id));
            }

            let intent = Self::stripe()
                .post("/v1/payment_intents", Value::Object(options))
                .await?;
            Ok(Payment::new(intent))
        }
    }

    /// Find a payment by its PaymentIntent ID.
    fn find_payment(&self, id: &str) -> impl Future<Output = laravel::Result<Option<Payment>>> + Send {
        async move {
            match Self::stripe()
                .get(&format!("/v1/payment_intents/{}", segment(id)), json!({}))
                .await
            {
                Ok(intent) => Ok(Some(Payment::new(intent))),
                Err(error) if is_invalid_request(&error) => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Refund a payment.
    fn refund(&self, payment_intent: &str, options: Value) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            let options = merge(options, json!({ "payment_intent": payment_intent }));
            Self::stripe().post("/v1/refunds", options).await
        }
    }

    // Checkout...

    /// Start a Checkout session for prices.
    fn checkout(
        &mut self,
        items: impl Into<LineItems> + Send,
        session_options: Value,
        customer_options: Value,
    ) -> impl Future<Output = laravel::Result<Checkout>> + Send {
        async move {
            CheckoutBuilder::customer(self)
                .create(items, session_options, customer_options)
                .await
        }
    }

    /// Start a Checkout session for a one-off charge of `amount` with a product `name`.
    fn checkout_charge(
        &mut self,
        amount: i64,
        name: &str,
        quantity: i64,
        session_options: Value,
        customer_options: Value,
        product_data: Value,
    ) -> impl Future<Output = laravel::Result<Checkout>> + Send {
        async move {
            let currency = self.preferred_currency();
            let item = json!([{
                "price_data": {
                    "currency": currency,
                    "product_data": merge(product_data, json!({ "name": name })),
                    "unit_amount_decimal": amount,
                },
                "quantity": quantity,
            }]);
            self.checkout(item, session_options, customer_options).await
        }
    }

    // Invoices...

    /// Add a one-off invoice item to the customer's next invoice.
    fn tab(
        &self,
        description: &str,
        amount: Option<i64>,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            if config::config().calculates_taxes && options.get("price_data").is_none() {
                return Err(InvalidArgument::new(
                    "When using automatic tax calculation, you must include \"price_data\" in the provided options array.",
                )
                .into());
            }
            let stripe_id = self.assert_customer_exists()?;
            let currency = self.preferred_currency();

            let mut options = crate::stripe::object(merge(
                json!({ "customer": stripe_id, "currency": currency, "description": description }),
                options,
            ));

            if let Some(price_data) = options.remove("price_data") {
                options.insert(
                    "price_data".into(),
                    merge(
                        json!({ "unit_amount_decimal": amount, "currency": currency }),
                        price_data,
                    ),
                );
            } else if options.contains_key("quantity") {
                if options.get("unit_amount_decimal").is_none_or(Value::is_null) {
                    options.insert("unit_amount_decimal".into(), json!(amount));
                }
            } else {
                options.insert("amount".into(), json!(amount));
            }

            Self::stripe().post("/v1/invoiceitems", Value::Object(options)).await
        }
    }

    /// Invoice the customer for a one-off charge now.
    fn invoice_for(
        &self,
        description: &str,
        amount: i64,
        tab_options: Value,
        invoice_options: Value,
    ) -> impl Future<Output = laravel::Result<Invoice>> + Send {
        async move {
            self.tab(description, Some(amount), tab_options).await?;
            self.invoice(invoice_options).await
        }
    }

    /// Add an invoice item for a price to the customer's next invoice.
    fn tab_price(
        &self,
        price: &str,
        quantity: i64,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            let options = merge(
                json!({ "customer": stripe_id, "pricing": { "price": price }, "quantity": quantity }),
                options,
            );
            Self::stripe().post("/v1/invoiceitems", options).await
        }
    }

    /// Invoice the customer for a price now.
    fn invoice_price(
        &self,
        price: &str,
        quantity: i64,
        tab_options: Value,
        invoice_options: Value,
    ) -> impl Future<Output = laravel::Result<Invoice>> + Send {
        async move {
            self.tab_price(price, quantity, tab_options).await?;
            self.invoice(invoice_options).await
        }
    }

    /// Invoice the customer's pending invoice items now, paying or sending the invoice.
    fn invoice(&self, options: Value) -> impl Future<Output = laravel::Result<Invoice>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            invoice::invoice_customer(stripe_id, options).await
        }
    }

    /// Create a draft invoice.
    fn create_invoice(&self, options: Value) -> impl Future<Output = laravel::Result<Invoice>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            invoice::create_invoice(stripe_id, options).await
        }
    }

    /// Preview the customer's upcoming invoice.
    fn upcoming_invoice(&self, options: Value) -> impl Future<Output = laravel::Result<Option<Invoice>>> + Send {
        async move {
            let Some(stripe_id) = self.stripe_id() else {
                return Ok(None);
            };
            invoice::upcoming_invoice(stripe_id, Some(Subscription::where_owned_by(self)), options).await
        }
    }

    /// Find one of the customer's invoices.
    fn find_invoice(&self, id: &str) -> impl Future<Output = laravel::Result<Option<Invoice>>> + Send {
        async move { invoice::find_invoice(self.stripe_id().unwrap_or_default(), id).await }
    }

    /// Find one of the customer's invoices, or fail with `404`, or `403` when it belongs to
    /// another customer.
    fn find_invoice_or_fail(&self, id: &str) -> impl Future<Output = laravel::Result<Invoice>> + Send {
        async move {
            match self.find_invoice(id).await {
                Ok(Some(invoice)) => Ok(invoice),
                Ok(None) => Err(laravel::abort(404)),
                Err(error) if error.downcast_ref::<InvalidInvoice>().is_some() => Err(laravel::abort(403)),
                Err(error) => Err(error),
            }
        }
    }

    /// The customer's invoices, only paid ones unless `include_pending`.
    fn invoices(
        &self,
        include_pending: bool,
        parameters: Value,
    ) -> impl Future<Output = laravel::Result<Vec<Invoice>>> + Send {
        async move {
            let Some(stripe_id) = self.stripe_id() else {
                return Ok(Vec::new());
            };
            invoice::list_invoices(stripe_id, include_pending, parameters).await
        }
    }

    /// A download response of one of the customer's invoices as a PDF, named `filename.pdf` when
    /// given, like PHP's `downloadInvoice`.
    fn download_invoice(
        &self,
        id: &str,
        data: Value,
        filename: Option<&str>,
    ) -> impl Future<Output = laravel::Result<laravel::http::Response>> + Send {
        async move {
            let invoice = self.find_invoice_or_fail(id).await?;
            match filename {
                Some(filename) => invoice.download_as(filename, data).await,
                None => invoice.download(data).await,
            }
        }
    }

    /// A page of the customer's invoices, including pending ones, for cursor pagination, like
    /// PHP's `cursorPaginateInvoices`. Pass the cursor the request carries in its `cursor_name`
    /// query parameter.
    fn cursor_paginate_invoices(
        &self,
        per_page: u64,
        parameters: Value,
        cursor_name: &str,
        cursor: Option<&str>,
    ) -> impl Future<Output = laravel::Result<InvoiceCursorPaginator>> + Send {
        async move { crate::pagination::cursor_paginate_invoices(self, per_page, parameters, cursor_name, cursor).await }
    }

    /// The customer's invoices, including pending ones.
    fn invoices_including_pending(
        &self,
        parameters: Value,
    ) -> impl Future<Output = laravel::Result<Vec<Invoice>>> + Send {
        self.invoices(true, parameters)
    }

    /// The invoice payments of a PaymentIntent.
    fn invoice_payments_for_payment_intent(
        &self,
        payment_intent: &str,
    ) -> impl Future<Output = laravel::Result<Vec<InvoicePayment>>> + Send {
        async move {
            invoice::invoice_payments(json!({
                "payment": { "type": "payment_intent", "payment_intent": payment_intent },
            }))
            .await
        }
    }

    /// The payments of an invoice.
    fn invoice_payments_for_invoice(
        &self,
        invoice: &str,
    ) -> impl Future<Output = laravel::Result<Vec<InvoicePayment>>> + Send {
        async move { invoice::invoice_payments(json!({ "invoice": invoice })).await }
    }

    // Usage-based billing...

    /// The account's billing meters.
    fn meters(&self, options: Value) -> impl Future<Output = laravel::Result<Vec<Value>>> + Send {
        async move { Ok(list(&Self::stripe().get("/v1/billing/meters", options).await?)) }
    }

    /// Report a billing meter event for the customer.
    fn report_meter_event(
        &self,
        meter: &str,
        quantity: i64,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Value>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            let body = merge(
                json!({
                    "event_name": meter,
                    "payload": { "stripe_customer_id": stripe_id, "value": quantity.to_string() },
                    "identifier": laravel::str::uuid().to_string(),
                }),
                options,
            );
            Self::stripe()
                .post_v2("/v2/billing/meter_events", body, &RequestOptions::default())
                .await
        }
    }

    /// The customer's event summaries of a billing meter between two Unix times, until now if
    /// `end_time` is `None`.
    fn meter_event_summaries(
        &self,
        meter_id: &str,
        start_time: i64,
        end_time: Option<i64>,
        options: Value,
    ) -> impl Future<Output = laravel::Result<Vec<Value>>> + Send {
        async move {
            let stripe_id = self.assert_customer_exists()?;
            let end_time = end_time.unwrap_or_else(|| now().as_second());
            let summaries = Self::stripe()
                .get(
                    &format!("/v1/billing/meters/{}/event_summaries", segment(meter_id)),
                    merge(
                        json!({ "customer": stripe_id, "start_time": start_time, "end_time": end_time }),
                        options,
                    ),
                )
                .await?;
            Ok(list(&summaries))
        }
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

async fn resolve_payment_method(id: &str) -> laravel::Result<Value> {
    Cashier::stripe()
        .get(&format!("/v1/payment_methods/{}", segment(id)), json!({}))
        .await
}

async fn attach_payment_method<B: Billable>(owner: &B, method: Value) -> laravel::Result<PaymentMethod> {
    let stripe_id = owner.assert_customer_exists()?;

    let method = if id_of(&method["customer"]) == Some(stripe_id) {
        method
    } else {
        let id = text(&method, "id").unwrap_or_default().to_owned();
        Cashier::stripe()
            .post(
                &format!("/v1/payment_methods/{}/attach", segment(&id)),
                json!({ "customer": stripe_id }),
            )
            .await?
    };

    PaymentMethod::new(stripe_id, method)
}

/// Implement [`BillableColumns`] and [`Billable`] for a model.
///
/// The model needs an `id` key (an integer, `String`, `Uuid`, or `Ulid`), `name`, `email` (each
/// a `String` or an `Option<String>`), `stripe_id: Option<String>`, `pm_type: Option<String>`,
/// `pm_last_four: Option<String>`, and `trial_ends_at: Option<Timestamp>` fields. To customize
/// what Cashier sends to Stripe, or the `subscriptions` column that holds the model's key, pass
/// the methods and constants of [`Billable`] to override in braces:
///
/// ```ignore
/// laravel_cashier::billable!(User);
///
/// laravel_cashier::billable!(User {
///     fn stripe_preferred_locales(&self) -> Vec<String> {
///         vec!["en".into()]
///     }
/// });
///
/// laravel_cashier::billable!(Tenant {
///     const FOREIGN_KEY: &'static str = "tenant_id";
/// });
/// ```
#[macro_export]
macro_rules! billable {
    ($model:ident { $($overrides:tt)* }) => {
        impl $crate::BillableColumns for $model {
            fn billable_key(&self) -> $crate::BillableKey<Self> {
                ::core::clone::Clone::clone(&self.id)
            }

            fn billable_name(&self) -> ::std::option::Option<::std::string::String> {
                $crate::BillableText::billable_text(&self.name)
            }

            fn billable_email(&self) -> ::std::option::Option<::std::string::String> {
                $crate::BillableText::billable_text(&self.email)
            }

            fn billing_columns(&self) -> $crate::BillingColumns<'_> {
                $crate::BillingColumns {
                    stripe_id: self.stripe_id.as_deref(),
                    pm_type: self.pm_type.as_deref(),
                    pm_last_four: self.pm_last_four.as_deref(),
                    trial_ends_at: self.trial_ends_at,
                }
            }

            fn billing_columns_mut(&mut self) -> $crate::BillingColumnsMut<'_> {
                $crate::BillingColumnsMut {
                    stripe_id: &mut self.stripe_id,
                    pm_type: &mut self.pm_type,
                    pm_last_four: &mut self.pm_last_four,
                    trial_ends_at: &mut self.trial_ends_at,
                }
            }
        }

        impl $crate::Billable for $model {
            $($overrides)*
        }
    };
    ($model:ident) => {
        $crate::billable!($model {});
    };
}
