//! Billing flows against stripe-mock, Stripe's official mock API server.
//!
//! Start it, then run these tests explicitly:
//!
//! ```shell
//! docker run -d --name stripe-mock -p 12111-12112:12111-12112 stripe/stripe-mock:latest
//! cargo test --test stripe_mock -- --ignored
//! ```
//!
//! Set `STRIPE_MOCK_URL` when stripe-mock listens elsewhere. stripe-mock is stateless: it
//! validates each request against Stripe's OpenAPI spec and answers with fixtures, reflecting
//! some of the request's parameters. The assertions only rely on what it reflects.

mod common;

use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use laravel::testing::prelude::*;
use laravel::time::{SignedDuration, Timestamp};
use laravel_cashier::{Billable, Checkout, IncompletePayment, InvalidInvoice, StripeError, SubscriptionTarget};
use serde_json::json;

/// The customer stripe-mock's fixtures belong to.
const FIXTURE_CUSTOMER: &str = "cus_QXg1o8vcGmoR32";

fn mock_url() -> String {
    std::env::var("STRIPE_MOCK_URL").unwrap_or_else(|_| "http://localhost:12111".into())
}

fn reachable() -> bool {
    let url = mock_url();
    let host = url.trim_start_matches("http://").trim_start_matches("https://");
    let host = host.split('/').next().unwrap_or_default();
    host.to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
        .is_some_and(|address| TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok())
}

fn mock() -> Option<Application> {
    if !reachable() {
        eprintln!("stripe-mock isn't reachable at {}; skipping", mock_url());
        return None;
    }
    Some(
        common::configure()
            .with_env("STRIPE_API_BASE", mock_url())
            .with_env("STRIPE_SECRET", "sk_test_123")
            .create(),
    )
}

#[laravel::test]
#[ignore = "needs stripe-mock on localhost:12111; run with `-- --ignored`"]
async fn customers_payment_methods_and_tax_ids() -> laravel::Result<()> {
    let Some(app) = mock() else { return Ok(()) };
    app.scope(async || {
        let mut user = common::user(None).await?;

        let customer = user
            .create_as_stripe_customer(json!({ "metadata": { "plan": "pro" } }))
            .await?;
        assert_eq!(customer["email"], user.email.as_str(), "stripe-mock reflects the email");
        assert_eq!(customer["name"], "Taylor Otwell");
        let stripe_id = user.stripe_id().expect("the customer ID is stored").to_owned();
        assert!(stripe_id.starts_with("cus_"));

        let fetched = user.as_stripe_customer(&[]).await?;
        assert_eq!(fetched["id"], stripe_id.as_str());
        user.update_stripe_customer(json!({ "description": "VIP" })).await?;
        user.sync_stripe_customer_details().await?;
        assert!(user.is_not_tax_exempt().await?);

        let intent = user.create_setup_intent(json!({ "usage": "off_session" })).await?;
        assert_eq!(intent["customer"], stripe_id.as_str());

        let method = user.add_payment_method("pm_card_visa").await?;
        assert_eq!(method.owner_stripe_id(), stripe_id);

        let method = user.update_default_payment_method("pm_card_visa").await?;
        assert_eq!(method.kind(), "card");
        user.refresh().await?;
        assert_eq!(user.pm_type.as_deref(), Some("visa"));
        assert_eq!(user.pm_last_four.as_deref(), Some("4242"));

        let tax_id = user.create_tax_id("eu_vat", "BE0123456789").await?;
        assert_eq!(tax_id["value"], "BE0123456789");
        assert!(!user.tax_ids(json!({})).await?.is_empty());
        assert!(user.find_tax_id("txi_123").await?.is_some());
        user.delete_tax_id("txi_123").await?;

        let transaction = user.credit_balance(500, Some("Goodwill"), json!({})).await?;
        assert_eq!(transaction["amount"], -500);

        let code = user.find_active_promotion_code("SUMMER", json!({})).await?;
        assert!(code.is_some());

        let url = user
            .billing_portal_url(Some("https://example.test/billing"), json!({}))
            .await?;
        assert!(url.starts_with("https://"));

        Ok::<_, laravel::Error>(())
    })
    .await
}

#[laravel::test]
#[ignore = "needs stripe-mock on localhost:12111; run with `-- --ignored`"]
async fn subscriptions_are_created_changed_and_canceled() -> laravel::Result<()> {
    let Some(app) = mock() else { return Ok(()) };
    app.scope(async || {
        let mut user = common::user(None).await?;

        let mut subscription = user
            .new_subscription("default", "price_monthly")
            .trial_days(7)
            .with_coupon("FIRST")
            .with_metadata(json!({ "source": "stripe-mock" }))
            .create("pm_card_visa")
            .await?;
        assert_eq!(subscription.stripe_status, "active");
        assert!(subscription.on_trial());
        assert!(subscription.has_single_price());
        assert_eq!(subscription.items.len(), 1);
        assert!(user.subscribed("default").await?);

        subscription.apply_coupon("TEN").await?;
        user.apply_coupon("TEN", SubscriptionTarget::All).await?;
        let _ = subscription.discounts().await?;
        subscription.sync_stripe_status().await?;
        assert!(subscription.current_period_end().await?.is_some());

        // stripe-mock answers every subscription with the same fixture item, so a second
        // subscription would collide with the first one's `subscription_items.stripe_id`.
        let builder = user
            .new_subscription("addons", ["price_a", "price_b"])
            .quantity_for(Some(2), "price_a");
        assert_eq!(builder.items().len(), 2);

        subscription.no_prorate().swap("price_yearly").await?;
        assert!(subscription.ends_at.is_none());

        // PHP Cashier sends a top-level `quantity` for a single-price subscription, which the
        // API spec stripe-mock serves no longer lists, so stripe-mock rejects it...
        let error = subscription.update_quantity(3).await.unwrap_err();
        assert_eq!(error.downcast_ref::<StripeError>().map(|error| error.status), Some(400));

        // ...while updating the item's quantity is accepted.
        let price = subscription.items[0].stripe_price.clone();
        subscription.changes().update_quantity_for(&price, 3).await?;

        let future = laravel::now().timestamp() + SignedDuration::from_hours(24 * 30);
        subscription.cancel_at(future).await?;
        assert!(subscription.canceled());

        subscription.end_trial().await?;
        assert!(subscription.trial_ends_at.is_none());

        subscription.cancel().await?;
        assert!(subscription.canceled());

        subscription.cancel_now().await?;
        assert_eq!(subscription.stripe_status, "canceled");
        assert!(subscription.ended());
        assert!(!user.subscribed("default").await?);

        Ok::<_, laravel::Error>(())
    })
    .await
}

#[laravel::test]
#[ignore = "needs stripe-mock on localhost:12111; run with `-- --ignored`"]
async fn checkout_charges_and_refunds() -> laravel::Result<()> {
    let Some(app) = mock() else { return Ok(()) };
    app.scope(async || {
        let mut user = common::user(None).await?;

        let checkout = user.checkout(vec![("price_tshirt", 2)], json!({}), json!({})).await?;
        assert!(
            checkout
                .url()
                .is_some_and(|url| url.starts_with("https://checkout.stripe.com/"))
        );
        assert!(user.has_stripe_id(), "checkout creates the customer");

        let checkout = user
            .new_subscription("default", "price_monthly")
            .trial_days(3)
            .checkout(json!({ "ui_mode": "embedded" }), json!({}))
            .await?;
        assert_eq!(checkout["ui_mode"], "embedded_page");

        let guest = Checkout::guest()
            .with_promotion_code("promo_123")
            .create("price_guest", json!({}), json!({}))
            .await?;
        assert!(guest.id().starts_with("cs_"));

        user.checkout_charge(1500, "T-shirt", 1, json!({}), json!({}), json!({}))
            .await?;

        // stripe-mock answers every PaymentIntent with `requires_payment_method`, so a charge
        // reports the incomplete payment like a declined card would.
        let error = user.charge(1000, "pm_card_visa", json!({})).await.unwrap_err();
        let incomplete = error
            .downcast_ref::<IncompletePayment>()
            .expect("an incomplete payment");
        assert_eq!(incomplete.payment.raw_amount(), 1000);
        assert!(incomplete.payment.requires_payment_method());

        let payment = user.pay(2500, json!({})).await?;
        assert_eq!(payment.raw_amount(), 2500);
        assert!(payment.client_secret().is_some());

        let found = user.find_payment(payment.id()).await?;
        assert!(found.is_some());

        let page = app.get(format!("/stripe/payment/{}", payment.id())).await;
        page.assert_ok();
        page.assert_see("js.stripe.com");

        let refund = user.refund(payment.id(), json!({})).await?;
        assert!(refund["id"].as_str().is_some_and(|id| id.starts_with("re_")));

        Ok::<_, laravel::Error>(())
    })
    .await
}

#[laravel::test]
#[ignore = "needs stripe-mock on localhost:12111; run with `-- --ignored`"]
async fn invoices_and_usage_billing() -> laravel::Result<()> {
    let Some(app) = mock() else { return Ok(()) };
    app.scope(async || {
        let user = common::user(Some(FIXTURE_CUSTOMER)).await?;

        let invoices = user.invoices_including_pending(json!({})).await?;
        assert!(!invoices.is_empty());
        assert!(user.invoices(false, json!({})).await?.len() <= invoices.len());

        let invoice = user.find_invoice("in_123").await?.expect("the invoice exists");
        assert_eq!(invoice.owner_stripe_id(), FIXTURE_CUSTOMER);
        let _ = invoice.total();
        let _ = invoice.invoice_line_items(json!({})).await?;
        let _ = invoice.taxes().await?;
        let html = invoice.view(json!({ "vendor": "Rivervo" })).await?;
        assert!(html.contains("Rivervo"));
        #[cfg(feature = "pdf")]
        assert!(invoice.pdf(json!({})).await?.starts_with(b"%PDF"));
        let page = user.cursor_paginate_invoices(1, json!({}), "cursor", None).await?;
        assert_eq!(page.items().len(), 1);

        let upcoming = user
            .upcoming_invoice(json!({ "subscription": "sub_123" }))
            .await?
            .expect("a preview");
        assert_eq!(upcoming.owner_stripe_id(), FIXTURE_CUSTOMER);

        user.tab("One-off", Some(500), json!({})).await?;
        let invoice = user.invoice_for("Setup fee", 1500, json!({}), json!({})).await?;
        assert!(!invoice.id().is_empty());

        let other = common::user(Some("cus_other")).await?;
        let error = other.find_invoice("in_123").await.unwrap_err();
        assert!(
            error.downcast_ref::<InvalidInvoice>().is_some(),
            "invoices check their owner"
        );
        let error = other.find_invoice_or_fail("in_123").await.unwrap_err();
        assert_eq!(error.status(), 403);

        assert!(user.meters(json!({})).await.is_ok());
        let summaries = user
            .meter_event_summaries("mtr_123", 1, Some(Timestamp::now().as_second()), json!({}))
            .await?;
        let _ = summaries;

        // stripe-mock doesn't serve the v2 API, so meter events fail with its 404.
        let error = user.report_meter_event("api_requests", 3, json!({})).await.unwrap_err();
        let stripe = error.downcast_ref::<StripeError>().expect("a Stripe API error");
        assert_eq!(stripe.status, 404);

        Ok::<_, laravel::Error>(())
    })
    .await
}
