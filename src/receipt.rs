//! Invoice receipts: the `cashier::invoice` view and PDF rendering, the counterparts of PHP's
//! `Invoice::view`, `Invoice::pdf`, and the `InvoiceRenderer` contract.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use laravel::http::{IntoResponse, Response, StatusCode};
use serde_json::{Map, Value, json};

use crate::invoice::Invoice;
use crate::line_item::{formatted_date, percentage};
use crate::text;

/// A future returned by an [`InvoiceRenderer`].
pub type RenderFuture<'a> = Pin<Box<dyn Future<Output = laravel::Result<Vec<u8>>> + Send + 'a>>;

/// The options PHP Cashier passes to its invoice renderer: `config('cashier.invoices.options')`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceRenderOptions {
    /// The paper size: `letter`, `legal`, or `A4`.
    pub paper: String,
    /// Whether the renderer may load remote resources.
    pub remote_enabled: bool,
}

impl InvoiceRenderOptions {
    /// The options from [`CashierConfig`](crate::CashierConfig).
    pub fn from_config() -> Self {
        let config = crate::config::config();
        Self {
            paper: config.paper,
            remote_enabled: config.remote_enabled,
        }
    }

    /// The paper's width and height in millimeters.
    pub fn paper_size(&self) -> (f32, f32) {
        match self.paper.to_ascii_lowercase().as_str() {
            "a4" => (210.0, 297.0),
            "legal" => (215.9, 355.6),
            _ => (215.9, 279.4),
        }
    }
}

/// Renders invoices as PDFs, PHP Cashier's `InvoiceRenderer` contract.
///
/// With the `pdf` feature, Cashier registers [`PrintPdfInvoiceRenderer`]. Register your own in
/// `src/app.rs` to replace it:
///
/// ```ignore
/// use std::sync::Arc;
/// use laravel_cashier::InvoiceRenderer;
///
/// Application::configure()
///     .with_services(|app| {
///         app.instance_as::<dyn InvoiceRenderer>(Arc::new(MyRenderer));
///     })
/// ```
pub trait InvoiceRenderer: Send + Sync + 'static {
    /// Render the invoice with extra view data as a PDF.
    fn render<'a>(&'a self, invoice: &'a Invoice, data: Value, options: &'a InvoiceRenderOptions) -> RenderFuture<'a>;
}

/// Renders the `cashier::invoice` view with [printpdf](https://crates.io/crates/printpdf), a
/// pure-Rust HTML and CSS to PDF engine, the counterpart of PHP's `DompdfInvoiceRenderer`.
#[cfg(feature = "pdf")]
#[derive(Debug, Clone, Default)]
pub struct PrintPdfInvoiceRenderer {
    fonts: std::collections::BTreeMap<String, Vec<u8>>,
}

#[cfg(feature = "pdf")]
impl PrintPdfInvoiceRenderer {
    /// A renderer with printpdf's built-in fonts.
    pub fn new() -> Self {
        Self::default()
    }

    /// Embed a font, such as `DejaVu Sans`, which the invoice view asks for.
    pub fn with_font(mut self, family: impl Into<String>, bytes: Vec<u8>) -> Self {
        self.fonts.insert(family.into(), bytes);
        self
    }

    /// Render HTML as a PDF.
    pub fn render_html(&self, html: &str, options: &InvoiceRenderOptions) -> laravel::Result<Vec<u8>> {
        use std::collections::BTreeMap;

        use printpdf::{Base64OrRaw, GeneratePdfOptions, PdfDocument, PdfSaveOptions};

        let (width, height) = options.paper_size();
        let pdf_options = GeneratePdfOptions {
            page_width: Some(width),
            page_height: Some(height),
            ..Default::default()
        };
        let images = BTreeMap::new();
        let fonts: BTreeMap<String, Base64OrRaw> = self
            .fonts
            .iter()
            .map(|(family, bytes)| (family.clone(), Base64OrRaw::Raw(bytes.clone())))
            .collect();

        let mut warnings = Vec::new();
        let document = PdfDocument::from_html(&xhtml(html), &images, &fonts, &pdf_options, &mut warnings)
            .map_err(|error| laravel::abort_with(500, format!("The invoice can't be rendered as a PDF: {error}")))?;
        Ok(document.save(&PdfSaveOptions::default(), &mut warnings))
    }
}

#[cfg(feature = "pdf")]
impl InvoiceRenderer for PrintPdfInvoiceRenderer {
    fn render<'a>(&'a self, invoice: &'a Invoice, data: Value, options: &'a InvoiceRenderOptions) -> RenderFuture<'a> {
        Box::pin(async move {
            let html = invoice.view(data).await?;
            self.render_html(&html, options)
        })
    }
}

/// The view as XML, which printpdf's parser reads: without the doctype.
#[cfg(feature = "pdf")]
fn xhtml(html: &str) -> String {
    let trimmed = html.trim_start();
    match trimmed.strip_prefix("<!DOCTYPE html>") {
        Some(rest) => rest.to_owned(),
        None => trimmed.to_owned(),
    }
}

/// Render the invoice's PDF with the registered renderer.
pub(crate) async fn render_pdf(invoice: &Invoice, data: Value) -> laravel::Result<Vec<u8>> {
    let Ok(renderer) = laravel::resolve::<dyn InvoiceRenderer>().await else {
        return Err(laravel::abort_with(
            500,
            "No invoice renderer is registered. Enable laravel-cashier's `pdf` feature, or register an `InvoiceRenderer`.",
        ));
    };
    let options = InvoiceRenderOptions::from_config();
    renderer.render(invoice, data, &options).await
}

/// Register the default renderer, when the `pdf` feature is on.
pub(crate) fn default_renderer() -> Option<Arc<dyn InvoiceRenderer>> {
    #[cfg(feature = "pdf")]
    {
        Some(Arc::new(PrintPdfInvoiceRenderer::new()))
    }
    #[cfg(not(feature = "pdf"))]
    {
        None
    }
}

/// A PDF download response, with PHP Cashier's headers.
pub(crate) fn download_response(filename: &str, pdf: Vec<u8>) -> Response {
    let filename = filename.replace(['"', '\\', '\r', '\n'], "");
    (
        StatusCode::OK,
        [
            ("content-description", "File Transfer".to_owned()),
            (
                "content-disposition",
                format!("attachment; filename=\"{filename}.pdf\""),
            ),
            ("content-transfer-encoding", "binary".to_owned()),
            ("content-type", "application/pdf".to_owned()),
            ("x-vapor-base64-encode", "True".to_owned()),
        ],
        pdf,
    )
        .into_response()
}

/// A slug the way Laravel's `Str::slug` writes one: lowercase words joined by dashes.
pub(crate) fn slug(text: &str) -> String {
    let mut slug = String::new();
    for character in text.chars() {
        if character.is_alphanumeric() {
            slug.extend(character.to_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

/// Render the `cashier::invoice` view with the invoice's details and `data`.
pub(crate) async fn render_view(invoice: &Invoice, data: Value) -> laravel::Result<String> {
    let context = view_data(invoice, data).await?;
    Ok(laravel::view::view("cashier::invoice", context).render()?.into_string())
}

async fn view_data(invoice: &Invoice, data: Value) -> laravel::Result<Value> {
    let stripe = invoice.as_stripe_invoice();
    let has_tax = invoice.has_tax().await?;

    let mut items = Vec::new();
    for item in invoice.invoice_line_items(json!({})).await? {
        let inclusive = item.inclusive_tax_percentage().await;
        let exclusive = item.exclusive_tax_percentage().await;
        items.push(json!({
            "description": item.description(),
            "show_period": item.has_period() && !item.period_start_and_end_are_equal(),
            "start_date": item.start_date(),
            "end_date": item.end_date(),
            "quantity": item.quantity(),
            "unit_amount_excluding_tax": item.unit_amount_excluding_tax(),
            "inclusive_tax_percentage": (inclusive != 0.0).then(|| percentage(inclusive)),
            "exclusive_tax_percentage": (exclusive != 0.0).then(|| percentage(exclusive)),
            "has_both_inclusive_and_exclusive_tax": inclusive != 0.0 && exclusive != 0.0,
            "total": item.total(),
        }));
    }

    let mut discounts = Vec::new();
    if invoice.has_discount() {
        let mut invoice = invoice.clone();
        for discount in invoice.discounts().await? {
            let coupon = discount.coupon().await?;
            let label = if coupon.is_percentage() {
                format!(
                    "{} ({}% Off)",
                    coupon.name(),
                    percentage(coupon.percent_off().unwrap_or_default())
                )
            } else {
                format!("{} ({} Off)", coupon.name(), coupon.amount_off().unwrap_or_default())
            };
            discounts.push(json!({
                "label": label,
                "amount": invoice.discount_for(&discount).unwrap_or_default(),
            }));
        }
    }

    let mut taxes = Vec::new();
    for tax in invoice.taxes().await? {
        taxes.push(json!({
            "display_name": tax.field("display_name"),
            "jurisdiction": tax.field("jurisdiction"),
            "percentage": tax.field("percentage").and_then(Value::as_f64).map(percentage),
            "inclusive": tax.is_inclusive(),
            "amount": tax.amount(),
        }));
    }

    let tax_values = |ids: Vec<Value>| -> Vec<Value> { ids.iter().map(|id| id["value"].clone()).collect() };

    let details = json!({
        "is_paid": invoice.is_paid(),
        "date": invoice.date().map(formatted_date),
        "due_date": invoice.due_date().map(formatted_date),
        "number": text(stripe, "number"),
        "account_name": text(stripe, "account_name"),
        "account_tax_ids": tax_values(invoice.account_tax_ids()),
        "customer_name": text(stripe, "customer_name"),
        "customer_email": text(stripe, "customer_email"),
        "customer_phone": text(stripe, "customer_phone"),
        "customer_address": stripe.get("customer_address").filter(|address| address.is_object()),
        "customer_tax_ids": tax_values(invoice.customer_tax_ids()),
        "description": text(stripe, "description"),
        "has_tax": has_tax,
        "has_discount": invoice.has_discount(),
        "has_starting_balance": invoice.has_starting_balance(),
        "is_not_tax_exempt": invoice.is_not_tax_exempt(),
        "is_tax_exempt": invoice.is_tax_exempt(),
        "subtotal": invoice.subtotal(),
        "real_total": invoice.real_total(),
        "has_applied_balance": invoice.has_applied_balance(),
        "applied_balance": invoice.applied_balance(),
        "amount_due": invoice.amount_due(),
        "items": items,
        "discounts": discounts,
        "taxes": taxes,
    });

    let mut context = match data {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Some(vat) = context.remove("vendorVat") {
        context.entry("vendor_vat").or_insert(vat);
    }
    context.insert("invoice".into(), details);
    context.insert("owner_stripe_id".into(), json!(invoice.owner_stripe_id()));
    Ok(Value::Object(context))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_paper_sizes() {
        assert_eq!(slug("Laravel Rust App!"), "laravel-rust-app");
        let options = InvoiceRenderOptions {
            paper: "A4".into(),
            remote_enabled: false,
        };
        assert_eq!(options.paper_size(), (210.0, 297.0));
    }
}
