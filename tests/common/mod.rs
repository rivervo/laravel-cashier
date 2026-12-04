#![allow(dead_code)]

use laravel::foundation::ApplicationBuilder;
use laravel::mail::Address;
use laravel::model::{create, model};
use laravel::notification::ReceivesMail;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_cashier::CashierServiceProvider;

pub const WEBHOOK_SECRET: &str = "whsec_test_secret";

#[model]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub stripe_id: Option<String>,
    pub pm_type: Option<String>,
    pub pm_last_four: Option<String>,
    pub trial_ends_at: Option<Timestamp>,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}

laravel_cashier::billable!(User);

impl ReceivesMail for User {
    fn mail_address(&self) -> Option<Address> {
        Some(Address::new(&self.email))
    }
}

pub fn configure() -> ApplicationBuilder {
    configure_with(CashierServiceProvider::<User>::new())
}

laravel::db::migrations!(fn migrations = "tests/fixtures/migrations");

pub fn configure_with(provider: CashierServiceProvider<User>) -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("DATABASE_URL", "sqlite::memory:"),
            ("APP_URL", "https://example.test"),
            ("STRIPE_SECRET", "sk_test_cashier"),
            ("STRIPE_API_BASE", "https://api.stripe.com"),
            ("STRIPE_WEBHOOK_SECRET", ""),
        ])
        .with_providers(move |providers| {
            providers.add(provider);
        })
        .with_migrations(migrations())
        .refresh_database()
}

pub fn create() -> Application {
    configure().create()
}

pub fn with_webhook_secret() -> Application {
    configure().with_env("STRIPE_WEBHOOK_SECRET", WEBHOOK_SECRET).create()
}

pub async fn user(stripe_id: Option<&str>) -> laravel::Result<User> {
    let email = format!("{}@example.test", laravel::str::uuid());
    let user = create!(User {
        name: "Taylor Otwell",
        email,
    })
    .await?;

    let mut user = user;
    if let Some(stripe_id) = stripe_id {
        user.update().stripe_id(stripe_id.to_owned()).await?;
    }
    Ok(user)
}
