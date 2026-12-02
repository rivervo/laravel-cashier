use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("subscription_items", |table| {
            table.string("meter_event_name").nullable().after("quantity");
        })
        .await
}
