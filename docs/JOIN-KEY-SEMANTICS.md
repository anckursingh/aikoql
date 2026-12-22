# Join key equality

`JOIN ... ON` compares keys after one narrow import compatibility rule: a text value that is the canonical decimal spelling of a signed 64-bit integer matches the same integer value. The rule is symmetric. For example, text `"10"` joins integer `10`, and integer `20` joins text `"20"`.

Text with leading zeros, a leading plus sign, whitespace, or an out-of-range value stays text. Floats, booleans, and other types are not coerced across type boundaries by JOIN. An absent key or explicit `Null` never joins, including to another `Null`. This rule applies to JOIN keys only; `WHERE` comparison semantics are separate.

The runtime checks text length before attempting integer parsing. A signed 64-bit integer's canonical decimal spelling is at most 20 bytes, so longer text stays text without numeric parsing.

This reconciles SQLite tables where one source declares an ID as `TEXT` and another declares the matching ID as `INTEGER`, including live federated queries across sources. It does not claim full SQLite affinity or SQL type coercion. The production interpreter tests in `crates/runtime/tests/semantic_join.rs` and the cross-database public query test in `crates/services/api/mcp/src/sources/federated.rs` pin the behavior.
