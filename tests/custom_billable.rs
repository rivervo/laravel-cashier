//! A billable model with a string key and its own owner column, like PHP's
//! `Cashier::useCustomerModel(Tenant::class)` with a `tenant_id` column: subscriptions created by
//! the builder and by webhooks, and lookups by owner.

use laravel::db::{self, col};
use laravel::event;
use laravel::http::Method;
use laravel::http::client::{self, HttpFake, Request};
use laravel::model::{Created, create, model};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_cashier::{Billable, Cashier, CashierConfig, CashierServiceProvider, Subscription};
use serde_json::{Value, json};

#[model]
pub struct Tenant {
    pub id: String,
    pub name: String,
    pub email: Option<String>,
    pub stripe_id: Option<String>,
    pub pm_type: Option<String>,
    pub pm_last_four: Option<String>,
    pub trial_ends_at: Option<Timestamp>,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}

laravel_cashier::billable!(Tenant {
    const FOREIGN_KEY: &'static str = "tenant_id";
});

laravel::db::migrations!(fn migrations = "tests/fixtures/tenant_migrations");

fn create_app() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("DATABASE_URL", "sqlite::memory:"),
            ("APP_URL", "https://example.test"),
            ("STRIPE_SECRET", "sk_test_cashier"),
            ("STRIPE_API_BASE", "https://api.stripe.com"),
            ("STRIPE_WEBHOOK_SECRET", ""),
        ])
        // Cashier's migrations alter `users` and add a `user_id` column, so the fixtures create
        // the tables instead, as an application with its own billable model does.
        .with_config(|config, _| {
            config.section_mut::<CashierConfig>().ignore_migrations();
        })
        .with_providers(|providers| {
            providers.add(CashierServiceProvider::<Tenant>::new());
        })
        .with_migrations(migrations())
        .refresh_database()
        .create()
}

/// A tenant whose key is a lowercase ULID, as `HasUlids` stores them.
async fn tenant(stripe_id: Option<&str>) -> laravel::Result<Tenant> {
    let id = laravel::str::ulid().to_string().to_lowercase();
    let mut tenant = create!(Tenant { id, name: "Acme" }).await?;
    if let Some(stripe_id) = stripe_id {
        tenant.update().stripe_id(stripe_id.to_owned()).await?;
    }
    Ok(tenant)
}

/// The `tenant_id` of the subscription row with a Stripe ID.
async fn owner_column(stripe_id: &str) -> laravel::Result<Option<String>> {
    db::table("subscriptions")
        .filter(col("stripe_id").eq(stripe_id))
        .value::<String>("tenant_id")
        .await
}

fn path(request: &Request) -> String {
    let url = request.url();
    let path = url.split_once("api.stripe.com").map_or(url, |(_, path)| path);
    path.split('?').next().unwrap_or_default().to_owned()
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

fn stripe_subscription(customer: &str, id: &str, items: Value) -> Value {
    json!({
        "id": id,
        "object": "subscription",
        "customer": customer,
        "status": "active",
        "metadata": { "type": "main" },
        "billing_mode": { "type": "classic" },
        "cancel_at_period_end": false,
        "cancel_at": null,
        "canceled_at": null,
        "trial_end": null,
        "items": { "object": "list", "data": items },
        "latest_invoice": null,
    })
}

/// A fake Stripe API for a new customer, `cus_new`, subscribing to `price_monthly`.
fn stripe() -> HttpFake {
    client::fake()
        .with("api.stripe.com/*", |request: &Request| {
            let data = request.data();
            match (request.method().clone(), path(request).as_str()) {
                (Method::POST, "/v1/customers") => json!({ "id": "cus_new", "object": "customer" }),
                (_, "/v1/customers/cus_new") => json!({
                    "id": "cus_new",
                    "object": "customer",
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
                    stripe_subscription("cus_new", "sub_1", json!([item("si_1", "price_monthly", 1)]))
                }
                (Method::POST, "/v1/subscriptions/sub_1") => {
                    let price = data["items[0][price]"].as_str().unwrap_or("price_monthly").to_owned();
                    stripe_subscription("cus_new", "sub_1", json!([item("si_9", &price, 1)]))
                }
                (Method::POST, "/v1/invoices/create_preview") => json!({
                    "id": "upcoming_in_1",
                    "object": "invoice",
                    "customer": data["customer"],
                    "subscription": data["subscription"],
                }),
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

fn event(kind: &str, object: Value) -> Value {
    json!({
        "id": "evt_test",
        "object": "event",
        "type": kind,
        "data": { "object": object },
    })
}

async fn post(app: &Application, payload: &Value) -> laravel::testing::TestResponse {
    app.post("/stripe/webhook")
        .header("content-type", "application/json")
        .body(payload.to_string())
        .await
}

#[laravel::test(app = create_app)]
async fn new_subscriptions_are_stored_under_the_tenants_key(app: Application) -> laravel::Result<()> {
    app.freeze_second();
    let http = stripe();
    let mut tenant = tenant(None).await?;
    let events = event::fake();

    let mut subscription = tenant
        .new_subscription("default", "price_monthly")
        .trial_days(14)
        .create("pm_card")
        .await?;

    assert_eq!(owner_column("sub_1").await?.as_deref(), Some(tenant.id.as_str()));
    events.assert_dispatched_where::<Created<Subscription>>(|event| event.model.id == subscription.id);
    assert_eq!(subscription.r#type, "default");
    assert_eq!(subscription.items.len(), 1);
    assert_eq!(subscription.owner::<Tenant>().await?.id, tenant.id);

    assert!(tenant.subscribed("default").await?);
    assert!(tenant.on_trial().await?);
    assert!(tenant.subscribed_to_price(&["price_monthly"], "default").await?);
    assert_eq!(
        tenant
            .subscription("default")
            .await?
            .map(|subscription| subscription.id),
        Some(subscription.id)
    );

    tenant.upcoming_invoice(json!({})).await?;
    let preview = sent(&http, Method::POST, "/v1/invoices/create_preview");
    assert_eq!(preview["customer"], "cus_new");
    assert_eq!(
        preview["subscription"], "sub_1",
        "the tenant's active subscription is previewed"
    );

    subscription.swap("price_yearly").await?;
    let swap = sent(&http, Method::POST, "/v1/subscriptions/sub_1");
    assert_eq!(swap["items[0][price]"], "price_yearly");
    assert_eq!(subscription.stripe_price.as_deref(), Some("price_yearly"));
    Ok(())
}

#[laravel::test(app = create_app)]
async fn webhooks_sync_the_tenants_subscriptions(app: Application) -> laravel::Result<()> {
    let mut tenant = tenant(Some("cus_tenant")).await?;
    tenant
        .update()
        .trial_ends_at("2030-01-01T00:00:00Z".parse::<Timestamp>().unwrap())
        .await?;

    let object = stripe_subscription("cus_tenant", "sub_created", json!([item("si_a", "price_a", 2)]));
    post(&app, &event("customer.subscription.created", object.clone()))
        .await
        .assert_ok()
        .assert_see("Webhook Handled");

    assert_eq!(owner_column("sub_created").await?.as_deref(), Some(tenant.id.as_str()));
    let created = tenant.subscription("main").await?.expect("the subscription is stored");
    assert_eq!(created.stripe_price.as_deref(), Some("price_a"));
    assert_eq!(created.quantity, Some(2));
    assert_eq!(created.items.len(), 1);
    assert!(tenant.subscribed("main").await?);
    tenant.refresh().await?;
    assert_eq!(tenant.trial_ends_at, None, "the generic trial ends");

    let mut updated = object.clone();
    updated["status"] = json!("past_due");
    updated["items"]["data"] = json!([item("si_b", "price_b", 3)]);
    post(&app, &event("customer.subscription.updated", updated))
        .await
        .assert_ok();
    let subscription = tenant.subscription("main").await?.unwrap();
    assert_eq!(subscription.stripe_status, "past_due");
    assert_eq!(subscription.stripe_price.as_deref(), Some("price_b"));
    assert!(
        !tenant.subscribed("main").await?,
        "past due subscriptions are inactive by default"
    );

    let mut unknown = stripe_subscription("cus_tenant", "sub_unknown", json!([item("si_u", "price_u", 1)]));
    unknown["metadata"] = json!({});
    post(&app, &event("customer.subscription.updated", unknown))
        .await
        .assert_ok();
    assert_eq!(owner_column("sub_unknown").await?.as_deref(), Some(tenant.id.as_str()));
    assert!(
        tenant.subscribed("default").await?,
        "an update for an unknown subscription creates it"
    );

    post(&app, &event("customer.subscription.deleted", object))
        .await
        .assert_ok();
    let canceled = tenant.subscription("main").await?.unwrap();
    assert_eq!(canceled.stripe_status, "canceled");
    assert!(canceled.ended());
    Ok(())
}

#[laravel::test(app = create_app)]
async fn lookups_by_owner_only_find_the_tenants_own_subscriptions(app: Application) -> laravel::Result<()> {
    let acme = tenant(Some("cus_acme")).await?;
    let globex = tenant(Some("cus_globex")).await?;
    for (customer, id) in [("cus_acme", "sub_acme"), ("cus_globex", "sub_globex")] {
        let object = stripe_subscription(customer, id, json!([item(&format!("si_{id}"), "price_a", 1)]));
        post(&app, &event("customer.subscription.created", object))
            .await
            .assert_ok();
    }

    let stripe_ids = |subscriptions: Vec<Subscription>| {
        subscriptions
            .into_iter()
            .map(|subscription| subscription.stripe_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(stripe_ids(acme.subscriptions().get().await?), ["sub_acme"]);
    assert_eq!(stripe_ids(globex.subscriptions().get().await?), ["sub_globex"]);

    let found = Cashier::find_billable::<Tenant>(Some("cus_globex")).await?.unwrap();
    assert_eq!(found.id, globex.id);
    let subscription = globex.subscription("main").await?.unwrap();
    assert_eq!(subscription.owner::<Tenant>().await?.id, globex.id);

    post(
        &app,
        &event("customer.deleted", json!({ "id": "cus_acme", "object": "customer" })),
    )
    .await
    .assert_ok();
    assert!(!acme.subscribed("main").await?);
    assert!(
        globex.subscribed("main").await?,
        "another tenant's subscriptions are left alone"
    );
    let acme = Tenant::find(acme.id.clone()).await?.unwrap();
    assert_eq!(acme.stripe_id, None);
    Ok(())
}
