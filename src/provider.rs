//! The service provider, the counterpart of `CashierServiceProvider`.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::notification::ReceivesMail;
use serde_json::Value;

use crate::billable::{Billable, find_by_key, find_by_stripe_id};
use crate::config::CashierConfig;
use crate::notification::ConfirmPayment;
use crate::payment::Payment;
use crate::receipt::{InvoiceRenderer, default_renderer};
use crate::update::OwnerDetails;
use crate::webhook::{self, WebhookHandler, WebhookOptions, handle_webhook};

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type NameAndEmail = (Option<String>, Option<String>);

/// The billable model the provider was registered with, for code that only knows a
/// subscription's `user_id` or a Stripe customer ID.
pub(crate) struct CustomerModel {
    owner: fn(i64) -> BoxFuture<laravel::Result<Option<OwnerDetails>>>,
    customer: fn(String) -> BoxFuture<laravel::Result<NameAndEmail>>,
}

/// Registers Cashier's configuration, migrations, views, routes (the webhook and the payment
/// page), and the `cashier:webhook` command for the billable model `B`.
///
/// ```ignore
/// // src/app.rs
/// Application::configure()
///     .with_providers(|providers| {
///         providers.add(laravel_cashier::CashierServiceProvider::<User>::new());
///     })
/// ```
pub struct CashierServiceProvider<B: Billable> {
    model: PhantomData<fn() -> B>,
    webhooks: WebhookOptions<B>,
    sync_customer_details: bool,
}

impl<B: Billable> CashierServiceProvider<B> {
    /// A provider for the billable model `B`.
    pub fn new() -> Self {
        Self {
            model: PhantomData,
            webhooks: WebhookOptions::default(),
            sync_customer_details: false,
        }
    }

    /// Handle a webhook event, or replace Cashier's handling of one, the counterpart of adding
    /// a `handleInvoicePaid` method to a `WebhookController` subclass. Cashier dispatches
    /// `WebhookHandled` after the handler and responds with `Webhook Handled`.
    pub fn handle_webhook<F, Fut>(mut self, event: &str, handler: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<()>> + Send + 'static,
    {
        let handler: WebhookHandler = Arc::new(move |payload| Box::pin(handler(payload)));
        self.webhooks.handlers.push((event.to_owned(), handler));
        self
    }

    /// Name new subscriptions that webhooks create without a `type` in their metadata, the
    /// counterpart of overriding `newSubscriptionType`. The function receives the payload.
    pub fn new_subscription_type_using(mut self, resolve: fn(&Value) -> String) -> Self {
        self.webhooks.subscription_type = Some(resolve);
        self
    }

    /// Queue the [`ConfirmPayment`] notification on the `invoice.payment_action_required`
    /// webhook when `CASHIER_PAYMENT_NOTIFICATION` is set, like PHP Cashier does for a
    /// `Notifiable` model.
    pub fn with_payment_notifications(self) -> Self
    where
        B: ReceivesMail,
    {
        self.with_payment_notifications_using(|user: B, payment: Payment| async move {
            laravel::notification::to(&user)
                .queue(ConfirmPayment::new(&payment))
                .await?;
            Ok(())
        })
    }

    /// Notify customers with your own function on the `invoice.payment_action_required`
    /// webhook when `CASHIER_PAYMENT_NOTIFICATION` is set, the counterpart of naming your own
    /// notification class in `cashier.payment_notification`.
    pub fn with_payment_notifications_using<F, Fut>(mut self, notify: F) -> Self
    where
        F: Fn(B, Payment) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<()>> + Send + 'static,
    {
        self.webhooks.notifier = Some(Arc::new(move |user, payment| Box::pin(notify(user, payment))));
        self
    }

    /// Sync the customer's details to Stripe whenever the model is updated, the counterpart of
    /// dispatching PHP's `SyncCustomerDetails` from the model's `updated` event.
    pub fn sync_customer_details(mut self) -> Self {
        self.sync_customer_details = true;
        self
    }
}

impl<B: Billable> Default for CashierServiceProvider<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: Billable> std::fmt::Debug for CashierServiceProvider<B> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CashierServiceProvider")
            .field("model", &B::META.name)
            .field(
                "webhook_handlers",
                &self
                    .webhooks
                    .handlers
                    .iter()
                    .map(|(event, _)| event)
                    .collect::<Vec<_>>(),
            )
            .field("payment_notifications", &self.webhooks.notifier.is_some())
            .field("sync_customer_details", &self.sync_customer_details)
            .finish()
    }
}

laravel::db::migrations!(fn migrations = "database/migrations");

impl<B: Billable> ServiceProvider for CashierServiceProvider<B> {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.instance(CustomerModel {
            owner: |key| {
                Box::pin(async move { Ok(find_by_key::<B>(key).await?.map(|owner| OwnerDetails::of(&owner))) })
            },
            customer: |stripe_id| {
                Box::pin(async move {
                    Ok(find_by_stripe_id::<B>(&stripe_id)
                        .await?
                        .map_or((None, None), |owner| (owner.stripe_name(), owner.stripe_email())))
                })
            },
        });
        app.instance(webhook::processor::<B>(self.webhooks.clone()));
        if let Some(renderer) = default_renderer() {
            app.instance_as::<dyn InvoiceRenderer>(renderer);
        }

        if self.sync_customer_details {
            app.events().listen(crate::sync::sync_customer_details::<B>);
        }

        app.migrations().add(migrations());
        app.views().namespace("cashier", laravel::embed!("resources/views"));
        app.commands().add::<crate::console::WebhookCommand>();

        let config = app.config().section::<CashierConfig>().clone();
        if config.registers_routes {
            let prefix = format!("/{}", config.path.trim_matches('/'));
            app.routing().routes(move |route| {
                route.prefix(&prefix).group(|route| {
                    route.get("/payment/{id}", crate::payment_page::show_payment);
                    route.post("/webhook", handle_webhook);
                });
            });
        }
    }
}

/// The details of the billable model with key `user_id`.
pub(crate) async fn owner_details(user_id: i64) -> laravel::Result<OwnerDetails> {
    let model = laravel::resolve::<CustomerModel>().await?;
    Ok((model.owner)(user_id).await?.unwrap_or_default())
}

/// The Stripe customer ID of the billable model with key `user_id`.
pub(crate) async fn owner_stripe_id(user_id: i64) -> laravel::Result<Option<String>> {
    Ok(owner_details(user_id).await?.stripe_id)
}

/// The name and email address the billable model with a Stripe customer ID sends to Stripe.
pub(crate) async fn customer_details(stripe_id: &str) -> laravel::Result<(Option<String>, Option<String>)> {
    let model = laravel::resolve::<CustomerModel>().await?;
    (model.customer)(stripe_id.to_owned()).await
}
