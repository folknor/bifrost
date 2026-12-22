use super::{Checkpoint, CursorScope, Partition};

impl Checkpoint {
    /// Durable row within one account. A change scope has one row and
    /// each backfill partition has its own. Match exhaustively here so
    /// a new checkpoint kind must choose its identity before sync uses it.
    #[must_use]
    pub fn lane(&self) -> (&CursorScope, Option<&Partition>) {
        match self {
            Self::Change(cursor) => (&cursor.scope, None),
            Self::Backfill(row) => (&row.scope, Some(&row.partition)),
        }
    }
}
