//! One withdrawal and at most one settlement, read from the source transaction.
//! The canonical ledger expands this into balanced postings on each event.
use crate::{Account, AccountTypes, Amount, MetaValue, Moment, Number, Transaction};

/// The only four valid states for an owned-asset movement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Settlement {
    /// Source and destination change together.
    Immediate,
    /// The principal remains entirely in transit.
    Pending,
    /// The whole principal arrived.
    Received(Moment),
    /// The whole principal came back to the source.
    Returned(Moment),
}

/// A transfer as recorded, before expanding it into ledger events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    /// Unique within the journal.
    pub id: String,
    /// Original owner account.
    pub source: Account,
    /// Intended recipient, even for an eventual return.
    pub destination: Account,
    /// Positive principal excluding departure fees.
    pub principal: Amount,
    /// Primary moment of the source transaction.
    pub departure: Moment,
    /// Receipt state at this journal revision.
    pub settlement: Settlement,
}

impl Transfer {
    /// Read a recorded receipt or return without changing its source spelling.
    pub fn settlement_moment(value: &MetaValue) -> Result<Moment, String> {
        match value {
            MetaValue::Date(date) => Ok(Moment::Date(*date)),
            MetaValue::String(raw) => raw.parse(),
            _ => Err("expected a date, quoted timestamp or pending receipt".into()),
        }
    }

    /// Internal movements may only connect asset or liability accounts.
    pub fn validate_endpoint(account: &Account, types: &AccountTypes) -> Result<(), String> {
        use crate::AccountTypeKind::{Assets, Liabilities};
        if !matches!(types.kind(account.as_str()), Some(Assets | Liabilities)) {
            return Err(format!(
                "transfer endpoint {account} must be an asset or liability account"
            ));
        }
        Ok(())
    }

    /// The same fee rules apply before and after the transfer has been split into lots.
    pub fn validate_fee_accounts(
        postings: &[crate::Spanned<crate::Posting>],
        destination: &Account,
        types: &AccountTypes,
    ) -> Result<(), String> {
        if postings
            .chunks_exact(2)
            .any(|pair| pair[0].account == pair[1].account)
        {
            return Err("a transfer fee must use two different accounts".into());
        }
        for p in postings {
            let amount = p.amount().ok_or("transfer fees need explicit amounts")?;
            if amount.number < Number::ZERO {
                Self::validate_endpoint(&p.account, types).map_err(|_| {
                    format!(
                        "transfer fee source {} must be an asset or liability account",
                        p.account
                    )
                })?;
            }
            if p.account == *destination
                || (amount.number > Number::ZERO
                    && p.account.as_str().split(':').next() != Some(types.expenses.as_str()))
            {
                return Err("only expense postings may receive a transfer fee".into());
            }
        }
        Ok(())
    }

    /// Read a source transaction. Ordinary transactions have no transfer ID.
    ///
    /// # Errors
    /// Rejects inconsistent principal postings, fees or settlement instructions.
    pub fn read(tx: &Transaction, types: &AccountTypes) -> Result<Option<Self>, String> {
        let id =
            match tx.meta.get("transfer_id") {
                None => return Ok(None),
                Some(MetaValue::String(s))
                    if !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) =>
                {
                    s.clone()
                }
                _ => return Err(
                    "transfer_id must be a quoted identifier containing letters, digits, - or _"
                        .into(),
                ),
            };
        let transit = Account::new(format!("{}:Transit", types.assets));
        let [a, b, ..] = tx.postings.as_slice() else {
            return Err("expected source and destination postings".into());
        };
        Self::validate_endpoint(&a.account, types)?;
        Self::validate_endpoint(&b.account, types)?;
        let sent = a
            .units
            .as_ref()
            .and_then(|u| u.as_amount())
            .ok_or("explicit withdrawal required")?;
        let principal = -sent;
        if sent.number >= Number::ZERO
            || b.units.as_ref().and_then(|u| u.as_amount()) != Some(&principal)
            || a.account == b.account
            || a.account == transit
            || b.account == transit
            || a.price.is_some()
            || b.price.is_some()
            || b.cost.is_some()
            || a.cost.as_ref().is_some_and(|c| c.merge)
        {
            return Err("expected a withdrawal and one equal receipt of the same asset in another account. Put fees in separate postings and cost only on the source".into());
        }
        if tx.postings[2..].iter().any(|p| p.account == transit) {
            return Err("fees cannot use the transit account".into());
        }
        Self::validate_fee_accounts(&tx.postings[2..], &b.account, types)?;
        let departure = match tx.execution() {
            Some(key) => key.moment()?,
            None => Moment::from_metadata(tx.date, &tx.meta)?,
        };
        let settlement = match (tx.meta.get("received"), tx.meta.get("returned_at")) {
            (None, None) => Settlement::Immediate,
            (Some(_), Some(_)) => return Err("choose one receipt or return".into()),
            (Some(MetaValue::String(s)), None) if s == "pending" => Settlement::Pending,
            (Some(v), None) | (None, Some(v)) => {
                let back = tx.meta.contains_key("returned_at");
                let end = Self::settlement_moment(v)?;
                let later = match (departure, end) {
                    (Moment::Instant(a), Moment::Instant(b)) => a < b,
                    (Moment::Date(a), Moment::Date(b)) => a < b,
                    _ => false,
                };
                if !back && end == departure {
                    Settlement::Immediate
                } else if !later {
                    return Err(
                        "receipt or return must follow departure with the same time precision"
                            .into(),
                    );
                } else if back {
                    Settlement::Returned(end)
                } else {
                    Settlement::Received(end)
                }
            }
        };
        Ok(Some(Self {
            id,
            source: a.account.clone(),
            destination: b.account.clone(),
            principal,
            departure,
            settlement,
        }))
    }
}
