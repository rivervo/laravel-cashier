use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("tenants", |table| {
            table.char("id").length(26).primary();
            table.string("name");
            table.string("email").nullable();
            table.string("stripe_id").nullable().index();
            table.string("pm_type").nullable();
            table.string("pm_last_four").length(4).nullable();
            table.timestamp("trial_ends_at").nullable();
            table.timestamps();
        })
        .await
}
