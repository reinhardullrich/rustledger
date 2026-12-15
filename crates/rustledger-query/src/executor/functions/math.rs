//! Math function implementations for the BQL executor.

use rustledger_core::Number;

use crate::error::QueryError;

use super::super::Executor;
use super::super::types::Value;

impl Executor<'_> {
    /// Value-core for ROUND, called by the eager registry; the lazy path reaches
    /// it through delegation. Supports negative precision (rounds tens/hundreds),
    /// matching Python/beanquery `round`.
    pub(crate) fn round_on_values(args: &[Value]) -> Result<Value, QueryError> {
        if args.is_empty() || args.len() > 2 {
            return Err(QueryError::InvalidArguments(
                "ROUND".to_string(),
                "expected 1 or 2 arguments".to_string(),
            ));
        }

        let val = args[0].clone();
        let decimals: i64 = if args.len() == 2 {
            args[1]
                .whole_i64()
                .ok_or_else(|| QueryError::Type("ROUND second arg must be integer".into()))?
        } else {
            0
        };

        if decimals > 1_000_000 && matches!(&val, Value::Number(n) if n.is_recurring()) {
            return Err(QueryError::InvalidArguments(
                "ROUND".into(),
                "requested precision exceeds one million places".into(),
            ));
        }
        match val {
            Value::Number(n) => Ok(Value::Number(round_decimal(n, decimals))),
            Value::Null => Ok(Value::Null),
            _ => Err(QueryError::Type("ROUND expects a number".to_string())),
        }
    }
}

/// Round `n` to `places` decimal places, matching Python's `round` (and thus
/// beanquery): a NEGATIVE `places` rounds to the left of the decimal point
/// (tens, hundreds, …). Uses banker's rounding (half-to-even), consistent with
/// `Number::round_dp`.
///
/// The old code cast `places` to `u32`, so a negative value wrapped to a huge
/// precision and `round_dp` became a silent no-op.
fn round_decimal(n: Number, places: i64) -> Number {
    if places >= 0 {
        return n.round_dp(u32::try_from(places).unwrap_or(u32::MAX));
    }
    let k = places.unsigned_abs();
    // Avoid allocating an enormous power for a trivially zero result.
    if k > n.numerator_bits() {
        return Number::ZERO;
    }
    let scale = Number::TEN.checked_powu(k).expect("in-memory digit count");
    (n / &scale).round() * scale
}
