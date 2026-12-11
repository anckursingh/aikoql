//! The metric decimal: a scaled 128-bit integer of at most 38 digits (every 38-digit value fits an
//! i128). Results are exact, or round half away from zero to a stated scale; a value that does not
//! fit is [`DecimalError::Overflow`], never a wrapped or f64-rounded one. Multiplication, division
//! and rescaling go through a 256-bit magnitude, which holds any product of two 38-digit values.

use std::cmp::Ordering;

/// The most digits (and the largest scale) a decimal holds.
pub const MAX_DIGITS: u32 = 38;

const LIMIT: u128 = 100_000_000_000_000_000_000_000_000_000_000_000_000; // 10^38

/// Why a decimal could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecimalError {
    /// Not `-?digits[.digits]` in ASCII, or not a finite number.
    Malformed,
    /// More than 38 digits, or a scale past 38.
    Overflow,
    DivisionByZero,
}

/// `mantissa / 10^scale`, with `|mantissa| < 10^38` and `scale <= 38`.
#[derive(Clone, Copy, Debug)]
pub struct Decimal {
    m: i128,
    s: u32,
}

impl Decimal {
    pub const ZERO: Decimal = Decimal { m: 0, s: 0 };

    /// `-?digits[.digits]`, ASCII only; leading zeros are not significant.
    pub fn parse(text: &str) -> Result<Decimal, DecimalError> {
        let b = text.as_bytes();
        let (neg, body) = match b.first() {
            Some(b'-') => (true, &b[1..]),
            _ => (false, b),
        };
        let (int, frac) = match body.iter().position(|&c| c == b'.') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &body[..0]),
        };
        let digits = |p: &[u8]| !p.is_empty() && p.iter().all(u8::is_ascii_digit);
        if !digits(int) || (frac.len() != body.len() - int.len() && !digits(frac)) {
            return Err(DecimalError::Malformed);
        }
        if body.len() > int.len() && frac.is_empty() {
            return Err(DecimalError::Malformed);
        }
        let int = &int[int.iter().take_while(|&&c| c == b'0').count()..];
        if frac.len() > MAX_DIGITS as usize || int.len() + frac.len() > MAX_DIGITS as usize {
            return Err(DecimalError::Overflow);
        }
        let m = int
            .iter()
            .chain(frac)
            .fold(0i128, |m, c| m * 10 + i128::from(c - b'0'));
        Ok(Decimal {
            m: if neg { -m } else { m },
            s: frac.len() as u32,
        })
    }

    /// The shortest text that reads back to `f`, read exactly.
    pub fn from_f64(f: f64) -> Result<Decimal, DecimalError> {
        if !f.is_finite() {
            return Err(DecimalError::Malformed);
        }
        Decimal::parse(&format!("{f}"))
    }

    /// An integer, exactly.
    pub fn from_i64(i: i64) -> Decimal {
        Decimal {
            m: i128::from(i),
            s: 0,
        }
    }

    pub fn scale(&self) -> u32 {
        self.s
    }

    pub fn is_zero(&self) -> bool {
        self.m == 0
    }

    pub fn is_negative(&self) -> bool {
        self.m < 0
    }

    /// Rounded half away from zero to an integer, if it fits 64 bits.
    pub fn round_to_i64(&self) -> Result<i64, DecimalError> {
        i64::try_from(self.rescale(0)?.m).map_err(|_| DecimalError::Overflow)
    }

    /// The nearest f64.
    pub fn to_f64(&self) -> f64 {
        self.to_string().parse().unwrap_or(f64::NAN)
    }

    /// The value at `scale`, padded with zeros or rounded half away from zero.
    pub fn rescale(&self, scale: u32) -> Result<Decimal, DecimalError> {
        if scale > MAX_DIGITS {
            return Err(DecimalError::Overflow);
        }
        let mag = U256::from(self.m.unsigned_abs());
        let mag = if scale >= self.s {
            mag.mul(&U256::pow10(scale - self.s))
                .ok_or(DecimalError::Overflow)?
        } else {
            mag.round_div(&U256::pow10(self.s - scale))
        };
        finish(self.m < 0, mag, scale)
    }

    /// Rounded to `scale`, then refused unless it has at most `precision` digits.
    pub fn fit(&self, precision: u32, scale: u32) -> Result<Decimal, DecimalError> {
        let r = self.rescale(scale)?;
        let cap = U256::pow10(precision.min(MAX_DIGITS));
        if U256::from(r.m.unsigned_abs()).cmp(&cap) != Ordering::Less {
            return Err(DecimalError::Overflow);
        }
        Ok(r)
    }

    /// Exact, at the larger scale.
    pub fn add(&self, other: &Decimal) -> Result<Decimal, DecimalError> {
        let s = self.s.max(other.s);
        let (a, b) = (self.aligned(s), other.aligned(s));
        let (neg, mag) = match (self.m < 0, other.m < 0) {
            (x, y) if x == y => (x, a.add(&b).ok_or(DecimalError::Overflow)?),
            (x, _) => match a.cmp(&b) {
                Ordering::Less => (!x, b.sub(&a)),
                _ => (x, a.sub(&b)),
            },
        };
        finish(neg, mag, s)
    }

    pub fn sub(&self, other: &Decimal) -> Result<Decimal, DecimalError> {
        self.add(&Decimal {
            m: -other.m,
            s: other.s,
        })
    }

    /// Exact, at the sum of the scales.
    pub fn mul(&self, other: &Decimal) -> Result<Decimal, DecimalError> {
        let s = self.s + other.s;
        if s > MAX_DIGITS {
            return Err(DecimalError::Overflow);
        }
        let mag = U256::from(self.m.unsigned_abs())
            .mul(&U256::from(other.m.unsigned_abs()))
            .ok_or(DecimalError::Overflow)?;
        finish((self.m < 0) != (other.m < 0), mag, s)
    }

    /// `self * other` at `scale`: the exact product, then padded or rounded half away from zero.
    /// Fits whenever the result at `scale` does, whatever the two input scales add up to.
    pub fn mul_at(&self, other: &Decimal, scale: u32) -> Result<Decimal, DecimalError> {
        if scale > MAX_DIGITS {
            return Err(DecimalError::Overflow);
        }
        let mag = U256::from(self.m.unsigned_abs())
            .mul(&U256::from(other.m.unsigned_abs()))
            .ok_or(DecimalError::Overflow)?;
        let exact = self.s + other.s;
        let mag = if scale >= exact {
            mag.mul(&U256::pow10(scale - exact))
                .ok_or(DecimalError::Overflow)?
        } else {
            mag.round_div(&U256::pow10(exact - scale))
        };
        finish((self.m < 0) != (other.m < 0), mag, scale)
    }

    /// `self / other` at `scale`, rounded half away from zero.
    pub fn div(&self, other: &Decimal, scale: u32) -> Result<Decimal, DecimalError> {
        if other.m == 0 {
            return Err(DecimalError::DivisionByZero);
        }
        if scale > MAX_DIGITS {
            return Err(DecimalError::Overflow);
        }
        let (a, b) = (
            U256::from(self.m.unsigned_abs()),
            U256::from(other.m.unsigned_abs()),
        );
        // self / other = (a / 10^sa) / (b / 10^sb) = a * 10^(scale + sb - sa) / b at `scale`
        let e = i64::from(scale) + i64::from(other.s) - i64::from(self.s);
        let (num, den) = if e >= 0 {
            // past 256 bits the quotient is past 10^38 too: b < 10^38 and 2^256 > 10^76
            let num = a
                .mul(&U256::pow10(e as u32))
                .ok_or(DecimalError::Overflow)?;
            (num, b)
        } else {
            (
                a,
                b.mul(&U256::pow10((-e) as u32))
                    .ok_or(DecimalError::Overflow)?,
            )
        };
        finish((self.m < 0) != (other.m < 0), num.round_div(&den), scale)
    }

    /// The same key for the same value at any scale (`1.50` and `1.5`; `0` and `-0.00`).
    pub fn key(&self) -> (i128, u32) {
        let (mut m, mut s) = (self.m, self.s);
        while s > 0 && m % 10 == 0 {
            m /= 10;
            s -= 1;
        }
        if m == 0 {
            s = 0;
        }
        (m, s)
    }

    fn aligned(&self, scale: u32) -> U256 {
        // scale - self.s <= 38 and |m| < 10^38: the product is below 10^76 < 2^256
        U256::from(self.m.unsigned_abs())
            .mul(&U256::pow10(scale - self.s))
            .expect("two 38-digit factors fit 256 bits")
    }
}

/// An exact running sum whose answer, or overflow, does not depend on the order of its terms:
/// the positive and the negative terms are kept apart, each in 256 bits at the largest scale seen.
/// Each part only grows, so a part that overflows overflows in every order; the total must fit
/// 38 digits only at the end.
#[derive(Clone, Copy)]
pub struct DecimalSum {
    pos: U256,
    neg: U256,
    s: u32,
    over: bool,
}

impl Default for DecimalSum {
    fn default() -> Self {
        DecimalSum {
            pos: U256::ZERO,
            neg: U256::ZERO,
            s: 0,
            over: false,
        }
    }
}

impl DecimalSum {
    pub fn add(&mut self, d: &Decimal) {
        if self.over {
            return;
        }
        if d.s > self.s {
            let k = U256::pow10(d.s - self.s);
            match (self.pos.mul(&k), self.neg.mul(&k)) {
                (Some(p), Some(n)) => (self.pos, self.neg, self.s) = (p, n, d.s),
                _ => {
                    self.over = true;
                    return;
                }
            }
        }
        let part = if d.m < 0 {
            &mut self.neg
        } else {
            &mut self.pos
        };
        match part.add(&d.aligned(self.s)) {
            Some(v) => *part = v,
            None => self.over = true,
        }
    }

    /// The exact total at the largest scale seen.
    pub fn total(&self) -> Result<Decimal, DecimalError> {
        if self.over {
            return Err(DecimalError::Overflow);
        }
        match self.pos.cmp(&self.neg) {
            Ordering::Less => finish(true, self.neg.sub(&self.pos), self.s),
            _ => finish(false, self.pos.sub(&self.neg), self.s),
        }
    }
}

fn finish(neg: bool, mag: U256, scale: u32) -> Result<Decimal, DecimalError> {
    match mag.to_u128() {
        Some(m) if m < LIMIT && scale <= MAX_DIGITS => {
            let m = m as i128;
            Ok(Decimal {
                m: if neg { -m } else { m },
                s: scale,
            })
        }
        _ => Err(DecimalError::Overflow),
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.m < 0, other.m < 0) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (neg, _) => {
                let s = self.s.max(other.s);
                let o = self.aligned(s).cmp(&other.aligned(s));
                if neg {
                    o.reverse()
                } else {
                    o
                }
            }
        }
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Decimal {}

impl std::fmt::Display for Decimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let digits = format!("{:0>w$}", self.m.unsigned_abs(), w = self.s as usize + 1);
        let (int, frac) = digits.split_at(digits.len() - self.s as usize);
        if self.m < 0 {
            f.write_str("-")?;
        }
        f.write_str(int)?;
        if self.s > 0 {
            write!(f, ".{frac}")?;
        }
        Ok(())
    }
}

/// An unsigned 256-bit magnitude, four little-endian 64-bit limbs.
#[derive(Clone, Copy, PartialEq, Eq)]
struct U256([u64; 4]);

impl U256 {
    const ZERO: U256 = U256([0; 4]);

    fn from(v: u128) -> U256 {
        U256([v as u64, (v >> 64) as u64, 0, 0])
    }

    fn to_u128(self) -> Option<u128> {
        (self.0[2] == 0 && self.0[3] == 0)
            .then(|| u128::from(self.0[0]) | (u128::from(self.0[1]) << 64))
    }

    /// `10^k` for `k <= 76`.
    fn pow10(k: u32) -> U256 {
        (0..k).fold(U256::from(1), |v, _| {
            v.mul(&U256::from(10)).expect("10^76 fits 256 bits")
        })
    }

    fn add(&self, o: &U256) -> Option<U256> {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for (i, slot) in out.iter_mut().enumerate() {
            let t = u128::from(self.0[i]) + u128::from(o.0[i]) + carry;
            *slot = t as u64;
            carry = t >> 64;
        }
        (carry == 0).then_some(U256(out))
    }

    /// `self - o` for `self >= o`.
    fn sub(&self, o: &U256) -> U256 {
        let mut out = [0u64; 4];
        let mut borrow = 0u64;
        for (i, slot) in out.iter_mut().enumerate() {
            let (d, b1) = self.0[i].overflowing_sub(o.0[i]);
            let (d, b2) = d.overflowing_sub(borrow);
            *slot = d;
            borrow = u64::from(b1 || b2);
        }
        U256(out)
    }

    fn mul(&self, o: &U256) -> Option<U256> {
        let mut wide = [0u64; 8];
        for i in 0..4 {
            let mut carry = 0u128;
            for j in 0..4 {
                let t =
                    u128::from(self.0[i]) * u128::from(o.0[j]) + u128::from(wide[i + j]) + carry;
                wide[i + j] = t as u64;
                carry = t >> 64;
            }
            wide[i + 4] = carry as u64;
        }
        wide[4..]
            .iter()
            .all(|&l| l == 0)
            .then(|| U256([wide[0], wide[1], wide[2], wide[3]]))
    }

    fn bit(&self, i: usize) -> bool {
        self.0[i / 64] >> (i % 64) & 1 == 1
    }

    fn shl1(&self) -> U256 {
        let l = self.0;
        U256([
            l[0] << 1,
            l[1] << 1 | l[0] >> 63,
            l[2] << 1 | l[1] >> 63,
            l[3] << 1 | l[2] >> 63,
        ])
    }

    /// `(self / d, self % d)`, `d != 0`, by long division.
    fn divrem(&self, d: &U256) -> (U256, U256) {
        let (mut q, mut r) = (U256::ZERO, U256::ZERO);
        for i in (0..256).rev() {
            // r < d <= 2^255 here (d is at most 10^76), so shifting it left cannot lose a bit
            r = r.shl1();
            if self.bit(i) {
                r.0[0] |= 1;
            }
            if r.cmp(d) != Ordering::Less {
                r = r.sub(d);
                q.0[i / 64] |= 1 << (i % 64);
            }
        }
        (q, r)
    }

    /// `self / d` rounded half away from zero (the sign is applied by the caller).
    fn round_div(&self, d: &U256) -> U256 {
        let (q, r) = self.divrem(d);
        if r.shl1().cmp(d) == Ordering::Less {
            q
        } else {
            q.add(&U256::from(1)).expect("a quotient below 2^256 - 1")
        }
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U256 {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.iter().rev().cmp(o.0.iter().rev())
    }
}
