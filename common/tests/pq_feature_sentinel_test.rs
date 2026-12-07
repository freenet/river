//! CI sets `RIVER_EXPECT_PQ_TESTS=1` on the steps that are meant to run the
//! post-quantum tests (freenet/river#43). Those tests sit behind features
//! (`pq-kem`, `pq-kem-randomized`, and `ecies-client` for
//! `pq_state_size_test.rs`), so a step that loses or trims its `--features`
//! still passes, having run some or none of them. This test is not gated, so
//! it runs either way and fails when the step expects the features and one is
//! off. It checks the widest set any of those files needs.

#[test]
fn the_post_quantum_tests_are_compiled_in_where_ci_expects_them() {
    let compiled_in = cfg!(feature = "pq-kem-randomized") && cfg!(feature = "ecies-client");
    if std::env::var("RIVER_EXPECT_PQ_TESTS").as_deref() == Ok("1") && !compiled_in {
        panic!(
            "RIVER_EXPECT_PQ_TESTS=1 but river-core was built without pq-kem-randomized and \
             ecies-client: some post-quantum tests did not run"
        );
    }
}
