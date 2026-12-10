//! Deterministic object ids shared by the importers, resolution and document commit: the same
//! input always names the same object (so a repeat run updates instead of duplicating), and an
//! id that was tombstoned moves to a fresh generation (the kernel never revives a tombstone).

use crate::{Kernel, Subject, KOID};
use aikoql_kernel::Value;

/// 128 bits from two independent FNV-1a passes over (source, container, key values).
pub(crate) fn identity_koid(source: &str, container: &str, parts: &[String]) -> KOID {
    let text = format!("{source}\u{1f}{container}\u{1f}{}", parts.join("\u{1e}"));
    let fnv = |seed: u64| {
        text.bytes().fold(seed, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    };
    let mut koid = [0u8; 16];
    koid[..8].copy_from_slice(&fnv(0xcbf2_9ce4_8422_2325).to_be_bytes());
    koid[8..].copy_from_slice(&fnv(0x8422_2325_cbf2_9ce4).to_be_bytes());
    KOID(koid)
}

/// The first id of `id_of(0), id_of(1), ...` that is not a tombstone. The kernel never
/// revives a tombstoned id (a write to it stays deleted), so a row that was retired and
/// then comes back takes the next generation of its id: still deterministic for a given
/// history, and what an earlier version said stays under the old id.
pub(crate) fn live_koid(k: &Kernel, id_of: impl Fn(u32) -> KOID) -> KOID {
    let reader = crate::KnowledgeContext::from(Subject::with_roles("system", &["admin"]));
    let dead = |id: &KOID| {
        k.get(reader.clone(), id)
            .is_ok_and(|h| h.lifecycle.state == crate::LifecycleState::Deleted)
    };
    // 1000 generations is far past any real history: a loop bound, not a limit anyone meets
    (0..1000)
        .map(&id_of)
        .find(|id| !dead(id))
        .unwrap_or_else(|| id_of(1000))
}

/// One key value as an identity part.
pub(crate) fn identity_part(v: &Value) -> String {
    text_of(v)
}

/// One key value as what a reference to it must equal.
pub(crate) fn match_key(v: &Value) -> String {
    text_of(v)
}

fn text_of(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn id(s: &str, c: &str, p: &[&str]) -> KOID {
        identity_koid(
            s,
            c,
            &p.iter().map(|x| (*x).to_string()).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn fields_never_run_into_each_other() {
        assert_ne!(
            id("a", "b", &["x\u{1e}y", "z"]),
            id("a", "b", &["x", "y\u{1e}z"])
        );
        assert_ne!(id("a\u{1f}b", "c", &[]), id("a", "b\u{1f}c", &[]));
        assert_ne!(id("a", "b", &[""]), id("a", "b", &[]));
        assert_ne!(id("a", "b", &["", ""]), id("a", "b", &[""]));
    }

    #[test]
    fn a_key_is_its_value_and_its_type() {
        let t = |s: &str| Value::Text(s.into());
        let e = identity_part;
        assert_ne!(e(&Value::Int(1)), e(&t("1")));
        assert_ne!(e(&Value::Int(1)), e(&Value::Float(1.0)));
        assert_ne!(e(&Value::Bool(true)), e(&t("true")));
        assert_ne!(e(&Value::Bytes(b"1".to_vec())), e(&t("1")));
        assert_ne!(
            e(&Value::List(vec![t("a,b")])),
            e(&Value::List(vec![t("a"), t("b")]))
        );
        // a reference matches a number by its value, never by how it prints
        let m = match_key;
        assert_eq!(m(&Value::Int(1)), m(&Value::Float(1.0)));
        assert_eq!(m(&Value::Int(0)), m(&Value::Float(-0.0)));
        assert_ne!(m(&Value::Int(1)), m(&t("1")));
        assert_ne!(m(&Value::Int(1)), m(&Value::Float(1.5)));
        assert_ne!(m(&Value::Bool(true)), m(&t("true")));
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
        fn text(&mut self) -> String {
            const A: [&str; 9] = ["", "1", "a", "\u{1e}", "\u{1f}", "/", ",", "é", ":"];
            (0..self.below(4))
                .map(|_| A[self.below(9) as usize])
                .collect()
        }
        fn value(&mut self, depth: u32) -> Value {
            match self.below(if depth > 0 { 7 } else { 5 }) {
                0 => Value::Int(self.below(4) as i64 - 1),
                1 => Value::Float([1.0, 1.5, -0.0, 2.0][self.below(4) as usize]),
                2 => Value::Text(self.text()),
                3 => Value::Bool(self.below(2) == 1),
                4 => Value::Bytes(self.text().into_bytes()),
                5 => Value::List((0..self.below(3)).map(|_| self.value(depth - 1)).collect()),
                _ => Value::Map(
                    (0..self.below(3))
                        .map(|_| (self.text(), self.value(depth - 1)))
                        .collect(),
                ),
            }
        }
    }

    /// The value as a number when it is a whole one: what a reference compares.
    fn loose(v: &Value) -> Value {
        match v {
            Value::Float(f) if f.fract() == 0.0 => Value::Int(*f as i64),
            Value::List(l) => Value::List(l.iter().map(loose).collect()),
            Value::Map(m) => Value::Map(m.iter().map(|(k, v)| (k.clone(), loose(v))).collect()),
            other => other.clone(),
        }
    }

    /// Seeded: two different inputs never share an id or an encoding, and two references
    /// share a match key exactly when their values are equal as numbers or as themselves.
    #[test]
    fn distinct_inputs_never_share_an_id_or_an_encoding_fuzz() {
        let mut r = Rng(0x05ee_d1d5);
        let (mut ids, mut parts, mut keys) = (HashMap::new(), HashMap::new(), HashMap::new());
        for _ in 0..20_000 {
            let n = r.below(3) as usize;
            let input = (
                r.text(),
                r.text(),
                (0..n).map(|_| r.text()).collect::<Vec<_>>(),
            );
            let k = identity_koid(&input.0, &input.1, &input.2);
            if let Some(prev) = ids.insert(k, input.clone()) {
                assert_eq!(prev, input, "two inputs share an id");
            }
            let v = r.value(2);
            let bits = format!("{v:?}").replace("-0.0", "0.0");
            if let Some(prev) = parts.insert(identity_part(&v), (bits.clone(), v.clone())) {
                assert_eq!(
                    prev.0, bits,
                    "{:?} and {v:?} share an identity part",
                    prev.1
                );
            }
            if let Some(prev) = keys.insert(match_key(&v), loose(&v)) {
                assert_eq!(prev, loose(&v), "{prev:?} and {v:?} share a match key");
            }
        }
    }
}
