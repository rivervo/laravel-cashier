//! Stripe Checkout, the counterpart of `Laravel\Cashier\Checkout` and `CheckoutBuilder`.

use std::future::Future;
use std::pin::Pin;

use laravel::http::{IntoResponse, Redirect, Response};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::billable::Billable;
use crate::invoice::automatic_tax;
use crate::stripe::{merge, object};
use crate::{Cashier, config, text};

type CustomerFuture<'a> = Pin<Box<dyn Future<Output = laravel::Result<String>> + Send + 'a>>;
type ResolveCustomer<'a> = Box<dyn FnOnce(Value) -> CustomerFuture<'a> + Send + 'a>;

/// A Stripe Checkout session.
///
/// Return it from a handler to redirect the customer to Checkout with a `303`, like PHP's
/// `Responsable` implementation. It serializes as the session itself.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Checkout {
    session: Value,
}

impl Checkout {
    /// Wrap a Stripe Checkout session.
    pub fn new(session: Value) -> Self {
        Self { session }
    }

    /// Start a Checkout session for a guest, without a customer.
    pub fn guest() -> CheckoutBuilder<'static> {
        CheckoutBuilder::guest()
    }

    /// Start a Checkout session for the billable model, creating its Stripe customer if needed.
    pub fn customer<B: Billable>(owner: &mut B) -> CheckoutBuilder<'_> {
        CheckoutBuilder::customer(owner)
    }

    /// The session's ID.
    pub fn id(&self) -> &str {
        text(&self.session, "id").unwrap_or_default()
    }

    /// The URL to redirect the customer to.
    pub fn url(&self) -> Option<&str> {
        text(&self.session, "url")
    }

    /// A `303` redirect to Checkout.
    pub fn redirect(&self) -> Redirect {
        Redirect::to(self.url().unwrap_or_default()).status(303)
    }

    /// The Stripe Checkout session.
    pub fn as_stripe_checkout_session(&self) -> &Value {
        &self.session
    }
}

impl std::ops::Index<&str> for Checkout {
    type Output = Value;

    /// A field of the session, like PHP's `$checkout->client_secret`.
    fn index(&self, key: &str) -> &Value {
        &self.session[key]
    }
}

impl IntoResponse for Checkout {
    fn into_response(self) -> Response {
        self.redirect().into_response()
    }
}

/// Line items for a Checkout session: price IDs, price IDs with quantities, or full line items,
/// like PHP's `checkout('price_a')`, `checkout(['price_a' => 2])`, and
/// `checkout([['price' => 'price_a', 'quantity' => 2]])`.
#[derive(Debug, Clone, Default)]
pub struct LineItems(pub Vec<Value>);

impl From<&str> for LineItems {
    fn from(price: &str) -> Self {
        Self(vec![json!({ "price": price, "quantity": 1 })])
    }
}

impl From<Vec<&str>> for LineItems {
    fn from(prices: Vec<&str>) -> Self {
        Self(
            prices
                .into_iter()
                .map(|price| json!({ "price": price, "quantity": 1 }))
                .collect(),
        )
    }
}

impl<const N: usize> From<[&str; N]> for LineItems {
    fn from(prices: [&str; N]) -> Self {
        Self(
            prices
                .iter()
                .map(|price| json!({ "price": price, "quantity": 1 }))
                .collect(),
        )
    }
}

impl From<Vec<(&str, i64)>> for LineItems {
    fn from(prices: Vec<(&str, i64)>) -> Self {
        Self(
            prices
                .into_iter()
                .map(|(price, quantity)| json!({ "price": price, "quantity": quantity }))
                .collect(),
        )
    }
}

impl From<Value> for LineItems {
    /// A price ID, a list of price IDs or line items, or an object of price IDs and quantities.
    fn from(value: Value) -> Self {
        let item = |item: Value| match item {
            Value::String(price) => json!({ "price": price, "quantity": 1 }),
            Value::Object(mut map) => {
                map.entry("quantity").or_insert(json!(1));
                Value::Object(map)
            }
            other => other,
        };

        match value {
            Value::Array(items) => Self(items.into_iter().map(item).collect()),
            Value::Object(prices) => Self(
                prices
                    .into_iter()
                    .map(|(price, quantity)| json!({ "price": price, "quantity": quantity }))
                    .collect(),
            ),
            Value::Null => Self::default(),
            other => Self(vec![item(other)]),
        }
    }
}

/// Builds a Checkout session, with coupons, promotion codes, and taxes.
#[must_use = "a Checkout builder does nothing until `create` is awaited"]
pub struct CheckoutBuilder<'a> {
    customer: Option<ResolveCustomer<'a>>,
    pub(crate) coupon: Option<String>,
    pub(crate) promotion_code: Option<String>,
    pub(crate) allow_promotion_codes: bool,
    pub(crate) customer_ip_address: Option<String>,
    pub(crate) estimation_billing_address: Option<Value>,
    pub(crate) collect_tax_ids: bool,
}

impl std::fmt::Debug for CheckoutBuilder<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CheckoutBuilder")
            .field("customer", &self.customer.is_some())
            .field("coupon", &self.coupon)
            .field("promotion_code", &self.promotion_code)
            .field("allow_promotion_codes", &self.allow_promotion_codes)
            .finish_non_exhaustive()
    }
}

impl CheckoutBuilder<'static> {
    /// A builder for a guest checkout.
    pub fn guest() -> Self {
        Self::empty()
    }
}

impl<'a> CheckoutBuilder<'a> {
    fn empty() -> Self {
        Self {
            customer: None,
            coupon: None,
            promotion_code: None,
            allow_promotion_codes: false,
            customer_ip_address: None,
            estimation_billing_address: None,
            collect_tax_ids: false,
        }
    }
}

impl<'a> CheckoutBuilder<'a> {
    /// A builder for the billable model's checkout.
    pub fn customer<B: Billable>(owner: &'a mut B) -> Self {
        let mut builder = Self::empty();
        builder.customer = Some(Box::new(move |options| {
            Box::pin(async move {
                let customer = owner.create_or_get_stripe_customer(options).await?;
                Ok(text(&customer, "id").unwrap_or_default().to_owned())
            })
        }));
        builder
    }

    /// Apply a coupon.
    pub fn with_coupon(mut self, coupon: impl Into<String>) -> Self {
        self.coupon = Some(coupon.into());
        self
    }

    /// Apply a promotion code.
    pub fn with_promotion_code(mut self, promotion_code: impl Into<String>) -> Self {
        self.promotion_code = Some(promotion_code.into());
        self
    }

    /// Let the customer enter promotion codes on the Checkout page.
    pub fn allow_promotion_codes(mut self) -> Self {
        self.allow_promotion_codes = true;
        self
    }

    /// Estimate taxes from the customer's IP address.
    pub fn with_tax_ip_address(mut self, ip_address: impl Into<String>) -> Self {
        self.customer_ip_address = Some(ip_address.into());
        self
    }

    /// Estimate taxes from the customer's address.
    pub fn with_tax_address(mut self, country: &str, postal_code: Option<&str>, state: Option<&str>) -> Self {
        self.estimation_billing_address = Some(tax_address(country, postal_code, state));
        self
    }

    /// Collect the customer's tax ID on the Checkout page.
    pub fn collect_tax_ids(mut self) -> Self {
        self.collect_tax_ids = true;
        self
    }

    fn discounts(&self) -> Option<Value> {
        let mut discounts = Vec::new();
        if let Some(coupon) = &self.coupon {
            discounts.push(json!({ "coupon": coupon }));
        }
        if let Some(code) = &self.promotion_code {
            discounts.push(json!({ "promotion_code": code }));
        }
        (!discounts.is_empty()).then(|| Value::Array(discounts))
    }

    /// The session parameters the builder adds to `items` and `session_options`.
    pub(crate) fn payload(&self, items: LineItems) -> Map<String, Value> {
        let mut payload = Map::new();
        if self.allow_promotion_codes {
            payload.insert("allow_promotion_codes".into(), json!(true));
        }
        if let Some(tax) = automatic_tax(
            self.customer_ip_address.as_deref(),
            self.estimation_billing_address.as_ref(),
        ) {
            payload.insert("automatic_tax".into(), tax);
        }
        if let Some(discounts) = self.discounts() {
            payload.insert("discounts".into(), discounts);
        }
        if !items.0.is_empty() {
            payload.insert("line_items".into(), Value::Array(items.0));
        }
        if config::config().calculates_taxes || self.collect_tax_ids {
            payload.insert("tax_id_collection".into(), json!({ "enabled": true }));
        }
        payload
    }

    /// Create the Checkout session for `items`, with extra session parameters and the options
    /// for creating the customer.
    pub async fn create(
        self,
        items: impl Into<LineItems>,
        session_options: Value,
        customer_options: Value,
    ) -> laravel::Result<Checkout> {
        let payload = self.payload(items.into());
        let data = merge(Value::Object(payload), session_options);
        create_session(self.customer, data, customer_options).await
    }
}

/// The estimation address for tax calculations.
pub(crate) fn tax_address(country: &str, postal_code: Option<&str>, state: Option<&str>) -> Value {
    let mut address = Map::new();
    address.insert("country".into(), json!(country));
    if let Some(postal_code) = postal_code.filter(|code| !code.is_empty()) {
        address.insert("postal_code".into(), json!(postal_code));
    }
    if let Some(state) = state.filter(|state| !state.is_empty()) {
        address.insert("state".into(), json!(state));
    }
    Value::Object(address)
}

/// Create a Checkout session, the counterpart of PHP's `Checkout::create`.
async fn create_session(
    customer: Option<ResolveCustomer<'_>>,
    session_options: Value,
    customer_options: Value,
) -> laravel::Result<Checkout> {
    let mut data = object(merge(json!({ "mode": "payment" }), session_options));

    if let Some(customer) = customer {
        let id = customer(customer_options).await?;
        data.insert("customer".into(), json!(id));
    }

    if data.contains_key("customer") && field(&data, "tax_id_collection")["enabled"].as_bool().unwrap_or(false) {
        data.entry("billing_address_collection").or_insert(json!("required"));
        let update = data.entry("customer_update").or_insert(json!({}));
        if let Value::Object(update) = update {
            update.insert("name".into(), json!("auto"));
        }
    }

    let mode = field(&data, "mode").as_str().unwrap_or_default().to_owned();
    if mode == "payment" && field(&data, "invoice_creation")["enabled"].as_bool().unwrap_or(false) {
        set_path(
            &mut data,
            &["invoice_creation", "invoice_data", "metadata", "is_on_session_checkout"],
            json!(true),
        );
    } else if mode == "subscription" {
        set_path(
            &mut data,
            &["subscription_data", "metadata", "is_on_session_checkout"],
            json!(true),
        );
    }

    let home = home_url();
    let ui_mode = data.get("ui_mode").and_then(Value::as_str).map(str::to_owned);
    if ui_mode
        .as_deref()
        .is_some_and(|mode| matches!(mode, "embedded" | "embedded_page" | "custom" | "elements"))
    {
        data.entry("return_url").or_insert_with(|| json!(home));
        if data.get("redirect_on_completion").and_then(Value::as_str) == Some("never") {
            data.remove("return_url");
        }
    } else {
        data.entry("success_url")
            .or_insert_with(|| json!(format!("{home}?checkout=success")));
        data.entry("cancel_url")
            .or_insert_with(|| json!(format!("{home}?checkout=cancelled")));
    }

    if let Some(ui_mode) = ui_mode {
        data.insert("ui_mode".into(), json!(transform_ui_mode(&ui_mode)));
    }

    let session = Cashier::stripe()
        .post("/v1/checkout/sessions", Value::Object(data))
        .await?;
    Ok(Checkout::new(session))
}

/// Rename Checkout's UI modes for Stripe's `dahlia` API versions.
fn transform_ui_mode(mode: &str) -> &str {
    match mode {
        "hosted" => "hosted_page",
        "embedded" => "embedded_page",
        "custom" => "elements",
        other => other,
    }
}

/// The application's home URL, which PHP Cashier takes from the `home` route.
fn home_url() -> String {
    laravel::config().app.url.to_string().trim_end_matches('/').to_owned()
}

fn field<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&Value::Null)
}

fn set_path(map: &mut Map<String, Value>, path: &[&str], value: Value) {
    let (last, parents) = path.split_last().expect("the path has a key");
    let mut current = map;
    for key in parents {
        let entry = current.entry(key.to_string()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        current = entry.as_object_mut().expect("the entry is an object");
    }
    current.insert(last.to_string(), value);
}
