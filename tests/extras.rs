//! Receipts, the payment page, notifications, webhook extensions, retries, locales, and
//! pagination against a faked Stripe API.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};

use laravel::event;
use laravel::http::Method;
use laravel::http::client::{self, HttpFake, Request};
use laravel::notification;
use laravel::testing::prelude::*;
use laravel_cashier::{
    Billable, CashierServiceProvider, ConfirmPayment, InvoiceCursor, WebhookHandled, sync_customer_details,
};
use serde_json::{Value, json};

fn path(request: &Request) -> String {
    let url = request.url();
    let path = url.split_once("api.stripe.com").map_or(url, |(_, path)| path);
    path.split('?').next().unwrap_or_default().to_owned()
}

fn invoice() -> Value {
    json!({
        "id": "in_1",
        "object": "invoice",
        "customer": "cus_receipt",
        "number": "RCPT-0001",
        "status": "paid",
        "currency": "usd",
        "created": 1_764_633_600,
        "account_name": "Rivervo",
        "customer_name": "Taylor Otwell",
        "customer_email": "taylor@example.test",
        "customer_address": { "line1": "1 Main St.", "city": "Baku", "country": "AZ", "line2": null, "state": null, "postal_code": "AZ1000" },
        "customer_tax_exempt": "none",
        "customer_tax_ids": [{ "type": "eu_vat", "value": "BE0123456789" }],
        "account_tax_ids": [],
        "subtotal": 2000,
        "total": 2180,
        "amount_due": 0,
        "amount_paid": 2180,
        "starting_balance": 0,
        "ending_balance": 0,
        "discounts": [],
        "total_discount_amounts": [],
        "total_taxes": [{
            "amount": 180,
            "type": "tax_rate_details",
            "tax_behavior": "exclusive",
            "tax_rate_details": { "tax_rate": "txr_vat" },
        }],
    })
}

fn line() -> Value {
    json!({
        "id": "il_1",
        "object": "line_item",
        "amount": 2000,
        "currency": "usd",
        "description": "2 × Pro (at $10.00 / month)",
        "quantity": 2,
        "period": { "start": 1_764_633_600, "end": 1_767_312_000 },
        "pricing": { "type": "price_details", "price_details": { "price": "price_pro" }, "unit_amount_decimal": "1000" },
        "parent": { "type": "subscription_item_details", "subscription_item_details": { "subscription": "sub_1", "subscription_item": "si_1", "proration": false } },
        "taxes": [{
            "amount": 180,
            "type": "tax_rate_details",
            "tax_behavior": "exclusive",
            "taxable_amount": 2000,
            "tax_rate_details": { "tax_rate": "txr_vat" },
        }],
    })
}

fn stripe() -> HttpFake {
    client::fake()
        .with("api.stripe.com/*", |request: &Request| {
            let (status, body) = match (request.method().clone(), path(request).as_str()) {
                (Method::GET, "/v1/invoices/in_1") => (200, invoice()),
                (Method::GET, "/v1/invoices/in_1/lines") => (200, json!({ "object": "list", "data": [line()] })),
                (Method::GET, "/v1/tax_rates/txr_vat") => (200, json!({
                    "id": "txr_vat", "object": "tax_rate", "display_name": "VAT", "jurisdiction": "AZ",
                    "percentage": 9.0, "inclusive": false,
                })),
                (Method::GET, "/v1/payment_intents/pi_sca") => (200, json!({
                    "id": "pi_sca", "object": "payment_intent", "amount": 1000, "currency": "usd",
                    "status": "requires_action", "client_secret": "pi_sca_secret_123",
                    "customer": "cus_receipt", "payment_method_types": ["card"],
                    "payment_method": { "id": "pm_1", "type": "card" },
                })),
                (Method::GET, "/v1/invoices") => (200, json!({ "object": "list", "data": [
                    { "id": "in_3", "customer": "cus_receipt", "status": "paid" },
                    { "id": "in_2", "customer": "cus_receipt", "status": "open" },
                    { "id": "in_1", "customer": "cus_receipt", "status": "paid" },
                ] })),
                (Method::POST, "/v1/customers/cus_receipt/balance_transactions") => (200, json!({
                    "id": "cbtxn_1", "object": "customer_balance_transaction", "customer": "cus_receipt",
                    "amount": -500, "currency": "usd", "ending_balance": -500, "type": "adjustment",
                })),
                (Method::POST, "/v1/customers/cus_receipt") => (200, json!({ "id": "cus_receipt", "object": "customer" })),
                (_, path) if path.starts_with("/v1/payment_intents/") || path.starts_with("/v1/invoices/") => (
                    404,
                    json!({
                        "error": { "type": "invalid_request_error", "code": "resource_missing", "message": "No such object" },
                    }),
                ),
                (method, path) => (200, json!({ "unexpected": format!("{method} {path}") })),
            };
            client::response().status(status).json(body)
        })
        .prevent_stray_requests()
}

#[laravel::test(app = common::create)]
async fn invoices_render_the_receipt_view(_app: Application) -> laravel::Result<()> {
    let _http = stripe();
    let user = common::user(Some("cus_receipt")).await?;
    let invoice = user.find_invoice("in_1").await?.expect("the invoice");

    assert!(invoice.has_tax().await?);
    let taxes = invoice.taxes().await?;
    assert_eq!(taxes.len(), 1);
    assert_eq!(taxes[0].amount(), "$1.80");
    assert_eq!(taxes[0].field("display_name"), Some(&json!("VAT")));

    let lines = invoice.invoice_line_items(json!({})).await?;
    assert_eq!(lines[0].unit_amount_excluding_tax(), "$10.00");
    assert_eq!(lines[0].exclusive_tax_percentage().await, 9.0);
    assert_eq!(lines[0].start_date().as_deref(), Some("Dec 2, 2025"));
    assert_eq!(lines[0].subscription_item_id(), Some("si_1"));

    let html = invoice
        .view(json!({ "vendor": "Rivervo LLC", "product": "Hosting", "street": "1 Nizami St.", "vendorVat": "AZ123", "url": "https://rivervo.com" }))
        .await?;
    for expected in [
        "(Paid)",
        "<strong>Product:</strong> Hosting",
        "RCPT-0001",
        "Rivervo LLC",
        "1 Nizami St.",
        "AZ123",
        "<a href=\"https://rivervo.com\">",
        "Taylor Otwell",
        "AZ1000",
        "BE0123456789",
        "Dec 2, 2025 - Jan 2, 2026",
        "$10.00",
        "9%",
        "VAT  - AZ",
        "$21.80",
    ] {
        assert!(
            !html.contains("closure"),
            "framework globals don't leak into the receipt"
        );
        assert!(html.contains(expected), "the receipt is missing `{expected}`:\n{html}");
    }
    Ok(())
}

#[cfg(feature = "pdf")]
#[laravel::test(app = common::create)]
async fn invoices_download_as_pdfs(_app: Application) -> laravel::Result<()> {
    let _http = stripe();
    let user = common::user(Some("cus_receipt")).await?;

    let invoice = user.find_invoice("in_1").await?.unwrap();
    let pdf = invoice.pdf(json!({ "vendor": "Rivervo LLC" })).await?;
    assert!(pdf.starts_with(b"%PDF"), "a PDF document");
    assert!(pdf.len() > 1000);
    let _ = std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/target/receipt-test.pdf"), &pdf);

    let response = user
        .download_invoice("in_1", json!({ "product": "Hosting" }), None)
        .await?;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/pdf");
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename=\"Hosting_12_2025.pdf\""
    );
    Ok(())
}

#[laravel::test(app = common::create)]
async fn the_payment_page_shows_payments_that_need_confirmation(app: Application) -> laravel::Result<()> {
    let _http = stripe();
    let _user = common::user(Some("cus_receipt")).await?;

    let response = app.get("/stripe/payment/pi_sca?redirect=/billing").await;
    response.assert_ok();
    for expected in [
        "Your $10.00 payment",
        "pi_sca_secret_123",
        "https://js.stripe.com/v3",
        "Taylor Otwell",
        "/stripe/payment/pi_sca?redirect=",
    ] {
        response.assert_see(expected);
    }

    app.get("/stripe/payment/pi_sca?redirect=https://evil.test/")
        .await
        .assert_status(403);
    app.get("/stripe/payment/pi_sca?redirect=javascript:alert(1)")
        .await
        .assert_status(403);
    app.get("/stripe/payment/pi_missing").await.assert_status(404);
    Ok(())
}

fn with_extensions() -> Application {
    static HANDLED: AtomicUsize = AtomicUsize::new(0);
    let provider = CashierServiceProvider::<common::User>::new()
        .with_payment_notifications()
        .new_subscription_type_using(|payload| {
            format!("plan-{}", payload["data"]["object"]["id"].as_str().unwrap_or_default())
        })
        .handle_webhook("invoice.paid", |payload| async move {
            HANDLED.fetch_add(1, Ordering::SeqCst);
            assert_eq!(payload["data"]["object"]["id"], "in_paid");
            Ok(())
        });
    common::configure_with(provider)
        .with_env("CASHIER_PAYMENT_NOTIFICATION", "true")
        .create()
}

async fn post_webhook(app: &Application, payload: &Value) -> laravel::testing::TestResponse {
    app.post("/stripe/webhook")
        .header("content-type", "application/json")
        .body(payload.to_string())
        .await
}

#[laravel::test(app = with_extensions)]
async fn webhook_handlers_and_subscription_types_extend_cashier(app: Application) -> laravel::Result<()> {
    let user = common::user(Some("cus_ext")).await?;
    let events = event::fake().only::<WebhookHandled>();

    post_webhook(
        &app,
        &json!({ "type": "invoice.paid", "data": { "object": { "id": "in_paid" } } }),
    )
    .await
    .assert_ok()
    .assert_see("Webhook Handled");
    events.assert_dispatched_where::<WebhookHandled>(|event| event.payload["type"] == "invoice.paid");

    let payload = json!({
        "type": "customer.subscription.created",
        "data": { "object": {
            "id": "sub_ext", "customer": "cus_ext", "status": "active", "metadata": {},
            "items": { "data": [{ "id": "si_ext", "price": { "id": "price_x", "product": "prod_x" }, "quantity": 1 }] },
        } },
    });
    post_webhook(&app, &payload).await.assert_ok();
    assert!(user.subscription("plan-sub_ext").await?.is_some());
    Ok(())
}

#[laravel::test(app = with_extensions)]
async fn payment_action_required_webhooks_notify_the_customer(app: Application) -> laravel::Result<()> {
    let user = common::user(Some("cus_receipt")).await?;
    let notifications = notification::fake();
    let http = client::fake()
        .with("api.stripe.com/v1/invoices/in_sca*", json!({
            "id": "in_sca", "customer": "cus_receipt",
            "payments": { "data": [{ "payment": { "type": "payment_intent", "payment_intent": "pi_sca" } }] },
        }))
        .with("api.stripe.com/v1/payment_intents/pi_sca*", json!({
            "id": "pi_sca", "amount": 1000, "currency": "usd", "status": "requires_action", "customer": "cus_receipt",
        }))
        .prevent_stray_requests();

    post_webhook(
        &app,
        &json!({
            "type": "invoice.payment_action_required",
            "data": { "object": { "id": "in_sca", "customer": "cus_receipt", "metadata": {} } },
        }),
    )
    .await
    .assert_ok();

    notifications.assert_sent_to_where::<ConfirmPayment>(&user, |sent| {
        sent.queued()
            && sent.notification().payment_id == "pi_sca"
            && sent.notification().amount == "$10.00"
            && sent.mail().is_some_and(|email| email.subject() == "Confirm Payment")
    });
    http.assert_sent(|request| request.url().contains("expand"));
    Ok(())
}

#[laravel::test(app = common::create)]
async fn requests_made_while_handling_webhooks_are_retried(app: Application) -> laravel::Result<()> {
    let _user = common::user(Some("cus_retry")).await?;
    let http = client::fake()
        .with(
            "api.stripe.com/v1/subscriptions/sub_retry",
            client::sequence()
                .push(
                    client::response()
                        .status(500)
                        .json(json!({ "error": { "type": "api_error", "message": "Try again" } })),
                )
                .push(json!({ "id": "sub_retry" })),
        )
        .prevent_stray_requests();

    post_webhook(
        &app,
        &json!({
            "type": "invoice.payment_succeeded",
            "data": { "object": {
                "id": "in_retry", "customer": "cus_retry", "metadata": { "is_on_session_checkout": "true" },
                "parent": { "subscription_details": { "subscription": "sub_retry" } },
            } },
        }),
    )
    .await
    .assert_ok();

    let sent = http.sent();
    assert_eq!(sent.len(), 2, "the failed request is retried");
    let keys: Vec<_> = sent
        .iter()
        .map(|request| request.header("idempotency-key").map(str::to_owned))
        .collect();
    assert!(keys[0].is_some(), "retried requests carry an idempotency key");
    assert_eq!(keys[0], keys[1], "a retry reuses the key");

    // Outside webhooks, requests aren't retried, like PHP's default of no retries.
    let error = laravel_cashier::Cashier::stripe()
        .post("/v1/subscriptions/sub_other", json!({}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Stripe API error") || error.to_string().contains("stray"));
    Ok(())
}

#[cfg(feature = "intl")]
fn azerbaijani() -> Application {
    common::configure()
        .with_env("CASHIER_CURRENCY", "azn")
        .with_env("CASHIER_CURRENCY_LOCALE", "az")
        .create()
}

#[cfg(feature = "intl")]
#[laravel::test(app = azerbaijani)]
async fn money_is_formatted_in_the_configured_locale(_app: Application) -> laravel::Result<()> {
    use laravel_cashier::Payment;

    let payment = Payment::new(json!({ "amount": 123_456, "currency": "azn" }));
    assert_eq!(payment.amount(), "1.234,56\u{a0}₼");
    assert_eq!(
        laravel_cashier::Cashier::format_amount(123_456, Some("eur"), Some("de")),
        "1.234,56\u{a0}€"
    );
    assert_eq!(
        laravel_cashier::Cashier::format_amount(123_456, Some("rub"), Some("ru")),
        "1\u{a0}234,56\u{a0}₽"
    );
    Ok(())
}

#[laravel::test(app = common::create)]
async fn invoices_paginate_with_cursors_and_balances_are_wrapped(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let user = common::user(Some("cus_receipt")).await?;

    let page = user.cursor_paginate_invoices(2, json!({}), "cursor", None).await?;
    assert_eq!(page.items().len(), 2);
    assert!(page.has_more_pages());
    assert!(page.previous_cursor().is_none());
    let next = page.next_cursor().expect("a next page");
    assert_eq!(
        InvoiceCursor::decode(&next),
        Some(InvoiceCursor {
            id: "in_2".into(),
            points_to_next_items: true,
        })
    );
    let json = serde_json::to_value(&page).unwrap();
    assert_eq!(json["per_page"], 2);
    assert!(json["next_page_url"].as_str().unwrap().contains("?cursor="));

    user.cursor_paginate_invoices(2, json!({}), "cursor", Some(&next))
        .await?;
    http.assert_sent(|request| request.url().contains("starting_after=in_2") && request.url().contains("limit=3"));

    let transaction = user.credit_balance(500, Some("Goodwill"), json!({})).await?;
    assert_eq!(transaction.raw_amount(), -500);
    assert_eq!(transaction.amount(), "-$5.00");
    assert_eq!(transaction.ending_balance(), "-$5.00");
    assert_eq!(transaction.balance_type(), Some("adjustment"));
    Ok(())
}

fn syncing() -> Application {
    common::configure_with(CashierServiceProvider::<common::User>::new().sync_customer_details()).create()
}

#[laravel::test(app = syncing)]
async fn updated_customers_sync_their_details(_app: Application) -> laravel::Result<()> {
    let http = stripe();
    let mut user = common::user(Some("cus_receipt")).await?;

    user.update().name("Abigail Otwell".to_owned()).await?;

    http.assert_sent(|request| {
        *request.method() == Method::POST
            && path(request) == "/v1/customers/cus_receipt"
            && request.data()["name"] == "Abigail Otwell"
    });

    let _ = sync_customer_details::<common::User>;
    Ok(())
}
