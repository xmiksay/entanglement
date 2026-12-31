//! Runs `examples/multi_tenant_db` (#1031) as a test, so the reference
//! wiring the embedding guide points at cannot rot: compiling it is not
//! enough — its scenario checks each effect it shows and fails otherwise.

#[path = "../../examples/multi_tenant_db/main.rs"]
mod example;

#[tokio::test(flavor = "multi_thread")]
async fn multi_tenant_db_example_runs() {
    example::run().await.expect("the example's scenario holds");
}
