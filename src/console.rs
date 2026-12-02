//! The `cashier:webhook` command, the counterpart of PHP Cashier's `WebhookCommand`.

use laravel::console::{Console, clap};
use serde_json::{Map, Value, json};

use crate::stripe::segment;
use crate::{Cashier, text};

/// Create the Stripe webhook to interact with Cashier.
#[derive(Debug, clap::Parser)]
#[command(name = "cashier:webhook")]
pub struct WebhookCommand {
    /// Immediately disable the webhook after creation.
    #[arg(long)]
    disabled: bool,
    /// The URL endpoint for the webhook.
    #[arg(long)]
    url: Option<String>,
    /// The Stripe API version the webhook should use.
    #[arg(long)]
    api_version: Option<String>,
}

#[laravel::console::command]
impl WebhookCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let config = crate::config::config();
        let events = if config.webhook_events.is_empty() {
            crate::webhook::default_events()
        } else {
            config.webhook_events.clone()
        };
        let url = self.url.unwrap_or_else(|| {
            format!(
                "{}{}",
                laravel::config().app.url.to_string().trim_end_matches('/'),
                config.webhook_path()
            )
        });

        let mut params = Map::new();
        params.insert("enabled_events".into(), json!(events));
        params.insert("url".into(), json!(url));
        params.insert(
            "api_version".into(),
            json!(self.api_version.unwrap_or_else(|| crate::STRIPE_VERSION.to_owned())),
        );

        let stripe = Cashier::stripe();
        let endpoint = stripe.post("/v1/webhook_endpoints", Value::Object(params)).await?;

        console.info(
            "The Stripe webhook was created successfully. Retrieve the webhook secret in your Stripe dashboard and define it as an environment variable.",
        );

        if self.disabled {
            let id = text(&endpoint, "id").unwrap_or_default();
            stripe
                .post(
                    &format!("/v1/webhook_endpoints/{}", segment(id)),
                    json!({ "disabled": true }),
                )
                .await?;
            console.info(
                "The Stripe webhook was disabled as requested. You may enable the webhook via the Stripe dashboard when needed.",
            );
        }

        Ok(())
    }
}
