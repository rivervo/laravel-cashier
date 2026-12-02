//! Writing Stripe subscriptions and items into the `subscriptions` and `subscription_items`
//! tables.

use laravel::model::create;
use serde_json::Value;

use crate::subscription_item::SubscriptionItem;
use crate::{id_of, text};

/// Create the local item for a Stripe subscription item.
pub(crate) async fn create_item(
    subscription_id: i64,
    item: &Value,
    meter_id: Option<String>,
    meter_event_name: Option<String>,
) -> laravel::Result<SubscriptionItem> {
    let stripe_id = text(item, "id").unwrap_or_default().to_owned();
    let stripe_product = id_of(&item["price"]["product"]).unwrap_or_default().to_owned();
    let stripe_price = text(&item["price"], "id").unwrap_or_default().to_owned();
    let quantity = item["quantity"].as_i64();

    create!(SubscriptionItem {
        subscription_id,
        stripe_id,
        stripe_product,
        stripe_price,
        meter_id,
        quantity,
        meter_event_name,
    })
    .await
}

/// Update the local item for a Stripe subscription item, or create it. With `with_meter`, the
/// item's meter columns are written too.
pub(crate) async fn update_or_create_item(
    subscription_id: i64,
    item: &Value,
    meter_id: Option<String>,
    meter_event_name: Option<String>,
    with_meter: bool,
) -> laravel::Result<()> {
    let stripe_id = text(item, "id").unwrap_or_default().to_owned();
    let stripe_product = id_of(&item["price"]["product"]).unwrap_or_default().to_owned();
    let stripe_price = text(&item["price"], "id").unwrap_or_default().to_owned();
    let quantity = item["quantity"].as_i64();

    let existing = SubscriptionItem::query()
        .filter(SubscriptionItem::subscription_id.eq(subscription_id) & SubscriptionItem::stripe_id.eq(&stripe_id))
        .first()
        .await?;

    match existing {
        Some(mut existing) => {
            let mut update = existing
                .update()
                .stripe_product(stripe_product)
                .stripe_price(stripe_price)
                .quantity(quantity);
            if with_meter {
                update = update.meter_id(meter_id).meter_event_name(meter_event_name);
            }
            update.await?;
        }
        None => {
            let (meter_id, meter_event_name) = if with_meter {
                (meter_id, meter_event_name)
            } else {
                (None, None)
            };
            create!(SubscriptionItem {
                subscription_id,
                stripe_id,
                stripe_product,
                stripe_price,
                meter_id,
                quantity,
                meter_event_name,
            })
            .await?;
        }
    }

    Ok(())
}

/// Sync an updated billable model's details to its Stripe customer, the counterpart of PHP's
/// `SyncCustomerDetails` job. Register it with
/// [`CashierServiceProvider::sync_customer_details`](crate::CashierServiceProvider::sync_customer_details),
/// or listen with it yourself.
pub async fn sync_customer_details<B: crate::Billable>(
    event: laravel::event::Event<laravel::model::Updated<B>>,
) -> laravel::Result<()> {
    if event.model.has_stripe_id() {
        event.model.sync_stripe_customer_details().await?;
    }
    Ok(())
}
