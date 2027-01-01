use std::sync::Arc;

use aikoql_kernel::*;

#[test]
fn memory_name_lookup_tracks_live_heads_and_rebuilds_after_a_stale_journal() {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
    let alice = Subject::new("alice").in_tenant("acme");
    let bob = Subject::new("bob").in_tenant("acme");
    let metadata = Metadata {
        type_name: "Memory".into(),
        tenant: Some("acme".into()),
        schema_version: 1,
        tags: vec![],
    };
    let mut create = RememberRequest::create(alice.clone(), metadata.clone());
    create
        .properties
        .insert("name".into(), Value::Text("old".into()));
    let koid = k.remember(create).unwrap().koid;
    let original_marker = store.get(b"meta/mcp_lookup_journal").unwrap().unwrap();
    assert_eq!(
        k.named_memories(&alice, "old", Some("alice")).unwrap()[0].koid,
        koid
    );
    assert!(k.named_memories(&bob, "old", None).unwrap().is_empty());

    let mut rename = RememberRequest::update(alice.clone(), koid, metadata.clone());
    rename
        .properties
        .insert("name".into(), Value::Text("new".into()));
    k.transact(vec![TransactionOp::new(alice.clone(), rename)])
        .unwrap();
    assert!(k
        .named_memories(&alice, "old", Some("alice"))
        .unwrap()
        .is_empty());
    assert_eq!(
        k.named_memories(&alice, "new", Some("alice")).unwrap()[0].koid,
        koid
    );

    let mut legacy = WriteBatch::new();
    legacy.put(b"meta/mcp_lookup_journal".to_vec(), original_marker.clone());
    for (key, _) in store.scan(b"mcp-lookup/").unwrap() {
        legacy.del(key);
    }
    store.write_batch(&legacy).unwrap();
    k.remember(RememberRequest::create(
        alice.clone(),
        Metadata {
            type_name: "Note".into(),
            ..metadata.clone()
        },
    ))
    .unwrap();
    assert_eq!(
        store.get(b"meta/mcp_lookup_journal").unwrap(),
        Some(original_marker)
    );
    assert_eq!(
        k.named_memories(&alice, "new", Some("alice")).unwrap()[0].koid,
        koid
    );
    drop(k);
    clock.tick(1);
    let k = Kernel::open(store.clone(), clock, 42).unwrap();
    assert_eq!(
        store.get(b"meta/mcp_lookup_journal").unwrap(),
        store.get(b"meta/journal").unwrap()
    );
    assert_eq!(store.scan(b"mcp-lookup/").unwrap().len(), 2);
    let operator = Subject::with_roles("operator", &["admin"]).in_tenant("acme");
    let mut transfer = RememberRequest::update(operator.clone(), koid, metadata);
    transfer
        .properties
        .insert("name".into(), Value::Text("new".into()));
    transfer.security = Some(SecurityDescriptor {
        owner: "bob".into(),
        acl: vec![],
        classification: None,
    });
    k.remember(transfer).unwrap();
    assert_eq!(k.named_memories(&bob, "new", None).unwrap()[0].koid, koid);
    assert_eq!(
        k.named_memories(&bob, "new", Some("bob")).unwrap()[0].koid,
        koid
    );
    k.forget(operator, &koid, ForgetMode::Erase, None, None)
        .unwrap();
    assert!(store.scan(b"mcp-lookup/").unwrap().is_empty());
    assert!(k
        .named_memories(&alice, "new", Some("alice"))
        .unwrap()
        .is_empty());
}
