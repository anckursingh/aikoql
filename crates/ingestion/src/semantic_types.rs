//! Deterministic semantic-type detectors: what kind of value a column holds, from a few of its values,
//! its name and whether it is a key. Every matcher is a single pass over a value cut to 64 characters,
//! so hostile input costs no more than ordinary input. Counts, not order, decide the result.

use std::collections::BTreeSet;

use crate::{PiiBasis, PiiCandidate, PiiClass, SemanticType as T, TypeCandidate};

/// Bumped whenever a detector's answer can change for the same input.
pub const SEMANTIC_DETECTOR_VERSION: &str = "1";

/// Values are judged by their first 64 characters, as the profile keeps them.
const MAX_CHARS: usize = 64;

/// What the detectors see of one column.
#[derive(Clone, Copy, Debug)]
pub struct Column<'a> {
    pub name: &'a str,
    /// The declared type, when the source has one.
    pub declared: Option<&'a str>,
    /// Part of the container's key.
    pub is_key: bool,
    /// Non-null and distinct counts for the whole column, when known: a profile lists each value once.
    pub non_null: Option<u64>,
    pub distinct: Option<u64>,
    /// Values read from the column, repeats included.
    pub values: &'a [&'a str],
}

/// Value-based families, most specific first: when two match as many values, the earlier one wins.
const FAMILIES: &[(T, fn(&str) -> bool)] = &[
    (T::Uuid, uuid),
    (T::Email, email),
    (T::Url, url),
    (T::Timestamp, timestamp),
    (T::Date, date),
    (T::PostalCode, postal_code),
    (T::Phone, phone),
    (T::Currency, currency),
    (T::Unit, unit),
    (T::Address, address),
    (T::Country, country),
    (T::Region, region),
];

fn rank(t: &T) -> usize {
    match t {
        T::Boolean => 100,
        T::Enumeration => 101,
        t => FAMILIES.iter().position(|(f, _)| f == t).unwrap_or(102),
    }
}

/// Candidates, strongest first: value matches (at least 4 in 5 of the values tried), then the declared type,
/// the name and the key; an enumeration read from repetition alone yields to a key or an `_id` name. A column whose values contradict its name is read by its values.
pub fn detect_semantic_types(c: &Column) -> Vec<TypeCandidate> {
    let values: Vec<&str> = c
        .values
        .iter()
        .map(|v| cut(v.trim()))
        .filter(|v| !v.is_empty())
        .collect();
    let of = values.len() as u64;
    let named = name_semantic_type(c.name);
    let enough = |m: u64| m > 0 && m * 5 >= of * 4;
    let mut found: Vec<(T, u64)> = Vec::new();
    for (t, f) in FAMILIES {
        let m = values.iter().filter(|v| f(v)).count() as u64;
        if enough(m) {
            found.push((t.clone(), m));
        }
    }
    let bool_digits = c.declared.is_some_and(|d| {
        let d = d.to_ascii_uppercase();
        d.contains("BOOL") || d == "BIT"
    });
    let yes_no: Vec<String> = values
        .iter()
        .map(|v| v.to_ascii_lowercase())
        .filter(|v| {
            matches!(
                v.as_str(),
                "true" | "false" | "t" | "f" | "yes" | "no" | "y" | "n"
            ) || (bool_digits && (v == "0" || v == "1"))
        })
        .collect();
    if enough(yes_no.len() as u64) && yes_no.iter().collect::<BTreeSet<_>>().len() <= 2 {
        found.push((T::Boolean, yes_no.len() as u64));
    }
    // a closed set: few distinct words, each seen about three times or more
    let (n, d) = match (c.non_null, c.distinct) {
        (Some(n), Some(d)) => (n, d),
        _ => (of, values.iter().collect::<BTreeSet<_>>().len() as u64),
    };
    let words = values.iter().filter(|v| wordish(v)).count() as u64;
    if n >= 6 && d <= 100 && d.saturating_mul(3) <= n && enough(words) {
        found.push((T::Enumeration, words));
    }
    found.sort_by(|a, b| {
        (b.1, named.as_ref() == Some(&b.0))
            .cmp(&(a.1, named.as_ref() == Some(&a.0)))
            .then(rank(&a.0).cmp(&rank(&b.0)))
    });
    // two-letter codes and names that are both countries and states: only the name can tell them apart
    let top = found.first().map(|x| x.1);
    let tied: Vec<&T> = found
        .iter()
        .filter(|x| Some(x.1) == top)
        .map(|x| &x.0)
        .collect();
    if tied.contains(&&T::Country)
        && tied.contains(&&T::Region)
        && !matches!(named, Some(T::Country | T::Region))
    {
        found.retain(|x| !matches!(x.0, T::Country | T::Region));
    }
    let candidate = |t: T, matched, of, detector: &str| TypeCandidate {
        semantic_type: t,
        matched,
        of,
        detector: detector.into(),
        version: SEMANTIC_DETECTOR_VERSION.into(),
    };
    let mut out: Vec<TypeCandidate> = found
        .into_iter()
        .map(|(t, m)| candidate(t, m, of, "values"))
        .collect();
    if let Some(t) = c.declared.and_then(declared_type) {
        out.push(candidate(t, 0, 0, "declared"));
    }
    if let Some(t) = named {
        out.push(candidate(t, 0, 0, "name"));
    }
    if c.is_key {
        mark_key(&mut out);
    } else if tokens(c.name).last().is_some_and(|t| t == "id") {
        repetition_yields(&mut out);
    }
    out
}

fn declared_type(d: &str) -> Option<T> {
    let d = d.to_ascii_uppercase();
    Some(if d.starts_with("TIMESTAMP") || d.starts_with("DATETIME") {
        T::Timestamp
    } else if d == "DATE" {
        T::Date
    } else if d.starts_with("BOOL") {
        T::Boolean
    } else if d == "UUID" || d == "UNIQUEIDENTIFIER" {
        T::Uuid
    } else {
        return None;
    })
}

/// Marks a column a key, part of its container's key or a reference to another's, once. The key candidate
/// counts no values and comes after the value, declared-type and name candidates (a key named zip_code holds
/// postal codes), except an enumeration read from repetition alone, which it outranks.
pub fn mark_key(c: &mut Vec<TypeCandidate>) {
    if c.iter().any(|t| t.detector == "key") {
        return;
    }
    c.push(TypeCandidate {
        semantic_type: T::Identifier,
        matched: 0,
        of: 0,
        detector: "key".into(),
        version: SEMANTIC_DETECTOR_VERSION.into(),
    });
    repetition_yields(c);
}

/// A key repeats a few values of what it points to: repetition alone no longer makes it a closed set.
fn repetition_yields(c: &mut Vec<TypeCandidate>) {
    if let Some(i) = c
        .iter()
        .position(|t| t.detector == "values" && t.semantic_type == T::Enumeration)
    {
        let e = c.remove(i);
        c.push(e);
    }
}

/// Distinct values handed to the detectors per column, first seen first: the shape they were tuned on.
const DETECT_VALUES: usize = 8;

/// The first distinct values of a sampled column (`None` is a null), with its non-null and distinct counts.
fn first_distinct(values: &[Option<String>]) -> (Vec<&str>, u64, u64) {
    let mut seen = BTreeSet::new();
    let mut first: Vec<&str> = Vec::new();
    let mut non_null = 0u64;
    for v in values.iter().flatten() {
        non_null += 1;
        // cut first: a value is judged by its first 64 characters, so it is counted by them too
        let v = cut(v.trim());
        if seen.insert(v) && first.len() < DETECT_VALUES {
            first.push(v);
        }
    }
    (first, non_null, seen.len() as u64)
}

/// Candidates for one sampled column (`None` is a null): its first distinct values, with the sample's
/// non-null and distinct counts, so a value repeated in many rows weighs once.
pub fn semantic_types_of(
    name: &str,
    declared: Option<&str>,
    is_key: bool,
    values: &[Option<String>],
) -> Vec<TypeCandidate> {
    let (first, non_null, distinct) = first_distinct(values);
    detect_semantic_types(&Column {
        name,
        declared,
        is_key,
        non_null: Some(non_null),
        distinct: Some(distinct),
        values: &first,
    })
}

/// Personal-data candidates for one sampled column, from the same distinct values the type detectors see.
pub fn pii_of(name: &str, values: &[Option<String>]) -> Vec<PiiCandidate> {
    detect_pii(name, Some(&first_distinct(values).0))
}

/// The type a column's name alone points to, for columns whose values were never read.
pub fn name_semantic_type(name: &str) -> Option<T> {
    let t = tokens(name);
    let has = |words: &[&str]| t.iter().any(|x| words.contains(&x.as_str()));
    let starts = |p: &str| t.iter().any(|x| x.starts_with(p));
    let last = t.last().map(String::as_str).unwrap_or("");
    // MailCity, MailZip: a mailing address's parts, so "mail" counts only as the last word
    Some(if last == "mail" || starts("email") {
        T::Email
    } else if has(&["uuid", "guid"]) {
        T::Uuid
    } else if has(&["uri", "website", "homepage"]) || starts("url") {
        T::Url
    } else if has(&["telephone", "tel", "mobile", "fax"])
        || starts("phone")
        // cell_count, cell_type: a cell of a grid or a body
        || (has(&["cell"]) && (t.len() == 1 || has(&["number", "no", "num"])))
    {
        T::Phone
    } else if has(&["zip", "zipcode", "postcode", "postal"]) {
        T::PostalCode
    } else if matches!(last, "id" | "key" | "ref" | "sku" | "isbn")
        || (t.len() == 1
            && last.len() <= 4
            && last.ends_with("id")
            && ![
                "paid", "said", "void", "raid", "grid", "acid", "arid", "laid",
            ]
            .contains(&last))
    {
        // country_id names a row of another table, not a country
        T::Identifier
    } else if has(&["country", "nationality", "nation"]) {
        T::Country
    } else if has(&["currency"]) {
        T::Currency
    } else if has(&["state", "province", "region", "county"]) {
        T::Region
    } else if has(&["address", "street", "addr"])
        && !has(&["ip", "mac", "wallet", "memory", "web", "server", "contract"])
    {
        T::Address
    } else if has(&["datetime", "timestamp"]) || (has(&["date"]) && has(&["time"])) {
        T::Timestamp
    } else if has(&["date", "dob", "birthday"]) {
        T::Date
    } else if (last == "at" && t.len() > 1) || has(&["time"]) {
        T::Timestamp
    } else if (t.len() > 1 && matches!(t[0].as_str(), "is" | "has" | "can" | "should" | "was"))
        || matches!(last, "yn" | "flag")
    {
        T::Boolean
    } else if matches!(last, "code" | "no" | "num" | "number") {
        T::Identifier
    } else if has(&["status", "type", "category", "kind", "gender", "sex"]) {
        T::Enumeration
    } else {
        return None;
    })
}

/// Lower-case words of a name: `contactEmail`, `URLPath` and `zip_code` split as a reader would.
pub(crate) fn tokens(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().take(128).collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if c.is_uppercase() && !cur.is_empty() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                out.push(std::mem::take(&mut cur));
            }
        }
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn cut(v: &str) -> &str {
    match v.char_indices().nth(MAX_CHARS) {
        Some((i, _)) => &v[..i],
        None => v,
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// A plain number: optional sign, digits with optional thousands commas, optional decimals.
fn number(v: &str) -> bool {
    let v = v.strip_prefix(['-', '+']).unwrap_or(v);
    let (int, frac) = v.split_once('.').unwrap_or((v, "0"));
    digits(frac) && !int.is_empty() && int.split(',').all(digits)
}

fn wordish(v: &str) -> bool {
    !number(v)
        && v.chars().any(|c| c.is_alphabetic())
        && v.chars()
            .all(|c| c.is_alphanumeric() || " -_/&'.,()[]".contains(c))
        && v.split_whitespace().count() <= 4
}

fn uuid(v: &str) -> bool {
    let v = v
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(v);
    let groups: Vec<&str> = v.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn email(v: &str) -> bool {
    let Some((local, domain)) = v.split_once('@') else {
        return false;
    };
    let labels: Vec<&str> = domain.split('.').collect();
    let tld = labels.last().copied().unwrap_or("");
    !local.is_empty()
        && local.len() <= 64
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._%+-".contains(&b))
        && labels.len() >= 2
        && labels
            .iter()
            .all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
}

fn url(v: &str) -> bool {
    if v.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    let host = ["https://", "http://", "ftp://"]
        .iter()
        .find_map(|p| lower.strip_prefix(p))
        .or_else(|| lower.starts_with("www.").then_some(lower.as_str()));
    host.is_some_and(|h| {
        let h = h.split(['/', '?', '#']).next().unwrap_or("");
        h.contains('.') && !h.starts_with('.') && !h.ends_with('.')
    })
}

fn valid_date(y: &str, m: &str, d: &str) -> bool {
    let (Ok(y), Ok(m), Ok(d)) = (y.parse::<u32>(), m.parse::<u32>(), d.parse::<u32>()) else {
        return false;
    };
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1000..=9999).contains(&y) && (1..=days).contains(&d)
}

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// A calendar date without a time: 2021-03-04, 2012/12/1, 04/03/2021 (either day order), 4.3.2021,
/// Mar 4, 2021 or 4 March 2021. Eight bare digits are not a date: they are as likely an id or an amount.
fn date(v: &str) -> bool {
    if let Some(sep) = v.chars().find(|c| !c.is_ascii_digit()) {
        if "-/.".contains(sep) {
            let p: Vec<&str> = v.split(sep).collect();
            if p.len() == 3 && p.iter().all(|s| digits(s)) {
                return if p[0].len() == 4 {
                    p[1].len() <= 2 && p[2].len() <= 2 && valid_date(p[0], p[1], p[2])
                } else {
                    p[2].len() == 4
                        && p[0].len() <= 2
                        && p[1].len() <= 2
                        && (valid_date(p[2], p[1], p[0]) || valid_date(p[2], p[0], p[1]))
                };
            }
            return false;
        }
    }
    let w: Vec<&str> = v.split([' ', ',']).filter(|s| !s.is_empty()).collect();
    if w.len() != 3 {
        return false;
    }
    let month = |s: &str| {
        let s = s.trim_end_matches('.').to_ascii_lowercase();
        if s.len() < 3 {
            None
        } else {
            MONTHS.iter().position(|m| m.starts_with(&s))
        }
    };
    let (m, d, y) = match (month(w[0]), month(w[1])) {
        (Some(m), _) => (m, w[1], w[2]),
        (_, Some(m)) => (m, w[0], w[2]),
        _ => return false,
    };
    digits(d) && d.len() <= 2 && y.len() == 4 && valid_date(y, &(m + 1).to_string(), d)
}

/// A date with a time of day: the numeric date forms, then `T` or a space, then HH:MM[:SS[.fff]] and an
/// optional Z or offset.
fn timestamp(v: &str) -> bool {
    let Some(i) = v.find([' ', 'T']) else {
        return false;
    };
    if !date(&v[..i]) {
        return false;
    }
    let mut t = v[i + 1..].trim_start();
    t = t.strip_suffix(['Z', 'z']).unwrap_or(t);
    if let Some(j) = t.rfind(['+', '-']) {
        let off = t[j + 1..].replace(':', "");
        if !(digits(&off) && (off.len() == 2 || off.len() == 4)) {
            return false;
        }
        t = &t[..j];
    }
    let p: Vec<&str> = t.split(':').collect();
    let num =
        |s: &str, max: u32| digits(s) && s.len() == 2 && s.parse::<u32>().is_ok_and(|n| n <= max);
    let sec = |s: &str| {
        let (s, frac) = s.split_once('.').unwrap_or((s, "0"));
        num(s, 60) && digits(frac)
    };
    match p.as_slice() {
        [h, m] => num(h, 23) && num(m, 59),
        [h, m, s] => num(h, 23) && num(m, 59) && sec(s),
        _ => false,
    }
}

/// US ZIP+4, a UK postcode or a Canadian one. Five bare digits are left to the name: they are as likely an
/// id or an amount.
fn postal_code(v: &str) -> bool {
    let b = v.as_bytes();
    let up = |c: &u8| c.is_ascii_uppercase();
    let dig = |c: &u8| c.is_ascii_digit();
    if b.len() == 10 && b[5] == b'-' && b[..5].iter().all(dig) && b[6..].iter().all(dig) {
        return true;
    }
    let compact: Vec<u8> = b.iter().copied().filter(|c| *c != b' ').collect();
    if compact.len() == 6 && b.len() <= 7 {
        let c = &compact;
        if up(&c[0]) && dig(&c[1]) && up(&c[2]) && dig(&c[3]) && up(&c[4]) && dig(&c[5]) {
            return true;
        }
    }
    let Some((out, inw)) = v.split_once(' ') else {
        return false;
    };
    let (o, i) = (out.as_bytes(), inw.as_bytes());
    let letters = o.iter().take_while(|c| up(c)).count();
    i.len() == 3
        && dig(&i[0])
        && up(&i[1])
        && up(&i[2])
        && (1..=2).contains(&letters)
        && (letters + 1..=letters + 2).contains(&o.len())
        && dig(&o[letters])
        && o[letters + 1..].iter().all(|c| up(c) || dig(c))
}

/// Digits with separators (spaces, dashes, dots, brackets) or a leading +: 7 to 15 digits. Plain digits,
/// decimals, dates and dotted IPv4 addresses are refused.
fn phone(v: &str) -> bool {
    // an extension after the number: x123, ext 12
    let lower = v.to_ascii_lowercase();
    let v = ["ext.", "ext", "x"]
        .iter()
        .find_map(|e| lower.rsplit_once(e).filter(|(_, n)| digits(n.trim())))
        .map_or(lower.as_str(), |(b, _)| b.trim_end());
    if v.is_empty() {
        return false;
    }
    let n = v.bytes().filter(u8::is_ascii_digit).count();
    let seps = v.len() - n;
    v.bytes()
        .all(|b| b.is_ascii_digit() || b" +-.()".contains(&b))
        && (7..=15).contains(&n)
        && seps > 0
        && !v.starts_with('-')
        && !v.get(1..).is_some_and(|rest| rest.contains('+'))
        && !(v.matches('.').count() == 1 && v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        && v.parse::<std::net::Ipv4Addr>().is_err()
        && !date(v)
        && !ssn(v)
}

const CURRENCIES: &[&str] = &[
    "USD", "EUR", "JPY", "GBP", "CNY", "INR", "AUD", "CAD", "CHF", "HKD", "SGD", "SEK", "NOK",
    "DKK", "NZD", "KRW", "MXN", "BRL", "ZAR", "RUB", "TRY", "PLN", "THB", "IDR", "MYR", "PHP",
    "CZK", "HUF", "ILS", "AED", "SAR", "TWD", "ARS", "CLP", "COP", "PEN", "VND", "EGP", "NGN",
    "PKR", "BDT", "KES", "UAH", "RON",
];

/// A currency code, or an amount written with its symbol or code.
fn currency(v: &str) -> bool {
    if CURRENCIES.contains(&v) {
        return true;
    }
    if let Some(rest) = ["$", "€", "£", "¥", "₹", "₩", "₽", "₺", "₪"]
        .iter()
        .find_map(|s| v.strip_prefix(s))
    {
        return number(rest.trim_start());
    }
    match v.split_once(' ') {
        Some((a, b)) => {
            (number(a) && CURRENCIES.contains(&b)) || (CURRENCIES.contains(&a) && number(b))
        }
        None => false,
    }
}

const UNITS: &[&str] = &[
    "kg", "g", "mg", "lb", "lbs", "oz", "t", "km", "m", "cm", "mm", "mi", "ft", "in", "yd", "l",
    "ml", "cl", "gal", "%", "s", "ms", "sec", "min", "h", "hr", "hrs", "kb", "mb", "gb", "tb",
    "kwh", "w", "kw", "v", "mph", "kmh", "km/h", "°c", "°f", "°", "px", "pt",
];

/// A quantity written with its unit (12 kg, 80%), or a unit symbol on its own.
fn unit(v: &str) -> bool {
    let lower = v.to_ascii_lowercase();
    let split = lower
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || ".,-+".contains(*c)))
        .map_or(lower.len(), |(i, _)| i);
    let (num, rest) = lower.split_at(split);
    if num.is_empty() {
        // lower case only: upper-case CM, MM, GB are country codes
        return v.len() >= 2 && v != "in" && UNITS.contains(&v);
    }
    number(num) && UNITS.contains(&rest.trim_start())
}

const STREET: &[&str] = &[
    "street",
    "st",
    "avenue",
    "ave",
    "road",
    "rd",
    "lane",
    "ln",
    "boulevard",
    "blvd",
    "drive",
    "dr",
    "way",
    "court",
    "ct",
    "place",
    "pl",
    "square",
    "sq",
    "parkway",
    "pkwy",
    "highway",
    "hwy",
    "terrace",
    "close",
    "crescent",
    "strasse",
    "straße",
    "rue",
    "via",
    "calle",
];

/// A street address: a house number and a street word.
fn address(v: &str) -> bool {
    let w: Vec<String> = v
        .split([' ', ','])
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('.').to_lowercase())
        .collect();
    w.len() >= 3
        && w.iter()
            .any(|s| s.starts_with(|c: char| c.is_ascii_digit()))
        && w.iter().any(|s| STREET.contains(&s.as_str()))
}

const ALPHA2: &str = "AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI BJ BL BM BN BO BQ \
BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE DJ DK DM DO DZ EC EE EG EH ER \
ES ET FI FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS GT GU GW GY HK HM HN HR HT HU ID IE IL IM \
IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF \
MG MH MK ML MM MN MO MP MQ MR MS MT MU MV MW MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF PG PH PK \
PL PM PN PR PS PT PW PY QA RE RO RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV SX SY SZ TC TD \
TF TG TH TJ TK TL TM TN TO TR TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS YE YT ZA ZM ZW UK";

const COUNTRY_NAMES: &str = "Afghanistan|Albania|Algeria|Andorra|Angola|Argentina|Armenia|Australia|Austria|\
Azerbaijan|Bahamas|Bahrain|Bangladesh|Barbados|Belarus|Belgium|Belize|Benin|Bhutan|Bolivia|Bosnia and Herzegovina|\
Botswana|Brazil|Brunei|Bulgaria|Burkina Faso|Burundi|Cambodia|Cameroon|Canada|Cape Verde|Central African Republic|\
Chad|Chile|China|Colombia|Comoros|Congo|Costa Rica|Croatia|Cuba|Cyprus|Czech Republic|Czechia|Denmark|Djibouti|\
Dominica|Dominican Republic|East Timor|Ecuador|Egypt|El Salvador|England|Equatorial Guinea|Eritrea|Estonia|\
Eswatini|Ethiopia|Fiji|Finland|France|Gabon|Gambia|Georgia|Germany|Ghana|Greece|Grenada|Guatemala|Guinea|\
Guinea-Bissau|Guyana|Haiti|Honduras|Hong Kong|Hungary|Iceland|India|Indonesia|Iran|Iraq|Ireland|Israel|Italy|\
Ivory Coast|Jamaica|Japan|Jordan|Kazakhstan|Kenya|Kiribati|Kosovo|Kuwait|Kyrgyzstan|Laos|Latvia|Lebanon|Lesotho|\
Liberia|Libya|Liechtenstein|Lithuania|Luxembourg|Madagascar|Malawi|Malaysia|Maldives|Mali|Malta|\
Marshall Islands|Mauritania|Mauritius|Mexico|Micronesia|Moldova|Monaco|Mongolia|Montenegro|Morocco|Mozambique|\
Myanmar|Namibia|Nauru|Nepal|Netherlands|New Zealand|Nicaragua|Niger|Nigeria|North Korea|North Macedonia|Norway|\
Oman|Pakistan|Palau|Palestine|Panama|Papua New Guinea|Paraguay|Peru|Philippines|Poland|Portugal|Puerto Rico|\
Qatar|Romania|Russia|Russian Federation|Rwanda|Saint Lucia|Samoa|San Marino|Saudi Arabia|Scotland|Senegal|Serbia|\
Seychelles|Sierra Leone|Singapore|Slovakia|Slovenia|Solomon Islands|Somalia|South Africa|South Korea|Korea|\
South Sudan|Spain|Sri Lanka|Sudan|Suriname|Sweden|Switzerland|Syria|Taiwan|Tajikistan|Tanzania|Thailand|Togo|\
Tonga|Trinidad and Tobago|Tunisia|Turkey|Turkmenistan|Tuvalu|Uganda|Ukraine|United Arab Emirates|United Kingdom|\
United States|United States of America|Uruguay|Uzbekistan|Vanuatu|Vatican City|Venezuela|Vietnam|Viet Nam|Wales|\
Yemen|Zambia|Zimbabwe|USA|UK|UAE";

/// What people of a country are called; a nationality names its country.
const DEMONYMS: &str = "Afghan|Albanian|Algerian|American|Andorran|Angolan|Argentine|Argentinian|Armenian|\
Australian|Austrian|Azerbaijani|Bahraini|Bangladeshi|Belarusian|Belgian|Bolivian|Bosnian|Brazilian|British|\
Bulgarian|Cambodian|Cameroonian|Canadian|Chilean|Chinese|Colombian|Costa Rican|Croatian|Cuban|Cypriot|Czech|\
Danish|Dominican|Dutch|Ecuadorian|Egyptian|English|Estonian|Ethiopian|Filipino|Finnish|French|Georgian|German|\
Ghanaian|Greek|Guatemalan|Haitian|Honduran|Hungarian|Icelandic|Indian|Indonesian|Iranian|Iraqi|Irish|Israeli|\
Italian|Ivorian|Jamaican|Japanese|Jordanian|Kazakh|Kenyan|Korean|Kuwaiti|Latvian|Lebanese|Libyan|Lithuanian|\
Luxembourgish|Malaysian|Maltese|Mexican|Moldovan|Monegasque|Mongolian|Montenegrin|Moroccan|Nepalese|New Zealander|\
Nigerian|Norwegian|Pakistani|Panamanian|Paraguayan|Peruvian|Polish|Portuguese|Qatari|Romanian|Russian|Rwandan|\
Saudi|Scottish|Senegalese|Serbian|Singaporean|Slovak|Slovenian|South African|Spanish|Sri Lankan|Swedish|Swiss|\
Syrian|Taiwanese|Thai|Tunisian|Turkish|Ugandan|Ukrainian|Uruguayan|Uzbek|Venezuelan|Vietnamese|Welsh|Yemeni|\
Zambian|Zimbabwean";

/// A country: an ISO 3166 two-letter code (upper case), a name or a nationality.
fn country(v: &str) -> bool {
    if v.len() == 2 {
        return ALPHA2.split(' ').any(|c| c == v);
    }
    COUNTRY_NAMES
        .split('|')
        .chain(DEMONYMS.split('|'))
        .any(|c| c.eq_ignore_ascii_case(v))
}

const REGION_CODES: &str = "AL AK AZ AR CA CO CT DE FL GA HI ID IL IN IA KS KY LA ME MD MA MI MN MS MO MT NE NV NH \
NJ NM NY NC ND OH OK OR PA RI SC SD TN TX UT VT VA WA WV WI WY DC AB BC MB NB NL NS NT NU ON PE QC SK YT NSW VIC \
QLD TAS ACT";

const REGION_NAMES: &str = "Alabama|Alaska|Arizona|Arkansas|California|Colorado|Connecticut|Delaware|Florida|\
Georgia|Hawaii|Idaho|Illinois|Indiana|Iowa|Kansas|Kentucky|Louisiana|Maine|Maryland|Massachusetts|Michigan|\
Minnesota|Mississippi|Missouri|Montana|Nebraska|Nevada|New Hampshire|New Jersey|New Mexico|New York|\
North Carolina|North Dakota|Ohio|Oklahoma|Oregon|Pennsylvania|Rhode Island|South Carolina|South Dakota|Tennessee|\
Texas|Utah|Vermont|Virginia|Washington|West Virginia|Wisconsin|Wyoming|District of Columbia|Alberta|\
British Columbia|Manitoba|New Brunswick|Newfoundland and Labrador|Nova Scotia|Ontario|Prince Edward Island|Quebec|\
Saskatchewan|Yukon|Northwest Territories|Nunavut|New South Wales|Victoria|Queensland|South Australia|\
Western Australia|Tasmania|Northern Territory|Bavaria|Bayern|Baden-Württemberg|Saxony|Sachsen|Hesse|Hessen|\
Lower Saxony|North Rhine-Westphalia|Brandenburg|Thuringia|Maharashtra|Karnataka|Tamil Nadu|Kerala|Gujarat|\
Rajasthan|Punjab|West Bengal|Uttar Pradesh|Bihar|Telangana|Andhra Pradesh|Catalonia|Andalusia|Lombardy|Tuscany";

/// A state, province or similar subdivision: a postal code (upper case) or a name.
fn region(v: &str) -> bool {
    if v.len() <= 3 {
        return REGION_CODES.split(' ').any(|c| c == v);
    }
    REGION_NAMES.split('|').any(|c| c.eq_ignore_ascii_case(v))
}

/// Personal-data classes a column may hold: from its values when at least 4 in 5 of them show the class,
/// otherwise from its name alone (`values` is `None` for a column that was never read, such as an excluded
/// one). One candidate per class; a candidate never holds a value.
pub fn detect_pii(name: &str, values: Option<&[&str]>) -> Vec<PiiCandidate> {
    let values: Vec<&str> = values
        .unwrap_or_default()
        .iter()
        .map(|v| cut(v.trim()))
        .filter(|v| !v.is_empty())
        .collect();
    let shown = |f: fn(&str) -> bool| {
        let m = values.iter().filter(|v| f(v)).count();
        m > 0 && m * 5 >= values.len() * 4
    };
    let t = tokens(name);
    let has = |w: &str| t.iter().any(|x| x == w);
    let after = |w: &str, before: &[&str]| {
        t.windows(2)
            .any(|p| p[1] == w && before.contains(&p[0].as_str()))
    };
    let named_type = name_semantic_type(name);
    let person = [
        "first",
        "last",
        "full",
        "given",
        "family",
        "middle",
        "maiden",
        "person",
        "customer",
        "employee",
        "contact",
        "user",
        "student",
        "patient",
        "author",
        "driver",
        "member",
        "owner",
        "manager",
        "teacher",
        "professor",
        "player",
        "actor",
        "artist",
        "director",
        "writer",
        "staff",
    ];
    let classes: [(PiiClass, bool, bool); 8] = [
        (PiiClass::Email, shown(email), named_type == Some(T::Email)),
        (
            PiiClass::Phone,
            shown(|v| phone(v) && !ssn(v)),
            named_type == Some(T::Phone),
        ),
        (
            PiiClass::PersonName,
            false,
            [
                "firstname",
                "lastname",
                "surname",
                "forename",
                "fullname",
                "givenname",
                "familyname",
                "middlename",
            ]
            .iter()
            .any(|w| has(w))
                || after("name", &person),
        ),
        (
            PiiClass::Address,
            shown(address),
            named_type == Some(T::Address),
        ),
        (
            PiiClass::DateOfBirth,
            false,
            has("dob") || has("birthdate") || has("birthday") || (has("birth") && has("date")),
        ),
        (
            PiiClass::GovernmentId,
            shown(ssn),
            ["ssn", "passport", "aadhaar", "nino"]
                .iter()
                .any(|w| has(w))
                || after("id", &["national", "tax"])
                || (has("social") && has("security")),
        ),
        (
            PiiClass::PaymentCard,
            shown(payment_card),
            has("creditcard")
                || (has("credit") && has("card"))
                || (has("card")
                    && t.iter()
                        .any(|x| matches!(x.as_str(), "number" | "no" | "num")))
                || (has("cc") && has("number")),
        ),
        (
            PiiClass::IpAddress,
            shown(|v| v.parse::<std::net::IpAddr>().is_ok()),
            ["ip", "ipv4", "ipv6", "ipaddress"].iter().any(|w| has(w)),
        ),
    ];
    classes
        .into_iter()
        .filter(|(_, by_values, by_name)| *by_values || *by_name)
        .map(|(class, by_values, _)| PiiCandidate {
            class,
            basis: if by_values {
                PiiBasis::Values
            } else {
                PiiBasis::Name
            },
            detector: if by_values { "values" } else { "name" }.into(),
            version: SEMANTIC_DETECTOR_VERSION.into(),
        })
        .collect()
}

/// A US social security number written ddd-dd-dddd.
fn ssn(v: &str) -> bool {
    let p: Vec<&str> = v.split('-').collect();
    p.len() == 3
        && p.iter()
            .zip([3, 2, 4])
            .all(|(g, n)| g.len() == n && digits(g))
}

/// 13 to 19 digits, grouped by spaces or dashes or not at all, that pass the Luhn checksum.
fn payment_card(v: &str) -> bool {
    if !v
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b' ' || b == b'-')
    {
        return false;
    }
    let d: Vec<u32> = v
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| u32::from(b - b'0'))
        .collect();
    let sum: u32 = d
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &x)| {
            if i % 2 == 1 {
                if x * 2 > 9 {
                    x * 2 - 9
                } else {
                    x * 2
                }
            } else {
                x
            }
        })
        .sum();
    (13..=19).contains(&d.len()) && sum.is_multiple_of(10)
}
