use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use aikoql_kernel::{
    embedding::EmbeddingProvider, KResult, Kernel, ManualClock, MemoryEngine, Subject,
};

struct Model {
    count: AtomicUsize,
    marker: f32,
}

impl EmbeddingProvider for Model {
    fn embed(&self, _: &str, _: Option<&str>) -> KResult<Vec<f32>> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(vec![self.marker])
    }

    fn identity(&self) -> String {
        "http:shared-model-name".into()
    }
}

#[test]
fn embeddings_are_reused_only_for_the_same_provider_installation_and_run_scope() {
    let source = Arc::new(Model {
        count: AtomicUsize::new(0),
        marker: 1.0,
    });
    let other = Arc::new(Model {
        count: AtomicUsize::new(0),
        marker: 2.0,
    });
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10)),
        10,
    )
    .unwrap()
    .with_embedding_provider(source.clone());
    let owner = Subject::new("alice").in_tenant("acme");
    for _ in 0..2 {
        assert_eq!(
            kernel
                .embed_recall_text(&owner, Some("run-one"), "test lookup")
                .unwrap(),
            vec![1.0]
        );
    }
    assert_eq!(source.count.load(Ordering::SeqCst), 1);

    kernel
        .embed_recall_text(&owner, Some("run-two"), "test lookup")
        .unwrap();
    kernel
        .embed_recall_text(
            &Subject::new("bob").in_tenant("acme"),
            Some("run-one"),
            "test lookup",
        )
        .unwrap();
    kernel
        .embed_recall_text(
            &Subject::new("alice").in_tenant("globex"),
            Some("run-one"),
            "test lookup",
        )
        .unwrap();
    for _ in 0..2 {
        kernel
            .embed_recall_text(&owner, None, "test lookup")
            .unwrap();
    }
    assert_eq!(source.count.load(Ordering::SeqCst), 6);
    let replacement = kernel.with_embedding_provider(other.clone());
    assert_eq!(
        replacement
            .embed_recall_text(&owner, Some("run-one"), "test lookup")
            .unwrap(),
        vec![2.0]
    );
    assert_eq!(other.count.load(Ordering::SeqCst), 1);
}
