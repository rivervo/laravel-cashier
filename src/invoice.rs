//! Invoices, the counterpart of `Laravel\Cashier\Invoice` and `InvoiceLineItem`.

use laravel::db::Condition;
use laravel::time::Timestamp;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::billable::Billable;
use crate::errors::{IncompletePayment, InvalidInvoice, StripeError};
use crate::invoice_payment::InvoicePayment;
use crate::line_item::InvoiceLineItem;
use crate::payment::Payment;
use crate::promotion::Discount;
use crate::stripe::{merge, segment};
use crate::subscription::{Subscription, is_invalid_request, unix_field};
use crate::tax::{Tax, tax_rate};
use crate::{Cashier, config, id_of, text};

/// A Stripe invoice of the billable model's customer.
///
/// It serializes as the Stripe invoice itself. PHP Cashier's PDF rendering (`view`, `pdf`,
/// `download`) isn't ported; Stripe's own PDF is at
/// `invoice.as_stripe_invoice()["invoice_pdf"]`.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Invoice {
    invoice: Value,
    #[serde(skip)]
    owner: String,
}

impl Invoice {
    /// Wrap an invoice of the customer `owner`, or return [`InvalidInvoice`] when it belongs to
    /// another customer.
    pub fn new(owner: impl Into<String>, invoice: Value) -> laravel::Result<Self> {
        let owner = owner.into();
        if id_of(&invoice["customer"]) != Some(owner.as_str()) {
            return Err(InvalidInvoice {
                invoice: text(&invoice, "id").unwrap_or_default().to_owned(),
                owner,
            }
            .into());
        }

        Ok(Self { invoice, owner })
    }

    fn format(&self, amount: i64) -> String {
        Cashier::format_amount(amount, text(&self.invoice, "currency"), None)
    }

    fn amount(&self, key: &str) -> i64 {
        self.invoice[key].as_i64().unwrap_or_default()
    }

    fn path(&self) -> String {
        format!("/v1/invoices/{}", segment(self.id()))
    }

    /// The invoice's ID.
    pub fn id(&self) -> &str {
        text(&self.invoice, "id").unwrap_or_default()
    }

    /// When the invoice was created.
    pub fn date(&self) -> Option<Timestamp> {
        unix_field(&self.invoice, "created")
    }

    /// When the invoice is due, if it has a due date.
    pub fn due_date(&self) -> Option<Timestamp> {
        unix_field(&self.invoice, "due_date")
    }

    /// The formatted total, including the starting balance.
    pub fn total(&self) -> String {
        self.format(self.raw_total())
    }

    /// The total, including the starting balance.
    pub fn raw_total(&self) -> i64 {
        self.amount("total") + self.raw_starting_balance()
    }

    /// The formatted total, without the starting balance.
    pub fn real_total(&self) -> String {
        self.format(self.raw_real_total())
    }

    /// The total, without the starting balance.
    pub fn raw_real_total(&self) -> i64 {
        self.amount("total")
    }

    /// The formatted subtotal.
    pub fn subtotal(&self) -> String {
        self.format(self.amount("subtotal"))
    }

    /// The formatted amount due.
    pub fn amount_due(&self) -> String {
        self.format(self.raw_amount_due())
    }

    /// The amount due.
    pub fn raw_amount_due(&self) -> i64 {
        self.amount("amount_due")
    }

    /// The formatted amount paid.
    pub fn amount_paid(&self) -> String {
        self.format(self.raw_amount_paid())
    }

    /// The amount paid.
    pub fn raw_amount_paid(&self) -> i64 {
        self.amount("amount_paid")
    }

    /// Whether the customer had a credit balance when the invoice was created.
    pub fn has_starting_balance(&self) -> bool {
        self.raw_starting_balance() < 0
    }

    /// The formatted starting balance.
    pub fn starting_balance(&self) -> String {
        self.format(self.raw_starting_balance())
    }

    /// The starting balance.
    pub fn raw_starting_balance(&self) -> i64 {
        self.amount("starting_balance")
    }

    /// Whether the invoice has an ending balance.
    pub fn has_ending_balance(&self) -> bool {
        !self.invoice["ending_balance"].is_null()
    }

    /// The formatted ending balance.
    pub fn ending_balance(&self) -> String {
        self.format(self.raw_ending_balance())
    }

    /// The ending balance.
    pub fn raw_ending_balance(&self) -> i64 {
        self.amount("ending_balance")
    }

    /// Whether the invoice applied some of the customer's balance.
    pub fn has_applied_balance(&self) -> bool {
        self.raw_applied_balance() < 0
    }

    /// The formatted balance the invoice applied.
    pub fn applied_balance(&self) -> String {
        self.format(self.raw_applied_balance())
    }

    /// The balance the invoice applied.
    pub fn raw_applied_balance(&self) -> i64 {
        if !self.has_starting_balance() {
            return 0;
        }
        self.raw_starting_balance() - self.raw_ending_balance()
    }

    /// Whether the invoice has discounts.
    pub fn has_discount(&self) -> bool {
        self.invoice["discounts"]
            .as_array()
            .is_some_and(|discounts| !discounts.is_empty())
    }

    /// The invoice's discounts, loading them from Stripe when the invoice holds only their IDs.
    pub async fn discounts(&mut self) -> laravel::Result<Vec<Discount>> {
        if self.invoice["discounts"]
            .as_array()
            .and_then(|discounts| discounts.first())
            .is_some_and(Value::is_string)
        {
            self.refresh(&["discounts"]).await?;
        }

        Ok(self.invoice["discounts"]
            .as_array()
            .map(|discounts| discounts.iter().cloned().map(Discount::new).collect())
            .unwrap_or_default())
    }

    /// The formatted amount a discount took off.
    pub fn discount_for(&self, discount: &Discount) -> Option<String> {
        self.raw_discount_for(discount).map(|amount| self.format(amount))
    }

    /// The amount a discount took off.
    pub fn raw_discount_for(&self, discount: &Discount) -> Option<i64> {
        self.invoice["total_discount_amounts"]
            .as_array()?
            .iter()
            .find(|amount| id_of(&amount["discount"]) == Some(discount.id()))
            .and_then(|amount| amount["amount"].as_i64())
    }

    /// The formatted total of the invoice's discounts.
    pub fn discount(&self) -> String {
        self.format(self.raw_discount())
    }

    /// The total of the invoice's discounts.
    pub fn raw_discount(&self) -> i64 {
        self.invoice["total_discount_amounts"]
            .as_array()
            .map(|amounts| amounts.iter().filter_map(|amount| amount["amount"].as_i64()).sum())
            .unwrap_or_default()
    }

    /// The formatted total of the invoice's taxes.
    pub fn tax(&self) -> String {
        self.format(self.raw_tax())
    }

    /// The total of the invoice's taxes.
    pub fn raw_tax(&self) -> i64 {
        self.invoice["total_taxes"]
            .as_array()
            .map(|taxes| taxes.iter().filter_map(|tax| tax["amount"].as_i64()).sum())
            .unwrap_or_default()
    }

    /// Whether the invoice charges the customer's payment method automatically.
    pub fn charges_automatically(&self) -> bool {
        text(&self.invoice, "collection_method") == Some("charge_automatically")
    }

    /// Whether the invoice is sent to the customer to pay.
    pub fn sends_invoice(&self) -> bool {
        text(&self.invoice, "collection_method") == Some("send_invoice")
    }

    /// The invoice's line items, loaded from Stripe.
    pub async fn invoice_line_items(&self, params: Value) -> laravel::Result<Vec<InvoiceLineItem>> {
        let mut params = merge(json!({ "expand": [] }), params);
        if let Some(expand) = params["expand"].as_array_mut()
            && !expand.iter().any(|field| field == "data.price")
        {
            expand.push(json!("data.price"));
        }

        let lines = Cashier::stripe().get(&format!("{}/lines", self.path()), params).await?;

        Ok(lines["data"]
            .as_array()
            .map(|lines| {
                lines
                    .iter()
                    .cloned()
                    .map(|line| InvoiceLineItem::of_invoice(&self.invoice, line))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The line items for one-off invoice items.
    pub async fn invoice_items(&self) -> laravel::Result<Vec<InvoiceLineItem>> {
        let items = self.invoice_line_items(json!({})).await?;
        Ok(items.into_iter().filter(InvoiceLineItem::is_invoice_item).collect())
    }

    /// The line items for subscriptions.
    pub async fn subscriptions(&self) -> laravel::Result<Vec<InvoiceLineItem>> {
        let items = self.invoice_line_items(json!({})).await?;
        Ok(items.into_iter().filter(InvoiceLineItem::is_subscription).collect())
    }

    /// Reload the invoice from Stripe, with the given fields expanded.
    pub async fn refresh(&mut self, expand: &[&str]) -> laravel::Result<()> {
        self.invoice = Cashier::stripe().get(&self.path(), json!({ "expand": expand })).await?;
        Ok(())
    }

    async fn action(&mut self, action: &str, options: Value) -> laravel::Result<&mut Self> {
        self.invoice = Cashier::stripe()
            .post(&format!("{}/{action}", self.path()), options)
            .await?;
        Ok(self)
    }

    /// Finalize a draft invoice.
    pub async fn finalize(&mut self, options: Value) -> laravel::Result<&mut Self> {
        self.action("finalize", options).await
    }

    /// Pay the invoice.
    pub async fn pay(&mut self, options: Value) -> laravel::Result<&mut Self> {
        self.action("pay", options).await
    }

    /// Send the invoice to the customer.
    pub async fn send(&mut self, options: Value) -> laravel::Result<&mut Self> {
        self.action("send", options).await
    }

    /// Void the invoice.
    pub async fn void(&mut self, options: Value) -> laravel::Result<&mut Self> {
        self.action("void", options).await
    }

    /// Mark the invoice as uncollectible.
    pub async fn mark_uncollectible(&mut self, options: Value) -> laravel::Result<&mut Self> {
        self.action("mark_uncollectible", options).await
    }

    /// Delete a draft invoice.
    pub async fn delete(&mut self, options: Value) -> laravel::Result<&mut Self> {
        self.invoice = Cashier::stripe().delete(&self.path(), options).await?;
        Ok(self)
    }

    /// Apply a coupon to the invoice.
    pub async fn apply_coupon(&mut self, coupon: &str, options: Value) -> laravel::Result<&mut Self> {
        let options = merge(json!({ "discounts": [{ "coupon": coupon }] }), options);
        self.invoice = Cashier::stripe().post(&self.path(), options).await?;
        Ok(self)
    }

    /// Replace the invoice's discounts with one discount, such as `{"promotion_code": ".."}`.
    pub async fn apply_discount(&mut self, discount: Value) -> laravel::Result<&mut Self> {
        self.invoice = Cashier::stripe()
            .post(&self.path(), json!({ "discounts": [discount] }))
            .await?;
        Ok(self)
    }

    /// Whether the invoice is a draft.
    pub fn is_draft(&self) -> bool {
        text(&self.invoice, "status") == Some("draft")
    }

    /// Whether the invoice is open.
    pub fn is_open(&self) -> bool {
        text(&self.invoice, "status") == Some("open")
    }

    /// Whether the invoice is paid.
    pub fn is_paid(&self) -> bool {
        text(&self.invoice, "status") == Some("paid")
    }

    /// Whether the invoice is uncollectible.
    pub fn is_uncollectible(&self) -> bool {
        text(&self.invoice, "status") == Some("uncollectible")
    }

    /// Whether the invoice is void.
    pub fn is_void(&self) -> bool {
        text(&self.invoice, "status") == Some("void")
    }

    /// The invoice's payments, loaded from Stripe.
    pub async fn payments(&self) -> laravel::Result<Vec<InvoicePayment>> {
        invoice_payments(json!({ "invoice": self.id() })).await
    }

    /// The client secret for confirming the invoice's payment.
    pub fn confirmation_secret(&self) -> Option<&str> {
        text(&self.invoice["confirmation_secret"], "client_secret")
    }

    /// The invoice's parent: the subscription or quote it was created for.
    pub fn parent(&self) -> Option<&Value> {
        self.invoice.get("parent").filter(|parent| parent.is_object())
    }

    /// The subscription details, when a subscription created the invoice.
    pub fn subscription_details(&self) -> Option<&Value> {
        self.parent()
            .filter(|parent| text(parent, "type") == Some("subscription_details"))
            .map(|parent| &parent["subscription_details"])
    }

    /// The ID of the subscription that created the invoice.
    pub fn subscription_id(&self) -> Option<&str> {
        self.subscription_details()
            .and_then(|details| id_of(&details["subscription"]))
    }

    /// The proration date of the subscription change that created the invoice.
    pub fn subscription_proration_date(&self) -> Option<i64> {
        self.subscription_details()
            .and_then(|details| details["subscription_proration_date"].as_i64())
    }

    /// The ID of the quote that created the invoice.
    pub fn quote_id(&self) -> Option<&str> {
        self.parent()
            .filter(|parent| text(parent, "type") == Some("quote_details"))
            .and_then(|parent| id_of(&parent["quote_details"]["quote"]))
    }

    /// The account's tax IDs on the invoice.
    pub fn account_tax_ids(&self) -> Vec<Value> {
        self.invoice["account_tax_ids"].as_array().cloned().unwrap_or_default()
    }

    /// The customer's tax IDs on the invoice.
    pub fn customer_tax_ids(&self) -> Vec<Value> {
        self.invoice["customer_tax_ids"].as_array().cloned().unwrap_or_default()
    }

    /// Whether the customer is tax exempt.
    pub fn is_tax_exempt(&self) -> bool {
        text(&self.invoice, "customer_tax_exempt") == Some("exempt")
    }

    /// Whether the customer isn't tax exempt.
    pub fn is_not_tax_exempt(&self) -> bool {
        text(&self.invoice, "customer_tax_exempt") == Some("none")
    }

    /// Whether a reverse charge applies to the customer.
    pub fn reverse_charge_applies(&self) -> bool {
        text(&self.invoice, "customer_tax_exempt") == Some("reverse")
    }

    /// Whether any of the invoice's lines has taxes.
    pub async fn has_tax(&self) -> laravel::Result<bool> {
        let lines = self.invoice_line_items(json!({})).await?;
        Ok(lines
            .iter()
            .filter(|line| line.is_invoice_item() || line.is_subscription())
            .any(InvoiceLineItem::has_tax_rates))
    }

    /// The invoice's taxes, with their tax rates.
    pub async fn taxes(&self) -> laravel::Result<Vec<Tax>> {
        let currency = text(&self.invoice, "currency").unwrap_or_default().to_owned();
        let mut taxes = Vec::new();
        for tax in self.invoice["total_taxes"].as_array().into_iter().flatten() {
            let amount = tax["amount"].as_i64().unwrap_or_default();
            let rate = if text(tax, "type") == Some("tax_rate_details") {
                tax_rate(&tax["tax_rate_details"]).await
            } else {
                None
            };
            taxes.push(Tax::new(amount, currency.clone(), rate));
        }
        Ok(taxes)
    }

    /// Add a one-off item to this draft invoice for `owner`, the invoice's customer.
    pub async fn tab<B: Billable>(
        &mut self,
        owner: &B,
        description: &str,
        amount: i64,
        options: Value,
    ) -> laravel::Result<Value> {
        let options = merge(options, json!({ "invoice": self.id() }));
        let item = owner.tab(description, Some(amount), options).await?;
        self.refresh(&[]).await?;
        Ok(item)
    }

    /// Add an item for a price to this draft invoice for `owner`, the invoice's customer.
    pub async fn tab_price<B: Billable>(
        &mut self,
        owner: &B,
        price: &str,
        quantity: i64,
        options: Value,
    ) -> laravel::Result<Value> {
        let options = merge(options, json!({ "invoice": self.id() }));
        let item = owner.tab_price(price, quantity, options).await?;
        self.refresh(&[]).await?;
        Ok(item)
    }

    /// Render the invoice's receipt view, `cashier::invoice`, with extra data such as `vendor`,
    /// `product`, `street`, `location`, `phone`, `email`, `url`, `vendor_vat`, `header`, `id`,
    /// and `vat`, like PHP's `$invoice->view($data)`.
    pub async fn view(&self, data: Value) -> laravel::Result<String> {
        crate::receipt::render_view(self, data).await
    }

    /// Render the invoice as a PDF with the registered [`InvoiceRenderer`](crate::InvoiceRenderer).
    pub async fn pdf(&self, data: Value) -> laravel::Result<Vec<u8>> {
        crate::receipt::render_pdf(self, data).await
    }

    /// A download response of the invoice's PDF, named after `data["product"]` or the
    /// application, and the invoice's month and year.
    pub async fn download(&self, data: Value) -> laravel::Result<laravel::http::Response> {
        let mut filename = match data.get("product").and_then(Value::as_str) {
            Some(product) => product.to_owned(),
            None => crate::receipt::slug(&laravel::config().app.name),
        };
        if let Some(date) = self.date() {
            filename.push_str(&date.strftime("_%-m_%Y").to_string());
        }
        self.download_as(&filename, data).await
    }

    /// A download response of the invoice's PDF named `filename.pdf`.
    pub async fn download_as(&self, filename: &str, data: Value) -> laravel::Result<laravel::http::Response> {
        let pdf = self.pdf(data).await?;
        Ok(crate::receipt::download_response(filename, pdf))
    }

    /// The Stripe customer ID of the invoice's owner.
    pub fn owner_stripe_id(&self) -> &str {
        &self.owner
    }

    /// The Stripe invoice.
    pub fn as_stripe_invoice(&self) -> &Value {
        &self.invoice
    }
}

impl std::ops::Index<&str> for Invoice {
    type Output = Value;

    /// A field of the invoice, like PHP's `$invoice->number`.
    fn index(&self, key: &str) -> &Value {
        &self.invoice[key]
    }
}

/// The `automatic_tax` parameter, when Stripe Tax is enabled.
pub(crate) fn automatic_tax(customer_ip_address: Option<&str>, estimation_address: Option<&Value>) -> Option<Value> {
    let mut payload = Map::new();
    if let Some(ip) = customer_ip_address {
        payload.insert("customer_ip_address".into(), json!(ip));
    }
    if config::config().calculates_taxes {
        payload.insert("enabled".into(), json!(true));
    }
    if let Some(address) = estimation_address.filter(|address| address.as_object().is_some_and(|map| !map.is_empty())) {
        payload.insert("estimation_billing_address".into(), address.clone());
    }

    (!payload.is_empty()).then_some(Value::Object(payload))
}

fn with_automatic_tax(mut parameters: Map<String, Value>) -> Map<String, Value> {
    if let Some(tax) = automatic_tax(None, None) {
        parameters.insert("automatic_tax".into(), tax);
    }
    parameters
}

/// Preview the customer's upcoming invoice, of the newest active subscription that `owner`
/// selects when `options` don't name one.
pub(crate) async fn upcoming_invoice(
    customer: &str,
    owner: Option<Condition>,
    options: Value,
) -> laravel::Result<Option<Invoice>> {
    let mut defaults = with_automatic_tax(Map::new());
    defaults.insert("customer".into(), json!(customer));
    let mut parameters = merge(Value::Object(defaults), options);

    let has_details = [
        "subscription",
        "subscription_details",
        "schedule",
        "schedule_details",
        "invoice_items",
    ]
    .iter()
    .any(|key| !parameters[*key].is_null());

    if !has_details && let Some(owner) = owner {
        let active = Subscription::query()
            .filter(owner & Subscription::where_active())
            .order_by(Subscription::created_at.desc())
            .first()
            .await?;
        if let (Some(active), Some(map)) = (active, parameters.as_object_mut()) {
            map.insert("subscription".into(), json!(active.stripe_id));
        }
    }

    match Cashier::stripe().post("/v1/invoices/create_preview", parameters).await {
        Ok(invoice) => Ok(Some(Invoice::new(customer, invoice)?)),
        Err(error) if is_invalid_request(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The customer's invoices, only paid ones unless `include_pending`.
pub(crate) async fn list_invoices(
    customer: &str,
    include_pending: bool,
    parameters: Value,
) -> laravel::Result<Vec<Invoice>> {
    let parameters = merge(
        merge(json!({ "limit": 24 }), parameters),
        json!({ "customer": customer }),
    );
    let invoices = Cashier::stripe().get("/v1/invoices", parameters).await?;

    let mut list = Vec::new();
    for invoice in invoices["data"].as_array().into_iter().flatten() {
        let invoice = Invoice::new(customer, invoice.clone())?;
        if invoice.is_paid() || include_pending {
            list.push(invoice);
        }
    }
    Ok(list)
}

/// Create an invoice for the customer.
pub(crate) async fn create_invoice(customer: &str, options: Value) -> laravel::Result<Invoice> {
    let stripe = Cashier::stripe();
    let stripe_customer = stripe
        .get(&format!("/v1/customers/{}", segment(customer)), json!({}))
        .await?;
    let currency = text(&stripe_customer, "currency")
        .map(str::to_owned)
        .unwrap_or_else(|| config::config().currency);

    let mut defaults = with_automatic_tax(Map::new());
    defaults.insert("customer".into(), json!(customer));
    defaults.insert("currency".into(), json!(currency));

    let mut parameters = merge(Value::Object(defaults), options);
    if let Some(map) = parameters.as_object_mut() {
        if map
            .get("subscription")
            .is_some_and(|subscription| !subscription.is_null())
        {
            map.remove("currency");
        }
        if map.contains_key("subscription") {
            map.remove("pending_invoice_items_behavior");
        }
    }

    let invoice = stripe.post("/v1/invoices", parameters).await?;
    Invoice::new(customer, invoice)
}

/// Invoice the customer's pending items, then pay the invoice or send it.
pub(crate) async fn invoice_customer(customer: &str, options: Value) -> laravel::Result<Invoice> {
    let mut options = crate::stripe::object(options);
    let mut pay_options = Map::new();
    for key in ["forgive", "mandate", "off_session", "payment_method", "source"] {
        if let Some(value) = options.remove(key) {
            pay_options.insert(key.into(), value);
        }
    }

    let mut invoice = create_invoice(
        customer,
        merge(
            json!({ "pending_invoice_items_behavior": "include" }),
            Value::Object(options),
        ),
    )
    .await?;

    let result = if invoice.charges_automatically() {
        invoice.pay(Value::Object(pay_options)).await.map(|_| ())
    } else {
        invoice.send(json!({})).await.map(|_| ())
    };

    match result {
        Ok(()) => Ok(invoice),
        Err(error)
            if error
                .downcast_ref::<StripeError>()
                .is_some_and(StripeError::is_card_error) =>
        {
            invoice.refresh(&["payments"]).await?;
            let payments = invoice.invoice["payments"]["data"]
                .as_array()
                .cloned()
                .unwrap_or_default();

            if let Some(payment_intent) = payments
                .last()
                .and_then(|payment| id_of(&payment["payment"]["payment_intent"]))
            {
                let intent = Cashier::stripe()
                    .get(
                        &format!("/v1/payment_intents/{}", segment(payment_intent)),
                        json!({ "expand": ["invoice.subscription"] }),
                    )
                    .await?;
                Payment::new(intent)
                    .validate()
                    .map_err(|incomplete: IncompletePayment| -> laravel::Error { incomplete.into() })?;
            }

            Err(error)
        }
        Err(error) => Err(error),
    }
}

/// List invoice payments.
pub(crate) async fn invoice_payments(params: Value) -> laravel::Result<Vec<InvoicePayment>> {
    let payments = Cashier::stripe().get("/v1/invoice_payments", params).await?;
    Ok(payments["data"]
        .as_array()
        .map(|payments| payments.iter().cloned().map(InvoicePayment::new).collect())
        .unwrap_or_default())
}

/// Find one of the customer's invoices: `None` when Stripe doesn't have it, or
/// [`InvalidInvoice`] when it belongs to another customer.
pub(crate) async fn find_invoice(customer: &str, id: &str) -> laravel::Result<Option<Invoice>> {
    match Cashier::stripe()
        .get(&format!("/v1/invoices/{}", segment(id)), json!({}))
        .await
    {
        Ok(invoice) => Invoice::new(customer, invoice).map(Some),
        Err(error) if is_invalid_request(&error) => Ok(None),
        Err(error) => Err(error),
    }
}
