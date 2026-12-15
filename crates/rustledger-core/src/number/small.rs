//! Arithmetic on the compact representation. Escalate before accepting any rounded value.
use bigdecimal::BigDecimal;
use rust_decimal::Decimal;
pub(super) fn to_bigdecimal(d: Decimal) -> BigDecimal {
    BigDecimal::new(d.mantissa().into(), d.scale().into())
}
pub(super) fn checked_add_exact(a: Decimal, b: Decimal) -> Option<Decimal> {
    let result = a.checked_add(b)?;
    if result.scale() < a.scale().max(b.scale())
        && to_bigdecimal(result) != to_bigdecimal(a) + to_bigdecimal(b)
    {
        return None;
    }
    Some(result)
}
pub(super) fn checked_mul_exact(a: Decimal, b: Decimal) -> Option<Decimal> {
    let product = a.checked_mul(b)?;
    if product.scale() < a.scale() + b.scale()
        && to_bigdecimal(product) != to_bigdecimal(a) * to_bigdecimal(b)
    {
        return None;
    }
    Some(product)
}
