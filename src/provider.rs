//! The service provider, the counterpart of `CashierServiceProvider`.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

use crate::billable::{Billable, find_by_key};
use crate::config::CashierConfig;
use crate::update::OwnerDetails;
use crate::webhook::{self, handle_webhook};

type OwnerFuture = Pin<Box<dyn Future<Output = laravel::Result<Option<OwnerDetails>>> + Send>>;

/// The billable model the provider was registered with, for code that only knows a
/// subscription's `user_id`.
pub(crate) struct CustomerModel {
    owner: fn(i64) -> OwnerFuture,
}

/// Registers Cashier's configuration, migrations, webhook route, and `cashier:webhook` command
/// for the billable model `B`.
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
}

impl<B: Billable> CashierServiceProvider<B> {
    /// A provider for the billable model `B`.
    pub fn new() -> Self {
        Self { model: PhantomData }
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
            .finish()
    }
}

impl<B: Billable> ServiceProvider for CashierServiceProvider<B> {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.instance(CustomerModel {
            owner: |key| {
                Box::pin(async move { Ok(find_by_key::<B>(key).await?.map(|owner| OwnerDetails::of(&owner))) })
            },
        });
        app.instance(webhook::processor::<B>());

        app.migrations().add(laravel::db::migrations!("database/migrations"));
        app.commands().add::<crate::console::WebhookCommand>();

        let config = app.config().section::<CashierConfig>().clone();
        if config.registers_routes {
            let prefix = format!("/{}", config.path.trim_matches('/'));
            app.routing().routes(move |route| {
                route.prefix(&prefix).group(|route| {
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
