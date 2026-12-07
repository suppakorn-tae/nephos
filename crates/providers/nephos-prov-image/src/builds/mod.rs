//! Image builds: the tested template versions of a release (`image_builds`).
//!
//! A build is the concrete version a VM pins (IMG-01, IMG-20). The download
//! flow inserts it (IMG-06, `insert_build`), the test boot records its label
//! (`record_test_result`, IMG-09), and a VM create resolves the build to use
//! with [`store::latest_selectable_build`] — only a *Full* build may back a
//! new VM (issue #40).

pub mod model;
pub mod store;

#[cfg(test)]
mod tests;

pub use model::{BuildUnderTest, ImageBuild, TestResult, TestSignals};
pub use store::{
    Error, Result, get_build_for_testing, insert_build, latest_selectable_build, record_test_result,
};
