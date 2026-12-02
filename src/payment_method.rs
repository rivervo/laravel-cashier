//! Payment methods, the counterpart of `Laravel\Cashier\PaymentMethod`.

use serde::Serialize;
use serde_json::Value;

use crate::billable::Billable;
use crate::errors::{InvalidArgument, InvalidPaymentMethod};
use crate::{id_of, text};

/// A Stripe PaymentMethod attached to the billable model's customer.
///
/// It serializes as the PaymentMethod itself.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct PaymentMethod {
    payment_method: Value,
    #[serde(skip)]
    owner: String,
}

impl PaymentMethod {
    /// Wrap a PaymentMethod that belongs to the customer `owner`.
    ///
    /// Returns an error when the payment method isn't attached to a customer, or is attached to
    /// another customer.
    pub fn new(owner: &str, payment_method: Value) -> laravel::Result<Self> {
        let Some(customer) = id_of(&payment_method["customer"]).map(str::to_owned) else {
            return Err(InvalidArgument::new("The payment method is not attached to a customer.").into());
        };

        if customer != owner {
            return Err(InvalidPaymentMethod {
                payment_method: text(&payment_method, "id").unwrap_or_default().to_owned(),
                customer,
                owner: owner.to_owned(),
            }
            .into());
        }

        Ok(Self {
            payment_method,
            owner: owner.to_owned(),
        })
    }

    /// The PaymentMethod's ID.
    pub fn id(&self) -> &str {
        text(&self.payment_method, "id").unwrap_or_default()
    }

    /// The PaymentMethod's type, such as `card`.
    pub fn kind(&self) -> &str {
        text(&self.payment_method, "type").unwrap_or_default()
    }

    /// The Stripe customer ID of the payment method's owner.
    pub fn owner_stripe_id(&self) -> &str {
        &self.owner
    }

    /// Detach the payment method from `owner`, the billable model it belongs to.
    pub async fn delete<B: Billable>(&self, owner: &mut B) -> laravel::Result<()> {
        owner.delete_payment_method(self.id()).await
    }

    /// The Stripe PaymentMethod.
    pub fn as_stripe_payment_method(&self) -> &Value {
        &self.payment_method
    }
}

impl std::ops::Index<&str> for PaymentMethod {
    type Output = Value;

    /// A field of the PaymentMethod, like PHP's `$paymentMethod->card`.
    fn index(&self, key: &str) -> &Value {
        &self.payment_method[key]
    }
}
