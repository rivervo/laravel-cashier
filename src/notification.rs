//! The `ConfirmPayment` notification, the counterpart of PHP Cashier's notification of the same
//! name.

use laravel::mail::{Mailable, Message};
use laravel::notification::{Mail, Notification, ReceivesMail, ToMail};
use serde_json::json;

use crate::payment::Payment;

/// Asks a customer to confirm a payment that needs extra verification, such as 3D Secure, on
/// Cashier's payment page.
///
/// Cashier queues it on the `invoice.payment_action_required` webhook when
/// `CASHIER_PAYMENT_NOTIFICATION` is set and the provider was registered with
/// [`with_payment_notifications`](crate::CashierServiceProvider::with_payment_notifications).
/// The email renders the `cashier::emails.confirm-payment` view.
#[derive(Debug, Clone)]
pub struct ConfirmPayment {
    /// The PaymentIntent's ID.
    pub payment_id: String,
    /// The formatted amount, such as `$10.00`.
    pub amount: String,
}

impl ConfirmPayment {
    /// The notification for a payment.
    pub fn new(payment: &Payment) -> Self {
        Self {
            payment_id: payment.id().to_owned(),
            amount: payment.amount(),
        }
    }

    /// The absolute URL of the payment's confirmation page.
    pub fn url(&self) -> String {
        let config = crate::config::config();
        let app = laravel::config();
        format!(
            "{}{}",
            app.app.url.to_string().trim_end_matches('/'),
            config.payment_path(&self.payment_id)
        )
    }
}

impl<N: ReceivesMail + Send + Sync + 'static> Notification<N> for ConfirmPayment {
    type Channels = Mail;
}

impl<N: ReceivesMail> ToMail<N> for ConfirmPayment {
    fn mail(&self, _notifiable: &N) -> laravel::Result<impl Mailable> {
        let app = laravel::config();
        let year = laravel::now().year();
        Ok(Message::new().subject("Confirm Payment").view(laravel::view::view(
            "cashier::emails.confirm-payment",
            json!({
                "amount": self.amount,
                "url": self.url(),
                "app_name": app.app.name.to_string(),
                "year": year,
            }),
        )))
    }
}
