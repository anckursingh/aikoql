# PR90 Fabric boundary RED

At HEAD `60750f6c`, `cargo test -p aikoql --bin aikoql fabric::tests::tenant_binding_requires_a_grant_and_an_unambiguous_selection -- --exact` fails with E0425: `select_org` is absent. The new test pins tenant grants, unambiguous selection and reserved tenant rejection. `query_tokens_never_reach_the_fabric_upstream` also fails against the imported PR80 `target` because it forwards URL token parameters.
