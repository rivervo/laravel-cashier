//! Cashier's configuration section, read from the environment like PHP Cashier's
//! `config/cashier.php`.

use std::fmt;

use laravel::config::Section;

/// The Stripe API's base URL, which Stripe's own SDKs use by default.
pub const DEFAULT_API_BASE: &str = "https://api.stripe.com";

/// Cashier's settings.
///
/// Every field reads the same environment variable as PHP Cashier. Applications may change any
/// field in `src/app.rs` with `config.section_mut::<CashierConfig>()`.
#[derive(Clone, Section)]
pub struct CashierConfig {
    /// The publishable key, which Stripe.js uses in the browser.
    #[env("STRIPE_KEY")]
    pub key: Option<String>,

    /// The secret key, which Cashier sends with every API request.
    #[env("STRIPE_SECRET")]
    pub secret: Option<String>,

    /// The path that Cashier's routes, such as the webhook, are served under.
    #[env("CASHIER_PATH", default = "stripe")]
    pub path: String,

    /// The webhook endpoint's signing secret. When it is set, every webhook request must carry a
    /// valid `Stripe-Signature` header.
    #[env("STRIPE_WEBHOOK_SECRET")]
    pub webhook_secret: Option<String>,

    /// How many seconds a signed webhook's timestamp may differ from the current time.
    #[env("STRIPE_WEBHOOK_TOLERANCE", default = 300)]
    pub webhook_tolerance: i64,

    /// The events that `cashier:webhook` subscribes the new webhook endpoint to.
    #[section(default = crate::webhook::default_events())]
    pub webhook_events: Vec<String>,

    /// The default currency of charges, invoices, and Checkout sessions.
    #[env("CASHIER_CURRENCY", default = "usd")]
    pub currency: String,

    /// The locale that money amounts are formatted in.
    #[env("CASHIER_CURRENCY_LOCALE", default = "en")]
    pub currency_locale: String,

    /// The base URL of the Stripe API, such as `http://localhost:12111` for `stripe-mock`.
    ///
    /// PHP Cashier sets this with `Cashier::$apiBaseUrl`.
    #[env("STRIPE_API_BASE", default = "https://api.stripe.com")]
    pub api_base: String,

    /// Whether Cashier registers its webhook route. See [`ignore_routes`](Self::ignore_routes).
    #[section(default = true)]
    pub registers_routes: bool,

    /// Whether Cashier registers its migrations. See [`ignore_migrations`](Self::ignore_migrations).
    #[section(default = true)]
    pub registers_migrations: bool,

    /// Whether `past_due` subscriptions count as inactive.
    #[section(default = true)]
    pub deactivate_past_due: bool,

    /// Whether `incomplete` subscriptions count as inactive.
    #[section(default = true)]
    pub deactivate_incomplete: bool,

    /// Whether Stripe Tax calculates taxes for new subscriptions, invoices, and Checkout sessions.
    #[section(default = false)]
    pub calculates_taxes: bool,

    /// Whether the `invoice.payment_action_required` webhook notifies the customer, PHP's
    /// `payment_notification`. Any value other than an empty one, `false`, or `0` turns it on;
    /// the provider's [`with_payment_notifications`](crate::CashierServiceProvider::with_payment_notifications)
    /// says how to notify.
    #[env("CASHIER_PAYMENT_NOTIFICATION")]
    pub payment_notification: Option<String>,

    /// The log channel that Stripe API errors are reported under, PHP's `logger`. When it's set,
    /// each failed request is logged at the `error` level on the `laravel_cashier::stripe` target
    /// with a `channel` field.
    #[env("CASHIER_LOGGER")]
    pub logger: Option<String>,

    /// The paper size of invoice PDFs: `letter`, `legal`, or `A4`.
    #[env("CASHIER_PAPER", default = "letter")]
    pub paper: String,

    /// Whether invoice PDFs may load remote resources, PHP's `remote_enabled`.
    #[env("CASHIER_REMOTE_ENABLED", default = false)]
    pub remote_enabled: bool,
}

impl CashierConfig {
    /// Don't register Cashier's webhook route, so the application can register its own.
    pub fn ignore_routes(&mut self) -> &mut Self {
        self.registers_routes = false;
        self
    }

    /// Don't register Cashier's migrations, so the application can create the tables itself,
    /// such as for a billable model other than `User` or a key that isn't an integer.
    pub fn ignore_migrations(&mut self) -> &mut Self {
        self.registers_migrations = false;
        self
    }

    /// Keep `past_due` subscriptions active.
    pub fn keep_past_due_subscriptions_active(&mut self) -> &mut Self {
        self.deactivate_past_due = false;
        self
    }

    /// Keep `incomplete` subscriptions active.
    pub fn keep_incomplete_subscriptions_active(&mut self) -> &mut Self {
        self.deactivate_incomplete = false;
        self
    }

    /// Let Stripe Tax calculate taxes automatically.
    pub fn calculate_taxes(&mut self) -> &mut Self {
        self.calculates_taxes = true;
        self
    }

    /// Whether the payment notification is turned on.
    pub fn sends_payment_notifications(&self) -> bool {
        self.payment_notification
            .as_deref()
            .is_some_and(|value| !matches!(value.trim(), "" | "false" | "0" | "null"))
    }

    /// The URI of the payment page for a PaymentIntent, such as `/stripe/payment/pi_123`.
    pub fn payment_path(&self, id: &str) -> String {
        format!(
            "/{}/payment/{}",
            self.path.trim_matches('/'),
            crate::stripe::segment(id)
        )
    }

    /// The webhook route's URI, such as `/stripe/webhook`.
    pub fn webhook_path(&self) -> String {
        format!("/{}/webhook", self.path.trim_matches('/'))
    }
}

impl fmt::Debug for CashierConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = |value: &Option<String>| value.as_ref().map(|_| "[redacted]");

        formatter
            .debug_struct("CashierConfig")
            .field("key", &self.key)
            .field("secret", &redacted(&self.secret))
            .field("path", &self.path)
            .field("webhook_secret", &redacted(&self.webhook_secret))
            .field("webhook_tolerance", &self.webhook_tolerance)
            .field("webhook_events", &self.webhook_events)
            .field("currency", &self.currency)
            .field("currency_locale", &self.currency_locale)
            .field("api_base", &self.api_base)
            .field("registers_routes", &self.registers_routes)
            .field("registers_migrations", &self.registers_migrations)
            .field("deactivate_past_due", &self.deactivate_past_due)
            .field("deactivate_incomplete", &self.deactivate_incomplete)
            .field("calculates_taxes", &self.calculates_taxes)
            .field("payment_notification", &self.payment_notification)
            .field("logger", &self.logger)
            .field("paper", &self.paper)
            .field("remote_enabled", &self.remote_enabled)
            .finish()
    }
}

/// The current Cashier configuration.
pub(crate) fn config() -> CashierConfig {
    let config = laravel::config();
    config.section::<CashierConfig>().clone()
}
