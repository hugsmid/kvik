//! A drill's store: read-only, with no `LogWriter`, serving through a reader (restore-83 A.6 R2b; spec §8 Restore
//! drill).

use super::*;
use crate::health::{RestoreStats, SetAsideReport};

/// The store of a drill's directory: it holds `LOCK` until shut down and serves the restored log through its reader.
#[derive(Debug)]
pub(crate) struct Drill {
    dir: PathBuf,
    env: Env,
    held: Mutex<Option<StoreDir>>,
    reader: Arc<DurableReader>,
    report: crate::RestoreReport,
    aside: kvik_log::setaside::SetAside,
    reports: Vec<SetAsideReport>,
}

impl Drill {
    /// Opens the drill in `config.dir`. A corrupt manifest record ends the drill rather than rebuilding (spec §7
    /// Manifest); a directory without its first mark is `RestoreUnfinished` (A.1, Q-8170).
    pub(crate) fn open(config: &StoreConfig) -> Result<Arc<Drill>, OpenError> {
        config.validate()?;
        jiff::tz::TimeZone::get(&config.time_zone).map_err(|_| OpenError::UnknownZone)?;
        let dir = config.dir.clone();
        let env = config.env.clone();
        super::open::restore_before_store(&env.fs, &dir)?;
        let store = StoreDir::open(env.fs.clone(), &dir, None).map_err(|e| store_error(&dir, e))?;
        super::restore::manifest_intact(&*env.fs, &dir, &store.descriptor().store_id)?;
        let (restored, report) = super::restore::opening(&env.fs, &dir)?
            .filter(|(r, _)| r.drill)
            .ok_or(OpenError::NotAStore)?;
        let aside = restored.start.set_aside.clone();
        let reports = set_aside::reports(&dir, &env, &aside).map_err(|e| OpenError::Io {
            path: dir.clone(),
            source: io::Error::other(e.to_string()),
        })?;
        kvik_log::sealed_check::check_store(&*env.fs, &dir).map_err(|e| store_error(&dir, e))?;
        let reader = Arc::new(
            DurableReader::open(&dir, &env, READER_LEASE, READER_LEASE)?.with_repair(config.repair),
        );
        reader.refresh().map_err(|e| OpenError::Io {
            path: dir.clone(),
            source: io::Error::other(e.to_string()),
        })?;
        Ok(Arc::new(Drill {
            dir,
            env,
            held: Mutex::new(Some(store)),
            reader,
            report,
            aside,
            reports,
        }))
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The reader every read of the drill goes through.
    pub(crate) fn reader(&self) -> &Arc<DurableReader> {
        &self.reader
    }

    pub(crate) fn now(&self) -> Timestamp {
        Timestamp(self.reader.now())
    }

    /// Releases `LOCK`; reads go on, as a reader's do after its writer shuts down.
    pub(crate) fn shutdown(&self) {
        lock(&self.held).take();
    }

    pub(crate) fn is_shut(&self) -> bool {
        lock(&self.held).is_none()
    }

    /// One `SetAside` reason per report, as a restored writer's health has.
    pub(crate) fn reasons(&self) -> impl Iterator<Item = Reason> + '_ {
        self.reports.iter().cloned().map(Reason::SetAside)
    }

    pub(crate) fn stats(&self) -> Stats {
        Stats {
            restore: RestoreStats {
                drill: true,
                generation: self.report.generation,
                restored_end: Some(self.report.restored_end),
                report: Some(self.report.clone()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub(crate) fn export_set_aside(
        &self,
        range: std::ops::RangeInclusive<Position>,
    ) -> Result<Vec<(String, Fact)>, crate::error::BackupError> {
        set_aside::export(&self.dir, &self.env, &self.aside, &range)
    }

    pub(crate) fn export_orphaned(
        &self,
        range: std::ops::RangeInclusive<Position>,
    ) -> Result<Vec<Fact>, QueryError> {
        self.reader.with(|i, _| Ok(status::orphaned(i, &range)))
    }
}
