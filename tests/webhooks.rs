mod common;

use common::{User, WEBHOOK_SECRET};
use laravel::event;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_cashier::webhook::signature_header;
use laravel_cashier::{Billable, Subscription, SubscriptionItem, WebhookHandled, WebhookReceived};
use serde_json::{Value, json};

fn event(kind: &str, object: Value) -> Value {
    json!({
        "id": "evt_test",
        "object": "event",
        "type": kind,
        "data": { "object": object },
    })
}

fn subscription_object(customer: &str, id: &str, items: Value) -> Value {
    json!({
        "id": id,
        "object": "subscription",
        "customer": customer,
        "status": "active",
        "metadata": { "type": "main" },
        "cancel_at_period_end": false,
        "cancel_at": null,
        "canceled_at": null,
        "trial_end": null,
        "items": { "object": "list", "data": items },
    })
}

fn item(id: &str, price: &str, product: &str, quantity: Option<i64>) -> Value {
    json!({
        "id": id,
        "object": "subscription_item",
        "price": { "id": price, "product": product },
        "quantity": quantity,
    })
}

async fn post(app: &Application, payload: &Value, signature: Option<String>) -> laravel::testing::TestResponse {
    let body = payload.to_string();
    let mut request = app.post("/stripe/webhook").header("content-type", "application/json");
    if let Some(signature) = signature {
        request = request.header("stripe-signature", signature);
    }
    request.body(body).await
}

fn signed(payload: &Value) -> String {
    signature_header(
        payload.to_string().as_bytes(),
        WEBHOOK_SECRET,
        laravel::now().timestamp().as_second(),
    )
}

#[laravel::test(app = common::with_webhook_secret)]
async fn a_signed_subscription_created_webhook_stores_the_subscription(app: Application) -> laravel::Result<()> {
    let mut user = common::user(Some("cus_signed")).await?;
    user.update()
        .trial_ends_at("2030-01-01T00:00:00Z".parse::<Timestamp>().unwrap())
        .await?;
    let events = event::fake();

    let payload = event(
        "customer.subscription.created",
        subscription_object(
            "cus_signed",
            "sub_signed",
            json!([item("si_one", "price_monthly", "prod_basic", Some(2))]),
        ),
    );
    let signature = signed(&payload);
    post(&app, &payload, Some(signature))
        .await
        .assert_ok()
        .assert_see("Webhook Handled");

    let subscription = user.subscription("main").await?.expect("the subscription is stored");
    assert_eq!(subscription.stripe_id, "sub_signed");
    assert_eq!(subscription.stripe_status, "active");
    assert_eq!(subscription.stripe_price.as_deref(), Some("price_monthly"));
    assert_eq!(subscription.quantity, Some(2));
    assert_eq!(subscription.items.len(), 1);
    assert_eq!(subscription.items[0].stripe_product, "prod_basic");
    assert!(subscription.valid());

    user.refresh().await?;
    assert_eq!(user.trial_ends_at, None, "the generic trial ends");

    events.assert_dispatched_times::<WebhookReceived>(1);
    events.assert_dispatched_where::<WebhookHandled>(|event| event.payload["type"] == "customer.subscription.created");
    Ok(())
}

#[laravel::test(app = common::with_webhook_secret)]
async fn webhooks_with_invalid_signatures_are_rejected(app: Application) -> laravel::Result<()> {
    let user = common::user(Some("cus_invalid")).await?;
    let events = event::fake();
    let payload = event(
        "customer.subscription.created",
        subscription_object(
            "cus_invalid",
            "sub_invalid",
            json!([item("si_x", "price_x", "prod_x", Some(1))]),
        ),
    );

    post(&app, &payload, None).await.assert_status(403);

    let wrong = signature_header(
        payload.to_string().as_bytes(),
        "whsec_wrong",
        laravel::now().timestamp().as_second(),
    );
    post(&app, &payload, Some(wrong)).await.assert_status(403);

    let stale = signature_header(
        payload.to_string().as_bytes(),
        WEBHOOK_SECRET,
        laravel::now().timestamp().as_second() - 301,
    );
    post(&app, &payload, Some(stale)).await.assert_status(403);

    assert!(user.subscription("main").await?.is_none());
    events.assert_nothing_dispatched();
    Ok(())
}

#[laravel::test(app = common::create)]
async fn webhooks_are_accepted_without_a_signature_when_no_secret_is_configured(
    app: Application,
) -> laravel::Result<()> {
    let user = common::user(Some("cus_nosecret")).await?;
    let payload = event(
        "customer.subscription.created",
        subscription_object(
            "cus_nosecret",
            "sub_nosecret",
            json!([item("si_y", "price_y", "prod_y", Some(1))]),
        ),
    );

    post(&app, &payload, None).await.assert_ok();

    assert!(user.subscription("main").await?.is_some());
    Ok(())
}

#[laravel::test(app = common::create)]
async fn unhandled_events_are_received_but_not_handled(app: Application) -> laravel::Result<()> {
    let events = event::fake();

    let response = post(&app, &event("charge.succeeded", json!({ "id": "ch_1" })), None).await;
    response.assert_ok();
    assert_eq!(response.text(), "");

    events.assert_dispatched::<WebhookReceived>();
    events.assert_not_dispatched::<WebhookHandled>();
    Ok(())
}

#[laravel::test(app = common::create)]
async fn subscription_updated_webhooks_sync_prices_items_and_cancellation(app: Application) -> laravel::Result<()> {
    let user = common::user(Some("cus_update")).await?;
    let created = event(
        "customer.subscription.created",
        subscription_object(
            "cus_update",
            "sub_update",
            json!([
                item("si_a", "price_a", "prod_a", Some(1)),
                item("si_b", "price_b", "prod_b", Some(1)),
            ]),
        ),
    );
    post(&app, &created, None).await.assert_ok();

    let subscription = user.subscription("main").await?.unwrap();
    assert!(subscription.has_multiple_prices());
    assert_eq!(subscription.items.len(), 2);

    let mut object = subscription_object(
        "cus_update",
        "sub_update",
        json!([item("si_c", "price_c", "prod_c", Some(3))]),
    );
    object["status"] = json!("past_due");
    object["cancel_at"] = json!(1_900_000_000);
    post(&app, &event("customer.subscription.updated", object), None)
        .await
        .assert_ok();

    let subscription = user.subscription("main").await?.unwrap();
    assert_eq!(subscription.stripe_status, "past_due");
    assert_eq!(subscription.stripe_price.as_deref(), Some("price_c"));
    assert_eq!(subscription.quantity, Some(3));
    assert_eq!(subscription.ends_at.map(|ends| ends.as_second()), Some(1_900_000_000));
    assert!(subscription.on_grace_period());
    assert!(!subscription.active(), "past due subscriptions are inactive by default");
    assert_eq!(
        subscription
            .items
            .iter()
            .map(|item| item.stripe_id.as_str())
            .collect::<Vec<_>>(),
        vec!["si_c"]
    );
    Ok(())
}

#[laravel::test(app = common::create)]
async fn subscription_updated_webhooks_create_unknown_subscriptions(app: Application) -> laravel::Result<()> {
    let user = common::user(Some("cus_unknown")).await?;
    let mut object = subscription_object(
        "cus_unknown",
        "sub_unknown",
        json!([item("si_u", "price_u", "prod_u", Some(1))]),
    );
    object["metadata"] = json!({});
    object["trial_end"] = json!(1_950_000_000);
    object["status"] = json!("trialing");

    post(&app, &event("customer.subscription.updated", object), None)
        .await
        .assert_ok();

    let subscription = user
        .subscription("default")
        .await?
        .expect("the subscription is created");
    assert_eq!(subscription.stripe_status, "trialing");
    assert!(subscription.on_trial());
    Ok(())
}

#[laravel::test(app = common::create)]
async fn incomplete_expired_subscriptions_are_deleted(app: Application) -> laravel::Result<()> {
    let user = common::user(Some("cus_expired")).await?;
    let created = event(
        "customer.subscription.created",
        subscription_object(
            "cus_expired",
            "sub_expired",
            json!([item("si_e", "price_e", "prod_e", Some(1))]),
        ),
    );
    post(&app, &created, None).await.assert_ok();

    let mut object = subscription_object("cus_expired", "sub_expired", json!([]));
    object["status"] = json!("incomplete_expired");
    let response = post(&app, &event("customer.subscription.updated", object), None).await;
    response.assert_ok();
    assert_eq!(response.text(), "");

    assert!(user.subscription("main").await?.is_none());
    assert_eq!(
        SubscriptionItem::query()
            .filter(SubscriptionItem::stripe_id.eq("si_e"))
            .count()
            .await?,
        0
    );
    Ok(())
}

#[laravel::test(app = common::create)]
async fn deleted_subscriptions_are_marked_as_canceled(app: Application) -> laravel::Result<()> {
    let user = common::user(Some("cus_deleted")).await?;
    let mut object = subscription_object(
        "cus_deleted",
        "sub_deleted",
        json!([item("si_d", "price_d", "prod_d", Some(1))]),
    );
    object["trial_end"] = json!(1_950_000_000);
    post(&app, &event("customer.subscription.created", object.clone()), None)
        .await
        .assert_ok();
    assert!(user.subscription("main").await?.unwrap().on_trial());

    post(&app, &event("customer.subscription.deleted", object), None)
        .await
        .assert_ok();

    let subscription = user.subscription("main").await?.unwrap();
    assert_eq!(subscription.stripe_status, "canceled");
    assert!(subscription.canceled());
    assert!(subscription.ended());
    assert_eq!(subscription.trial_ends_at, None, "the trial is skipped");
    assert!(!user.subscribed("main").await?);
    Ok(())
}

#[laravel::test(app = common::create)]
async fn deleted_customers_are_detached(app: Application) -> laravel::Result<()> {
    let mut user = common::user(Some("cus_gone")).await?;
    user.update()
        .pm_type("visa".to_owned())
        .pm_last_four("4242".to_owned())
        .await?;
    post(
        &app,
        &event(
            "customer.subscription.created",
            subscription_object(
                "cus_gone",
                "sub_gone",
                json!([item("si_g", "price_g", "prod_g", Some(1))]),
            ),
        ),
        None,
    )
    .await
    .assert_ok();

    post(
        &app,
        &event("customer.deleted", json!({ "id": "cus_gone", "object": "customer" })),
        None,
    )
    .await
    .assert_ok();

    user.refresh().await?;
    assert_eq!(user.stripe_id, None);
    assert_eq!(user.pm_type, None);
    assert_eq!(user.pm_last_four, None);
    let subscription = Subscription::query()
        .filter(Subscription::stripe_id.eq("sub_gone"))
        .first()
        .await?
        .unwrap();
    assert_eq!(subscription.stripe_status, "canceled");
    Ok(())
}

#[laravel::test(app = common::create)]
async fn customer_updated_webhooks_refresh_the_default_payment_method(app: Application) -> laravel::Result<()> {
    let mut user = common::user(Some("cus_card")).await?;
    let http = client::fake()
        .with(
            "api.stripe.com/v1/customers/cus_card*",
            json!({
                "id": "cus_card",
                "object": "customer",
                "default_source": null,
                "invoice_settings": {
                    "default_payment_method": {
                        "id": "pm_card",
                        "object": "payment_method",
                        "type": "card",
                        "customer": "cus_card",
                        "card": { "brand": "mastercard", "last4": "4444" },
                    },
                },
            }),
        )
        .prevent_stray_requests();

    post(
        &app,
        &event("customer.updated", json!({ "id": "cus_card", "object": "customer" })),
        None,
    )
    .await
    .assert_ok();

    user.refresh().await?;
    assert_eq!(user.pm_type.as_deref(), Some("mastercard"));
    assert_eq!(user.pm_last_four.as_deref(), Some("4444"));
    http.assert_sent(|request| {
        request.has_header("authorization", "Bearer sk_test_cashier")
            && request.header("stripe-version") == Some(laravel_cashier::STRIPE_VERSION)
    });
    Ok(())
}

#[laravel::test(app = common::create)]
async fn webhooks_for_unknown_customers_are_ignored(app: Application) -> laravel::Result<()> {
    let _ = common::user(Some("cus_known")).await?;
    post(
        &app,
        &event(
            "customer.subscription.created",
            subscription_object(
                "cus_stranger",
                "sub_stranger",
                json!([item("si_s", "price_s", "prod_s", Some(1))]),
            ),
        ),
        None,
    )
    .await
    .assert_ok()
    .assert_see("Webhook Handled");

    assert_eq!(
        Subscription::query()
            .filter(Subscription::stripe_id.eq("sub_stranger"))
            .count()
            .await?,
        0
    );
    let users: Vec<User> = User::all().await?;
    assert!(!users.is_empty());
    Ok(())
}

#[laravel::test]
async fn the_webhook_route_follows_the_configured_path() -> laravel::Result<()> {
    let app = common::configure().with_env("CASHIER_PATH", "billing").create();

    app.post("/billing/webhook")
        .header("content-type", "application/json")
        .body(event("charge.succeeded", json!({})).to_string())
        .await
        .assert_ok();
    app.post("/stripe/webhook")
        .header("content-type", "application/json")
        .body("{}")
        .await
        .assert_status(404);
    Ok(())
}

#[laravel::test(app = common::create)]
async fn subscription_updated_cancel_at_period_end_reads_period_end_from_payload(
    app: Application,
) -> laravel::Result<()> {
    let user = common::user(Some("cus_cancel_period")).await?;
    let created = event(
        "customer.subscription.created",
        subscription_object(
            "cus_cancel_period",
            "sub_cancel_period",
            json!([item("si_old", "price_old", "prod_old", Some(1))]),
        ),
    );
    post(&app, &created, None).await.assert_ok();

    let http = client::fake();

    let mut item_a = item("si_new_a", "price_a", "prod_a", Some(1));
    item_a["current_period_end"] = json!(1_920_000_000);
    let mut item_b = item("si_new_b", "price_b", "prod_b", Some(1));
    item_b["current_period_end"] = json!(1_950_000_000);

    let mut object = subscription_object("cus_cancel_period", "sub_cancel_period", json!([item_a, item_b]));
    object["cancel_at_period_end"] = json!(true);

    post(&app, &event("customer.subscription.updated", object), None)
        .await
        .assert_ok();

    let subscription = user.subscription("main").await?.unwrap();
    assert_eq!(subscription.ends_at.map(|ends| ends.as_second()), Some(1_950_000_000));
    assert!(subscription.on_grace_period());
    assert!(subscription.canceled());
    http.assert_nothing_sent();
    Ok(())
}

#[laravel::test(app = common::create)]
async fn subscription_updated_cancel_at_period_end_sets_ends_at_for_unknown_subscription(
    app: Application,
) -> laravel::Result<()> {
    let user = common::user(Some("cus_unknown_cancel")).await?;
    let http = client::fake();

    let mut object = subscription_object(
        "cus_unknown_cancel",
        "sub_unknown_cancel",
        json!([item("si_uc", "price_uc", "prod_uc", Some(1))]),
    );
    object["cancel_at_period_end"] = json!(true);
    object["current_period_end"] = json!(1_930_000_000);

    post(&app, &event("customer.subscription.updated", object), None)
        .await
        .assert_ok();

    let subscription = user.subscription("main").await?.expect("the subscription is created");
    assert_eq!(subscription.ends_at.map(|ends| ends.as_second()), Some(1_930_000_000));
    assert!(subscription.on_grace_period());
    assert!(subscription.canceled());
    http.assert_nothing_sent();
    Ok(())
}
