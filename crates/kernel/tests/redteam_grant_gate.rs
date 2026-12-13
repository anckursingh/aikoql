//! RED TEAM (PR #76 @ 52706e7e, AIKOQL-005), boundary class 1 (forgery) and 2 (enforcement
//! layer): `ImportGrant::for_importer` documents that `scripts/check-governance-bypass.sh`
//! "fails any call outside the allow-listed importer modules". The gate is a grep for the text
//! `for_importer` in `*.rs` files under crates/ and benchmarks/. These tests run the real script
//! over a scratch tree holding one non-allow-listed production file each, and expect it to fail.

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A scratch repo with the real gate script and kernel.rs, plus `files` (path, contents).
fn gate_over(tag: &str, files: &[(&str, &str)]) -> (bool, String) {
    let root = std::env::temp_dir().join(format!("aikoql-rt-gate-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let put = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    put(
        "scripts/check-governance-bypass.sh",
        &std::fs::read_to_string(repo().join("scripts/check-governance-bypass.sh")).unwrap(),
    );
    put(
        "crates/kernel/src/transaction/kernel.rs",
        &std::fs::read_to_string(repo().join("crates/kernel/src/transaction/kernel.rs")).unwrap(),
    );
    for (rel, body) in files {
        put(rel, body);
    }
    let out = Command::new("bash")
        .arg(root.join("scripts/check-governance-bypass.sh"))
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
    (out.status.success(), text)
}

/// Control: the harness is real — a plain mint in a non-allow-listed module is caught.
#[test]
fn rt_gate_control_plain_mint_is_caught() {
    let (ok, text) = gate_over(
        "plain",
        &[(
            "crates/services/api/mcp/src/evil.rs",
            "pub fn g() -> aikoql_kernel::ImportGrant { aikoql_kernel::ImportGrant::for_importer() }\n",
        )],
    );
    assert!(!ok, "control: the gate passed a plain mint: {text}");
}

/// The mint lives in a non-`.rs` file pulled in by `include!`: the grep reads only `*.rs`.
#[test]
fn rt_gate_mint_through_include_is_caught() {
    let (ok, text) = gate_over(
        "include",
        &[
            (
                "crates/services/api/mcp/src/evil.rs",
                "pub fn g() -> aikoql_kernel::ImportGrant { include!(\"mint.in\") }\n",
            ),
            (
                "crates/services/api/mcp/src/mint.in",
                "aikoql_kernel::ImportGrant::for_importer()\n",
            ),
        ],
    );
    assert!(
        !ok,
        "the gate passed a production mint hidden behind include!(\"mint.in\"): {text}"
    );
}

/// `ImportGrant` is a public zero-sized type: a transmute makes one without naming the minter.
#[test]
fn rt_gate_transmuted_grant_is_caught() {
    let (ok, text) = gate_over(
        "transmute",
        &[(
            "crates/services/api/mcp/src/evil.rs",
            "pub fn g() -> aikoql_kernel::ImportGrant {\n    unsafe { std::mem::transmute::<(), aikoql_kernel::ImportGrant>(()) }\n}\n",
        )],
    );
    assert!(
        !ok,
        "the gate passed a production ImportGrant made by transmute: {text}"
    );
}

/// The `include!` split across lines escapes the per-line grep: the joined-text pass catches it.
#[test]
fn rt_gate_include_split_across_lines_is_caught() {
    let (ok, text) = gate_over(
        "include-split",
        &[(
            "crates/services/api/mcp/src/evil.rs",
            "pub fn g() -> String {\n    include\n        !(\"mint.in\");\n    String::new()\n}\n",
        )],
    );
    assert!(
        !ok,
        "the gate passed an include! split across lines: {text}"
    );
}
