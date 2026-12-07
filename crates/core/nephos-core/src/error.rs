//! Errors shared by the domain types. A value failing here fails the same
//! rule the database enforces, so the API, the store and the providers agree
//! on what is legal before anything is written.

/// A domain error: a value broke a rule the database enforces.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A string did not parse as a UUID.
    #[error("invalid id {0:?}")]
    InvalidId(String),
    /// A kind string is not one of the [`Kind`](crate::Kind) values.
    #[error("unknown resource kind {0:?}")]
    UnknownKind(String),
    /// A name broke the `resources.name` rule.
    #[error(
        "invalid resource name {0:?}: 1-63 lowercase letters, digits or '-', starting and ending with a letter or digit"
    )]
    InvalidName(String),
    /// A condition type broke the `resource_conditions.type` rule (`^[A-Z][A-Za-z]+$`).
    #[error(
        "invalid condition type {0:?}: must start with an uppercase letter and contain only letters"
    )]
    InvalidConditionType(String),
    /// An operation action broke the `operations.action` rule (`^[a-z_]+$`).
    #[error("invalid operation action {0:?}: must be lowercase letters and '_'")]
    InvalidAction(String),
    /// A resource would be its own parent, which the database forbids.
    #[error("a resource cannot be its own parent")]
    OwnParent,
    /// `resources.generation` must be at least 1.
    #[error("generation must be >= 1")]
    InvalidGeneration,
    /// `resources.observed_generation` must never exceed `generation`.
    #[error("observed_generation {observed} exceeds generation {generation}")]
    GenerationRegression {
        /// The latest spec generation.
        generation: u64,
        /// The generation the reconciler has applied.
        observed: u64,
    },
}

/// `Result` with the domain error attached.
pub type Result<T> = std::result::Result<T, Error>;
