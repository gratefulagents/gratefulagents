//! The api's contract, each test on a database of its own.

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
api::contract_tests!(common::Subject::new);

#[cfg(not(test_database))]
#[test]
fn skipped_set_test_database_url_to_run_the_contract_on_postgres() {
    eprintln!("Skipped: set TEST_DATABASE_URL to a Postgres database to run the contract.");
}
