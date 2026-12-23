use thiserror::Error;

#[derive(Error, Debug)]
pub enum UniqueConstraintError {
    #[error("The value for field '{0}' must be unique.")]
    UniquenessError(&'static str),
    #[error("Database error: {0}")]
    Other(sea_orm::DbErr),
}

/// Returns true if the error is a PostgreSQL unique constraint violation (SQLSTATE 23505).
pub fn is_unique_violation(err: &sea_orm::DbErr) -> bool {
    if matches!(
        err.sql_err(),
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
    ) {
        return true;
    }
    let msg = err.to_string();
    msg.contains("23505") || msg.contains("duplicate key value violates unique constraint")
}

/// Maps database unique constraint violations to uniqueness errors
pub fn handle_unique_constraint_violation(
    field_name: &'static str,
    index_name: &'static str,
) -> impl Fn(sea_orm::DbErr) -> UniqueConstraintError {
    move |db_err: sea_orm::DbErr| {
        let error_message = db_err.to_string();
        if error_message.contains("duplicate key value violates unique constraint")
            && error_message.contains(&index_name.to_string())
        {
            UniqueConstraintError::UniquenessError(field_name)
        } else {
            UniqueConstraintError::Other(db_err)
        }
    }
}
