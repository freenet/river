//! CI sets `RIVER_EXPECT_PQ_TESTS=1` on the steps that are meant to run the
//! post-quantum tests (freenet/river#43). Those tests sit behind the `pq-kem`
//! feature, so a step that loses its `--features` still passes, having run
//! none of them. This test is not gated, so it runs either way and fails
//! when the step expects the feature and it is off.

#[test]
fn the_post_quantum_tests_are_compiled_in_where_ci_expects_them() {
    if std::env::var("RIVER_EXPECT_PQ_TESTS").as_deref() == Ok("1") {
        assert!(
            cfg!(feature = "pq-kem"),
            "RIVER_EXPECT_PQ_TESTS=1 but river-core was built without the pq-kem feature: \
             the post-quantum tests did not run"
        );
    }
}
