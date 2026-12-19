//! The api's contract, each test on a database of its own.

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
api::contract_tests!(common::Subject::new);

#[cfg(not(test_database))]
#[path = "common/without_postgres.rs"]
mod skipped;
