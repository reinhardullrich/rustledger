//! Exact monetary arithmetic. Representation changes are private so equality,
//! ordering and hashing agree even after a change of representation.
use rust_decimal::Decimal;
mod small;
use bigdecimal::{BigDecimal, num_bigint::BigInt};
use num_rational::BigRational;
use num_traits::{One, Signed, ToPrimitive, Zero};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use small::{checked_add_exact, checked_mul_exact, to_bigdecimal};
use std::cmp::Ordering;
use std::fmt;
use std::ops::{Add, AddAssign, Div, DivAssign, Mul, MulAssign, Neg, Sub, SubAssign};
use std::str::FromStr;

/// A malformed ledger number or an unsupported input scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumberError(&'static str);

impl fmt::Display for NumberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for NumberError {}
impl From<&'static str> for NumberError {
    fn from(message: &'static str) -> Self {
        Self(message)
    }
}

/// An exact signed quantity. No conversion through binary floating point.
///
/// ```
/// use rustledger_core::Number;
/// let mut basis = Number::from(100);
/// basis /= 3;
/// assert_eq!(basis.to_string(), "(100 / 3)");
/// basis *= 3;
/// assert_eq!(basis, Number::from(100));
/// ```
#[derive(Clone, Debug, Eq)]
pub struct Number(Repr);

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum Repr {
    // Written fractional places can exceed the compact coefficient's capacity.
    Small(Decimal, u32),
    Wide(Box<BigDecimal>),
    Ratio(Box<BigRational>),
}

impl Default for Number {
    fn default() -> Self {
        Self::ZERO
    }
}

impl Number {
    /// Additive identity.
    pub const ZERO: Self = Self(Repr::Small(Decimal::ZERO, 0));
    /// Multiplicative identity.
    pub const ONE: Self = Self(Repr::Small(Decimal::ONE, 0));

    /// True if the exact decimal expansion does not terminate.
    #[must_use]
    pub const fn is_recurring(&self) -> bool {
        matches!(self.0, Repr::Ratio(_))
    }

    /// Coefficient at the stored scale, when available for bounded integer
    /// fast paths. On None, operate on the complete Number instead.
    #[must_use]
    pub fn coefficient(&self) -> Option<i128> {
        self.as_decimal()
            .filter(|n| n.scale() == self.scale())
            .map(|n| n.mantissa())
    }

    /// Upper bound for sizing a decimal shift in a display operation.
    pub fn numerator_bits(&self) -> u64 {
        self.ratio().numer().bits()
    }

    /// Truncate toward zero and return None if the integer does not fit in `i64`.
    pub fn to_i64(&self) -> Option<i64> {
        ToPrimitive::to_i64(self)
    }
    /// Truncate toward zero and return None if the integer does not fit in `i32`.
    pub fn to_i32(&self) -> Option<i32> {
        ToPrimitive::to_i32(self)
    }
    /// Truncate toward zero and return None if the integer does not fit in `u32`.
    pub fn to_u32(&self) -> Option<u32> {
        ToPrimitive::to_u32(self)
    }
    /// Truncate toward zero and return None if the integer does not fit in `usize`.
    pub fn to_usize(&self) -> Option<usize> {
        ToPrimitive::to_usize(self)
    }
    /// Approximation for the final rate solver and non-ledger scores.
    pub fn to_f64(&self) -> Option<f64> {
        ToPrimitive::to_f64(self)
    }

    /// Convert to a compact decimal only if no value would be lost.
    #[must_use]
    const fn as_decimal(&self) -> Option<Decimal> {
        match self.0 {
            Repr::Small(n, _) => Some(n),
            _ => None,
        }
    }

    /// True for any written scale of zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        matches!(self.0,Repr::Small(v, _) if v.is_zero())
    }

    /// Absolute value without changing precision.
    #[must_use]
    pub fn abs(&self) -> Self {
        if self.is_sign_negative() {
            -self.clone()
        } else {
            self.clone()
        }
    }

    /// Return the exact numerator and positive denominator as a reduced ratio.
    #[must_use]
    fn ratio(&self) -> BigRational {
        match &self.0 {
            Repr::Small(n, _) => decimal_ratio(n.mantissa().into(), i64::from(n.scale())),
            Repr::Wide(n) => {
                let (m, s) = n.as_bigint_and_exponent();
                decimal_ratio(m, s)
            }
            Repr::Ratio(n) => (**n).clone(),
        }
    }

    /// Return a finite decimal if one exists. Repeating fractions have none.
    #[must_use]
    fn finite_decimal(&self) -> Option<BigDecimal> {
        match &self.0 {
            Repr::Small(n, _) => Some(to_bigdecimal(*n)),
            Repr::Wide(n) => Some((**n).clone()),
            Repr::Ratio(_) => None,
        }
    }

    fn from_literal(n: BigDecimal) -> Self {
        let scale = u32::try_from(n.fractional_digit_count().max(0)).unwrap_or(u32::MAX);
        let mut value = Self::finite(n);
        value.pad_to(scale);
        value
    }

    /// Keep a requested minimum scale without changing the value of a fraction.
    pub(crate) fn pad_to(&mut self, scale: u32) {
        if self.scale() >= scale {
            return;
        }
        match &mut self.0 {
            Repr::Small(n, written) => {
                if scale <= Decimal::MAX_SCALE {
                    n.rescale(scale);
                }
                *written = scale;
            }
            Repr::Wide(n) => **n = n.with_scale(i64::from(scale)),
            Repr::Ratio(_) => {}
        }
    }

    fn finite(n: BigDecimal) -> Self {
        if n.is_zero() {
            return Self::ZERO;
        }
        // Try the source scale before stripping zeros, so 1.2300 stays 1.2300.
        fn compact(x: &BigDecimal) -> Option<Decimal> {
            let (m, scale) = x.as_bigint_and_exponent();
            if !(-28..=28).contains(&scale) {
                return None;
            }
            let m = m
                .to_i128()?
                .checked_mul(10i128.pow(u32::try_from(-scale).unwrap_or(0)))?;
            Decimal::try_from_i128_with_scale(m, u32::try_from(scale).unwrap_or(0)).ok()
        }
        if let Some(value) = compact(&n).or_else(|| compact(&n.normalized())) {
            return Self::compact(value);
        }
        Self(Repr::Wide(Box::new(n)))
    }

    fn reduced(r: BigRational) -> Self {
        if r.is_integer() {
            return Self::finite(BigDecimal::from(r.to_integer()));
        }
        // In lowest terms the expansion terminates iff the only prime
        // factors of the denominator are 2 and 5.
        let mut d = r.denom().clone();
        let twos = d.trailing_zeros().unwrap_or(0);
        d >>= twos;
        let mut fives = 0u64;
        while (&d % 5u32).is_zero() {
            d /= 5u32;
            fives += 1;
        }
        if !d.is_one() {
            return Self(Repr::Ratio(Box::new(r)));
        }
        let scale = twos.max(fives);
        let coefficient = r.numer() * (pow10(scale) / r.denom());
        Self::finite(BigDecimal::new(
            coefficient,
            i64::try_from(scale).expect("in-memory digit count"),
        ))
    }

    /// Divide exactly. A zero denominator has no result.
    #[must_use]
    pub fn checked_div(&self, rhs: impl std::borrow::Borrow<Self>) -> Option<Self> {
        let rhs = rhs.borrow();
        if rhs.is_zero() {
            return None;
        }
        let mut quotient = if let (Some(a), Some(b)) = (self.as_decimal(), rhs.as_decimal())
            && let Some(q) = a.checked_div(b)
            && checked_mul_exact(q, b) == Some(a)
        {
            Self::compact(q.normalize())
        } else {
            Self::reduced(self.ratio() / rhs.ratio())
        };
        quotient.pad_to(self.scale().saturating_sub(rhs.scale()));
        Some(quotient)
    }
}

fn pow10(n: u64) -> BigInt {
    num_traits::pow(
        BigInt::from(10),
        usize::try_from(n).expect("in-memory decimal scale"),
    )
}
fn decimal_ratio(m: BigInt, s: i64) -> BigRational {
    if s == 0 {
        return BigRational::from_integer(m);
    }
    let factor = pow10(s.unsigned_abs());
    if s > 0 {
        BigRational::new(m, factor)
    } else {
        BigRational::from_integer(m * factor)
    }
}

impl From<i8> for Number {
    fn from(n: i8) -> Self {
        Self::from(i32::from(n))
    }
}
impl From<i16> for Number {
    fn from(n: i16) -> Self {
        Self::from(i32::from(n))
    }
}
impl From<i32> for Number {
    fn from(n: i32) -> Self {
        Self::compact(Decimal::from(n))
    }
}
impl From<i64> for Number {
    fn from(n: i64) -> Self {
        Self::compact(Decimal::from(n))
    }
}
impl From<u64> for Number {
    fn from(n: u64) -> Self {
        Self::compact(Decimal::from(n))
    }
}
impl FromStr for Number {
    type Err = NumberError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let s = text.trim();
        if let Some(body) = s.strip_prefix('(').and_then(|v| v.strip_suffix(')'))
            && let Some((a, b)) = body.split_once('/')
        {
            let numerator = a
                .trim()
                .parse::<BigInt>()
                .map_err(|_| "invalid numerator")?;
            let denominator = b
                .trim()
                .parse::<BigInt>()
                .map_err(|_| "invalid denominator")?;
            if denominator.is_zero() {
                return Err("division by zero".into());
            }
            return Ok(Self::reduced(BigRational::new(numerator, denominator)));
        }
        if s.contains(['e', 'E']) {
            return Self::from_scientific(s);
        }
        let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
        if !digits.bytes().all(|c| c.is_ascii_digit() || c == b'.')
            || !digits.bytes().any(|c| c.is_ascii_digit())
        {
            return Err("expected a decimal or (numerator / denominator)".into());
        }
        if let Ok(n) = Decimal::from_str_exact(s)
            && (digits.len() <= Decimal::MAX_SCALE as usize + 1
                || digits
                    .split_once('.')
                    .is_none_or(|(_, frac)| frac.len() == n.scale() as usize))
        {
            return Ok(Self::compact(n));
        }
        s.parse::<BigDecimal>()
            .map(Self::from_literal)
            .map_err(|_| "invalid decimal".into())
    }
}
impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(dp) = f.precision() {
            let places = u32::try_from(dp).map_err(|_| fmt::Error)?;
            let rounded = self.round_dp(places);
            let mut digits = rounded.abs().to_string();
            let scale = rounded.scale() as usize;
            if dp > scale {
                if scale == 0 {
                    digits.push('.');
                }
                digits.extend(std::iter::repeat_n('0', dp - scale));
            }
            return f.pad_integral(!self.is_sign_negative(), "", &digits);
        }
        match &self.0 {
            Repr::Small(n, scale) if *scale > n.scale() => {
                let mut text = n.to_string();
                if n.scale() == 0 {
                    text.push('.');
                }
                text.extend(std::iter::repeat_n('0', (*scale - n.scale()) as usize));
                f.pad(&text)
            }
            Repr::Small(n, _) => fmt::Display::fmt(n, f),
            Repr::Wide(n) => f.write_str(&n.to_plain_string()),
            Repr::Ratio(r) => write!(f, "({} / {})", r.numer(), r.denom()),
        }
    }
}
impl Serialize for Number {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Number {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}
// The display scale is independent of the value. Each value still has one
// canonical numeric representation, including after a wide decimal reduces.
impl PartialEq for Number {
    fn eq(&self, rhs: &Self) -> bool {
        match (&self.0, &rhs.0) {
            (Repr::Small(a, _), Repr::Small(b, _)) => a == b,
            _ => self.0 == rhs.0,
        }
    }
}

impl std::hash::Hash for Number {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match &self.0 {
            Repr::Small(n, _) => n.hash(state),
            other => other.hash(state),
        }
    }
}

impl Ord for Number {
    fn cmp(&self, b: &Self) -> Ordering {
        match (&self.0, &b.0) {
            (Repr::Small(x, _), Repr::Small(y, _)) => x.cmp(y),
            (Repr::Wide(x), Repr::Wide(y)) => x.cmp(y),
            _ => self.ratio().cmp(&b.ratio()),
        }
    }
}
impl PartialOrd for Number {
    fn partial_cmp(&self, b: &Self) -> Option<Ordering> {
        Some(self.cmp(b))
    }
}

impl Neg for Number {
    type Output = Self;
    fn neg(self) -> Self {
        Self(match self.0 {
            Repr::Small(x, scale) => Repr::Small(if x.is_zero() { x.abs() } else { -x }, scale),
            Repr::Wide(x) => Repr::Wide(Box::new(-*x)),
            Repr::Ratio(x) => Repr::Ratio(Box::new(-*x)),
        })
    }
}
impl Add for &Number {
    type Output = Number;
    fn add(self, rhs: Self) -> Number {
        let mut result = if let (Some(a), Some(b)) = (self.as_decimal(), rhs.as_decimal())
            && let Some(n) = checked_add_exact(a, b)
        {
            Number::compact(n)
        } else if let (Some(a), Some(b)) = (self.finite_decimal(), rhs.finite_decimal()) {
            Number::finite(a + b)
        } else {
            return Number::reduced(self.ratio() + rhs.ratio());
        };
        result.pad_to(self.scale().max(rhs.scale()));
        result
    }
}
impl Sub for &Number {
    type Output = Number;
    fn sub(self, rhs: Self) -> Number {
        self + &(-rhs.clone())
    }
}
impl Mul for &Number {
    type Output = Number;
    fn mul(self, rhs: Self) -> Number {
        let mut result = if let (Some(a), Some(b)) = (self.as_decimal(), rhs.as_decimal())
            && let Some(n) = checked_mul_exact(a, b)
        {
            Number::compact(n)
        } else if let (Some(a), Some(b)) = (self.finite_decimal(), rhs.finite_decimal()) {
            Number::finite(a * b)
        } else {
            return Number::reduced(self.ratio() * rhs.ratio());
        };
        result.pad_to(self.scale().saturating_add(rhs.scale()));
        result
    }
}
impl Div for &Number {
    type Output = Number;
    fn div(self, rhs: Self) -> Number {
        self.checked_div(rhs).expect("division by zero")
    }
}
macro_rules! arithmetic {
    ($trait:ident,$method:ident,$assign:ident,$update:ident) => {
        impl $trait for Number {
            type Output = Self;
            fn $method(self, rhs: Self) -> Self {
                (&self).$method(&rhs)
            }
        }
        impl $trait<i32> for Number {
            type Output = Self;
            fn $method(self, rhs: i32) -> Self {
                self.$method(Self::from(rhs))
            }
        }
        impl $trait<&Number> for Number {
            type Output = Self;
            fn $method(self, rhs: &Self) -> Self {
                (&self).$method(rhs)
            }
        }
        impl $trait<Number> for &Number {
            type Output = Number;
            fn $method(self, rhs: Number) -> Number {
                self.$method(&rhs)
            }
        }
        impl $assign for Number {
            fn $update(&mut self, rhs: Self) {
                *self = (&*self).$method(&rhs);
            }
        }
        impl $assign<&Number> for Number {
            fn $update(&mut self, rhs: &Number) {
                *self = (&*self).$method(rhs);
            }
        }
        impl $assign<i32> for Number {
            fn $update(&mut self, rhs: i32) {
                self.$update(Self::from(rhs));
            }
        }
    };
}
arithmetic!(Add, add, AddAssign, add_assign);
arithmetic!(Sub, sub, SubAssign, sub_assign);
arithmetic!(Mul, mul, MulAssign, mul_assign);
arithmetic!(Div, div, DivAssign, div_assign);
impl std::iter::Sum for Number {
    fn sum<I: Iterator<Item = Self>>(values: I) -> Self {
        values.fold(Self::ZERO, |a, b| a + b)
    }
}

/// Parse literal digits directly. No floating point value is constructed.
#[macro_export]
macro_rules! dec {
    (-$value:literal) => {
        -$crate::dec!($value)
    };
    ($value:literal) => {
        stringify!($value)
            .replace('_', "")
            .parse::<$crate::Number>()
            .expect("valid ledger literal")
    };
}

#[allow(missing_docs)]
impl Number {
    pub const MAX: Self = Self::compact(Decimal::MAX);
    pub const MIN: Self = Self::compact(Decimal::MIN);
    /// Limit explicit input and display scales to bound padding allocations.
    pub const MAX_INPUT_SCALE: u32 = 1_000_000;
    pub const TEN: Self = Self::compact(Decimal::TEN);
    pub const TWO: Self = Self::compact(Decimal::TWO);
    pub const NEGATIVE_ONE: Self = Self::compact(Decimal::NEGATIVE_ONE);
    const fn compact(n: Decimal) -> Self {
        Self(Repr::Small(n, n.scale()))
    }
    #[cfg(test)]
    pub(crate) const fn from_parts(lo: u32, mid: u32, hi: u32, negative: bool, scale: u32) -> Self {
        Self::compact(Decimal::from_parts(lo, mid, hi, negative, scale))
    }
    pub(crate) fn negative_zero(scale: u32) -> Self {
        let mut zero = Decimal::new(0, scale.min(Decimal::MAX_SCALE));
        zero.set_sign_negative(true);
        Self(Repr::Small(zero, scale))
    }
    pub fn from_str_exact(s: &str) -> Result<Self, NumberError> {
        if s.contains(['e', 'E']) {
            return Err("expected plain decimal notation".into());
        }
        s.parse()
    }
    pub fn new(n: i64, s: u32) -> Self {
        Self::from_i128_with_scale(i128::from(n), s)
    }
    pub fn try_new(n: i64, s: u32) -> Result<Self, NumberError> {
        Self::try_from_i128_with_scale(i128::from(n), s)
    }
    pub fn from_i128_with_scale(m: i128, s: u32) -> Self {
        if let Ok(n) = Decimal::try_from_i128_with_scale(m, s) {
            return Number::compact(n);
        }
        Self::from_literal(BigDecimal::new(m.into(), s.into()))
    }
    pub fn try_from_i128_with_scale(m: i128, s: u32) -> Result<Self, NumberError> {
        if s > Self::MAX_INPUT_SCALE {
            return Err(NumberError("scale exceeds one million places"));
        }
        Ok(Self::from_i128_with_scale(m, s))
    }
    pub fn from_scientific(s: &str) -> Result<Self, NumberError> {
        if s.contains('_') {
            return Err("invalid scientific notation".into());
        }
        let v = s
            .parse::<BigDecimal>()
            .map_err(|_| "invalid scientific notation")?;
        if v.fractional_digit_count().unsigned_abs() > u64::from(Self::MAX_INPUT_SCALE) {
            return Err("exponent too large".into());
        }
        Ok(Self::from_literal(v))
    }
    pub fn scale(&self) -> u32 {
        match &self.0 {
            Repr::Small(_, scale) => *scale,
            Repr::Wide(n) => u32::try_from(n.fractional_digit_count().max(0)).unwrap_or(u32::MAX),
            Repr::Ratio(_) => 0,
        }
    }
    pub fn normalize(&self) -> Self {
        match &self.0 {
            Repr::Small(n, _) => Self::compact(n.normalize()),
            Repr::Wide(n) => Self::finite(n.normalized()),
            Repr::Ratio(_) => self.clone(),
        }
    }
    pub fn is_sign_negative(&self) -> bool {
        match &self.0 {
            Repr::Small(n, _) => n.is_sign_negative(),
            Repr::Wide(n) => n.is_negative(),
            Repr::Ratio(n) => n.is_negative(),
        }
    }
    pub fn is_sign_positive(&self) -> bool {
        !self.is_sign_negative()
    }
    pub fn signum(&self) -> Self {
        if self.is_zero() {
            Self::ZERO
        } else if self.is_sign_negative() {
            Self::NEGATIVE_ONE
        } else {
            Self::ONE
        }
    }
    pub fn is_integer(&self) -> bool {
        match &self.0 {
            Repr::Small(n, _) => n.fract().is_zero(),
            Repr::Wide(n) => n.is_integer(),
            Repr::Ratio(_) => false,
        }
    }
    pub fn checked_rem(&self, b: Self) -> Option<Self> {
        if b.is_zero() {
            None
        } else {
            Some(Self::reduced(self.ratio() % b.ratio()))
        }
    }
    pub fn trunc(&self) -> Self {
        Self::finite(BigDecimal::from(self.ratio().to_integer()))
    }
    pub fn fract(&self) -> Self {
        self - &self.trunc()
    }
    pub fn floor(&self) -> Self {
        Self::reduced(self.ratio().floor())
    }
    pub fn ceil(&self) -> Self {
        Self::reduced(self.ratio().ceil())
    }
    pub fn round(&self) -> Self {
        self.round_dp(0)
    }
    pub fn round_dp(&self, s: u32) -> Self {
        if !self.is_recurring() && self.scale() <= s {
            return self.clone();
        }
        if let Some(n) = self.as_decimal() {
            let mut rounded = Self::compact(n.round_dp(s));
            rounded.pad_to(s);
            return rounded;
        }
        let r = self.ratio() * pow10(s.into());
        let mut i = r.to_integer();
        let delta = (r.numer() % r.denom()).abs() * 2u32;
        let increment = delta > *r.denom() || (delta == *r.denom() && !(&i % 2u32).is_zero());
        if increment {
            i += r.numer().signum();
        }
        Self::finite(BigDecimal::new(i, s.into()))
    }
    pub fn rescale(&mut self, s: u32) {
        if self.is_recurring() || self.scale() > s {
            *self = self.round_dp(s);
        }
        self.pad_to(s);
    }
    pub fn to_plain_string(&self) -> String {
        self.to_string()
    }
    pub fn normalized(&self) -> Self {
        self.normalize()
    }
    pub fn fractional_digit_count(&self) -> i64 {
        self.scale().into()
    }
    pub fn abs_sub(&self, other: &Self) -> Self {
        if self > other {
            self - other
        } else {
            Self::ZERO
        }
    }
}
impl From<u32> for Number {
    fn from(n: u32) -> Self {
        Self::compact(Decimal::from(n))
    }
}
impl From<u8> for Number {
    fn from(n: u8) -> Self {
        Self::compact(Decimal::from(n))
    }
}
impl From<i128> for Number {
    fn from(n: i128) -> Self {
        Self::from_i128_with_scale(n, 0)
    }
}
impl From<usize> for Number {
    fn from(n: usize) -> Self {
        Self::finite(BigDecimal::from(BigInt::from(n)))
    }
}
impl From<u128> for Number {
    fn from(n: u128) -> Self {
        Self::finite(BigDecimal::from(BigInt::from(n)))
    }
}
impl num_traits::Zero for Number {
    fn zero() -> Self {
        Self::ZERO
    }
    fn is_zero(&self) -> bool {
        self.is_zero()
    }
}
impl num_traits::One for Number {
    fn one() -> Self {
        Self::ONE
    }
}
impl num_traits::ToPrimitive for Number {
    fn to_f64(&self) -> Option<f64> {
        self.ratio().to_f64().filter(|x| x.is_finite())
    }
    fn to_i64(&self) -> Option<i64> {
        self.ratio().to_integer().to_i64()
    }
    fn to_u64(&self) -> Option<u64> {
        self.ratio().to_integer().to_u64()
    }
    fn to_i128(&self) -> Option<i128> {
        self.ratio().to_integer().to_i128()
    }
}
impl std::ops::Rem for Number {
    type Output = Self;
    fn rem(self, b: Self) -> Self {
        self.checked_rem(b).expect("remainder by zero")
    }
}
impl<'a> std::iter::Sum<&'a Number> for Number {
    fn sum<I: Iterator<Item = &'a Number>>(values: I) -> Self {
        values.fold(Self::ZERO, |a, b| &a + b)
    }
}

impl Number {
    /// Exponentiation by squaring for non-negative powers.
    pub fn checked_powu(&self, n: u64) -> Option<Self> {
        Some(num_traits::pow(self.clone(), usize::try_from(n).ok()?))
    }
}

impl TryFrom<Number> for f64 {
    type Error = &'static str;
    fn try_from(n: Number) -> Result<Self, Self::Error> {
        n.to_f64().ok_or("not a finite f64")
    }
}

impl fmt::LowerExp for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(n) = self.as_decimal() {
            return fmt::LowerExp::fmt(&n, f);
        }
        if let Some(n) = self.finite_decimal() {
            return fmt::LowerExp::fmt(&n, f);
        }
        fmt::Display::fmt(self, f)
    }
}

impl Neg for &Number {
    type Output = Number;
    fn neg(self) -> Number {
        -self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn number(s: &str) -> Number {
        s.parse().unwrap()
    }

    #[test]
    fn abs_clears_display_zero_sign_without_losing_scale() {
        let n = Number::negative_zero(3);
        assert!(n.is_sign_negative());
        assert_eq!(n.abs().to_string(), "0.000");
    }

    #[test]
    fn written_scale_survives_compaction_and_serialization() {
        for (whole, scale) in [
            ("0", 40),
            ("1", 29),
            ("9", 28),
            ("1000000000000000000000", 8),
        ] {
            let text = format!("{whole}.{}", "0".repeat(scale));
            let value = number(&text);
            assert_eq!(value.to_string(), text);
            assert_eq!(value.scale() as usize, scale);
            assert_eq!(value.cmp(&number(whole)), Ordering::Equal);
            let mut set = std::collections::HashSet::new();
            set.insert(value.clone());
            assert!(set.contains(&number(whole)));
            let decoded: Number =
                serde_json::from_str(&serde_json::to_string(&value).unwrap()).unwrap();
            assert_eq!(decoded.to_string(), text);
            for result in [
                &value + &Number::ZERO,
                &value * &Number::ONE,
                &value / &Number::ONE,
            ] {
                assert_eq!(result.to_string(), text);
            }
            assert_eq!((&value - &value).scale(), value.scale());
            assert_eq!((&value * &number("0.00")).scale(), value.scale() + 2);
            assert_eq!((&value * &number("1.00")).scale(), value.scale() + 2);
            assert_eq!((&value / &number("1.00")).scale(), value.scale() - 2);
            assert_eq!(format!("{value:.2}"), format!("{whole}.00"));
        }
    }

    #[test]
    fn backends_promote_and_reduce_without_loss() {
        let third = Number::from(100) / 3;
        assert!(matches!(third.0, Repr::Ratio(_)));
        assert!(matches!((third * 3).0, Repr::Small(_, _)));
        let tiny = Number::new(1, 18) * Number::new(1, 11);
        assert!(matches!(tiny.0, Repr::Wide(_)));
        assert!(matches!((tiny * 10).0, Repr::Small(_, _)));
    }

    #[test]
    fn mixed_arithmetic_matches_independent_ratios() {
        let values = [
            (1, 3),
            (-110, 7),
            (0, 1),
            (1, 10_i128.pow(30)),
            (i128::MAX, 1),
            (12345, 1000),
            (-5, 12),
            (1, 512),
        ];
        for (a, b) in values {
            for (c, d) in values {
                let r = |x: i128, y: i128| BigRational::new(BigInt::from(x), BigInt::from(y));
                let x = number(&format!("({a}/{b})"));
                let y = number(&format!("({c}/{d})"));
                assert_eq!((&x + &y).ratio(), r(a, b) + r(c, d));
                assert_eq!((&x - &y).ratio(), r(a, b) - r(c, d));
                assert_eq!((&x * &y).ratio(), r(a, b) * r(c, d));
                if c != 0 {
                    assert_eq!((&x / &y).ratio(), r(a, b) / r(c, d));
                }
            }
        }
    }
}
