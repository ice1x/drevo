//! The gRPC status a failed Cypher statement returns on the gRPC API and the
//! Arrow Flight endpoint.
//!
//! A statement the client got wrong is `INVALID_ARGUMENT`; a storage failure
//! on the server is not the client's fault, so it is `INTERNAL`, or
//! `UNAVAILABLE` when retrying later can succeed - the same split the HTTP
//! API makes between 400 and 500 / 503.

use tonic::Status;

use crate::cypher::executor::ExecError;
use crate::error::DrevoError;

/// The status for a failed statement.
pub(crate) fn exec_status(e: ExecError) -> Status {
    match e {
        ExecError::Storage(err @ DrevoError::PreparedTransactionPending(_)) => {
            Status::unavailable(err.to_string())
        }
        // An explicit transaction over its write limit (#751).
        ExecError::Storage(err @ DrevoError::TransactionTooLarge { .. }) => {
            Status::resource_exhausted(err.to_string())
        }
        // A declared constraint refused the write.
        ExecError::Storage(err @ DrevoError::ConstraintViolation { .. }) => {
            Status::failed_precondition(err.to_string())
        }
        // A write to a read-only database.
        ExecError::Storage(err @ DrevoError::ReadOnly) => {
            Status::permission_denied(err.to_string())
        }
        // The store is held by another process for now.
        ExecError::Storage(err @ DrevoError::Locked) => Status::unavailable(err.to_string()),
        // The server could not read or write its own files.
        ExecError::Storage(err) => Status::internal(format!("storage error: {err}")),
        // A missing privilege (#636).
        ExecError::Forbidden { message } => Status::permission_denied(message),
        e => Status::invalid_argument(format!("Cypher execution error: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    #[test]
    fn a_storage_failure_is_internal_and_a_bad_query_is_invalid() {
        let io = ExecError::Storage(DrevoError::Io(std::io::Error::other("disk full")));
        assert_eq!(exec_status(io).code(), Code::Internal);
        assert_eq!(
            exec_status(ExecError::Storage(DrevoError::Locked)).code(),
            Code::Unavailable
        );
        assert_eq!(
            exec_status(ExecError::InvalidMutation("no such label".into())).code(),
            Code::InvalidArgument
        );
    }
}
