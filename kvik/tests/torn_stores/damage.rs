//! Damage classes, how each is applied, and the outcome `docs/spec.md` requires of it (CLASSES.md has the table).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kvik::env::{Fs, OpenMode};

use crate::store::{BOOT_B, Batch, DIR, Segment, World, layout};

#[derive(Clone, Debug)]
pub struct Case {
    pub medium: bool,
    pub n: u32,
    pub class: String,
    pub p: [u64; 3],
    pub new_boot: bool,
}

impl Case {
    pub fn encode(&self) -> String {
        let size = if self.medium { "medium" } else { "small" };
        let boot = if self.new_boot { "newboot" } else { "sameboot" };
        format!(
            "{size} {} {} {} {} {} {boot}",
            self.n, self.class, self.p[0], self.p[1], self.p[2]
        )
    }

    pub fn decode(s: &str) -> Case {
        let t: Vec<&str> = s.split_whitespace().collect();
        Case {
            medium: t[0] == "medium",
            n: t[1].parse().unwrap(),
            class: t[2].to_string(),
            p: [
                t[3].parse().unwrap(),
                t[4].parse().unwrap(),
                t[5].parse().unwrap(),
            ],
            new_boot: t[6] == "newboot",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExpLoss {
    None,
    DataLost { first: u64, last: Option<u64> },
    Possible,
}

#[derive(Clone, Debug)]
pub enum Exp {
    Opens {
        survive: BTreeSet<u32>,
        loss: ExpLoss,
        clause: &'static str,
    },
    Refuses {
        error: &'static str,
        clause: &'static str,
    },
    /// The spec leaves the outcome open: only the invariants (no panic, no silent loss, no invented fact) are checked.
    Gap {
        survive: Option<BTreeSet<u32>>,
        why: &'static str,
    },
}

pub struct Expected {
    pub writer: Exp,
    pub reader: Exp,
}

struct Info {
    segs: Vec<Segment>,
    all: BTreeSet<u32>,
    mark_last: u64,
}

#[derive(Clone, Copy)]
struct Slot {
    valid: bool,
    counter: u64,
    last: u64,
}

fn slot(b: &[u8], at: usize) -> Slot {
    let s = &b[at..at + 128];
    Slot {
        valid: &s[0..8] == b"KVIKMARK",
        counter: u64::from_le_bytes(s[48..56].try_into().unwrap()),
        last: u64::from_le_bytes(s[72..80].try_into().unwrap()),
    }
}

fn slots(b: &[u8]) -> (Slot, Slot, usize) {
    let (a, c) = (slot(b, 0), slot(b, 4096));
    if !c.valid || (a.valid && a.counter > c.counter) {
        (a, c, 0)
    } else {
        (c, a, 4096)
    }
}

fn batches(segs: &[Segment]) -> impl Iterator<Item = (&Segment, &Batch)> {
    segs.iter()
        .flat_map(|s| s.batches.iter().map(move |b| (s, b)))
}

fn facts_upto(i: &Info, last: u64) -> BTreeSet<u32> {
    batches(&i.segs)
        .filter(|(_, b)| b.last <= last)
        .filter_map(|(_, b)| b.fact)
        .collect()
}

fn tail_seg(i: &Info) -> Option<&Segment> {
    i.segs
        .iter()
        .rev()
        .find(|s| !s.sealed && !s.batches.is_empty())
}

fn fs_op(w: &World, f: impl FnOnce(&dyn Fs) -> std::io::Result<()>) {
    f(&*w.fs).expect("damage op");
}

fn set_len(w: &World, p: &Path, len: u64) {
    fs_op(w, |fs| {
        let f = fs.open(p, OpenMode::ReadWrite)?;
        f.set_len(len)?;
        f.sync_all()
    });
}

fn flip(w: &World, p: &Path, at: usize, bit: u64) {
    let b = w.fs.read(p).unwrap();
    w.fs.poke(p, at, &[b[at] ^ (1 << (bit % 8))]);
}

fn files_named(w: &World, sub: &str, ext: &str) -> Vec<PathBuf> {
    let root = Path::new(DIR).join(sub);
    let mut v: Vec<_> =
        w.fs.paths()
            .into_iter()
            .filter(|p| p.starts_with(&root) && p.extension().is_some_and(|e| e == ext))
            .collect();
    v.sort();
    v
}

/// What an older mark with last sequence `l` leads to on a writer start (§3 Recovery rules 1 and 3, §11 Health).
fn older_mark(i: &Info, l: u64, new_boot: bool) -> (Exp, Exp) {
    let beyond: Vec<&Batch> = batches(&i.segs)
        .map(|(_, b)| b)
        .filter(|b| b.first > l)
        .collect();
    let sealed_above = batches(&i.segs).any(|(s, b)| s.sealed && b.last > l);
    let reader = Exp::Opens {
        survive: facts_upto(i, l),
        loss: ExpLoss::None,
        clause: "§3 Durable mark: readers read log segments only up to the mark",
    };
    let writer = if beyond.is_empty() {
        Exp::Opens {
            survive: i.all.clone(),
            loss: ExpLoss::None,
            clause: "§3 Recovery rule 1/3, nothing beyond the mark",
        }
    } else if new_boot && sealed_above {
        Exp::Opens {
            survive: i.all.clone(),
            loss: ExpLoss::Possible,
            clause: "§3 Recovery rule 1: on a new boot a mark below the newest sealed trailer is stale -> possible_loss",
        }
    } else if new_boot {
        Exp::Gap {
            survive: Some(i.all.clone()),
            why: "§3 rule 3 keeps every complete batch; whether an older readable mark on a new boot is 'stale' for the §11 possible_loss list is not said",
        }
    } else if beyond.len() >= 2 || sealed_above {
        Exp::Opens {
            survive: i.all.clone(),
            loss: ExpLoss::Possible,
            clause: "§3 Recovery rule 1 (stale-mark test) -> rule 3; §11 Health possible_loss for a stale mark",
        }
    } else {
        let mut s = i.all.clone();
        if let Some(f) = beyond[0].fact {
            s.remove(&f);
        }
        Exp::Opens {
            survive: s,
            loss: ExpLoss::Possible,
            clause: "§3 Recovery rule 1: one complete unflagged batch beyond a same-boot mark is truncated, reset point, possible_loss",
        }
    };
    (writer, reader)
}

/// Applies the damage and returns the outcome required, or `None` when the parameters do not fit this store.
pub fn apply(w: &World, c: &Case) -> Option<Expected> {
    let segs = layout(w);
    let mark = w.fs.read(&World::mark_path()).unwrap();
    let (hi, lo, hi_at) = slots(&mark);
    let all: BTreeSet<u32> = batches(&segs).filter_map(|(_, b)| b.fact).collect();
    let i = Info {
        segs,
        all,
        mark_last: hi.last,
    };
    let all_opens = |loss: ExpLoss, clause| Exp::Opens {
        survive: i.all.clone(),
        loss,
        clause,
    };
    let gap = |why| Exp::Gap { survive: None, why };
    let [p0, p1, p2] = c.p;
    let e = match c.class.as_str() {
        "trunc_boundary" | "trunc_mid" | "trunc_end" => {
            let t = tail_seg(&i)?;
            let facts: Vec<&Batch> = t.batches.iter().filter(|b| b.fact.is_some()).collect();
            if c.class == "trunc_end" {
                set_len(w, &t.path, t.batches.last()?.end as u64);
                let e = all_opens(
                    ExpLoss::None,
                    "§3 Recovery: nothing below the mark is missing",
                );
                return Some(Expected {
                    writer: e.clone(),
                    reader: e,
                });
            }
            let b = facts.get(facts.len().checked_sub(1 + p0 as usize)?)?;
            let cut = if c.class == "trunc_boundary" {
                b.start
            } else {
                b.start + 1 + (p1 as usize % (b.end - b.start - 1))
            };
            set_len(w, &t.path, cut as u64);
            let e = Exp::Opens {
                survive: facts_upto(&i, b.first - 1),
                loss: ExpLoss::DataLost {
                    first: b.first,
                    last: Some(i.mark_last),
                },
                clause: "§3 Recovery rule 2: invalid region below a valid mark is corruption, data_lost from the last valid batch to the mark's last position",
            };
            Expected {
                writer: e.clone(),
                reader: e,
            }
        }
        "torn_partial" | "torn_zero" | "torn_stale" => {
            let t = tail_seg(&i)?;
            let lb = t.batches.last()?;
            let seg = w.fs.read(&t.path).unwrap();
            let len = (p0 as usize).max(1);
            let bytes: Vec<u8> = match c.class.as_str() {
                "torn_partial" => seg[lb.start..lb.end][..len.min(lb.end - lb.start - 1)].to_vec(),
                "torn_zero" => vec![0; len],
                _ => {
                    let mut x = p1 | 1;
                    (0..len)
                        .map(|_| {
                            x ^= x << 13;
                            x ^= x >> 7;
                            x ^= x << 17;
                            (x as u8) | 1
                        })
                        .collect()
                }
            };
            w.fs.poke(&t.path, lb.end, &bytes);
            if c.new_boot {
                w.boot.set(Some(BOOT_B));
            }
            let reader = all_opens(
                ExpLoss::None,
                "§3 Durable mark: readers read only up to the mark",
            );
            let writer = if c.class == "torn_zero" {
                all_opens(
                    ExpLoss::None,
                    "§3 Recovery rules 1/3 and §11: an all-zero tail is empty; no possible_loss",
                )
            } else {
                all_opens(
                    ExpLoss::Possible,
                    "§3 Recovery rule 1 (non-zero byte beyond the mark: reset point) / rule 3 (non-empty tail); §11 possible_loss",
                )
            };
            Expected { writer, reader }
        }
        "flip_batch" => {
            let fb: Vec<(&Segment, &Batch)> =
                batches(&i.segs).filter(|(_, b)| b.fact.is_some()).collect();
            let (s, b) = *fb.get(fb.len().checked_sub(1 + p0 as usize)?)?;
            let covered: Vec<usize> = (b.start..b.end)
                .filter(|o| !b.padding.iter().any(|(a, z)| o >= a && o < z))
                .collect();
            let at = covered[p1 as usize % covered.len()];
            flip(w, &s.path, at, p2);
            let mut survive = i.all.clone();
            survive.remove(&b.fact.unwrap());
            let last_of_seg = s.batches.last().is_some_and(|x| x.start == b.start);
            let last = if s.sealed && last_of_seg {
                None
            } else if b.last == i.mark_last {
                Some(i.mark_last)
            } else {
                Some(b.last)
            };
            let e = Exp::Opens {
                survive,
                loss: ExpLoss::DataLost {
                    first: b.first,
                    last,
                },
                clause: "§3 Recovery rule 2 and format.md A.2: a synced batch failing its checks is corruption, later batches kept, data_lost over its range",
            };
            Expected {
                writer: e.clone(),
                reader: e,
            }
        }
        "flip_seg_header" => {
            let s = if p0 % 2 == 0 {
                tail_seg(&i)?
            } else {
                i.segs.iter().find(|s| s.sealed)?
            };
            flip(w, &s.path, (p1 % 64) as usize, p2);
            let g = gap(
                "format.md A.1 gives no outcome for a log segment whose header_crc32c fails (only a different store_id is 'refused')",
            );
            Expected {
                writer: g.clone(),
                reader: g,
            }
        }
        "flip_mark" => {
            let other = if hi_at == 0 { 4096 } else { 0 };
            let (at, keep) = if p0 % 2 == 0 {
                (hi_at, lo)
            } else {
                (other, hi)
            };
            flip(w, &World::mark_path(), at + (p1 % 128) as usize, p2);
            if c.new_boot {
                w.boot.set(Some(BOOT_B));
            }
            if !keep.valid {
                return None;
            }
            let (writer, reader) = older_mark(&i, keep.last, c.new_boot);
            Expected { writer, reader }
        }
        "mark_both" | "mark_missing" => {
            if c.class == "mark_missing" {
                fs_op(w, |fs| fs.remove_file(&World::mark_path()));
            } else {
                flip(w, &World::mark_path(), (p1 % 124) as usize, p2);
                flip(w, &World::mark_path(), 4096 + (p1 % 124) as usize, p2);
            }
            if c.new_boot {
                w.boot.set(Some(BOOT_B));
            }
            Expected {
                writer: all_opens(
                    ExpLoss::Possible,
                    "§3 Recovery: missing/unreadable mark treated as a different boot (rule 3); §11 possible_loss for a mark not readable",
                ),
                reader: Exp::Refuses {
                    error: "MarkUnreadable",
                    clause: "format.md A.10 Read: no valid slot or missing file -> MarkUnreadable",
                },
            }
        }
        "mark_stale" => {
            let old = w.mid_mark.clone();
            let (ohi, _, _) = slots(&old);
            w.fs.poke(&World::mark_path(), 0, &old);
            if c.new_boot {
                w.boot.set(Some(BOOT_B));
            }
            let (writer, reader) = older_mark(&i, ohi.last, c.new_boot);
            Expected { writer, reader }
        }
        "flip_registry" | "flip_derived" | "flip_descriptor" | "flip_manifest" => {
            let files = match c.class.as_str() {
                "flip_registry" => files_named(w, "registry", "reg"),
                "flip_derived" => {
                    let mut v = files_named(w, "derived", "grp");
                    v.extend(files_named(w, "derived", "root"));
                    v.extend(files_named(w, "derived", "sdir"));
                    v.extend(files_named(w, "derived", "stat"));
                    v
                }
                _ => {
                    let want = if c.class == "flip_manifest" {
                        "manifest"
                    } else {
                        "descriptor"
                    };
                    w.fs.paths()
                        .into_iter()
                        .filter(|p| p.to_string_lossy().to_lowercase().contains(want))
                        .collect()
                }
            };
            let p = files.get(p0 as usize % files.len().max(1))?.clone();
            let len = w.fs.read(&p)?.len();
            flip(w, &p, p1 as usize % len, p2);
            let g = gap(
                "no clause fixes the open outcome for a damaged copy of this file kind (§8 Self-repair covers tiers, not a writer start)",
            );
            Expected {
                writer: g.clone(),
                reader: g,
            }
        }
        "registry_missing" | "derived_missing" => {
            let files = if c.class == "registry_missing" {
                files_named(w, "registry", "reg")
            } else {
                files_named(w, "derived", "root")
            };
            let p = files.get(p0 as usize % files.len().max(1))?.clone();
            fs_op(w, |fs| fs.remove_file(&p));
            let g = gap(
                "§3 rule 3 reads the registry and derived files for F, but no clause says what a start does when one is missing",
            );
            Expected {
                writer: g.clone(),
                reader: g,
            }
        }
        "seg_dup_flip" | "seg_dup_of_misnamed" => {
            let sealed: Vec<&Segment> = i.segs.iter().filter(|s| s.sealed).collect();
            let a = sealed.get(p0 as usize % sealed.len().max(1))?;
            let ids: u64 = i.segs.iter().map(|s| id_of(&s.path)).max()? + 1;
            let to = a.path.with_file_name(format!("00000000-{ids:016x}.kvl"));
            let mut bytes = w.fs.read(&a.path).unwrap();
            if c.class == "seg_dup_flip" {
                let at = bytes.len() / 2;
                bytes[at] ^= 0x5A;
            } else {
                // The namesake moves to a further free name, so its own header disagrees with that name.
                let moved = a
                    .path
                    .with_file_name(format!("00000000-{:016x}.kvl", ids + 1));
                fs_op(w, |fs| fs.rename(&a.path, &moved));
                let b = sealed.get((p0 as usize + 1) % sealed.len())?;
                if b.path == a.path {
                    return None;
                }
                let nb = w.fs.read(&b.path).unwrap();
                fs_op(w, |fs| {
                    let f = fs.open(&a.path, OpenMode::CreateNew)?;
                    f.write_at(&nb, 0)?;
                    f.sync_all()
                });
            }
            fs_op(w, |fs| {
                let f = fs.open(&to, OpenMode::CreateNew)?;
                f.write_at(&bytes, 0)?;
                f.sync_all()
            });
            let e = Exp::Refuses {
                error: "Misnamed",
                clause: "format A.12: a copy that differs from its namesake, or whose namesake is misnamed, refuses the open",
            };
            Expected {
                writer: e.clone(),
                reader: e,
            }
        }
        "seg_dup" | "seg_swap" => {
            let sealed: Vec<&Segment> = i.segs.iter().filter(|s| s.sealed).collect();
            let a = sealed.get(p0 as usize % sealed.len().max(1))?;
            if c.class == "seg_dup" {
                let ids: u64 = i.segs.iter().map(|s| id_of(&s.path)).max()? + 1 + p1 % 3;
                let to = a.path.with_file_name(format!("00000000-{ids:016x}.kvl"));
                let bytes = w.fs.read(&a.path).unwrap();
                fs_op(w, |fs| {
                    let f = fs.open(&to, OpenMode::CreateNew)?;
                    f.write_at(&bytes, 0)?;
                    f.sync_all()
                });
            } else {
                let b = sealed.get((p0 as usize + 1 + p1 as usize) % sealed.len())?;
                if a.path == b.path {
                    return None;
                }
                let tmp = a.path.with_extension("tmp");
                fs_op(w, |fs| {
                    fs.rename(&a.path, &tmp)?;
                    fs.rename(&b.path, &a.path)?;
                    fs.rename(&tmp, &b.path)
                });
            }
            let e = if c.class == "seg_dup" {
                all_opens(
                    ExpLoss::None,
                    "format A.12: an identical copy of a sealed segment is set aside; no loss",
                )
            } else {
                Exp::Refuses {
                    error: "Misnamed",
                    clause: "format A.12: a sealed segment whose header disagrees with its name refuses the open",
                }
            };
            Expected {
                writer: e.clone(),
                reader: e,
            }
        }
        _ => return None,
    };
    Some(e)
}

fn id_of(p: &Path) -> u64 {
    let stem = p.file_stem().unwrap().to_string_lossy();
    u64::from_str_radix(stem.split('-').nth(1).unwrap_or("0"), 16).unwrap_or(0)
}
