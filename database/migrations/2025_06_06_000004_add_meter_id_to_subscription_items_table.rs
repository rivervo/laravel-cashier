use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("subscription_items", |table| {
            table.string("meter_id").nullable().after("stripe_price");
        })
        .await
}
