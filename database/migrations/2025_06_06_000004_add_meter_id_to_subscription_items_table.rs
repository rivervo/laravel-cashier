use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("subscription_items", |table| {
            table.string("meter_id").nullable().after("stripe_price");
        })
        .await
}
