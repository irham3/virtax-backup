//! One run backs up every machine that has a tag, and can bring all of them back.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::cluster::{
    Disk, Machine, Network, Words, machines_tagged, made, patiently, vx, vx_json,
};
use crate::helper::{Helper, copy_disk};
use crate::layers::{self, Worker};
use crate::repository::{Plan, Repository};

#[derive(Deserialize, Serialize)]
struct Run {
    machines: Vec<Machine>,
    networks: Vec<Network>,
    disks: Vec<SavedDisk>,
}

#[derive(Deserialize, Serialize)]
struct SavedDisk {
    #[serde(flatten)]
    disk: Disk,
    /// Where the next backup can go on from, if this server's storage said it.
    layer: Option<String>,
}

impl Run {
    fn read(repository: &Repository, name: &str) -> Result<Self> {
        serde_json::from_slice(&repository.read_run(name)?)
            .with_context(|| format!("cannot read what the run {name} has"))
    }
}

/// A copy of a disk, and how to read what the last backup does not have of it.
struct Copy {
    saved: SavedDisk,
    id: String,
    /// The last backup of the disk and the layers written since.
    changes: Option<(String, Vec<String>)>,
}

/// With `verify` every disk is read as a whole and compared with what was kept.
pub fn backup(repository: &Repository, tag: &str, verify: bool) -> Result<()> {
    let started = Instant::now();
    let name = Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();
    let machines = machines_tagged(tag)?;
    ensure!(!machines.is_empty(), "no machine has the tag {tag}");
    let worker = Worker::here();
    let last = last_backups(repository)?;
    let helper = Helper::start()?;

    let mut copies = Vec::new();
    let mut networks = BTreeSet::new();
    for machine in &machines {
        networks.extend(machine.networks());
        let worker = worker.as_ref().filter(|it| it.is(machine.on.as_deref()));
        for disk in machine.disks() {
            copies.push(copy(disk, worker, last.get(disk))?);
        }
        if let Some(why) = machine.needs_a_person() {
            eprintln!("note: a restore leaves {} to you: {why}", machine.name);
        }
    }
    for copy in &copies {
        store(repository, &name, &helper, worker.as_ref(), copy, verify)?;
    }
    helper.remove()?;

    let networks = networks
        .into_iter()
        .map(|network| vx_json(&["network", "get", network]))
        .collect::<Result<_>>()?;
    let run = Run {
        machines,
        networks,
        disks: copies.into_iter().map(|copy| copy.saved).collect(),
    };
    repository.write_run(&name, &serde_json::to_vec(&run)?)?;
    println!(
        "run={name} machines={} disks={} seconds={:.1}",
        run.machines.len(),
        run.disks.len(),
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// The newest run that has a disk, and the disk as it was then, by the disk's id.
fn last_backups(repository: &Repository) -> Result<BTreeMap<String, (String, SavedDisk)>> {
    let mut last = BTreeMap::new();
    for name in repository.runs()? {
        for saved in Run::read(repository, &name)?.disks {
            last.insert(saved.disk.id.clone(), (name.clone(), saved));
        }
    }
    Ok(last)
}

fn copy(disk: &str, worker: Option<&Worker>, last: Option<&(String, SavedDisk)>) -> Result<Copy> {
    let before = worker.and_then(Worker::links);
    let started = SystemTime::now();
    let id = copy_disk(disk)?;
    vx(&["disk", "wait", &id])?;
    let after = worker.and_then(Worker::links);
    let disk: Disk = vx_json(&["disk", "get", &id]).and_then(|copy: Disk| {
        let disk: Disk = vx_json(&["disk", "get", disk])?;
        ensure!(disk.size == copy.size, "{} grew just now", disk.id);
        Ok(disk)
    })?;

    let last = last.filter(|(_, last)| last.disk.size == disk.size);
    let base = last.and_then(|(_, last)| last.layer.as_deref());
    let frozen = match (before, after) {
        (Some(before), Some(after)) if before == after => worker
            .and_then(|worker| worker.not_written(&disk.id, started))
            .map(|top| layers::unchanged(&after, &top, base))
            .unwrap_or_default(),
        (Some(before), Some(after)) => layers::frozen(&before, &after, base),
        _ => layers::Frozen::default(),
    };
    Ok(Copy {
        saved: SavedDisk {
            disk,
            layer: frozen.base,
        },
        id,
        changes: last.map(|(run, _)| run.clone()).zip(frozen.since),
    })
}

fn store(
    repository: &Repository,
    run: &str,
    helper: &Helper,
    worker: Option<&Worker>,
    copy: &Copy,
    verify: bool,
) -> Result<()> {
    let started = Instant::now();
    let disk = &copy.saved.disk;
    let written = copy.changes.as_ref().and_then(|(run, layers)| {
        let written = worker?.written(layers)?;
        Some((run, written))
    });
    let (plan, how) = match written {
        Some((last, written)) => {
            let was = repository.disk(last, &disk.id)?;
            (Plan::changed(was, written)?, "changes")
        }
        None => (Plan::whole(disk.size)?, "whole"),
    };
    let stored = helper.with_disk(&copy.id, |device| {
        let reads: Vec<Range<u64>> = plan.reads().collect();
        let stored = helper.read(device, reads.into_iter(), |output| {
            repository.store_disk(run, &disk.id, plan, output)
        })?;
        if verify {
            read_back(repository, run, &disk.id, helper, device)?;
        }
        Ok(stored)
    })?;
    println!(
        "disk={} name={} bytes={} read={how} read_bytes={} new_chunks={} new_bytes={} seconds={:.1}",
        disk.id,
        disk.name,
        disk.size,
        stored.read_bytes,
        stored.new_chunks,
        stored.new_bytes,
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

/// Reads the whole device and fails unless it is what the run has of the disk.
fn read_back(
    repository: &Repository,
    run: &str,
    disk: &str,
    helper: &Helper,
    device: &str,
) -> Result<()> {
    let manifest = repository.disk(run, disk)?;
    let whole = std::iter::once(0..manifest.size);
    helper.read(device, whole, |output| {
        repository.verify_disk(&manifest, output)
    })
}

/// With `verify` every disk is read back and compared before a machine starts on it.
pub fn restore(repository: &Repository, name: Option<&str>, verify: bool) -> Result<()> {
    let started = Instant::now();
    let newest = repository.runs()?.pop();
    let name = name
        .or(newest.as_deref())
        .context("the repository has no run")?;
    let mut run = Run::read(repository, name)?;
    for machine in &mut run.machines {
        machine.drop_refused_addresses(&run.networks);
    }
    println!("run={name}");

    let mut ids = BTreeMap::new();
    for network in &run.networks {
        if network.outside.is_some() {
            eprintln!(
                "note: the network {} is connected outside the cluster, and its copy is not",
                network.name
            );
        }
        let mut words = Words(vec!["network".into(), "create".into()]);
        words.described(&network.name, &network.labels, &network.tags);
        if let Some(range) = &network.range {
            words.flag("--range", range);
        }
        ids.insert(network.id.clone(), made(&words.0)?);
    }

    let helper = Helper::start()?;
    for SavedDisk { disk, .. } in &run.disks {
        let writing = Instant::now();
        let manifest = repository.disk(name, &disk.id)?;
        let mut words = Words(vec![
            "disk".into(),
            "create".into(),
            manifest.size.to_string(),
        ]);
        words.described(&disk.name, &disk.labels, &disk.tags);
        let new = made(&words.0)?;
        vx(&["disk", "wait", &new])?;
        helper.with_disk(&new, |device| {
            let mut writer = helper.write(device)?;
            repository.load_disk(&manifest, |offset, data| writer.write(offset, data))?;
            writer.end()?;
            if verify {
                read_back(repository, name, &disk.id, &helper, device)?;
            }
            Ok(())
        })?;
        println!(
            "disk={new} name={} was={} seconds={:.1}",
            disk.name,
            disk.id,
            writing.elapsed().as_secs_f32()
        );
        ids.insert(disk.id.clone(), new);
    }
    helper.remove()?;

    let mut left = 0;
    for machine in &run.machines {
        if let Some(why) = machine.needs_a_person() {
            eprintln!("not made: the machine {}, because {why}", machine.name);
            left += 1;
            continue;
        }
        let words = machine.create_words(&ids)?;
        let new = patiently(|| made(&words))?;
        vx(&["machine", "wait", &new, "running"])?;
        if machine.wanted != "running" {
            vx(&["machine", "stop", &new, "--wait"])?;
        }
        println!("machine={new} name={} was={}", machine.name, machine.id);
    }
    println!(
        "restored machines={} disks={} seconds={:.1}",
        run.machines.len() - left,
        run.disks.len(),
        started.elapsed().as_secs_f32()
    );
    ensure!(left == 0, "{left} machines are left for you to make");
    Ok(())
}

pub fn list(repository: &Repository) -> Result<()> {
    for name in repository.runs()? {
        let run = Run::read(repository, &name)?;
        let machines: Vec<&str> = run.machines.iter().map(|it| it.name.as_str()).collect();
        println!(
            "{name} disks={} machines={}",
            run.disks.len(),
            machines.join(",")
        );
    }
    Ok(())
}

pub fn check(repository: &Repository) -> Result<()> {
    let runs = repository.runs()?;
    let chunks = repository.check(&disks_of(repository, &runs)?)?;
    println!("ok: runs={} chunks={chunks}", runs.len());
    Ok(())
}

pub fn prune(repository: &Repository, keep: usize) -> Result<()> {
    ensure!(keep > 0, "a prune has to keep at least one run");
    let runs = repository.runs()?;
    let kept = &runs[runs.len().saturating_sub(keep)..];
    let pruned = repository.keep_only(kept, &disks_of(repository, kept)?)?;
    println!(
        "kept_runs={} deleted_runs={} deleted_disks={} deleted_chunks={}",
        kept.len(),
        pruned.runs,
        pruned.disks,
        pruned.chunks
    );
    Ok(())
}

fn disks_of(repository: &Repository, runs: &[String]) -> Result<Vec<(String, String)>> {
    let mut disks = Vec::new();
    for name in runs {
        let run = Run::read(repository, name)?;
        disks.extend(run.disks.into_iter().map(|it| (name.clone(), it.disk.id)));
    }
    Ok(disks)
}
