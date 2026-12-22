//! Disk-space ladder and growth estimator per file system (design retention-local-cold §3; roadmap 4.9e).

use std::collections::VecDeque;

use std::path::Path;

use kvik_log::fs::{Fs, OpenMode};

use crate::health::{FillLevel, PathKind, PathStats, Reason};

const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;
const KEEP_DAYS: i64 = 28;
const MEDIAN_DAYS: usize = 7;
const MIN_DAYS: usize = 3;
/// A wall step that differs from the monotonic step by more than this is a clock jump.
const JUMP: i64 = 300;

/// Hourly used-byte samples of one file system and the rate drawn from them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Estimator {
    samples: VecDeque<(i64, u64)>,
    anchor: Option<(i64, i64)>,
}

impl Estimator {
    /// Records `used` at `wall` (seconds) with the process's monotonic seconds `mono`; returns whether it was kept.
    pub(crate) fn record(&mut self, wall: i64, mono: i64, used: u64) -> bool {
        let jump = self.anchor.map(|(w, m)| (wall - w) - (mono - m));
        if let Some(j) = jump.filter(|j| j.abs() > JUMP) {
            // The sample across the jump is dropped; the held ones move onto the new wall base, so day buckets and
            // the slope's span stay consistent. A suspended host reads as a forward jump (Q-8721).
            self.anchor = Some((wall, mono));
            for s in &mut self.samples {
                s.0 += j;
            }
            return false;
        }
        if let Some(&(at, _)) = self.samples.back() {
            if jump.is_none() && wall < at - JUMP {
                // A wall clock behind the history with no monotonic evidence (a restart before the clock is set):
                // up to a day behind the sample is dropped and the history kept (Q-8721); further behind, its base is
                // unknown and it is discarded.
                if at - wall <= DAY {
                    return false;
                }
                self.samples.clear();
            } else if wall - at < HOUR {
                self.anchor = Some((wall, mono));
                return false;
            }
        }
        self.anchor = Some((wall, mono));
        self.samples.push_back((wall, used));
        while self
            .samples
            .front()
            .is_some_and(|&(at, _)| at < wall - KEEP_DAYS * DAY)
        {
            self.samples.pop_front();
        }
        true
    }

    /// Growth in bytes per day: the larger of the 7-day median of daily increases and the net slope; `None` under 3
    /// complete days or when at or below zero.
    pub(crate) fn rate(&self) -> Option<u64> {
        let (&(t_new, u_new), &(t_old, u_old)) = (self.samples.back()?, self.samples.front()?);
        let mut ends: Vec<(i64, u64)> = Vec::new();
        for &(at, used) in &self.samples {
            let day = at.div_euclid(DAY);
            match ends.last_mut() {
                Some(e) if e.0 == day => e.1 = used,
                _ => ends.push((day, used)),
            }
        }
        let today = t_new.div_euclid(DAY);
        let mut increases: Vec<i128> = ends
            .windows(2)
            .filter(|w| w[1].0 == w[0].0 + 1 && w[1].0 < today)
            .map(|w| i128::from(w[1].1) - i128::from(w[0].1))
            .collect();
        if increases.len() < MIN_DAYS {
            return None;
        }
        let recent = increases.split_off(increases.len().saturating_sub(MEDIAN_DAYS));
        let median = median(recent);
        let span = t_new - t_old;
        let slope = if span > 0 {
            (i128::from(u_new) - i128::from(u_old)) * i128::from(DAY) / i128::from(span)
        } else {
            0
        };
        let rate = median.max(slope);
        (rate > 0).then(|| u64::try_from(rate).unwrap_or(u64::MAX))
    }

    /// The increase in used bytes over the last 24 hours, zero when falling or unknown.
    pub(crate) fn last_24h(&self) -> u64 {
        let Some(&(t_new, u_new)) = self.samples.back() else {
            return 0;
        };
        self.samples
            .iter()
            .rev()
            .find(|&&(at, _)| at <= t_new - DAY)
            .or(self.samples.front())
            .map_or(0, |&(_, u)| u_new.saturating_sub(u))
    }

    pub(crate) fn encode(&self, key: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.samples.len() * 16);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&key.to_le_bytes());
        for &(at, used) in &self.samples {
            out.extend_from_slice(&at.to_le_bytes());
            out.extend_from_slice(&used.to_le_bytes());
        }
        out
    }

    /// The samples saved under `key`; empty when the key differs (a restore or another path) or the bytes are bad.
    pub(crate) fn decode(bytes: &[u8], key: u64) -> Self {
        let mut e = Estimator::default();
        let Some(rest) = bytes.strip_prefix(MAGIC.as_slice()) else {
            return e;
        };
        let (k, body) = rest.split_at_checked(8).unwrap_or((&[], &[]));
        if k != key.to_le_bytes() || body.len() % 16 != 0 {
            return e;
        }
        let mut last = i64::MIN;
        for c in body.as_chunks::<16>().0 {
            let at = i64::from_le_bytes(c[..8].try_into().unwrap_or_default());
            let used = u64::from_le_bytes(c[8..].try_into().unwrap_or_default());
            if at <= last {
                return Estimator::default();
            }
            last = at;
            e.samples.push_back((at, used));
        }
        e
    }
}

const MAGIC: &[u8; 8] = b"kvikdsk1";

fn median(mut v: Vec<i128>) -> i128 {
    v.sort_unstable();
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2
    }
}

/// Days until free space reaches the low mark at `rate` bytes per day, clamped at zero.
pub(crate) fn days_left(free: u64, low_mark: u64, rate: u64) -> f32 {
    #[expect(clippy::cast_precision_loss, reason = "a day count for display")]
    let d = free.saturating_sub(low_mark) as f64 / rate as f64;
    #[expect(clippy::cast_possible_truncation, reason = "f32 is the reported type")]
    let d = d as f32;
    d
}

/// The fraction and days halves of one file system's ladder, each with its own hysteresis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ladder {
    frac: Option<FillLevel>,
    days: Option<FillLevel>,
}

impl Ladder {
    /// Steps the ladder with the used fraction and days left (either unknown) and returns the level now held.
    pub(crate) fn step(&mut self, used: Option<f64>, days_left: Option<f32>) -> Option<FillLevel> {
        let held = |cur: Option<FillLevel>, l| cur.is_some_and(|c| c >= l);
        self.frac = used.and_then(|u| {
            [(FillLevel::Warning, 0.90), (FillLevel::Notice, 0.80)]
                .into_iter()
                .find(|&(l, t)| u >= t || (held(self.frac, l) && u >= t - 0.02))
                .map(|(l, _)| l)
        });
        self.days = days_left.and_then(|d| {
            [
                (FillLevel::Warning, 7.0, 9.0),
                (FillLevel::Notice, 30.0, 35.0),
            ]
            .into_iter()
            .find(|&(l, t, c)| d <= t || (held(self.days, l) && d <= c))
            .map(|(l, ..)| l)
        });
        self.frac.max(self.days)
    }
}

/// What one look at the hot path's file system reads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Look {
    pub free: u64,
    /// 0 is unknown.
    pub total: u64,
    pub low_mark: u64,
    pub store_bytes: u64,
    pub device: Option<u64>,
    pub generation: u32,
    pub wall_secs: i64,
    pub mono_secs: i64,
    /// The low or critical mark holds, so it is the level listed (the most severe, never two).
    pub mark_held: bool,
}

/// The hot path's ladder and estimator, with the samples saved beside the store's derived files.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    est: Estimator,
    ladder: Ladder,
    key: Option<u64>,
}

pub(crate) const SAMPLES_FILE: &str = "derived/disk-samples";

impl Watch {
    /// Samples when due, steps the ladder and returns the reason to list (if any) and the path's statistics.
    pub(crate) fn look(&mut self, fs: &dyn Fs, dir: &Path, l: Look) -> (Option<Reason>, PathStats) {
        let key = samples_key(dir, l.device, l.generation, l.total > 0);
        if self.key != Some(key) {
            self.est = read_samples(fs, dir, key);
            self.key = Some(key);
        }
        let used_bytes = l.total.saturating_sub(l.free);
        // With no total the rate needs only differences, so free bytes stand in for used ones (Q-8720).
        let sampled = if l.total > 0 {
            used_bytes
        } else {
            u64::MAX - l.free
        };
        if self.est.record(l.wall_secs, l.mono_secs, sampled) {
            // Best effort (§3 Samples): a lost file costs at most the estimate's warm-up.
            let _ = write_samples(fs, dir, &self.est.encode(key));
        }
        self.judge(l)
    }

    /// The reason [`Watch::look`] would list by the estimate it last had, with no sample taken and no file read or
    /// written.
    pub(crate) fn peek(&mut self, l: Look) -> Option<Reason> {
        self.judge(l).0
    }

    fn judge(&mut self, l: Look) -> (Option<Reason>, PathStats) {
        let used_bytes = l.total.saturating_sub(l.free);
        #[expect(
            clippy::cast_precision_loss,
            reason = "a share for display and thresholds"
        )]
        let used = (l.total > 0).then(|| used_bytes as f64 / l.total as f64);
        let rate = self.est.rate();
        let days = rate.map(|r| days_left(l.free, l.low_mark, r));
        let level = self.ladder.step(used, days);
        let reason = level
            .filter(|_| !l.mark_held)
            .map(|level| Reason::DiskFilling {
                paths: vec![PathKind::Hot],
                level,
                used,
                free: l.free,
                days_left: days,
            });
        let stats = PathStats {
            kind: PathKind::Hot,
            free: l.free,
            total: l.total,
            used,
            store_bytes: l.store_bytes,
            growth_per_day: rate,
            growth_last_24h: self.est.last_24h(),
            days_left: days,
            same_device_as_hot: l.device.map(|_| true),
        };
        (reason, stats)
    }
}

/// Samples are discarded after a restore (a new generation) or a change of path, device or of whether the total is known.
pub(crate) fn samples_key(
    dir: &Path,
    device: Option<u64>,
    generation: u32,
    total_known: bool,
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let dev = device.unwrap_or(u64::MAX).to_le_bytes();
    let gen_ = generation.to_le_bytes();
    let path = dir.to_string_lossy();
    for b in dev
        .iter()
        .chain(&gen_)
        .chain(&[u8::from(total_known)])
        .chain(path.as_bytes())
    {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn read_samples(fs: &dyn Fs, dir: &Path, key: u64) -> Estimator {
    let read = || -> std::io::Result<Vec<u8>> {
        let f = fs.open(&dir.join(SAMPLES_FILE), OpenMode::Read)?;
        let mut buf = vec![0; usize::try_from(f.len()?.min(1 << 20)).unwrap_or(0)];
        let n = f.read_at(&mut buf, 0)?;
        buf.truncate(n);
        Ok(buf)
    };
    read().map_or_else(|_| Estimator::default(), |b| Estimator::decode(&b, key))
}

fn write_samples(fs: &dyn Fs, dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let to = dir.join(SAMPLES_FILE);
    let tmp = dir.join(format!("{SAMPLES_FILE}.tmp"));
    if let Some(parent) = to.parent() {
        fs.create_dir_all(parent)?;
    }
    let _ = fs.remove_file(&tmp);
    let f = fs.open(&tmp, OpenMode::CreateNew)?;
    let written = f.write_at(bytes, 0);
    drop(f);
    written.and_then(|()| fs.rename(&tmp, &to))
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
