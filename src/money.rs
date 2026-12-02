//! Formatting money amounts, the counterpart of `Cashier::formatAmount`.
//!
//! PHP Cashier formats amounts with PHP's `intl` extension (ICU). With the default `intl` feature,
//! Cashier formats them with [ICU4X](https://github.com/unicode-org/icu4x) and the same CLDR
//! data, in any locale: `$1,234.56` in `en`, `1.234,56 €` in `de`. Without the feature, amounts
//! are formatted the way the `en` locale formats them. To format amounts yourself, register a
//! formatter with [`Cashier::format_currency_using`](crate::Cashier::format_currency_using).

use std::sync::{Arc, RwLock};

/// A custom money formatter: the amount in the currency's smallest unit, the currency, and the
/// locale.
pub type Formatter = Arc<dyn Fn(i64, &str, &str) -> String + Send + Sync>;

static FORMATTER: RwLock<Option<Formatter>> = RwLock::new(None);

pub(crate) fn set_formatter(formatter: Option<Formatter>) {
    *FORMATTER.write().unwrap_or_else(std::sync::PoisonError::into_inner) = formatter;
}

/// Format an amount in the currency's smallest unit, such as cents.
pub(crate) fn format_amount(amount: i64, currency: Option<&str>, locale: Option<&str>) -> String {
    let (default_currency, default_locale) = defaults();
    let currency = currency.map_or(default_currency, str::to_owned);
    let locale = locale.map_or(default_locale, str::to_owned);

    let formatter = FORMATTER
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(formatter) = formatter {
        return formatter(amount, &currency, &locale);
    }

    format_locale(amount, &currency, &locale)
}

/// Format an amount in a locale with CLDR data, like PHP's `NumberFormatter::CURRENCY`.
#[cfg(feature = "intl")]
pub fn format_locale(amount: i64, currency: &str, locale: &str) -> String {
    use fixed_decimal::Decimal;
    use icu_experimental::dimension::currency::CurrencyType;
    use icu_experimental::dimension::currency::formatter::CurrencyFormatter;
    use icu_locale_core::Locale;

    let code = currency.to_ascii_uppercase();
    let locale = locale.replace('_', "-");
    let Ok(locale) = locale.parse::<Locale>() else {
        return format_english(amount, &code);
    };
    let Ok(currency_type) = CurrencyType::try_from_str(&code.to_ascii_lowercase()) else {
        return format_english(amount, &code);
    };
    let Ok(formatter) = CurrencyFormatter::try_new_symbol((&locale).into(), currency_type, Default::default()) else {
        return format_english(amount, &code);
    };

    let mut value = Decimal::from(amount);
    value.multiply_pow10(-(fraction_digits(&code) as i16));
    formatter.format_fixed_decimal(&value).to_string()
}

/// Format an amount in a locale. Without the `intl` feature, every locale formats like `en`.
#[cfg(not(feature = "intl"))]
pub fn format_locale(amount: i64, currency: &str, _locale: &str) -> String {
    format_english(amount, currency)
}

fn defaults() -> (String, String) {
    let config = crate::config::config();
    (config.currency, config.currency_locale)
}

/// Format an amount the way ICU's `en` locale formats currencies.
pub fn format_english(amount: i64, currency: &str) -> String {
    let code = currency.to_ascii_uppercase();
    let digits = fraction_digits(&code);
    let divisor = 10_i64.pow(digits);
    let absolute = amount.unsigned_abs();
    let whole = absolute / divisor as u64;
    let fraction = absolute % divisor as u64;

    let mut number = group_thousands(whole);
    if digits > 0 {
        number.push('.');
        number.push_str(&format!("{fraction:0width$}", width = digits as usize));
    }

    let sign = if amount < 0 { "-" } else { "" };
    match symbol(&code) {
        Some(symbol) => format!("{sign}{symbol}{number}"),
        None => format!("{sign}{code}\u{a0}{number}"),
    }
}

fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(character);
    }
    grouped
}

/// The number of digits after the decimal point, as ISO 4217 defines them (the data PHP Cashier formats with).
fn fraction_digits(code: &str) -> u32 {
    match code {
        "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF" | "UGX" | "VND" | "VUV"
        | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        _ => 2,
    }
}

/// The symbols that ICU's `en` locale uses. Other currencies show their code.
fn symbol(code: &str) -> Option<&'static str> {
    Some(match code {
        "USD" => "$",
        "EUR" => "€",
        "GBP" => "£",
        "JPY" => "¥",
        "CNY" => "CN¥",
        "INR" => "₹",
        "KRW" => "₩",
        "ILS" => "₪",
        "VND" => "₫",
        "CAD" => "CA$",
        "AUD" => "A$",
        "NZD" => "NZ$",
        "HKD" => "HK$",
        "MXN" => "MX$",
        "BRL" => "R$",
        "TWD" => "NT$",
        "XAF" => "FCFA",
        "XOF" => "F\u{202f}CFA",
        "XPF" => "CFPF",
        "PHP" => "₱",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "intl")]
    #[test]
    fn amounts_are_formatted_with_cldr_data() {
        assert_eq!(format_locale(123_456, "usd", "en"), "$1,234.56");
        assert_eq!(format_locale(1000, "jpy", "en"), "¥1,000");
        assert_eq!(format_locale(-550, "eur", "en"), "-€5.50");
        assert_eq!(format_locale(1000, "gbp", "en_GB"), "£10.00");
        assert_eq!(format_locale(123_456, "eur", "de"), "1.234,56\u{a0}€");
        assert_eq!(format_locale(123_456, "azn", "az"), "1.234,56\u{a0}₼");
        assert_eq!(format_locale(123_456, "rub", "ru"), "1\u{a0}234,56\u{a0}₽");
        assert_eq!(format_locale(123_456, "eur", "fr"), "1\u{202f}234,56\u{a0}€");
    }

    #[test]
    fn amounts_are_formatted_like_the_english_locale() {
        assert_eq!(format_english(1000, "usd"), "$10.00");
        assert_eq!(format_english(123_456_789, "usd"), "$1,234,567.89");
        assert_eq!(format_english(-550, "eur"), "-€5.50");
        assert_eq!(format_english(1000, "jpy"), "¥1,000");
        assert_eq!(format_english(1500, "azn"), "AZN\u{a0}15.00");
        assert_eq!(format_english(1234, "kwd"), "KWD\u{a0}1.234");
    }
}
