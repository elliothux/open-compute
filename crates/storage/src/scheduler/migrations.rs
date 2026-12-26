//! Frozen identities of the published pre-Refinery scheduler migrations.

use open_compute_core::{ErrorCode, PlatformError};
use sha2::{Digest as _, Sha256};

/// One published pre-Refinery scheduler migration identity.
#[derive(Clone, Copy, Debug)]
pub(super) struct SchedulerMigration {
    pub(super) version: i64,
    pub(super) name: &'static str,
    pub(super) sql: &'static [u8],
}

impl SchedulerMigration {
    pub(super) fn checksum(&self) -> [u8; 32] {
        Sha256::digest(self.sql).into()
    }
}

pub(super) const SCHEDULER_MIGRATIONS: &[SchedulerMigration] = &[
    SchedulerMigration {
        version: 1,
        name: "001_scheduler",
        sql: include_bytes!("../../scheduler-migrations/001_scheduler.sql"),
    },
    SchedulerMigration {
        version: 2,
        name: "002_queue_producer",
        sql: include_bytes!("../../scheduler-migrations/002_queue_producer.sql"),
    },
    SchedulerMigration {
        version: 3,
        name: "003_queue_consumer",
        sql: include_bytes!("../../scheduler-migrations/003_queue_consumer.sql"),
    },
    SchedulerMigration {
        version: 4,
        name: "004_cron",
        sql: include_bytes!("../../scheduler-migrations/004_cron.sql"),
    },
    SchedulerMigration {
        version: 5,
        name: "005_workflow",
        sql: include_bytes!("../../scheduler-migrations/005_workflow.sql"),
    },
];

pub(super) fn validate_registry(migrations: &[SchedulerMigration]) -> Result<(), PlatformError> {
    if migrations.is_empty()
        || migrations.iter().enumerate().any(|(index, migration)| {
            migration.version != i64::try_from(index + 1).unwrap_or(i64::MAX)
                || migration.name.is_empty()
        })
    {
        return Err(PlatformError::new(
            ErrorCode::SchedulerCorrupt,
            "scheduler migration registry is not contiguous",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: SchedulerMigration = SchedulerMigration {
        version: 1,
        name: "one",
        sql: b"",
    };
    const DUPLICATE: SchedulerMigration = SchedulerMigration {
        version: 1,
        name: "duplicate",
        sql: b"",
    };
    const GAP: SchedulerMigration = SchedulerMigration {
        version: 3,
        name: "gap",
        sql: b"",
    };

    #[test]
    fn registry_rejects_empty_duplicate_gap_and_reordering() {
        assert!(validate_registry(SCHEDULER_MIGRATIONS).is_ok());
        for invalid in [
            &[][..],
            &[ONE, DUPLICATE][..],
            &[ONE, GAP][..],
            &[GAP, ONE][..],
        ] {
            assert_eq!(
                validate_registry(invalid).unwrap_err().code(),
                ErrorCode::SchedulerCorrupt
            );
        }
    }
}
