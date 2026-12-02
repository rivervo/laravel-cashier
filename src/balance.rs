//! Customer balance transactions, the counterpart of `Laravel\Cashier\CustomerBalanceTransaction`.

use serde::Serialize;
use serde_json::Value;

use crate::errors::InvalidCustomerBalanceTransaction;
use crate::invoice::{Invoice, find_invoice};
use crate::{Cashier, id_of, text};

/// A transaction of a customer's balance. It serializes as the Stripe transaction itself.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct CustomerBalanceTransaction {
    transaction: Value,
    #[serde(skip)]
    owner: String,
}

impl CustomerBalanceTransaction {
    /// Wrap a transaction of the customer `owner`, or return
    /// [`InvalidCustomerBalanceTransaction`] when it belongs to another customer.
    pub fn new(owner: &str, transaction: Value) -> laravel::Result<Self> {
        if id_of(&transaction["customer"]) != Some(owner) {
            return Err(InvalidCustomerBalanceTransaction {
                transaction: text(&transaction, "id").unwrap_or_default().to_owned(),
                owner: owner.to_owned(),
            }
            .into());
        }

        Ok(Self {
            transaction,
            owner: owner.to_owned(),
        })
    }

    fn format(&self, amount: i64) -> String {
        Cashier::format_amount(amount, text(&self.transaction, "currency"), None)
    }

    /// The formatted amount.
    pub fn amount(&self) -> String {
        self.format(self.raw_amount())
    }

    /// The amount: negative for a credit, positive for a debit.
    pub fn raw_amount(&self) -> i64 {
        self.transaction["amount"].as_i64().unwrap_or_default()
    }

    /// The formatted balance after the transaction.
    pub fn ending_balance(&self) -> String {
        self.format(self.raw_ending_balance())
    }

    /// The balance after the transaction.
    pub fn raw_ending_balance(&self) -> i64 {
        self.transaction["ending_balance"].as_i64().unwrap_or_default()
    }

    /// The transaction's type, such as `adjustment`.
    pub fn balance_type(&self) -> Option<&str> {
        text(&self.transaction, "type")
    }

    /// The Checkout session the transaction belongs to.
    pub fn checkout_session(&self) -> Option<&str> {
        id_of(&self.transaction["checkout_session"])
    }

    /// Whether a Checkout subscription payment created the transaction.
    pub fn is_checkout_session_subscription_payment(&self) -> bool {
        self.balance_type() == Some("checkout_session_subscription_payment")
    }

    /// Whether a canceled Checkout subscription payment created the transaction.
    pub fn is_checkout_session_subscription_payment_canceled(&self) -> bool {
        self.balance_type() == Some("checkout_session_subscription_payment_canceled")
    }

    /// The invoice the transaction was applied to.
    pub async fn invoice(&self) -> laravel::Result<Option<Invoice>> {
        match id_of(&self.transaction["invoice"]) {
            Some(invoice) => find_invoice(&self.owner, invoice).await,
            None => Ok(None),
        }
    }

    /// The Stripe transaction.
    pub fn as_stripe_customer_balance_transaction(&self) -> &Value {
        &self.transaction
    }
}

impl std::ops::Index<&str> for CustomerBalanceTransaction {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        &self.transaction[key]
    }
}
