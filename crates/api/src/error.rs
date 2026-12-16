use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

/// What went wrong, with a message fit to show the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub code: Code,
    pub message: String,
}

/// What kind of failure an [`Error`] is. Only [`Code::Unavailable`] and
/// [`Code::Unreachable`] may pass when tried again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// The request is not one the server can carry out.
    BadRequest,
    /// No token, or one the server does not know.
    Unauthorized,
    /// The caller may not reach this: a runner asked about another run, or
    /// one kind of caller used the other's route.
    Forbidden,
    NotFound,
    /// The server has no working ChatGPT sign-in; the user has to sign in.
    SignedOut,
    /// The runner is no longer its run's latest, or the run is no longer
    /// running. It must stop without saving anything more.
    Replaced,
    /// The save does not follow the run's saved events.
    Conflict,
    /// The server could not do it just now, and did nothing.
    Unavailable,
    /// Only from the client: no complete reply came, so the request may or
    /// may not have been done.
    Unreachable,
    #[serde(other)]
    Internal,
}

impl Code {
    /// Whether the same request may pass if sent again later.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::Unavailable | Self::Unreachable)
    }
}

impl Error {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(Code::Internal, format!("The server failed: {error}"))
    }

    pub fn not_found(run: &str) -> Self {
        Self::new(Code::NotFound, format!("There is no run {run}."))
    }

    pub fn replaced() -> Self {
        Self::new(
            Code::Replaced,
            "This runner is no longer in charge of the run.",
        )
    }

    pub fn status(&self) -> StatusCode {
        match self.code {
            Code::BadRequest => StatusCode::BAD_REQUEST,
            Code::Unauthorized => StatusCode::UNAUTHORIZED,
            Code::Forbidden => StatusCode::FORBIDDEN,
            Code::NotFound => StatusCode::NOT_FOUND,
            Code::SignedOut | Code::Replaced | Code::Conflict => StatusCode::CONFLICT,
            Code::Unavailable | Code::Unreachable => StatusCode::SERVICE_UNAVAILABLE,
            Code::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        crate::server::json(self.status(), &self)
    }
}
