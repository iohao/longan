//! Each direct binding is committed immediately. Replacing the project's queue
//! row invalidates the previous timer, even across manual syncs and restarts.
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::db::{self, repo};
use crate::error::AppResult;
use crate::models::{EffectiveSkill, Project, SkillInstallMode, SyncReport};
use crate::paths::Paths;
use crate::services::linker;

pub const DELAY_KEY: &str = "project_copy_sync_delay_seconds";
const DEFAULT_DELAY: u64 = 5;

pub fn parse_delay(value: &str) -> Option<u64> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok().filter(|seconds| *seconds <= 60)
}

#[derive(Clone, Serialize)]
pub struct SyncState {
    project_id: i64,
    job_id: Option<i64>,
    syncing: bool,
    error: Option<String>,
    report: Option<SyncReport>,
}

#[derive(Serialize)]
pub struct SkillChange {
    project: Project,
    effective: Vec<EffectiveSkill>,
    sync: SyncState,
}

pub fn state(conn: &Connection, project_id: i64) -> AppResult<SyncState> {
    let pending = conn
        .query_row(
            "SELECT job_id, error FROM pending_project_syncs WHERE project_id = ?1",
            [project_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let (job_id, error, report) = match pending {
        Some((job, error)) => (Some(job), error, None),
        None => (None, None, repo::get_project_sync_report(conn, project_id)?),
    };
    Ok(SyncState {
        project_id,
        job_id,
        syncing: false,
        error,
        report,
    })
}

pub fn change_skill(
    conn: &Connection,
    paths: &Paths,
    project_id: i64,
    skill_id: i64,
    linked: bool,
) -> AppResult<(SkillChange, Option<(i64, Duration)>)> {
    let (project, effective, timer) = db::with_tx(conn, |conn| {
        repo::set_project_skill(conn, project_id, skill_id, linked)?;
        let project = repo::get_project(conn, project_id)?;
        let effective = linker::effective_skills(conn, project_id)?;
        let timer = if project.skill_install_mode == SkillInstallMode::Copy {
            let seconds = repo::get_setting(conn, DELAY_KEY)?
                .as_deref()
                .and_then(parse_delay)
                .unwrap_or(DEFAULT_DELAY);
            conn.execute(
                "INSERT OR REPLACE INTO pending_project_syncs (project_id) VALUES (?1)",
                [project_id],
            )?;
            Some((conn.last_insert_rowid(), Duration::from_secs(seconds)))
        } else {
            None
        };
        Ok((project, effective, timer))
    })?;
    if timer.is_none() {
        linker::sync_project(conn, paths, project_id)?;
    }
    Ok((
        SkillChange {
            project,
            effective,
            sync: state(conn, project_id)?,
        },
        timer,
    ))
}

pub fn jobs(conn: &Connection) -> AppResult<Vec<(i64, i64)>> {
    let mut stmt = conn.prepare("SELECT project_id, job_id FROM pending_project_syncs")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The caller holds the same DB mutex as change_skill from the generation
/// check through file reconciliation. A later edit always creates a fresh job.
pub fn run(
    conn: &Connection,
    paths: &Paths,
    project_id: i64,
    job_id: i64,
    notify: impl Fn(SyncState),
) -> AppResult<()> {
    let mut current = state(conn, project_id)?;
    if current.job_id != Some(job_id) {
        return Ok(());
    }
    current.syncing = true;
    current.error = None;
    notify(current.clone());
    current.syncing = false;
    match linker::sync_project(conn, paths, project_id) {
        Ok(report) => current.report = Some(report),
        Err(err) => {
            current.error = Some(err.to_string());
            notify(current);
            conn.execute(
                "UPDATE pending_project_syncs SET error = ?1 WHERE job_id = ?2",
                (err.to_string(), job_id),
            )?;
            return Err(err);
        }
    }
    notify(current);
    Ok(())
}

pub fn flush(
    conn: &Connection,
    paths: &Paths,
    pending: Vec<(i64, i64)>,
    notify: impl Fn(SyncState),
) {
    for (project_id, job_id) in pending {
        if let Err(error) = run(conn, paths, project_id, job_id, &notify) {
            tracing::warn!(project_id, %error, "project sync failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::scanner;
    use std::fs;

    struct Fixture {
        temp: tempfile::TempDir,
        conn: Connection,
        paths: Paths,
        project: i64,
        skill: i64,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let paths = Paths::with_root(temp.path().join("data"));
            paths.ensure_layout().unwrap();
            let source = paths.local_dir().join("example");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("SKILL.md"), "---\nname: example\n---\nTest").unwrap();
            let conn = db::Db::open(&paths.db_file())
                .unwrap()
                .conn
                .into_inner()
                .unwrap();
            scanner::rescan(&conn, &paths).unwrap();
            let skill = repo::list_skills(&conn).unwrap()[0].id;
            let project = copy_project(&conn, &temp.path().join("one"));
            Self {
                temp,
                conn,
                paths,
                project,
                skill,
            }
        }

        fn change(&self, linked: bool) -> (i64, Duration) {
            let (change, timer) =
                change_skill(&self.conn, &self.paths, self.project, self.skill, linked).unwrap();
            assert_eq!(change.project.skill_ids.contains(&self.skill), linked);
            assert_eq!(change.effective.len(), usize::from(linked));
            let (id, delay) = timer.unwrap();
            assert_eq!(change.sync.job_id, Some(id));
            assert!(change.sync.report.is_none());
            (id, delay)
        }

        fn destination(&self) -> std::path::PathBuf {
            self.temp.path().join("one/.agents/skills/example")
        }
    }

    fn copy_project(conn: &Connection, dir: &std::path::Path) -> i64 {
        fs::create_dir(dir).unwrap();
        let id = repo::create_project(conn, "demo", dir.to_str().unwrap()).unwrap();
        repo::set_project_skill_install_mode(conn, id, SkillInstallMode::Copy).unwrap();
        id
    }

    #[test]
    fn only_latest_timer_syncs_and_other_projects_keep_their_jobs() {
        let f = Fixture::new();
        let (first, delay) = f.change(true);
        assert_eq!(delay, Duration::from_secs(5));
        let second = f.change(false).0;
        let other = copy_project(&f.conn, &f.temp.path().join("two"));
        change_skill(&f.conn, &f.paths, other, f.skill, true).unwrap();
        let latest = f.change(true).0;
        for stale in [first, second] {
            run(&f.conn, &f.paths, f.project, stale, |_| panic!("stale job")).unwrap();
        }
        assert!(!f.destination().exists());
        assert_eq!(jobs(&f.conn).unwrap().len(), 2);
        let events = std::cell::RefCell::new(Vec::new());
        run(&f.conn, &f.paths, f.project, latest, |event| {
            events.borrow_mut().push(event)
        })
        .unwrap();
        let events = events.into_inner();
        assert!(events[0].syncing);
        assert_eq!(events[1].report.as_ref().unwrap().created, ["example"]);
        assert!(f.destination().join("SKILL.md").is_file());
        assert!(state(&f.conn, other).unwrap().job_id.is_some());
        f.change(false);
        flush(&f.conn, &f.paths, jobs(&f.conn).unwrap(), |_| {});
        assert!(!f.destination().exists());
        assert!(f
            .temp
            .path()
            .join("two/.agents/skills/example/SKILL.md")
            .exists());
        assert!(jobs(&f.conn).unwrap().is_empty());
    }

    #[test]
    fn manual_sync_mode_switch_and_deletion_invalidate_old_timers() {
        let f = Fixture::new();
        let first = f.change(true).0;
        linker::sync_project(&f.conn, &f.paths, f.project).unwrap();
        run(&f.conn, &f.paths, f.project, first, |_| {
            panic!("already synced")
        })
        .unwrap();
        let second = f.change(false).0;
        linker::set_project_mode(&f.conn, &f.paths, f.project, SkillInstallMode::Symlink).unwrap();
        run(&f.conn, &f.paths, f.project, second, |_| {
            panic!("mode switched")
        })
        .unwrap();
        let (change, timer) = change_skill(&f.conn, &f.paths, f.project, f.skill, true).unwrap();
        assert!(timer.is_none());
        assert_eq!(change.sync.report.unwrap().created, ["example"]);
        assert!(crate::services::platform_link::is_dir_link(
            &f.destination()
        ));
        linker::set_project_mode(&f.conn, &f.paths, f.project, SkillInstallMode::Copy).unwrap();
        f.change(false);
        repo::delete_project(&f.conn, f.project).unwrap();
        assert!(jobs(&f.conn).unwrap().is_empty());
    }

    #[test]
    fn recover_interrupted_job_and_retry_after_error() {
        let f = Fixture::new();
        f.change(true);
        drop(f.conn);
        let conn = db::Db::open(&f.paths.db_file())
            .unwrap()
            .conn
            .into_inner()
            .unwrap();
        let (project, job) = jobs(&conn).unwrap()[0];
        conn.execute_batch(
            "CREATE TRIGGER fail_copy BEFORE INSERT ON managed_skill_copies
            BEGIN SELECT RAISE(ABORT, 'write failed'); END;",
        )
        .unwrap();
        assert!(run(&conn, &f.paths, project, job, |_| {}).is_err());
        assert!(state(&conn, project)
            .unwrap()
            .error
            .unwrap()
            .contains("write failed"));
        assert_eq!(
            repo::get_project(&conn, project).unwrap().skill_ids,
            [f.skill]
        );
        conn.execute_batch("DROP TRIGGER fail_copy").unwrap();
        linker::sync_project(&conn, &f.paths, project).unwrap();
        assert!(jobs(&conn).unwrap().is_empty());
        assert_eq!(
            state(&conn, project).unwrap().report.unwrap().created,
            ["example"]
        );
    }

    #[test]
    fn delay_is_read_on_each_change_and_invalid_values_fall_back_to_five_seconds() {
        let f = Fixture::new();
        for (value, expected) in [
            ("0", 0),
            ("17", 17),
            ("60", 60),
            ("61", 5),
            ("-1", 5),
            ("0.5", 5),
            ("", 5),
        ] {
            repo::set_setting(&f.conn, DELAY_KEY, value).unwrap();
            assert_eq!(f.change(true).1, Duration::from_secs(expected));
        }
    }
}
