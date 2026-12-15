//! Exact ledger arithmetic on Number.
//! Only the compact branch of Number uses a bounded machine decimal.
use crate::Number;

/// Pad finite values without changing significant digits or rounding fractions.
pub fn with_ideal_scale(mut q: Number, s: i64) -> Number {
    q.pad_to(u32::try_from(s).unwrap_or_default());
    q
}
/// Round a display copy, preserving a negative sign on displayed zero.
pub fn round_dp_python(n: Number, dp: u32) -> Number {
    let mut value = n.round_dp(dp);
    value.pad_to(dp);
    if value.is_zero() && n.is_sign_negative() {
        return Number::negative_zero(dp);
    }
    value
}
