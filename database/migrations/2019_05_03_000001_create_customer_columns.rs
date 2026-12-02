use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("users", |table| {
            table.string("stripe_id").nullable().index();
            table.string("pm_type").nullable();
            table.string("pm_last_four").length(4).nullable();
            table.timestamp("trial_ends_at").nullable();
        })
        .await
}
