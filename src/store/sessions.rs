//! Persisted agent-session hosts (`agent_hosts`).

use rusqlite::OptionalExtension;

use crate::model::Host;
use crate::store::{StoreError, Tx};

fn start(host: &Host) -> i64 {
    i64::try_from(host.start_time).unwrap_or(i64::MAX)
}

/// Record `host` as one of the processes running `session_id`.
///
/// # Errors
/// [`StoreError`] on SQL failure.
pub fn add_host(tx: &Tx, session_id: &str, host: &Host, now_ms: i64) -> Result<(), StoreError> {
    tx.conn().execute(
        "INSERT OR REPLACE INTO agent_hosts (session_id, pid, start_time, last_seen, boot_id) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![session_id, host.pid, start(host), now_ms, host.boot_id],
    )?;
    Ok(())
}

/// Record that `host` no longer runs `session_id`.
///
/// # Errors
/// [`StoreError`] on SQL failure.
pub fn remove_host(tx: &Tx, session_id: &str, host: &Host) -> Result<(), StoreError> {
    tx.conn().execute(
        "DELETE FROM agent_hosts WHERE session_id = ?1 AND pid = ?2 AND start_time = ?3",
        rusqlite::params![session_id, host.pid, start(host)],
    )?;
    Ok(())
}

/// Record the boot id `host` reports on its existing row.
///
/// # Errors
/// [`StoreError`] on SQL failure.
pub fn set_boot_id(tx: &Tx, session_id: &str, host: &Host) -> Result<(), StoreError> {
    tx.conn().execute(
        "UPDATE agent_hosts SET boot_id = ?4 \
         WHERE session_id = ?1 AND pid = ?2 AND start_time = ?3",
        rusqlite::params![session_id, host.pid, start(host), host.boot_id],
    )?;
    Ok(())
}

/// Forget every host of `session_id`.
///
/// # Errors
/// [`StoreError`] on SQL failure.
pub fn forget(tx: &Tx, session_id: &str) -> Result<(), StoreError> {
    tx.conn().execute(
        "DELETE FROM agent_hosts WHERE session_id = ?1",
        [session_id],
    )?;
    Ok(())
}

/// The host that most recently started running `session_id`, if any.
///
/// # Errors
/// [`StoreError`] on SQL failure.
pub fn current_host(tx: &Tx, session_id: &str) -> Result<Option<Host>, StoreError> {
    let host = tx
        .conn()
        .query_row(
            "SELECT pid, start_time, boot_id FROM agent_hosts WHERE session_id = ?1 \
             ORDER BY last_seen DESC, rowid DESC LIMIT 1",
            [session_id],
            |r| {
                Ok(Host {
                    pid: r.get(0)?,
                    start_time: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    boot_id: r.get(2)?,
                })
            },
        )
        .optional()?;
    Ok(host)
}

/// Every (session, host) pair recorded.
///
/// # Errors
/// [`StoreError`] on SQL failure.
pub fn hosts(tx: &Tx) -> Result<Vec<(String, Host)>, StoreError> {
    let mut stmt = tx.conn().prepare(
        "SELECT session_id, pid, start_time, boot_id FROM agent_hosts ORDER BY session_id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Host {
                    pid: r.get(1)?,
                    start_time: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                    boot_id: r.get(3)?,
                },
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}
