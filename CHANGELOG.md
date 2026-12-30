# Changelog

All notable changes to this package are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## Unreleased

## 0.8.0 — 2026-12-30

- Requires laravel-rust 0.7 (`laravel-rust = "0.7"`). There is no release of this crate for laravel-rust 0.6; it moves straight from laravel-rust 0.5 to 0.7. The default table names of `Subscription` and `SubscriptionItem` stay `subscriptions` and `subscription_items` under 0.6's new plural rules, and the customer IP for automatic tax is only sent to Stripe, never stored, so there are no code changes. Applications follow the [laravel-rust upgrade guide](https://github.com/laravel/rust-framework/blob/v0.7.0/docs/upgrade.md).

## 0.7.0 — 2026-12-24

- Requires laravel-rust 0.5 (`laravel-rust = "0.5"`). The crate uses none of the APIs 0.5 changed, so its code doesn't change. Applications on laravel-rust 0.4 keep using 0.6.x. 0.5 runs a query once more when the database connection drops, writes included. `subscriptions.stripe_id` and `subscription_items.stripe_id` are unique, so a webhook's insert that is retried fails instead of writing a second row. Support for laravel-rust 0.5 by @tpharaoh (#5). Applications follow the [laravel-rust upgrade guide](https://github.com/laravel/rust-framework/blob/v0.5.0/docs/upgrade.md).
- Dependencies: printpdf 0.14 for the `pdf` feature (#6).

## 0.6.1 — 2026-12-22

- A `customer.subscription.updated` webhook with `cancel_at_period_end` takes the period end from its own payload (the latest `current_period_end` of its items, or the subscription's on older Stripe API versions) instead of asking Stripe about the subscription's stored items. That lookup failed when an item was swapped in the same update, and left `ends_at` empty for a subscription the webhook created. `SubscriptionChanges::cancel` reads it from Stripe's answer the same way. Thanks @keithgulbro, #4.

## 0.6.0 — 2026-12-17

- Requires laravel-rust 0.4 (`laravel-rust = "0.4"`; array choices in validation rules, `load_where` on models, a lowercase `Ulid` type). The crate's own code needed no changes. Support laravel-rust 0.4, thanks @MElkmeshi, #3.
- A billable model with a `Ulid` key now writes it in lowercase, as PHP's `HasUlids` does. If your billable model has a `Ulid` key and stored subscriptions with an earlier release, the `subscriptions` column that holds its key (`user_id`, or the column `FOREIGN_KEY` names) contains uppercase keys. On PostgreSQL and SQLite, lowercase that column in the same migration that lowercases the model's keys, as laravel-rust's upgrade guide describes, for example `UPDATE subscriptions SET tenant_id = lower(tenant_id)`. MySQL's default collations ignore case, so nothing changes there. Models with a `String`, `Uuid`, or integer key are not affected.

## 0.5.0 — 2026-12-09

- Requires laravel-rust 0.3 (unified database API without sqlx; CSRF token mismatches answer `403`). The package's migrations now take `laravel::db::Transaction`, so applications on laravel-rust 0.2 stay on the previous release.

## 0.4.0 — 2026-12-07

- Any model may be billable, whatever type its key is (an integer, a `String`, a `Uuid`, or a `Ulid`), like PHP's `Cashier::useCustomerModel`. `Billable::FOREIGN_KEY` names the `subscriptions` column that holds the model's key, `user_id` by default, and `BillableColumns::billable_key` returns the model's key type (`BillableKey<Self>`), so implementations that return `i64` for an `i64` key still compile.
- `CashierConfig::ignore_migrations()` skips Cashier's migrations, for applications that create the tables for another billable model themselves.
- `Subscription` no longer has a `user_id` field or typed column, because the owner's column depends on the billable model, which breaks code that read them. Load the owner with `subscription.owner::<User>()` and a model's subscriptions with `user.subscriptions()`, and insert rows that `create!(Subscription { user_id, .. })` made with `db::table("subscriptions")`. Cashier still dispatches `Created<Subscription>` for the subscriptions it creates, but `model::without_events` doesn't mute it.

## 0.3.0 — 2026-12-04

- Requires laravel-rust 0.2. Its `laravel::db::migrations!` macro is now declared at module level (`laravel::db::migrations!(fn migrations = "...");`), so applications on laravel-rust 0.1 stay on the previous release.
- base64 0.23 (#1).

## 0.2.2 — 2026-12-02

- The payment page's `redirect` is checked the way browsers read URLs: a backslash or extra slashes no longer let it point to another host, and an `https://` with no host is refused. This is stricter than PHP Cashier, whose `parse_url` check reads these URLs differently from browsers.
- Only `http` and `https` redirects are kept as they are; anything else is a path on the site, like Laravel's `url()`.

## 0.2.1 — 2026-12-02

- `sqlite`, `postgres` and `mysql` features that enable the matching Laravel database driver, like the other Rivervo packages (needed to build the docs and the library on its own).

## 0.2.0 — 2026-12-02

- Invoice PDFs in pure Rust (`pdf` feature), the `/stripe/payment/{id}` confirmation page and the `ConfirmPayment` notification.
- Money formatted in every locale with CLDR data (`intl` feature).
- Invoice tabs, taxes, balance transactions, cursor pagination, custom webhook handlers, customer details sync.
- Requests made while handling a webhook retry up to 3 times, like PHP Cashier.

## 0.1.0 — 2026-12-02

First release.
