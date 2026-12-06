use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("subscriptions", |table| {
            table.id();
            table.foreign_ulid("tenant_id").constrained().cascade_on_delete();
            table.string("type");
            table.string("stripe_id").unique();
            table.string("stripe_status");
            table.string("stripe_price").nullable();
            table.integer("quantity").nullable();
            table.timestamp("trial_ends_at").nullable();
            table.timestamp("ends_at").nullable();
            table.timestamps();
            table.index(["tenant_id", "stripe_status"]);
        })
        .await
}
