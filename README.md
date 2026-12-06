# Laravel Cashier (Stripe) for Laravel Rust

`laravel-cashier` is a port of [Laravel Cashier (Stripe)](https://github.com/laravel/cashier-stripe) to [Laravel Rust](https://crates.io/crates/laravel-rust). It gives your application Stripe subscriptions, payment methods, Stripe Checkout, single charges, invoices, the customer billing portal, and webhook handling, with the same concepts, tables, and webhook behavior as the PHP package.

> **Note**
> This is a community port maintained by [Rivervo](https://github.com/rivervo). It isn't an official Laravel package. It follows PHP Cashier 16.11 and pins the Stripe API version `2026-08-26.dahlia`. It was tested against [stripe-mock](https://github.com/stripe/stripe-mock), Stripe's official mock API server, and with a faked Stripe API.

- [Installation](#installation)
- [Configuration](#configuration)
- [Customers](#customers)
- [Payment methods](#payment-methods)
- [Subscriptions](#subscriptions)
- [Subscription trials](#subscription-trials)
- [Handling Stripe webhooks](#handling-stripe-webhooks)
- [Single charges](#single-charges)
- [Checkout](#checkout)
- [Invoices](#invoices)
- [Usage-based billing](#usage-based-billing)
- [Handling failed payments](#handling-failed-payments)
- [Syncing customer details](#syncing-customer-details)
- [Testing](#testing)
- [Differences from PHP Cashier](#differences-from-php-cashier)

## Installation

Add the crate to your application:

```shell
cargo add laravel-cashier
```

Register the service provider in `src/app.rs`, naming your billable model:

```rust
use crate::models::User;

Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_cashier::CashierServiceProvider::<User>::new());
    })
```

The provider registers Cashier's configuration, its migrations, the `POST /stripe/webhook` route, and the `cashier:webhook` command. Run the migrations to add the `stripe_id`, `pm_type`, `pm_last_four`, and `trial_ends_at` columns to your `users` table and to create the `subscriptions` and `subscription_items` tables:

```shell
laravel migrate
```

Then add the columns to your model and make it billable with the `billable!` macro:

```rust
// src/models/user.rs
use laravel::model::model;
use laravel::time::Timestamp;

#[model]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub stripe_id: Option<String>,
    pub pm_type: Option<String>,
    pub pm_last_four: Option<String>,
    pub trial_ends_at: Option<Timestamp>,
    // ...
}

laravel_cashier::billable!(User);
```

`billable!` implements the `Billable` trait, Cashier's counterpart of PHP's `Billable` trait. Its methods are async and return `laravel::Result`, so bring the trait into scope with `use laravel_cashier::Billable;`.

### Using another billable model

Any model with the billable columns may be billable, as with PHP's `Cashier::useCustomerModel`, and its key may be an integer, a `String`, a `Uuid`, or a `Ulid`. Register the provider with the model, and name the `subscriptions` column that holds its key with `FOREIGN_KEY`, which is `user_id` by default:

```rust
providers.add(laravel_cashier::CashierServiceProvider::<Tenant>::new());
```

```rust
#[model]
pub struct Tenant {
    pub id: String,
    pub name: String,
    pub email: Option<String>,
    pub stripe_id: Option<String>,
    pub pm_type: Option<String>,
    pub pm_last_four: Option<String>,
    pub trial_ends_at: Option<Timestamp>,
    // ...
}

laravel_cashier::billable!(Tenant {
    const FOREIGN_KEY: &'static str = "tenant_id";
});
```

Cashier's migrations add the billable columns to `users` and give `subscriptions` an integer `user_id` column, so skip them with `ignore_migrations()` and create the tables in your own migrations, as you would edit PHP Cashier's published migrations. Copy the rest from Cashier's [`database/migrations`](database/migrations):

```rust
Application::configure()
    .with_config(|config, _| {
        config.section_mut::<CashierConfig>().ignore_migrations();
    })
```

```rust
tx.schema()
    .create("subscriptions", |table| {
        table.id();
        table.foreign_ulid("tenant_id").constrained().cascade_on_delete();
        table.string("type");
        // ...
        table.index(["tenant_id", "stripe_status"]);
    })
    .await
```

A `Ulid` key is written in uppercase, so keys stored in lowercase, as PHP's `HasUlids` stores them, need a `String` key.

## Configuration

Cashier reads the same environment variables as PHP Cashier:

```ini
STRIPE_KEY=pk_test_...
STRIPE_SECRET=sk_test_...
STRIPE_WEBHOOK_SECRET=whsec_...
STRIPE_WEBHOOK_TOLERANCE=300
CASHIER_PATH=stripe
CASHIER_CURRENCY=usd
CASHIER_CURRENCY_LOCALE=en
```

`STRIPE_API_BASE` changes the API's base URL, which PHP Cashier sets with `Cashier::$apiBaseUrl`, such as `http://localhost:12111` for stripe-mock.

Settings without a variable live on the `CashierConfig` section, which you may change in `src/app.rs`:

```rust
use laravel_cashier::CashierConfig;

Application::configure()
    .with_config(|config, _| {
        config
            .section_mut::<CashierConfig>()
            .keep_past_due_subscriptions_active()
            .calculate_taxes();
    })
```

`ignore_routes()` skips the webhook route, `ignore_migrations()` skips Cashier's migrations (see [Using another billable model](#using-another-billable-model)), `keep_incomplete_subscriptions_active()` treats incomplete subscriptions as active, and `webhook_events` lists the events `cashier:webhook` subscribes to.

`CASHIER_PAYMENT_NOTIFICATION` turns on the payment confirmation email (see [Handling failed payments](#handling-failed-payments)), `CASHIER_LOGGER` names the channel Stripe API errors are logged under (as `error` events on the `laravel_cashier::stripe` target), and `CASHIER_PAPER` (`letter`, `legal`, or `A4`) sets the invoice PDF's paper size.

Money amounts, such as `invoice.total()`, are formatted in `CASHIER_CURRENCY_LOCALE` with Unicode CLDR data through [ICU4X](https://github.com/unicode-org/icu4x), as PHP's `intl` extension does: `$1,234.56` in `en`, `1.234,56 €` in `de`, `1 234,56 ₽` in `ru`. This is the default `intl` feature; without it, every locale formats like `en`. To format amounts yourself:

```rust
laravel_cashier::Cashier::format_currency_using(|amount, currency, locale| {
    // ...
});
```

## Customers

```rust
use laravel_cashier::Billable;
use serde_json::json;

let customer = user.create_as_stripe_customer(json!({})).await?;
let customer = user.create_or_get_stripe_customer(json!({})).await?;
let customer = user.as_stripe_customer(&[]).await?;

user.update_stripe_customer(json!({ "description": "VIP" })).await?;
user.sync_stripe_customer_details().await?;

let stripe_id = user.stripe_id();
```

Cashier sends the model's `name` and `email` when it creates a customer. To send more, pass the `Billable` methods to override to `billable!`:

```rust
laravel_cashier::billable!(User {
    fn stripe_phone(&self) -> Option<String> {
        self.phone.clone()
    }

    fn stripe_preferred_locales(&self) -> Vec<String> {
        vec!["en".into()]
    }
});
```

Balances, tax IDs, and the billing portal work as in PHP:

```rust
let balance = user.balance().await?;
user.credit_balance(500, Some("Premium customer top-up."), json!({})).await?;

let tax_id = user.create_tax_id("eu_vat", "BE0123456789").await?;
let tax_ids = user.tax_ids(json!({})).await?;

let url = user.billing_portal_url(Some("https://example.com/billing"), json!({})).await?;
let redirect = user.redirect_to_billing_portal(None, json!({})).await?;
```

## Payment methods

```rust
let intent = user.create_setup_intent(json!({})).await?;

let methods = user.payment_methods(Some("card"), json!({})).await?;
let method = user.add_payment_method("pm_...").await?;
let method = user.update_default_payment_method("pm_...").await?;
let default = user.default_payment_method().await?;

user.update_default_payment_method_from_stripe().await?;
user.delete_payment_method("pm_...").await?;
user.delete_payment_methods(None).await?;

if user.has_default_payment_method() {
    // ...
}
```

## Subscriptions

```rust
let subscription = user
    .new_subscription("default", "price_monthly")
    .create("pm_...")
    .await?;

let subscription = user
    .new_subscription("default", ["price_monthly", "price_chat"])
    .quantity_for(Some(5), "price_chat")
    .with_coupon("code")
    .with_metadata(json!({ "note": "..." }))
    .add()
    .await?;
```

Check a subscription's status like in PHP:

```rust
if user.subscribed("default").await? { /* ... */ }
if user.subscribed_to_price(&["price_monthly"], "default").await? { /* ... */ }
if user.on_trial().await? { /* ... */ }

let subscription = user.subscription("default").await?.unwrap();
subscription.active();
subscription.on_trial();
subscription.on_grace_period();
subscription.canceled();
subscription.ended();
subscription.past_due();
subscription.incomplete();
subscription.has_incomplete_payment();
```

The `where_*` conditions are the counterpart of PHP's query scopes:

```rust
use laravel_cashier::Subscription;

let active = Subscription::query().filter(Subscription::where_active()).get().await?;
let canceled = Subscription::query().filter(Subscription::where_canceled()).get().await?;
```

Change subscriptions with the same methods. Proration and payment behaviors come before the change:

```rust
subscription.swap("price_yearly").await?;
subscription.no_prorate().swap(["price_yearly", "price_chat"]).await?;
subscription.always_invoice().swap("price_yearly").await?;

subscription.increment_quantity(1).await?;
subscription.update_quantity(10).await?;
subscription.changes().update_quantity_for("price_chat", 10).await?;

subscription.add_price("price_chat").await?;
subscription.remove_price("price_chat").await?;

subscription.cancel().await?;
subscription.cancel_at(time).await?;
subscription.cancel_now().await?;
subscription.resume().await?;
```

Metered prices use Stripe's billing meters:

```rust
let subscription = user.new_subscription("default", "price_base").metered_price("price_metered").add().await?;
subscription.report_usage_for("price_metered", 15, None).await?;
```

## Subscription trials

```rust
user.new_subscription("default", "price_monthly")
    .trial_days(10)
    .create("pm_...")
    .await?;

subscription.end_trial().await?;
subscription.extend_trial(time).await?;
```

A generic trial without a subscription is the `trial_ends_at` column of your model: `user.on_generic_trial()`.

## Handling Stripe webhooks

Point a Stripe webhook at `https://your-app.com/stripe/webhook`, or create it with:

```shell
laravel cashier:webhook
laravel cashier:webhook --url "https://example.com/stripe/webhook" --disabled
```

When `STRIPE_WEBHOOK_SECRET` is set, Cashier verifies the `Stripe-Signature` header of every webhook, with `STRIPE_WEBHOOK_TOLERANCE` seconds of tolerance, and rejects invalid requests with `403`. Cashier keeps subscriptions and customers in sync on `customer.subscription.created`, `customer.subscription.updated`, `customer.subscription.deleted`, `customer.updated`, `customer.deleted`, `payment_method.automatically_updated`, and `invoice.payment_succeeded`.

While a webhook is handled, Cashier retries failed Stripe requests up to three times, as PHP Cashier's webhook controller does.

To handle more events, or replace Cashier's handling of one, register a handler on the provider, the counterpart of adding a `handleInvoicePaid` method to a `WebhookController` subclass. Cashier dispatches `WebhookHandled` after it and responds with `Webhook Handled`. `new_subscription_type_using` is the counterpart of overriding `newSubscriptionType`:

```rust
providers.add(
    CashierServiceProvider::<User>::new()
        .handle_webhook("invoice.paid", |payload| async move {
            // ...
            Ok(())
        })
        .new_subscription_type_using(|payload| "default".into()),
);
```

Every webhook dispatches `WebhookReceived`, and the ones Cashier handles also dispatch `WebhookHandled`. You may also listen for them:

```rust
use laravel::event::{Event, listener};
use laravel_cashier::WebhookReceived;

#[listener]
pub async fn handle_stripe_webhook(event: Event<WebhookReceived>) -> laravel::Result<()> {
    if event.payload["type"] == "invoice.payment_succeeded" {
        // ...
    }

    Ok(())
}
```

## Single charges

```rust
let payment = user.charge(100, "pm_...", json!({})).await?;
let payment = user.pay(100, json!({})).await?;
let payment = user.pay_with(100, &["card", "bancontact"], json!({})).await?;

user.refund(payment.id(), json!({})).await?;
```

## Checkout

Return a `Checkout` from a handler to redirect the customer to Stripe Checkout:

```rust
use laravel_cashier::{Billable, Checkout};

pub async fn checkout(Authenticated(mut user): Authenticated<User>) -> laravel::Result<Checkout> {
    user.checkout(vec![("price_tshirt", 15)], json!({
        "success_url": "https://example.com/success",
        "cancel_url": "https://example.com/cancel",
    }), json!({})).await
}

user.checkout_charge(1200, "T-Shirt", 5, json!({}), json!({}), json!({})).await?;

user.new_subscription("default", "price_monthly")
    .trial_days(3)
    .allow_promotion_codes()
    .checkout(json!({}), json!({}))
    .await?;

Checkout::guest()
    .with_promotion_code("promo-code")
    .create("price_tshirt", json!({}), json!({}))
    .await?;
```

## Invoices

```rust
let invoices = user.invoices(false, json!({})).await?;
let invoices = user.invoices_including_pending(json!({})).await?;
let invoice = user.find_invoice("in_...").await?;
let upcoming = user.upcoming_invoice(json!({})).await?;
let preview = subscription.preview_invoice("price_yearly", json!({})).await?;

user.invoice_for("One Time Fee", 500, json!({}), json!({})).await?;
user.tab("Setup fee", Some(1000), json!({})).await?;
user.invoice(json!({})).await?;

let total = invoice.total();
let taxes = invoice.taxes().await?;

let page = user.cursor_paginate_invoices(15, json!({}), "cursor", cursor.as_deref()).await?;
```

### Invoice PDFs

Enable the `pdf` feature to render invoices as PDFs, like PHP Cashier's Dompdf renderer:

```shell
cargo add laravel-cashier --features pdf
```

```rust
pub async fn download(Authenticated(user): Authenticated<User>, Params(id): Params<String>) -> laravel::Result<Response> {
    user.download_invoice(&id, json!({
        "vendor": "Your Company",
        "product": "Your Product",
        "street": "Main Str. 1",
        "location": "2000 Antwerp, Belgium",
        "phone": "+32 499 00 00 00",
        "email": "info@example.com",
        "url": "https://example.com",
        "vendor_vat": "BE123456789",
    }), None).await
}

let html = invoice.view(json!({ "vendor": "Your Company" })).await?;
let pdf = invoice.pdf(json!({})).await?;
```

The receipt is the `cashier::invoice` view: override it at `resources/views/vendor/cashier/invoice.html`. PDFs are rendered with [printpdf](https://crates.io/crates/printpdf), a pure-Rust HTML and CSS engine, with its built-in fonts unless you embed others with `PrintPdfInvoiceRenderer::new().with_font(..)`. To render PDFs another way, register your own `InvoiceRenderer`:

```rust
app.instance_as::<dyn laravel_cashier::InvoiceRenderer>(Arc::new(MyRenderer));
```

## Usage-based billing

```rust
user.report_meter_event("emails-sent", 15, json!({})).await?;
let summaries = user.meter_event_summaries("mtr_...", start, None, json!({})).await?;
let meters = user.meters(json!({})).await?;
```

## Handling failed payments

When a payment needs the customer to act, such as for 3D Secure, Cashier returns an `IncompletePayment` error:

```rust
use laravel_cashier::IncompletePayment;

match user.new_subscription("default", "price_monthly").create("pm_...").await {
    Ok(subscription) => { /* ... */ }
    Err(error) => {
        if let Some(incomplete) = error.downcast_ref::<IncompletePayment>() {
            let url = format!("/stripe/payment/{}?redirect=/billing", incomplete.payment.id());
            return Ok(Redirect::to(url));
        }
    }
}
```

Cashier's payment page, `/stripe/payment/{id}`, lets the customer confirm the payment with Stripe.js and returns to `redirect`. It renders the `cashier::payment` view, so your application needs Laravel's views (the `minijinja` feature of `laravel-rust`, on by default), and `STRIPE_KEY` set.

To email customers whose off-session payments need confirmation, set `CASHIER_PAYMENT_NOTIFICATION=true`, implement `ReceivesMail` for your model, and register the provider with `with_payment_notifications()`. Cashier then queues the `ConfirmPayment` notification on the `invoice.payment_action_required` webhook. Pass your own function to `with_payment_notifications_using` to send something else.

## Syncing customer details

To send name and email changes to Stripe whenever the model is updated, like PHP's `SyncCustomerDetails`:

```rust
providers.add(CashierServiceProvider::<User>::new().sync_customer_details());
```

## Testing

```shell
cargo test
```

The suite runs against SQLite and a faked Stripe API. The tests against stripe-mock are ignored by default; start stripe-mock and run them explicitly:

```shell
docker run -d --name stripe-mock -p 12111-12112:12111-12112 stripe/stripe-mock:latest
cargo test --test stripe_mock -- --ignored
```

## Differences from PHP Cashier

The public API mirrors PHP Cashier's with Rust naming. Where PHP passes option arrays, Cashier takes `serde_json::Value` objects; where PHP returns Stripe SDK objects, Cashier returns `serde_json::Value`s or thin wrappers (`Payment`, `PaymentMethod`, `Invoice`, `Checkout`, `Discount`, `Coupon`, `PromotionCode`) that serialize as the Stripe object.

Per-call options that PHP keeps on the subscription, such as `noProrate()`, start a `SubscriptionChanges`: `subscription.no_prorate().swap(..)`. The billable model of a subscription is loaded with `subscription.owner::<User>()`, and the subscriptions of a billable model with `user.subscriptions()`: the `subscriptions` column that holds the owner's key isn't a field of `Subscription`, because its name and type depend on the billable model.

The `subscriptions` column of a billable model is `user_id` unless `FOREIGN_KEY` names another, rather than PHP's `getForeignKey()`, which is `tenant_id` for a `Tenant`, because Cashier's migrations create `user_id` whatever the model is called.

What doesn't carry over from PHP:

- Custom subscription and subscription item models (`useSubscriptionModel`, `useSubscriptionItemModel`): `Subscription` and `SubscriptionItem` are concrete models that every API returns. Add your own methods with an extension trait.
- `CASHIER_LOGGER` can't route messages to one log channel: Laravel Rust writes every event to every configured channel, so the channel's name is a field of the event.
- `CASHIER_REMOTE_ENABLED` is read, but printpdf doesn't load remote resources.
- `cursor_paginate_invoices` takes the cursor as an argument instead of reading it from the current request.
- `SyncCustomerDetails` and `ConfirmPayment` aren't queued jobs: the listener runs when the model is updated, and the notification is queued with `notification::queue`.

## License

Laravel Cashier for Laravel Rust is open-sourced software licensed under the [MIT license](LICENSE.md).
