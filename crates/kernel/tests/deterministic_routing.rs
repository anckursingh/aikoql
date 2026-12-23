use aikoql_kernel::{
    routing::{decide, refine_after_hybrid, AliasIndex, QueryHint, Route, RouteMode},
    KOID,
};

fn id(n: u8) -> KOID {
    KOID([n; 16])
}

#[test]
fn exact_identity_and_relational_intent_are_distinct() {
    let identity = id(1);
    let exact = identity.to_hex();
    let hint = QueryHint {
        raw_query: &exact,
        requested: RouteMode::Auto,
        exact_ids: &[identity],
        linked_entities: &[],
        relation: None,
    };
    assert_eq!(decide(&hint), Route::Exact { seed: identity });
    let question = format!("Which account depends on {exact}?");
    let hint = QueryHint {
        raw_query: &question,
        ..hint
    };
    assert_eq!(decide(&hint), Route::Hybrid);
    assert!(matches!(
        refine_after_hybrid(&hint, &[]),
        Route::HybridPlusGraph { .. }
    ));
    let hint = QueryHint {
        relation: Some("depends_on"),
        ..hint
    };
    assert!(matches!(decide(&hint), Route::GraphOnly { .. }));
}

#[test]
fn aliases_have_word_boundaries_and_ambiguity_falls_back() {
    let index =
        AliasIndex::new([(id(1), "Acme"), (id(2), "ACME"), (id(3), "Bicycle shop")]).unwrap();
    assert!(index.resolve("Acme and Acmeville").is_empty());
    assert_eq!(index.resolve("The BICYCLE SHOP is open"), vec![id(3)]);
    assert!(index.resolve("bicycle shopper").is_empty());
    let linked = [id(1), id(2)];
    let hint = QueryHint {
        raw_query: "Compare Acme and Beta",
        requested: RouteMode::Auto,
        exact_ids: &[],
        linked_entities: &linked,
        relation: None,
    };
    assert_eq!(decide(&hint), Route::Hybrid);
}

#[test]
fn alias_resolution_prefers_the_longest_overlapping_name() {
    let index = AliasIndex::new([(id(1), "York"), (id(2), "New York")]).unwrap();
    assert_eq!(index.resolve("New York"), vec![id(2)]);
}

#[test]
fn semantic_queries_use_hybrid_unless_vector_is_explicit() {
    let hint = QueryHint {
        raw_query: "Find semantically similar passages",
        requested: RouteMode::Auto,
        exact_ids: &[],
        linked_entities: &[],
        relation: None,
    };
    assert_eq!(decide(&hint), Route::Hybrid);
    let vector = QueryHint {
        requested: RouteMode::Vector,
        ..hint
    };
    assert_eq!(decide(&vector), Route::VectorOnly);
    let vague = QueryHint {
        raw_query: "Find passages about the invoice",
        ..hint
    };
    assert_eq!(decide(&vague), Route::Hybrid);
}

#[test]
fn post_hybrid_promotes_linked_and_relational_queries_without_promoting_graphless_queries() {
    let hints = QueryHint {
        raw_query: "Which film has the director born earlier?",
        requested: RouteMode::Auto,
        exact_ids: &[],
        linked_entities: &[],
        relation: None,
    };
    assert_eq!(refine_after_hybrid(&hints, &[]), Route::Hybrid);
    assert_eq!(
        refine_after_hybrid(&hints, &[id(3)]),
        Route::HybridPlusGraph {
            seed_ids: vec![id(3)],
            max_hops: 1
        }
    );
    let flat = QueryHint {
        raw_query: "Summarize the report",
        ..hints
    };
    assert_eq!(
        refine_after_hybrid(&flat, &[id(4), id(2), id(4)]),
        Route::HybridPlusGraph {
            seed_ids: vec![id(4), id(2)],
            max_hops: 1
        }
    );
    let two = QueryHint {
        linked_entities: &[id(9), id(1)],
        ..flat
    };
    assert_eq!(
        refine_after_hybrid(&two, &[id(3), id(9)]),
        Route::HybridPlusGraph {
            seed_ids: vec![id(9), id(1), id(3)],
            max_hops: 1
        }
    );
    let explicit = QueryHint {
        requested: RouteMode::Hybrid,
        ..two
    };
    assert_eq!(
        refine_after_hybrid(&explicit, &[id(3), id(4)]),
        Route::Hybrid
    );
}

#[test]
fn direct_lineage_intent_uses_graph_but_compositional_intent_starts_hybrid() {
    let lineage = QueryHint {
        raw_query: "What superseded Policy V2?",
        requested: RouteMode::Auto,
        exact_ids: &[],
        linked_entities: &[id(1)],
        relation: None,
    };
    assert!(matches!(decide(&lineage), Route::GraphOnly { .. }));
    let comp = QueryHint {
        raw_query: "Where did the director of the film study?",
        ..lineage
    };
    assert_eq!(decide(&comp), Route::Hybrid);
    assert!(matches!(
        refine_after_hybrid(&comp, &[]),
        Route::HybridPlusGraph { .. }
    ));
}

#[test]
fn creator_and_sibling_relations_enrich_single_linked_queries() {
    for relation in ["creator", "founder", "author", "inventor"] {
        let question = format!("What is the place of birth of the {relation} of the work?");
        let hint = QueryHint {
            raw_query: &question,
            requested: RouteMode::Auto,
            exact_ids: &[],
            linked_entities: &[id(1)],
            relation: None,
        };
        assert_eq!(decide(&hint), Route::Hybrid);
        assert_eq!(
            refine_after_hybrid(&hint, &[id(1)]),
            Route::HybridPlusGraph {
                seed_ids: vec![id(1)],
                max_hops: 1
            }
        );
        let graphless = QueryHint {
            linked_entities: &[],
            ..hint
        };
        assert_eq!(refine_after_hybrid(&graphless, &[]), Route::Hybrid);
    }
}

#[test]
fn alias_index_rejects_excess_aliases_and_ignores_oversize_labels() {
    let labels: Vec<_> = (0..1025).map(|i| format!("alias {i}")).collect();
    assert!(AliasIndex::new(labels[..1024].iter().map(|name| (id(1), name.as_str()))).is_ok());
    assert!(AliasIndex::new(labels.iter().map(|name| (id(1), name.as_str()))).is_err());
    let oversize = "x".repeat(257);
    let valid = "y".repeat(256);
    let index = AliasIndex::new([(id(1), oversize.as_str()), (id(2), valid.as_str())]).unwrap();
    assert!(index.resolve(&oversize).is_empty());
    assert_eq!(index.resolve(&valid), vec![id(2)]);
}
