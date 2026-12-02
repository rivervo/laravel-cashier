# Changelog

All notable changes to this package are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## Unreleased

## 0.2.1 — 2026-12-02

- `sqlite`, `postgres` and `mysql` features that enable the matching Laravel database driver, like the other Rivervo packages (needed to build the docs and the library on its own).

## 0.2.0 — 2026-12-02

- Invoice PDFs in pure Rust (`pdf` feature), the `/stripe/payment/{id}` confirmation page and the `ConfirmPayment` notification.
- Money formatted in every locale with CLDR data (`intl` feature).
- Invoice tabs, taxes, balance transactions, cursor pagination, custom webhook handlers, customer details sync.
- Requests made while handling a webhook retry up to 3 times, like PHP Cashier.

## 0.1.0 — 2026-12-02

First release.
