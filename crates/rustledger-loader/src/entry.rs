//! The same pre-booking checks apply to parsed and host-supplied entries.
use rustledger_core::{Directive, MetaValue, Metadata};
use rustledger_parser::{is_valid_account_name, is_valid_currency, is_valid_link};

fn currency(c: &str) -> Result<(), String> {
    if !is_valid_currency(c) {
        return Err(format!("invalid currency {c:?}"));
    }
    Ok(())
}

fn account(a: &rustledger_core::Account) -> Result<(), String> {
    if !is_valid_account_name(a.as_str()) {
        return Err(format!("invalid account {:?}", a.as_str()));
    }
    Ok(())
}

fn flag(c: char) -> Result<(), String> {
    // The parser also accepts a lone capital as a custom flag.
    if !(rustledger_core::Transaction::is_valid_flag(c) || c.is_ascii_uppercase()) {
        return Err(format!("invalid flag {c:?}"));
    }
    Ok(())
}

// The grammar for the body of a tag and a link is identical.
fn reference(name: &str) -> Result<(), String> {
    if !is_valid_link(name) {
        return Err(format!("invalid tag or link {name:?}"));
    }
    Ok(())
}

fn references(
    tags: &rustledger_core::TagSet,
    links: &rustledger_core::LinkSet,
) -> Result<(), String> {
    for tag in tags {
        reference(tag.as_str())?;
    }
    for link in links {
        reference(link.as_str())?;
    }
    Ok(())
}

fn value(v: &MetaValue) -> Result<(), String> {
    match v {
        MetaValue::Currency(c) => currency(c),
        MetaValue::Amount(a) => currency(&a.currency),
        MetaValue::Account(a) => account(a),
        MetaValue::Tag(t) => reference(t.as_str()),
        MetaValue::Link(l) => reference(l.as_str()),
        _ => Ok(()),
    }
}

fn metadata(meta: &Metadata) -> Result<(), String> {
    for (name, v) in meta {
        if name.len() < 2
            || !name.as_bytes()[0].is_ascii_lowercase()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(format!("invalid metadata key {:?}", name.as_str()));
        }
        value(v)?;
        let valid = match name.as_str() {
            "inferred_transfer_lots"
            | "inferred_extra"
            | "selector_empty"
            | "allow_uncosted"
            | "transfer_pending"
            | "transfer_return" => matches!(v, MetaValue::Bool(true)),
            "inferred_date" | "inferred_transit_open" | "source_cost_date" | "selector_date" => {
                matches!(v, MetaValue::Date(_))
            }
            "inferred_units" => matches!(v, MetaValue::Amount(_)),
            "inferred_currency" => matches!(v, MetaValue::Number(_) | MetaValue::Currency(_)),
            "inferred_lot" => {
                matches!(v, MetaValue::Bool(true))
                    || matches!(v,MetaValue::Number(n) if n.is_integer() && !n.is_sign_negative())
            }
            "selector_number" | "selector_total" => matches!(v, MetaValue::Number(_)),
            "selector_currency" => matches!(v, MetaValue::Currency(_)),
            "selector_label" => matches!(v, MetaValue::String(_)),
            _ => true,
        };
        if !valid {
            return Err(format!("invalid {} metadata", name.as_str()));
        }
    }
    Ok(())
}

/// Validate one journal directive before assigning IDs or booking.
/// The full loader also checks cross-entry ordering, accounts and settlement.
///
/// # Errors
/// Returns the field that cannot be represented or interpreted unambiguously.
pub fn validate_directive(d: &Directive) -> Result<(), String> {
    crate::validate_entry_execution(d)?;
    metadata(d.meta())?;
    match d {
        Directive::Transaction(tx) => {
            flag(tx.flag)?;
            references(tx.tags(), tx.links())?;
            for p in &tx.postings {
                account(&p.account)?;
                if let Some(price) = p.price.as_ref().and_then(|p| p.amount.as_ref()) {
                    use rustledger_core::IncompleteAmount::{Complete, CurrencyOnly, NumberOnly};
                    let number = match price {
                        Complete(a) => Some(&a.number),
                        NumberOnly(n) => Some(n),
                        CurrencyOnly(_) => None,
                    };
                    if number.is_some_and(|n| n.is_sign_negative() && !n.is_zero()) {
                        return Err(format!("negative prices are not allowed: {price}"));
                    }
                }
                if let Some(c) = p.flag {
                    flag(c)?;
                }
                for c in [
                    p.units.as_ref().and_then(|u| u.currency()),
                    p.cost.as_ref().and_then(|cost| cost.currency.as_deref()),
                    p.price.as_ref().and_then(|p| p.amount.as_ref()?.currency()),
                ]
                .into_iter()
                .flatten()
                {
                    currency(c)?;
                }
                metadata(&p.meta)?;
            }
        }
        Directive::Open(o) => {
            account(&o.account)?;
            if let Some(method) = &o.booking
                && !rustledger_parser::cst::VALID_BOOKING_METHODS.contains(&method.as_str())
            {
                return Err(format!("invalid booking method {:?}", method.as_str()));
            }
            for c in &o.currencies {
                currency(c)?;
            }
        }
        Directive::Balance(b) => {
            account(&b.account)?;
            currency(&b.amount.currency)?;
        }
        Directive::Close(c) => account(&c.account)?,
        Directive::Pad(p) => {
            account(&p.account)?;
            account(&p.source_account)?;
        }
        Directive::Price(p) => {
            currency(&p.currency)?;
            currency(&p.amount.currency)?;
        }
        Directive::Commodity(c) => currency(&c.currency)?,
        Directive::Document(doc) => {
            account(&doc.account)?;
            references(&doc.tags, &doc.links)?;
        }
        Directive::Note(n) => {
            account(&n.account)?;
            references(&n.tags, &n.links)?;
        }
        Directive::Custom(c) => {
            for v in &c.values {
                value(v)?;
            }
        }
        Directive::Event(_) | Directive::Query(_) => {}
    }
    Ok(())
}

/// Validate precision before converting a host list to a map. Resolved
/// precision and declared overrides are separate lists with separate keys.
pub fn validate_precision(values: &[(String, u32)]) -> Result<(), String> {
    let mut keys = std::collections::HashSet::new();
    for (name, places) in values {
        check_precision(name, *places)?;
        if !keys.insert(name) {
            return Err(format!("duplicate display precision for {name}"));
        }
    }
    Ok(())
}

fn check_precision(name: &str, places: u32) -> Result<(), String> {
    currency(name)?;
    if places > rustledger_core::Number::MAX_INPUT_SCALE {
        return Err(format!(
            "display precision for {name} exceeds the input scale limit"
        ));
    }
    Ok(())
}

pub(crate) fn validate_options(options: &crate::Options) -> Result<(), crate::LedgerError> {
    let invalid = |key: &str, name: &str, message: String| {
        let mut error = crate::LedgerError::error("E7002", message).with_phase("parse");
        if let Some((_, _, site)) = options.value_sites().iter().rev().find(|(k, v, _)| {
            k == key
                && (v == name
                    || (key == "display_precision"
                        && v.rsplit_once(':')
                            .is_some_and(|(currency, _)| currency == name)))
        }) {
            error.location = Some(crate::ErrorLocation {
                file: site.file.clone().into(),
                line: site.line,
                column: 1,
            });
        }
        error
    };
    // Check final names so two roots can be swapped in a journal.
    let roots = options.account_types();
    for (i, root) in roots.iter().enumerate() {
        if roots[..i].contains(root) {
            let mut error = crate::LedgerError::error(
                "E7008",
                format!("Account root {root:?} is assigned to multiple account types"),
            )
            .with_phase("parse");
            if let Some((_, _, site)) = options
                .value_sites()
                .iter()
                .rev()
                .find(|(k, v, _)| k.starts_with("name_") && v == *root)
            {
                error.location = Some(crate::ErrorLocation {
                    file: site.file.clone().into(),
                    line: site.line,
                    column: 1,
                });
            }
            return Err(error);
        }
    }
    for name in &options.operating_currency {
        currency(name).map_err(|e| invalid("operating_currency", name, e))?;
    }
    if let Some(name) = &options.conversion_currency {
        currency(name).map_err(|e| invalid("conversion_currency", name, e))?;
    }
    for (name, places) in &options.display_precision {
        check_precision(name, *places).map_err(|e| invalid("display_precision", name, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustledger_core::{IncompleteAmount, Number, PriceAnnotation};

    #[test]
    fn typed_prices_are_checked_before_inference() {
        let mut parsed = rustledger_parser::parse(
            "2025-01-01 * \"exchange\"\n  Assets:A 3 BTC\n  Assets:Cash\n",
        );
        let d = &mut parsed.directives[0].value;
        for price in [
            PriceAnnotation::unit_incomplete,
            PriceAnnotation::total_incomplete,
        ] {
            for n in [-20, 0, 20] {
                let Directive::Transaction(tx) = d else {
                    panic!("expected transaction")
                };
                tx.postings[0].value.price = Some(Box::new(price(IncompleteAmount::NumberOnly(
                    Number::from(n),
                ))));
                assert_eq!(validate_directive(d).is_ok(), n >= 0);
            }
        }
    }
}
