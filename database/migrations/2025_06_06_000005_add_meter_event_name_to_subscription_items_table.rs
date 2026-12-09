use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("subscription_items", |table| {
            table.string("meter_event_name").nullable().after("quantity");
        })
        .await
}
