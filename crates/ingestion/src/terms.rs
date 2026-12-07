//! Terms: what a container or field name says, read as lower-case words. Only abbreviations with one
//! reading are expanded, from a dictionary whose version every proposal records; `st` (street, state or
//! status), `no` (number or no) and the like stay as written.

/// Bumped whenever the dictionary or the reading changes.
pub const TERMS_VERSION: &str = "1";

/// Abbreviation -> its one reading.
const ABBREVIATIONS: &[(&str, &str)] = &[
    ("acct", "account"),
    ("addr", "address"),
    ("amt", "amount"),
    ("avg", "average"),
    ("cat", "category"),
    ("cnt", "count"),
    ("cntry", "country"),
    ("ctry", "country"),
    ("cust", "customer"),
    ("dept", "department"),
    ("descr", "description"),
    ("dob", "date of birth"),
    ("dt", "date"),
    ("emp", "employee"),
    ("fname", "first name"),
    ("lat", "latitude"),
    ("lname", "last name"),
    ("lng", "longitude"),
    ("mgr", "manager"),
    ("msg", "message"),
    ("nbr", "number"),
    ("nm", "name"),
    ("num", "number"),
    ("org", "organization"),
    ("pct", "percent"),
    ("prod", "product"),
    ("pwd", "password"),
    ("qty", "quantity"),
    ("ref", "reference"),
    ("seq", "sequence"),
    ("tel", "telephone"),
    ("ts", "timestamp"),
    ("txn", "transaction"),
    ("usr", "user"),
    ("yr", "year"),
];

/// A name read as a term.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedTerm {
    /// Lower-case words joined by single spaces.
    pub text: String,
    /// Whether an abbreviation was expanded.
    pub expanded: bool,
}

/// `cust_id`, `custId` and `customer_id` all read as "customer id".
pub fn normalize_term(name: &str) -> NormalizedTerm {
    let mut expanded = false;
    let words: Vec<String> = crate::semantic_types::tokens(name)
        .into_iter()
        .map(
            |w| match ABBREVIATIONS.binary_search_by(|(a, _)| a.cmp(&w.as_str())) {
                Ok(i) => {
                    expanded = true;
                    ABBREVIATIONS[i].1.to_string()
                }
                Err(_) => w,
            },
        )
        .collect();
    NormalizedTerm {
        text: words.join(" "),
        expanded,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_dictionary_is_sorted_and_has_one_reading_per_abbreviation() {
        let keys: Vec<&str> = super::ABBREVIATIONS.iter().map(|(a, _)| *a).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(keys, sorted);
    }
}
