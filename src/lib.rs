//! # Laravel Cashier (Stripe) for Laravel Rust
//!
//! A port of [Laravel Cashier](https://github.com/laravel/cashier-stripe) to
//! [Laravel Rust](https://crates.io/crates/laravel-rust): subscriptions, payment methods,
//! Stripe Checkout, single charges, invoices, the billing portal, and webhook handling for
//! Stripe.
//!
//! Register the service provider with your billable model, add the billable columns to the
//! model, and implement [`Billable`] with the [`billable!`] macro:
//!
//! ```ignore
//! // src/app.rs
//! Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(laravel_cashier::CashierServiceProvider::<User>::new());
//!     })
//!
//! // src/models/user.rs
//! #[model]
//! pub struct User {
//!     pub id: i64,
//!     pub name: String,
//!     pub email: String,
//!     pub stripe_id: Option<String>,
//!     pub pm_type: Option<String>,
//!     pub pm_last_four: Option<String>,
//!     pub trial_ends_at: Option<Timestamp>,
//!     // ...
//! }
//!
//! laravel_cashier::billable!(User);
//! ```
//!
//! This is a community port by Rivervo. It isn't an official Laravel package.

#![warn(missing_docs)]

mod balance;
mod billable;
mod checkout;
mod config;
mod console;
mod errors;
mod invoice;
mod invoice_payment;
mod line_item;
mod money;
mod notification;
mod pagination;
mod payment;
mod payment_method;
mod payment_page;
mod promotion;
mod provider;
mod receipt;
pub mod stripe;
mod subscription;
mod subscription_builder;
mod subscription_item;
mod sync;
mod tax;
mod update;
pub mod webhook;

use serde_json::Value;

pub use crate::balance::CustomerBalanceTransaction;
pub use crate::billable::{
    Billable, BillableColumns, BillableKey, BillableText, BillingColumns, BillingColumnsMut, DefaultPaymentMethod,
    SubscriptionTarget,
};
pub use crate::checkout::{Checkout, CheckoutBuilder, LineItems};
pub use crate::config::{CashierConfig, DEFAULT_API_BASE};
pub use crate::console::WebhookCommand;
pub use crate::errors::{
    CustomerAlreadyCreated, IncompletePayment, InvalidArgument, InvalidCustomer, InvalidCustomerBalanceTransaction,
    InvalidInvoice, InvalidPaymentMethod, SignatureVerificationError, StripeError, SubscriptionUpdateFailure,
};
pub use crate::invoice::Invoice;
pub use crate::invoice_payment::InvoicePayment;
pub use crate::line_item::InvoiceLineItem;
pub use crate::money::{Formatter, format_english, format_locale};
pub use crate::notification::ConfirmPayment;
pub use crate::pagination::{InvoiceCursor, InvoiceCursorPaginator};
pub use crate::payment::Payment;
pub use crate::payment_method::PaymentMethod;
pub use crate::payment_page::{show_payment, verify_redirect_url};
pub use crate::promotion::{Coupon, Discount, PromotionCode};
pub use crate::provider::CashierServiceProvider;
#[cfg(feature = "pdf")]
pub use crate::receipt::PrintPdfInvoiceRenderer;
pub use crate::receipt::{InvoiceRenderOptions, InvoiceRenderer, RenderFuture};
pub use crate::stripe::{RequestOptions, Stripe, with_network_retries};
pub use crate::subscription::{Subscription, SubscriptionStatus};
pub use crate::subscription_builder::SubscriptionBuilder;
pub use crate::subscription_item::SubscriptionItem;
pub use crate::sync::sync_customer_details;
pub use crate::tax::Tax;
pub use crate::update::{Anchor, ItemChanges, Prices, SubscriptionChanges};
pub use crate::webhook::{WebhookHandled, WebhookHandler, WebhookReceived, handle_webhook};

/// The version of PHP Cashier this package follows.
pub const VERSION: &str = "16.11.0";

/// The Stripe API version every request sends, the version that PHP Cashier 16.11's newest
/// supported Stripe SDK (`stripe/stripe-php` 21.3) pins.
pub const STRIPE_VERSION: &str = "2026-08-26.dahlia";

/// Cashier's static helpers, the counterpart of PHP's `Laravel\Cashier\Cashier` class.
#[derive(Debug, Clone, Copy)]
pub struct Cashier;

impl Cashier {
    /// A Stripe client with the configured secret key, API base, and pinned API version.
    pub fn stripe() -> Stripe {
        Stripe::new()
    }

    /// Find the billable model whose Stripe customer ID is `stripe_id`.
    pub async fn find_billable<B: Billable>(stripe_id: Option<&str>) -> laravel::Result<Option<B>> {
        match stripe_id {
            Some(stripe_id) if !stripe_id.is_empty() => billable::find_by_stripe_id::<B>(stripe_id).await,
            _ => Ok(None),
        }
    }

    /// Format an amount in the currency's smallest unit, such as cents, with the configured
    /// currency and locale when they aren't given.
    pub fn format_amount(amount: i64, currency: Option<&str>, locale: Option<&str>) -> String {
        money::format_amount(amount, currency, locale)
    }

    /// Format money amounts with your own function, which receives the amount in the currency's
    /// smallest unit, the currency, and the locale.
    pub fn format_currency_using(formatter: impl Fn(i64, &str, &str) -> String + Send + Sync + 'static) {
        money::set_formatter(Some(std::sync::Arc::new(formatter)));
    }

    /// Go back to Cashier's built-in formatting.
    pub fn format_currency_with_defaults() {
        money::set_formatter(None);
    }
}

/// Read a string field from a Stripe object.
pub(crate) fn text<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// Read the ID of a field that may be an ID or an expanded object.
pub(crate) fn id_of(value: &Value) -> Option<&str> {
    match value {
        Value::String(id) => Some(id),
        Value::Object(_) => text(value, "id"),
        _ => None,
    }
}
