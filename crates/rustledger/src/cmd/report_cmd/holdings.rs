//! Holdings report - Investment holdings with cost basis.

use super::{NumberFormats, OutputFormat, csv_escape, json_escape, push_padded};
use anyhow::Result;
use rust_decimal::Decimal;
use rustledger_core::{Directive, DisplayContext};
use std::collections::BTreeMap;
use std::io::Write;

/// Generate a holdings report with cost basis.
pub(super) fn report_holdings<W: Write>(
    directives: &[Directive],
    account_types: &rustledger_core::AccountTypes,
    account_filter: Option<&str>,
    ctx: &DisplayContext,
    format: &OutputFormat,
    writer: &mut W,
) -> Result<()> {
    // A unit can have lots denominated in several different currencies.
    // None means no cost was supplied.
    let mut holdings = BTreeMap::new();

    for directive in directives {
        if let Directive::Transaction(txn) = directive {
            for posting in &txn.postings {
                if let Some(filter) = account_filter
                    && !posting.account.starts_with(filter)
                {
                    continue;
                }

                let account_str: &str = &posting.account;
                // Configured Assets root, not a hardcoded prefix (L5).
                if account_types.kind(account_str) != Some(rustledger_core::AccountTypeKind::Assets)
                {
                    continue;
                }

                if let Some(amount) = posting.amount() {
                    let basis = if posting
                        .cost
                        .as_ref()
                        .is_some_and(|cost| cost.number.is_some() && cost.currency.is_some())
                    {
                        Some(rustledger_booking::posting_weight(posting).ok_or_else(|| {
                            anyhow::anyhow!(
                                "Cannot determine exact cost for {} on {}",
                                posting.account,
                                txn.date
                            )
                        })?)
                    } else {
                        None
                    };
                    let key = (
                        posting.account.clone(),
                        amount.currency.clone(),
                        basis.as_ref().map(|b| b.currency.clone()),
                    );
                    let entry = holdings
                        .entry(key)
                        .or_insert((Decimal::ZERO, Decimal::ZERO));
                    entry.0 = rustledger_core::checked_add_exact(entry.0, amount.number)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Holdings quantity out of range for {}",
                                posting.account
                            )
                        })?;
                    if let Some(basis) = basis {
                        entry.1 = rustledger_core::checked_add_exact(entry.1, basis.number)
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Holdings cost out of range for {}",
                                    posting.account
                                )
                            })?;
                    }
                }
            }
        }
    }

    // Collect rows: (account, units, currency, cost basis, cost currency).
    // Units and cost basis render through the ledger's DisplayContext so
    // precision follows ledger convention, not booking-arithmetic scale (U4).
    // Units keep the places they have, up to the most the ledger wrote for
    // the commodity (`format_units_number`): 25.5 VTI in a ledger of whole
    // VTI is `25.5`, not `26` (#3359). The cost basis is money, at the
    // display precision.
    let mut formats = NumberFormats::new(ctx);
    let mut rows: Vec<(String, String, String, String, String)> = Vec::new();
    for ((account, currency, basis_currency), &(units, basis)) in &holdings {
        if units.is_zero() {
            continue;
        }
        let mut units_shown = String::new();
        let mut cost_basis_shown = String::new();
        if matches!(format, OutputFormat::Json | OutputFormat::Csv) {
            units_shown = units.to_string();
            if basis_currency.is_some() {
                cost_basis_shown = basis.to_string();
            }
        } else {
            formats.push_units(units, currency.as_str(), &mut units_shown);
            if let Some(ccy) = basis_currency {
                formats.push(basis, ccy.as_str(), &mut cost_basis_shown);
            }
        }
        rows.push((
            account.to_string(),
            units_shown,
            currency.to_string(),
            cost_basis_shown,
            basis_currency
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
        ));
    }

    match format {
        OutputFormat::Csv => {
            writeln!(writer, "account,units,currency,cost_basis,cost_currency")?;
            for (account, units, currency, cost_basis, cost_currency) in &rows {
                // `csv_escape` on the numeric fields: with `render_commas`
                // they contain thousands separators (review catch).
                writeln!(
                    writer,
                    "{},{},{},{},{}",
                    csv_escape(account),
                    csv_escape(units),
                    currency,
                    csv_escape(cost_basis),
                    cost_currency
                )?;
            }
        }
        OutputFormat::Json => {
            writeln!(writer, "[")?;
            for (i, (account, units, currency, cost_basis, cost_currency)) in
                rows.iter().enumerate()
            {
                let comma = if i < rows.len() - 1 { "," } else { "" };
                writeln!(
                    writer,
                    r#"  {{"account": "{}", "units": "{}", "currency": "{}", "cost_basis": "{}", "cost_currency": "{}"}}{}"#,
                    json_escape(account),
                    units,
                    currency,
                    cost_basis,
                    cost_currency,
                    comma
                )?;
            }
            writeln!(writer, "]")?;
        }
        OutputFormat::Text => {
            writeln!(writer, "Holdings")?;
            writeln!(writer, "{}", "=".repeat(80))?;
            writeln!(writer)?;
            writeln!(
                writer,
                "{:50} {:>12} {:>6} {:>12} {:>6}",
                "Account", "Units", "Curr", "Cost Basis", "Curr"
            )?;
            writeln!(writer, "{}", "-".repeat(80))?;

            // `{account:50} {units:>12} {currency:>6} {cost_basis:>12}
            // {cost_currency:>6}`, laid out by hand into one reused line:
            // `fmt` pads one `char` at a time.
            let mut line = String::new();
            for (account, units, currency, cost_basis, cost_currency) in &rows {
                line.clear();
                push_padded(&mut line, account, 50, false);
                line.push(' ');
                push_padded(&mut line, units, 12, true);
                line.push(' ');
                push_padded(&mut line, currency, 6, true);
                line.push(' ');
                push_padded(&mut line, cost_basis, 12, true);
                line.push(' ');
                push_padded(&mut line, cost_currency, 6, true);
                line.push('\n');
                writer.write_all(line.as_bytes())?;
            }
        }
    }

    Ok(())
}
