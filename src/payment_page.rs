//! The payment confirmation page, `GET /stripe/payment/{id}`, the counterpart of PHP Cashier's
//! `PaymentController` and its `VerifyRedirectUrl` middleware.

use laravel::http::{IntoResponse, Request, Response};
use laravel::routing::Params;
use serde_json::{Map, Value, json};

use crate::payment::Payment;
use crate::stripe::segment;
use crate::subscription::is_invalid_request;
use crate::{Cashier, id_of, text};

/// `GET /stripe/payment/{id}`: the page where a customer confirms a payment that needs extra
/// verification, such as 3D Secure, with Stripe.js.
///
/// The page renders the `cashier::payment` view. A `redirect` query parameter must be a relative
/// path or an `http`/`https` URL on the request's host, or the page responds with `403`.
pub async fn show_payment(Params(id): Params<String>, request: Request) -> laravel::Result<Response> {
    let redirect = query_param(&request, "redirect");
    if let Some(redirect) = &redirect {
        verify_redirect_url(redirect, &request.host())?;
    }

    let intent = match Cashier::stripe()
        .get(
            &format!("/v1/payment_intents/{}", segment(&id)),
            json!({ "expand": ["payment_method"] }),
        )
        .await
    {
        Ok(intent) => intent,
        Err(error) if is_invalid_request(&error) => return Err(laravel::abort_with(404, "Payment not found.")),
        Err(error) => return Err(error),
    };
    let payment = Payment::new(intent.clone());

    let mut payment_intent = Map::new();
    for key in ["id", "status", "payment_method_types", "client_secret"] {
        if let Some(value) = intent.get(key).filter(|value| !is_empty(value)) {
            payment_intent.insert(key.into(), value.clone());
        }
    }
    if let Some(method) = id_of(&intent["payment_method"]) {
        payment_intent.insert("payment_method".into(), json!({ "id": method }));
    }

    let types: Vec<&str> = intent["payment_method_types"]
        .as_array()
        .map(|types| types.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let payment_method = query_param(&request, "source_type")
        .or_else(|| text(&intent["payment_method"], "type").map(str::to_owned))
        .filter(|method| types.contains(&method.as_str()));

    let error_message = if query_param(&request, "redirect_status").as_deref() == Some("failed") {
        "Something went wrong when trying to confirm the payment. Please try again."
    } else {
        ""
    };

    let (customer_name, customer_email) = match id_of(&intent["customer"]) {
        Some(customer) => crate::provider::customer_details(customer).await?,
        None => (None, None),
    };

    let origin = request.origin();
    let redirect = absolute_redirect(&redirect.unwrap_or_else(|| "/".to_owned()), &origin);
    let config = crate::config::config();
    let return_url = format!(
        "{origin}{}?redirect={}",
        config.payment_path(&id),
        encode_component(&redirect)
    );
    let app = laravel::config();

    let data = json!({
        "stripe_key": config.key.unwrap_or_default(),
        "amount": payment.amount(),
        "payment": payment,
        "payment_intent": Value::Object(payment_intent),
        "payment_method": payment_method,
        "error_message": error_message,
        "customer_name": customer_name.unwrap_or_default(),
        "customer_email": customer_email.unwrap_or_default(),
        "redirect": redirect,
        "return_url": return_url,
        "app_name": app.app.name.to_string(),
        "locale": "en",
        "year": laravel::now().year(),
    });

    Ok(laravel::view::view("cashier::payment", data).into_response())
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::Bool(value) => !value,
        _ => false,
    }
}

/// The URL the page sends the customer back to, like Laravel's `url($redirect)`: an `http` or
/// `https` URL as it is, and anything else as a path on `origin`.
fn absolute_redirect(redirect: &str, origin: &str) -> String {
    let is_absolute = ["http://", "https://"].iter().any(|prefix| {
        redirect
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    });

    if is_absolute {
        redirect.to_owned()
    } else {
        format!("{origin}/{}", redirect.trim_start_matches('/'))
    }
}

/// Return `403` unless `redirect` is a relative URL or an `http`/`https` URL on `host`, like
/// PHP Cashier's `VerifyRedirectUrl` middleware.
///
/// The host is read the way browsers read it, which is stricter than PHP's `parse_url`: a `\`
/// ends the host as a `/` does, and any number of slashes may come before it.
pub fn verify_redirect_url(redirect: &str, host: &str) -> laravel::Result<()> {
    let (scheme, rest) = split_scheme(redirect);
    if let Some(scheme) = scheme
        && !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
    {
        return Err(laravel::abort_with(403, "Redirect scheme not allowed."));
    }

    let authority = rest.trim_start_matches(['/', '\\']);
    let slashes = rest.len() - authority.len();
    if scheme.is_some() || slashes >= 2 {
        let authority = authority.split(['/', '\\', '?', '#']).next().unwrap_or_default();
        let authority = authority.rsplit('@').next().unwrap_or_default();
        let redirect_host = if let Some(bracketed) = authority.strip_prefix('[') {
            bracketed.split(']').next().unwrap_or_default()
        } else {
            authority.split(':').next().unwrap_or_default()
        };
        let request_host = host.split(':').next().unwrap_or_default();
        if redirect_host != request_host {
            return Err(laravel::abort_with(403, "Redirect host mismatch."));
        }
    }

    Ok(())
}

fn split_scheme(url: &str) -> (Option<&str>, &str) {
    let end = url.find(['/', '?', '#']).unwrap_or(url.len());
    if let Some(colon) = url[..end].find(':') {
        let scheme = &url[..colon];
        if scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return (Some(scheme), &url[colon + 1..]);
        }
    }
    (None, url)
}

/// A query parameter of the request, decoded.
fn query_param(request: &Request, name: &str) -> Option<String> {
    let query = request.uri().query()?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (decode_component(key) == name).then(|| decode_component(value))
    })
}

fn decode_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => decoded.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                match u8::from_str_radix(std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("zz"), 16) {
                    Ok(byte) => {
                        decoded.push(byte);
                        index += 2;
                    }
                    Err(_) => decoded.push(b'%'),
                }
            }
            byte => decoded.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn encode_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_must_stay_on_the_host() {
        assert!(verify_redirect_url("/billing", "example.test").is_ok());
        assert!(verify_redirect_url("https://example.test/billing", "example.test").is_ok());
        assert!(verify_redirect_url("http://example.test:8000/x", "example.test:8000").is_ok());
        assert!(verify_redirect_url("https://evil.test/billing", "example.test").is_err());
        assert!(verify_redirect_url("//evil.test/billing", "example.test").is_err());
        assert!(verify_redirect_url("javascript:alert(1)", "example.test").is_err());
    }

    #[test]
    fn redirects_that_browsers_read_as_another_host_are_refused() {
        for redirect in [
            "https://evil.test\\@example.test/billing",
            "https:///evil.test/billing",
            "https:\\\\evil.test/billing",
            "https:evil.test",
            "HTTPS://evil.test",
            "\\\\evil.test/billing",
            "/\\evil.test/billing",
            "///evil.test/billing",
            "https://",
        ] {
            assert!(verify_redirect_url(redirect, "example.test").is_err(), "{redirect}");
        }

        assert!(verify_redirect_url("https://user@example.test/billing", "example.test").is_ok());
        assert!(verify_redirect_url("/billing\\more", "example.test").is_ok());
    }

    #[test]
    fn only_http_urls_are_kept_as_they_are_when_redirecting() {
        let origin = "https://example.test";

        assert_eq!(absolute_redirect("/", origin), "https://example.test/");
        assert_eq!(absolute_redirect("billing", origin), "https://example.test/billing");
        assert_eq!(
            absolute_redirect("https://example.test/billing", origin),
            "https://example.test/billing"
        );
        assert_eq!(
            absolute_redirect("HTTP://example.test/billing", origin),
            "HTTP://example.test/billing"
        );
        assert_eq!(
            absolute_redirect("/billing?next=https://example.test/x", origin),
            "https://example.test/billing?next=https://example.test/x"
        );
        assert_eq!(
            absolute_redirect(" https://evil.test", origin),
            "https://example.test/ https://evil.test"
        );
    }

    #[test]
    fn components_round_trip() {
        assert_eq!(
            decode_component(&encode_component("https://a.test/?x=1&y=ä")),
            "https://a.test/?x=1&y=ä"
        );
        assert_eq!(decode_component("a+b%2Fc%"), "a b/c%");
    }
}
