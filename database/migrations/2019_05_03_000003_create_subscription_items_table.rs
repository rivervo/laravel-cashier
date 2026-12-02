use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("subscription_items", |table| {
            table.id();
            table.foreign_id("subscription_id");
            table.string("stripe_id").unique();
            table.string("stripe_product");
            table.string("stripe_price");
            table.integer("quantity").nullable();
            table.timestamps();
            table.index(["subscription_id", "stripe_price"]);
        })
        .await
}
