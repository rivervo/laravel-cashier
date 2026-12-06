//! Billing flows against a faked Stripe API: the tables, and the requests Cashier sends.

mod common;

use laravel::db;
use laravel::http::Method;
use laravel::http::client::{self, HttpFake, Request};
use laravel::testing::prelude::*;
use laravel::time::{SignedDuration, Timestamp};
use laravel_cashier::{
    Billable, Checkout, IncompletePayment, InvalidCustomer, Subscription, SubscriptionItem, SubscriptionTarget,
};
use serde_json::{Value, json};

fn data(request: &Request) -> Value {
    request.data()
}

fn path(request: &Request) -> String {
    let url = request.url();
    let path = url.split_once("api.stripe.com").map_or(url, |(_, path)| path);
    path.split('?').next().unwrap_or_default().to_owned()
}

fn subscription(status: &str, items: Value) -> Value {
    json!({
        "id": "sub_1",
        "object": "subscription",
        "customer": "cus_new",
        "status": status,
        "quantity": items[0]["quantity"],
        "billing_mode": { "type": "classic" },
        "cancel_at": 1_900_000_000,
        "items": { "object": "list", "data": items },
        "latest_invoice": null,
    })
}

fn item(id: &str, price: &str, quantity: i64) -> Value {
    json!({
        "id": id,
        "object": "subscription_item",
        "price": { "id": price, "product": format!("prod_{price}"), "recurring": { "usage_type": "licensed" } },
        "quantity": quantity,
        "current_period_start": 1_800_000_000,
        "current_period_end": 1_900_000_000,
    })
}

/// A fake Stripe API that answers the requests the tests make.
fn stripe() -> HttpFake {
    client::fake()
        .with("api.stripe.com/*", |request: &Request| {
            let path = path(request);
            let method = request.method().clone();
            match (method, path.as_str()) {
                (Method::POST, "/v1/customers") => json!({ "id": "cus_new", "object": "customer" }),
                (_, "/v1/customers/cus_new") => json!({
                    "id": "cus_new",
                    "object": "customer",
                    "balance": -500,
                    "currency": "usd",
                    "tax_exempt": "none",
                    "invoice_settings": { "default_payment_method": null },
                }),
                (Method::GET, "/v1/payment_methods/pm_card") => json!({
                    "id": "pm_card", "object": "payment_method", "type": "card", "customer": null,
                    "card": { "brand": "visa", "last4": "4242" },
                }),
                (Method::POST, "/v1/payment_methods/pm_card/attach") => json!({
                    "id": "pm_card", "object": "payment_method", "type": "card", "customer": "cus_new",
                    "card": { "brand": "visa", "last4": "4242" },
                }),
                (Method::POST, "/v1/subscriptions") => {
                    let quantity = data(request)["items[0][quantity]"]
                        .as_str()
                        .and_then(|quantity| quantity.parse::<i64>().ok())
                        .unwrap_or(1);
                    let mut items = vec![item("si_1", "price_monthly", quantity)];
                    if data(request).get("items[1][price]").is_some() {
                        items.push(item("si_2", "price_addon", 1));
                    }
                    subscription("active", Value::Array(items))
                }
                (Method::GET, "/v1/subscriptions/sub_1") => {
                    subscription("active", json!([item("si_1", "price_monthly", 3)]))
                }
                (Method::POST, "/v1/subscriptions/sub_1") => {
                    let price = data(request)["items[0][price]"]
                        .as_str()
                        .unwrap_or("price_monthly")
                        .to_owned();
                    let quantity = data(request)["quantity"]
                        .as_str()
                        .and_then(|quantity| quantity.parse::<i64>().ok())
                        .unwrap_or(3);
                    let id = if price == "price_monthly" { "si_1" } else { "si_9" };
                    subscription("active", json!([item(id, &price, quantity)]))
                }
                (Method::DELETE, "/v1/subscriptions/sub_1") => {
                    subscription("canceled", json!([item("si_1", "price_monthly", 3)]))
                }
                (Method::GET, "/v1/subscription_items/si_1") => item("si_1", "price_monthly", 3),
                (Method::POST, "/v1/checkout/sessions") => json!({
                    "id": "cs_1",
                    "object": "checkout.session",
                    "url": "https://checkout.stripe.com/c/pay/cs_1",
                }),
                (Method::POST, "/v1/payment_intents") => json!({
                    "id": "pi_1",
                    "object": "payment_intent",
                    "amount": data(request)["amount"].as_str().unwrap_or("0").parse::<i64>().unwrap_or(0),
                    "currency": "usd",
                    "status": if data(request)["payment_method"] == "pm_3ds" { "requires_action" } else { "succeeded" },
                    "client_secret": "pi_1_secret",
                }),
                (Method::POST, "/v1/refunds") => json!({ "id": "re_1", "object": "refund" }),
                (Method::POST, "/v1/billing_portal/sessions") => {
                    json!({ "id": "bps_1", "url": "https://billing.stripe.com/session/bps_1" })
                }
                (method, path) => json!({ "unexpected": format!("{method} {path}") }),
            }
        })
        .prevent_stray_requests()
}

fn sent(http: &HttpFake, method: Method, path_is: &str) -> Value {
    http.sent()
        .into_iter()
        .rev()
        .find(|request| *request.method() == method && path(request) == path_is)
        .map(|request| request.data())
        .unwrap_or_else(|| panic!("no {method} {path_is} request was sent"))
}

fn query(http: &HttpFake, method: Method, path_is: &str) -> String {
    http.sent()
        .into_iter()
        .rev()
        .find(|request| *request.method() == method && path(request) == path_is)
        .map(|request| {
            request
                .url()
                .split_once('?')
                .map(|(_, query)| query.to_owned())
                .unwrap_or_default()
        })
        .unwrap_or_else(|| panic!("no {method} {path_is} request was sent"))
}

#[laravel::test(app = common::create)]
async fn the_migrations_add_the_billable_columns_and_tables(app: Application) -> laravel::Result<()> {
    let user = common::user(None).await?;
    assert_eq!(user.stripe_id, None);
    assert_eq!(user.pm_type, None);

    for (table, columns) in [
        ("users", vec!["stripe_id", "pm_type", "pm_last_four", "trial_ends_at"]),
        (
            "subscriptions",
            vec![
                "id",
                "user_id",
                "type",
                "stripe_id",
                "stripe_status",
                "stripe_price",
                "quantity",
                "trial_ends_at",
                "ends_at",
                "created_at",
                "updated_at",
            ],
        ),
        (
            "subscription_items",
            vec![
                "id",
                "subscription_id",
                "stripe_id",
                "stripe_product",
                "stripe_price",
                "meter_id",
                "quantity",
                "meter_event_name",
                "created_at",
                "updated_at",
            ],
        ),
    ] {
        let sql = format!("select {} from {table}", columns.join(", "));
        db::default_connection()?
            .query(db::sqlx::AssertSqlSafe(sql))
            .statement()
            .await?;
    }

    app.assert_database_count("subscriptions", 0).await;
    Ok(())
}

#[laravel::test(app = common::create)]
async fn creating_a_customer_sends_the_models_details(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let mut user = common::user(None).await?;

    assert!(!user.has_stripe_id());
    let error = user.as_stripe_customer(&[]).await.unwrap_err();
    assert!(error.downcast_ref::<InvalidCustomer>().is_some());

    let customer = user
        .create_as_stripe_customer(json!({ "metadata": { "plan": "pro" } }))
        .await?;
    assert_eq!(customer["id"], "cus_new");
    assert_eq!(user.stripe_id(), Some("cus_new"));

    let request = sent(&http, Method::POST, "/v1/customers");
    assert_eq!(request["name"], "Taylor Otwell");
    assert_eq!(request["email"], user.email);
    assert_eq!(request["metadata[plan]"], "pro");

    user.refresh().await?;
    assert_eq!(user.stripe_id.as_deref(), Some("cus_new"), "the customer ID is stored");

    let again = user.create_as_stripe_customer(json!({})).await.unwrap_err();
    assert!(again.to_string().contains("already a Stripe customer"));

    assert_eq!(user.raw_balance().await?, -500);
    assert_eq!(user.balance().await?, "-$5.00");
    Ok(())
}

#[laravel::test(app = common::create)]
async fn new_subscriptions_send_trials_quantities_coupons_and_metadata(app: Application) -> laravel::Result<()> {
    app.freeze_second();
    let http = stripe();
    let mut user = common::user(None).await?;

    let subscription = user
        .new_subscription("default", "price_monthly")
        .quantity(3)?
        .trial_days(14)
        .with_coupon("FIRST")
        .with_promotion_code("promo_1")
        .with_metadata(json!({ "source": "test" }))
        .create("pm_card")
        .await?;

    let request = sent(&http, Method::POST, "/v1/subscriptions");
    let trial_end = (laravel::now().timestamp() + SignedDuration::from_hours(14 * 24)).as_second();
    assert_eq!(request["customer"], "cus_new");
    assert_eq!(request["items[0][price]"], "price_monthly");
    assert_eq!(request["items[0][quantity]"], "3");
    assert_eq!(request["trial_end"], trial_end.to_string());
    assert_eq!(request["discounts[0][coupon]"], "FIRST");
    assert_eq!(request["discounts[1][promotion_code]"], "promo_1");
    assert_eq!(request["metadata[source]"], "test");
    assert_eq!(request["payment_behavior"], "default_incomplete");
    assert_eq!(request["proration_behavior"], "create_prorations");
    assert_eq!(request["billing_mode[type]"], "classic");
    assert_eq!(request["expand[0]"], "latest_invoice.confirmation_secret");
    assert_eq!(request["off_session"], "true");

    let update = sent(&http, Method::POST, "/v1/customers/cus_new");
    assert_eq!(update["invoice_settings[default_payment_method]"], "pm_card");
    user.refresh().await?;
    assert_eq!(user.pm_type.as_deref(), Some("visa"));
    assert_eq!(user.pm_last_four.as_deref(), Some("4242"));
    assert!(user.has_default_payment_method());

    assert_eq!(subscription.r#type, "default");
    assert_eq!(subscription.stripe_id, "sub_1");
    assert_eq!(subscription.quantity, Some(3));
    assert_eq!(
        subscription.trial_ends_at.map(|trial| trial.as_second()),
        Some(trial_end)
    );
    assert!(subscription.on_trial());
    assert!(subscription.valid());
    assert!(user.subscribed("default").await?);
    assert!(user.on_trial().await?);
    assert!(user.subscribed_to_price(&["price_monthly"], "default").await?);
    assert!(user.subscribed_to_product(&["prod_price_monthly"], "default").await?);
    assert!(user.on_price("price_monthly").await?);
    assert!(!user.on_price("price_yearly").await?);
    Ok(())
}

#[laravel::test(app = common::create)]
async fn subscriptions_with_several_prices_store_each_item(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let mut user = common::user(Some("cus_new")).await?;

    let subscription = user
        .new_subscription("default", ["price_monthly", "price_addon"])
        .skip_trial()
        .add()
        .await?;

    let request = sent(&http, Method::POST, "/v1/subscriptions");
    assert_eq!(request["items[1][price]"], "price_addon");
    assert_eq!(request["trial_end"], "now");

    assert!(subscription.has_multiple_prices());
    assert_eq!(subscription.stripe_price, None);
    assert_eq!(subscription.items.len(), 2);
    assert!(subscription.has_price("price_addon"));
    assert_eq!(
        SubscriptionItem::query()
            .filter(SubscriptionItem::subscription_id.eq(subscription.id))
            .count()
            .await?,
        2
    );
    Ok(())
}

async fn subscribed_user() -> laravel::Result<(common::User, Subscription)> {
    let mut user = common::user(Some("cus_new")).await?;
    let subscription = user
        .new_subscription("default", "price_monthly")
        .quantity(3)?
        .add()
        .await?;
    Ok((user, subscription))
}

#[laravel::test(app = common::create)]
async fn swapping_updates_stripe_and_the_items(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let (_user, mut subscription) = subscribed_user().await?;

    subscription.no_prorate().swap("price_yearly").await?;

    let request = sent(&http, Method::POST, "/v1/subscriptions/sub_1");
    assert_eq!(request["items[0][price]"], "price_yearly");
    assert_eq!(request["items[0][quantity]"], "3");
    assert_eq!(request["items[0][tax_rates]"], "");
    assert_eq!(request["items[1][deleted]"], "true");
    assert_eq!(request["items[1][id]"], "si_1");
    assert_eq!(request["proration_behavior"], "none");
    assert_eq!(request["cancel_at_period_end"], "false");
    assert_eq!(request["trial_end"], "now");

    assert_eq!(subscription.stripe_price.as_deref(), Some("price_yearly"));
    assert_eq!(subscription.items.len(), 1);
    assert_eq!(subscription.items[0].stripe_id, "si_9");
    assert_eq!(
        SubscriptionItem::query()
            .filter(SubscriptionItem::stripe_id.eq("si_1"))
            .count()
            .await?,
        0,
        "the old item is deleted"
    );
    Ok(())
}

#[laravel::test(app = common::create)]
async fn quantities_cancellation_and_resuming_update_stripe(app: Application) -> laravel::Result<()> {
    app.travel_to("2030-01-01T00:00:00Z".parse::<Timestamp>().unwrap());
    let http = stripe();
    let (_user, mut subscription) = subscribed_user().await?;

    subscription.increment_quantity(2).await?;
    let request = sent(&http, Method::POST, "/v1/subscriptions/sub_1");
    assert_eq!(request["quantity"], "5");
    assert_eq!(subscription.quantity, Some(5));

    subscription.cancel().await?;
    let request = sent(&http, Method::POST, "/v1/subscriptions/sub_1");
    assert_eq!(request["cancel_at_period_end"], "true");
    assert_eq!(subscription.ends_at.map(|ends| ends.as_second()), Some(1_900_000_000));
    assert!(subscription.on_grace_period());
    assert!(subscription.canceled());
    assert!(subscription.valid());

    subscription.resume().await?;
    let request = sent(&http, Method::POST, "/v1/subscriptions/sub_1");
    assert_eq!(request["cancel_at_period_end"], "false");
    assert_eq!(request["trial_end"], "now");
    assert_eq!(subscription.ends_at, None);

    subscription.cancel_now().await?;
    assert_eq!(query(&http, Method::DELETE, "/v1/subscriptions/sub_1"), "prorate=true");
    assert_eq!(subscription.stripe_status, "canceled");
    assert!(subscription.ended());
    assert!(!subscription.valid());

    let error = subscription.resume().await.unwrap_err();
    assert!(error.to_string().contains("not within grace period"));
    Ok(())
}

#[laravel::test(app = common::create)]
async fn checkout_sessions_carry_prices_customers_and_defaults(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let mut user = common::user(Some("cus_new")).await?;

    let checkout = user
        .checkout(
            vec![("price_tshirt", 2)],
            json!({ "success_url": "https://example.test/thanks" }),
            json!({}),
        )
        .await?;
    assert_eq!(checkout.url(), Some("https://checkout.stripe.com/c/pay/cs_1"));

    let request = sent(&http, Method::POST, "/v1/checkout/sessions");
    assert_eq!(request["mode"], "payment");
    assert_eq!(request["customer"], "cus_new");
    assert_eq!(request["line_items[0][price]"], "price_tshirt");
    assert_eq!(request["line_items[0][quantity]"], "2");
    assert_eq!(request["success_url"], "https://example.test/thanks");
    assert_eq!(request["cancel_url"], "https://example.test?checkout=cancelled");

    let response = checkout.redirect().into_response();
    assert_eq!(response.status(), 303);

    user.new_subscription("default", "price_monthly")
        .trial_days(1)
        .allow_promotion_codes()
        .checkout(json!({ "ui_mode": "embedded" }), json!({}))
        .await?;
    let request = sent(&http, Method::POST, "/v1/checkout/sessions");
    assert_eq!(request["mode"], "subscription");
    assert_eq!(request["allow_promotion_codes"], "true");
    assert_eq!(request["subscription_data[metadata][type]"], "default");
    assert_eq!(request["subscription_data[metadata][is_on_session_checkout]"], "true");
    assert_eq!(request["subscription_data[billing_mode][type]"], "classic");
    assert!(
        request["subscription_data[trial_end]"].is_string(),
        "the trial lasts at least 48 hours"
    );
    assert_eq!(request["ui_mode"], "embedded_page");
    assert_eq!(request["return_url"], "https://example.test");
    assert!(request.get("success_url").is_none());

    Checkout::guest()
        .with_coupon("SUMMER")
        .create("price_guest", json!({}), json!({}))
        .await?;
    let request = sent(&http, Method::POST, "/v1/checkout/sessions");
    assert!(request.get("customer").is_none());
    assert_eq!(request["discounts[0][coupon]"], "SUMMER");
    assert_eq!(request["line_items[0][quantity]"], "1");

    user.checkout_charge(1200, "T-shirt", 1, json!({}), json!({}), json!({}))
        .await?;
    let request = sent(&http, Method::POST, "/v1/checkout/sessions");
    assert_eq!(request["line_items[0][price_data][product_data][name]"], "T-shirt");
    assert_eq!(request["line_items[0][price_data][unit_amount_decimal]"], "1200");
    assert_eq!(request["line_items[0][price_data][currency]"], "usd");
    Ok(())
}

#[laravel::test(app = common::create)]
async fn charges_refunds_and_the_billing_portal(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let user = common::user(Some("cus_new")).await?;

    let payment = user.charge(1000, "pm_card", json!({})).await?;
    assert!(payment.is_succeeded());
    assert_eq!(payment.amount(), "$10.00");
    let request = sent(&http, Method::POST, "/v1/payment_intents");
    assert_eq!(request["amount"], "1000");
    assert_eq!(request["currency"], "usd");
    assert_eq!(request["customer"], "cus_new");
    assert_eq!(request["confirm"], "true");
    assert_eq!(request["confirmation_method"], "automatic");
    assert_eq!(request["payment_method"], "pm_card");

    let error = user.charge(1000, "pm_3ds", json!({})).await.unwrap_err();
    let incomplete = error
        .downcast_ref::<IncompletePayment>()
        .expect("the payment needs an action");
    assert!(incomplete.payment.requires_action());

    user.pay(500, json!({})).await?;
    let request = sent(&http, Method::POST, "/v1/payment_intents");
    assert_eq!(request["automatic_payment_methods[enabled]"], "true");

    user.refund("pi_1", json!({ "amount": 300 })).await?;
    let request = sent(&http, Method::POST, "/v1/refunds");
    assert_eq!(request["payment_intent"], "pi_1");
    assert_eq!(request["amount"], "300");

    let url = user.billing_portal_url(None, json!({})).await?;
    assert_eq!(url, "https://billing.stripe.com/session/bps_1");
    let request = sent(&http, Method::POST, "/v1/billing_portal/sessions");
    assert_eq!(request["customer"], "cus_new");
    assert_eq!(request["return_url"], "https://example.test");
    Ok(())
}

#[laravel::test(app = common::create)]
async fn coupons_apply_to_the_primary_or_every_subscription(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let (user, _subscription) = subscribed_user().await?;

    user.apply_coupon("TEN", SubscriptionTarget::Primary).await?;
    let request = sent(&http, Method::POST, "/v1/subscriptions/sub_1");
    assert_eq!(request["discounts[0][coupon]"], "TEN");

    user.apply_promotion_code_to_all_subscriptions("promo_all").await?;
    let request = sent(&http, Method::POST, "/v1/subscriptions/sub_1");
    assert_eq!(request["discounts[0][promotion_code]"], "promo_all");
    Ok(())
}

#[laravel::test(app = common::create)]
async fn scopes_find_subscriptions_by_state(app: Application) -> laravel::Result<()> {
    app.travel_to("2030-01-01T00:00:00Z".parse::<Timestamp>().unwrap());
    let user = common::user(Some("cus_scopes")).await?;
    let future = "2031-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
    let past = "2029-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

    for (stripe_id, status, trial, ends) in [
        ("sub_active", "active", None, None),
        ("sub_trial", "trialing", Some(future), None),
        ("sub_grace", "active", None, Some(future)),
        ("sub_ended", "canceled", None, Some(past)),
        ("sub_past_due", "past_due", None, None),
        ("sub_incomplete", "incomplete", None, None),
    ] {
        db::table("subscriptions")
            .insert(
                db::Values::new()
                    .set("user_id", user.id)
                    .set("type", stripe_id)
                    .set("stripe_id", stripe_id)
                    .set("stripe_status", status)
                    .set("trial_ends_at", trial)
                    .set("ends_at", ends),
            )
            .await?;
    }

    let ids = |subscriptions: Vec<Subscription>| {
        let mut ids: Vec<String> = subscriptions
            .into_iter()
            .map(|subscription| subscription.stripe_id)
            .collect();
        ids.sort();
        ids
    };

    let active = Subscription::query().filter(Subscription::where_active()).get().await?;
    assert_eq!(ids(active), ["sub_active", "sub_grace", "sub_trial"]);
    let on_trial = Subscription::query()
        .filter(Subscription::where_on_trial())
        .get()
        .await?;
    assert_eq!(ids(on_trial), ["sub_trial"]);
    let ended = Subscription::query().filter(Subscription::where_ended()).get().await?;
    assert_eq!(ids(ended), ["sub_ended"]);
    let grace = Subscription::query()
        .filter(Subscription::where_on_grace_period())
        .get()
        .await?;
    assert_eq!(ids(grace), ["sub_grace"]);
    let recurring = Subscription::query()
        .filter(Subscription::where_recurring())
        .get()
        .await?;
    assert_eq!(ids(recurring), ["sub_active", "sub_incomplete", "sub_past_due"]);
    let incomplete = Subscription::query()
        .filter(Subscription::where_incomplete())
        .get()
        .await?;
    assert_eq!(ids(incomplete), ["sub_incomplete"]);
    let past_due = Subscription::query()
        .filter(Subscription::where_past_due())
        .get()
        .await?;
    assert_eq!(ids(past_due), ["sub_past_due"]);

    Ok(())
}
