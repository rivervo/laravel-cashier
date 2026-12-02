//! Discounts, coupons, and promotion codes.

use laravel::time::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};

use crate::errors::InvalidArgument;
use crate::stripe::segment;
use crate::subscription::unix_field;
use crate::{Cashier, text};

macro_rules! stripe_object {
    ($name:ident, $field:ident, $doc:literal) => {
        #[doc = $doc]
        ///
        /// It serializes as the Stripe object itself.
        #[derive(Debug, Clone, Serialize)]
        #[serde(transparent)]
        pub struct $name {
            $field: Value,
        }

        impl std::ops::Index<&str> for $name {
            type Output = Value;

            fn index(&self, key: &str) -> &Value {
                &self.$field[key]
            }
        }
    };
}

stripe_object!(Discount, discount, "A discount applied to a subscription or invoice.");
stripe_object!(Coupon, coupon, "A Stripe coupon.");
stripe_object!(PromotionCode, promotion_code, "A Stripe promotion code.");

/// A coupon from a field that holds a coupon ID or a coupon object.
async fn coupon_from(value: &Value, what: &str) -> laravel::Result<Coupon> {
    match value {
        Value::Object(_) => Ok(Coupon::new(value.clone())),
        Value::String(id) => {
            let coupon = Cashier::stripe()
                .get(&format!("/v1/coupons/{}", segment(id)), json!({}))
                .await?;
            Ok(Coupon::new(coupon))
        }
        _ => Err(InvalidArgument::new(format!("Unable to retrieve coupon information for the {what}.")).into()),
    }
}

impl Discount {
    /// Wrap a Stripe discount.
    pub fn new(discount: Value) -> Self {
        Self { discount }
    }

    /// The discount's ID.
    pub fn id(&self) -> &str {
        text(&self.discount, "id").unwrap_or_default()
    }

    /// The discount's coupon, from `source.coupon` as Stripe's `dahlia` API versions return it.
    pub async fn coupon(&self) -> laravel::Result<Coupon> {
        coupon_from(&self.discount["source"]["coupon"], "discount").await
    }

    /// The promotion code the discount came from.
    pub async fn promotion_code(&self) -> laravel::Result<Option<PromotionCode>> {
        match &self.discount["promotion_code"] {
            code @ Value::Object(_) if code.get("id").is_some() => Ok(Some(PromotionCode::new(code.clone()))),
            Value::String(id) => {
                let code = Cashier::stripe()
                    .get(&format!("/v1/promotion_codes/{}", segment(id)), json!({}))
                    .await?;
                Ok(Some(PromotionCode::new(code)))
            }
            _ => Ok(None),
        }
    }

    /// When the discount started.
    pub fn start(&self) -> Option<Timestamp> {
        unix_field(&self.discount, "start")
    }

    /// When the discount ends, if it does.
    pub fn end(&self) -> Option<Timestamp> {
        unix_field(&self.discount, "end")
    }

    /// The Stripe discount.
    pub fn as_stripe_discount(&self) -> &Value {
        &self.discount
    }
}

impl Coupon {
    /// Wrap a Stripe coupon.
    pub fn new(coupon: Value) -> Self {
        Self { coupon }
    }

    /// The coupon's name, or its ID when it has none.
    pub fn name(&self) -> &str {
        text(&self.coupon, "name")
            .filter(|name| !name.is_empty())
            .or_else(|| text(&self.coupon, "id"))
            .unwrap_or_default()
    }

    /// Whether the coupon takes off a percentage.
    pub fn is_percentage(&self) -> bool {
        !self.coupon["percent_off"].is_null()
    }

    /// The percentage the coupon takes off.
    pub fn percent_off(&self) -> Option<f64> {
        self.coupon["percent_off"].as_f64()
    }

    /// The formatted amount the coupon takes off.
    pub fn amount_off(&self) -> Option<String> {
        self.raw_amount_off()
            .map(|amount| Cashier::format_amount(amount, text(&self.coupon, "currency"), None))
    }

    /// The amount the coupon takes off, in the currency's smallest unit.
    pub fn raw_amount_off(&self) -> Option<i64> {
        self.coupon["amount_off"].as_i64()
    }

    /// Whether the coupon takes an amount off forever.
    pub fn is_forever_amount_off(&self) -> bool {
        !self.coupon["amount_off"].is_null() && self.duration() == "forever"
    }

    /// The coupon's duration: `once`, `repeating`, or `forever`.
    pub fn duration(&self) -> &str {
        text(&self.coupon, "duration").unwrap_or_default()
    }

    /// The Stripe coupon.
    pub fn as_stripe_coupon(&self) -> &Value {
        &self.coupon
    }
}

impl PromotionCode {
    /// Wrap a Stripe promotion code.
    pub fn new(promotion_code: Value) -> Self {
        Self { promotion_code }
    }

    /// The promotion code's ID.
    pub fn id(&self) -> &str {
        text(&self.promotion_code, "id").unwrap_or_default()
    }

    /// The promotion code's coupon, from `promotion.coupon` as Stripe's `dahlia` API versions
    /// return it.
    pub async fn coupon(&self) -> laravel::Result<Coupon> {
        coupon_from(&self.promotion_code["promotion"]["coupon"], "promotion code").await
    }

    /// The Stripe promotion code.
    pub fn as_stripe_promotion_code(&self) -> &Value {
        &self.promotion_code
    }
}
