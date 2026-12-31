//! Driven conversation reset: its deadlines and the outcomes callers see.

/// Outer cap on a driven reset's `session/new` round trip (#2979).
pub const SESSION_RESET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The connection task's deadline for the whole reset sequence. Shorter than
/// `SESSION_RESET_TIMEOUT` so the task reports the specific failure and
/// resumes draining commands before the caller gives up.
pub const SESSION_RESET_IN_TASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(28);

#[derive(Debug)]
pub(super) enum ResetRequestError<E> {
    Request(E),
    ExpiredBeforeRequest,
    TimedOut,
}

pub(super) async fn await_reset_request<T, E, F, Fut>(
    deadline: tokio::time::Instant,
    request: F,
) -> Result<T, ResetRequestError<E>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    // `send_request` enqueues synchronously, so the request is built lazily:
    // a command that expired in the queue must send nothing.
    if tokio::time::Instant::now() >= deadline {
        return Err(ResetRequestError::ExpiredBeforeRequest);
    }
    match tokio::time::timeout_at(deadline, request()).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(ResetRequestError::Request(error)),
        Err(_) => Err(ResetRequestError::TimedOut),
    }
}

#[derive(Debug)]
#[cfg_attr(any(test, debug_assertions), derive(Clone))]
pub enum ResetSessionOutcome {
    /// The connection swapped onto a fresh ACP session.
    Reset { new_acp_session_id: String },
    /// The request was not issued or the adapter refused it.
    Failed { message: String },
    /// A reset request may have reached the adapter.
    Unknown { message: String },
}
