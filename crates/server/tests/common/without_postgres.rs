// A skipped suite must not look like a passing test, even with --ignored.
#[test]
#[ignore = "needs Postgres; run dev/postgres"]
fn postgres() {
    panic!("Build these tests with TEST_DATABASE_URL set. Run dev/postgres for a fresh database.");
}
