//! Cursor pagination of invoices, the counterpart of PHP's `cursorPaginateInvoices`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;
use serde::ser::SerializeStruct;
use serde_json::{Value, json};

use crate::billable::Billable;
use crate::invoice::Invoice;
use crate::stripe::merge;

/// Where a page of invoices starts, encoded like Laravel's cursors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceCursor {
    /// The invoice the page starts after or before.
    pub id: String,
    /// Whether the page holds the invoices after `id`, or the ones before it.
    pub points_to_next_items: bool,
}

impl InvoiceCursor {
    /// The cursor as a URL-safe string.
    pub fn encode(&self) -> String {
        let json = json!({ "id": self.id, "_pointsToNextItems": self.points_to_next_items });
        URL_SAFE_NO_PAD.encode(json.to_string())
    }

    /// The cursor `encode` wrote, or `None` when `encoded` isn't one.
    pub fn decode(encoded: &str) -> Option<Self> {
        let encoded = encoded.replace('+', "-").replace('/', "_");
        let bytes = URL_SAFE_NO_PAD.decode(encoded.trim_end_matches('=')).ok()?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        Some(Self {
            id: value["id"].as_str()?.to_owned(),
            points_to_next_items: value["_pointsToNextItems"].as_bool()?,
        })
    }
}

/// A page of invoices with cursors for the pages before and after it. It serializes like
/// Laravel's `CursorPaginator`.
#[derive(Debug, Clone)]
pub struct InvoiceCursorPaginator {
    items: Vec<Invoice>,
    per_page: u64,
    has_more: bool,
    cursor: Option<InvoiceCursor>,
    cursor_name: String,
    path: String,
}

impl InvoiceCursorPaginator {
    /// The page's invoices.
    pub fn items(&self) -> &[Invoice] {
        &self.items
    }

    /// The page's invoices, by value.
    pub fn into_items(self) -> Vec<Invoice> {
        self.items
    }

    /// The page size.
    pub fn per_page(&self) -> u64 {
        self.per_page
    }

    /// Whether there are invoices after this page.
    pub fn has_more_pages(&self) -> bool {
        self.has_more
    }

    /// Whether this is the first page.
    pub fn on_first_page(&self) -> bool {
        self.cursor.is_none()
            || (!self.cursor.as_ref().is_some_and(|cursor| cursor.points_to_next_items) && !self.has_more)
    }

    /// The query parameter the cursor travels in.
    pub fn cursor_name(&self) -> &str {
        &self.cursor_name
    }

    /// Use `path` as the base of the page URLs.
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// The cursor of the next page.
    pub fn next_cursor(&self) -> Option<String> {
        let points_to_next = self.cursor.as_ref().is_some_and(|cursor| cursor.points_to_next_items);
        if (self.cursor.is_none() || points_to_next) && !self.has_more {
            return None;
        }
        self.items.last().map(|invoice| {
            InvoiceCursor {
                id: invoice.id().to_owned(),
                points_to_next_items: true,
            }
            .encode()
        })
    }

    /// The cursor of the previous page.
    pub fn previous_cursor(&self) -> Option<String> {
        let cursor = self.cursor.as_ref()?;
        if !cursor.points_to_next_items && !self.has_more {
            return None;
        }
        self.items.first().map(|invoice| {
            InvoiceCursor {
                id: invoice.id().to_owned(),
                points_to_next_items: false,
            }
            .encode()
        })
    }

    fn url(&self, cursor: Option<String>) -> Option<String> {
        cursor.map(|cursor| format!("{}?{}={}", self.path, self.cursor_name, cursor))
    }

    /// The URL of the next page.
    pub fn next_page_url(&self) -> Option<String> {
        self.url(self.next_cursor())
    }

    /// The URL of the previous page.
    pub fn previous_page_url(&self) -> Option<String> {
        self.url(self.previous_cursor())
    }
}

impl Serialize for InvoiceCursorPaginator {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("InvoiceCursorPaginator", 7)?;
        state.serialize_field("data", &self.items)?;
        state.serialize_field("path", &self.path)?;
        state.serialize_field("per_page", &self.per_page)?;
        state.serialize_field("next_cursor", &self.next_cursor())?;
        state.serialize_field("next_page_url", &self.next_page_url())?;
        state.serialize_field("prev_cursor", &self.previous_cursor())?;
        state.serialize_field("prev_page_url", &self.previous_page_url())?;
        state.end()
    }
}

pub(crate) async fn cursor_paginate_invoices<B: Billable>(
    owner: &B,
    per_page: u64,
    parameters: Value,
    cursor_name: &str,
    cursor: Option<&str>,
) -> laravel::Result<InvoiceCursorPaginator> {
    let cursor = cursor.and_then(InvoiceCursor::decode);
    let mut parameters = parameters;
    if let Some(cursor) = &cursor {
        let key = if cursor.points_to_next_items {
            "starting_after"
        } else {
            "ending_before"
        };
        parameters = merge(parameters, json!({ key: cursor.id }));
    }

    let mut invoices = owner
        .invoices(true, merge(parameters, json!({ "limit": per_page + 1 })))
        .await?;
    let previous = cursor.as_ref().is_some_and(|cursor| !cursor.points_to_next_items);
    if previous {
        invoices.reverse();
    }

    let has_more = invoices.len() as u64 > per_page;
    invoices.truncate(per_page as usize);
    if previous {
        invoices.reverse();
    }

    let path = laravel::config().app.url.to_string().trim_end_matches('/').to_owned();
    Ok(InvoiceCursorPaginator {
        items: invoices,
        per_page,
        has_more,
        cursor,
        cursor_name: cursor_name.to_owned(),
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip() {
        let cursor = InvoiceCursor {
            id: "in_123".into(),
            points_to_next_items: true,
        };
        assert_eq!(InvoiceCursor::decode(&cursor.encode()), Some(cursor));
        assert_eq!(InvoiceCursor::decode("not a cursor"), None);
    }
}
