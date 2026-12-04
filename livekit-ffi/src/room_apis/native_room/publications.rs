use super::FfiRoomError;

pub(super) fn invalid(reason: &str) -> FfiRoomError {
    FfiRoomError::InvalidState { reason: reason.to_owned() }
}
