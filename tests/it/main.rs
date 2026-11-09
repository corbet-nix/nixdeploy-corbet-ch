//! Integration tests for the publisher/receiver: one test target instead of four.
//!
//! Each former `tests/*.rs` is a module here, so the suite links the dependency
//! closure once instead of once per file (build-efficiency rule 1).

mod outcome_test;
mod pipeline_test;
mod release_system_test;
mod rings_test;
