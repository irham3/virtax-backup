//! One run backs up every machine that has a tag, and can bring all of them back.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::cluster::{
    Disk, Machine, Network, Words, machines_tagged, made, patiently, vx, vx_json,
};
use crate::helper::{Helper, copy_disk};
use crate::repository::Repository;

#[derive(Deserialize, Serialize)]
struct Run {
    machines: Vec<Machine>,
    networks: Vec<Network>,
    disks: Vec<Disk>,
}

impl Run {
    fn read(repository: &Repository, name: &str) -> Result<Self> {
        serde_json::from_slice(&repository.read_run(name)?)
            .with_context(|| format!("cannot read what the run {name} has"))
    }
}

/// With `verify` every disk is read a second time and compared with what was kept.
pub fn backup(repository: &Repository, tag: &str, verify: bool) -> Result<()> {
    let started = Instant::now();
    let name = Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string();
    let machines = machines_tagged(tag)?;
    ensure!(!machines.is_empty(), "no machine has the tag {tag}");
    let helper = Helper::start()?;

    let mut disks = Vec::new();
    let mut copies = Vec::new();
    let mut networks = BTreeSet::new();
    for machine in &machines {
        networks.extend(machine.networks());
        for disk in machine.disks() {
            copies.push(copy_disk(disk)?);
            disks.push(vx_json::<Disk, _>(&["disk", "get", disk])?);
        }
        if let Some(why) = machine.needs_a_person() {
            eprintln!("note: a restore leaves {} to you: {why}", machine.name);
        }
    }

    for (disk, copy) in disks.iter().zip(&copies) {
        let reading = Instant::now();
        let stored = helper.with_disk(copy, |device| {
            let stored = helper.read(device, |output| {
                repository.store_disk(&name, &disk.id, disk.size, output)
            })?;
            if verify {
                let manifest = repository.disk(&name, &disk.id)?;
                helper.read(device, |output| repository.verify_disk(&manifest, output))?;
            }
            Ok(stored)
        })?;
        println!(
            "disk={} name={} bytes={} read_bytes={} new_chunks={} new_bytes={} seconds={:.1}",
            disk.id,
            disk.name,
            disk.size,
            stored.read_bytes,
            stored.new_chunks,
            stored.new_bytes,
            reading.elapsed().as_secs_f32()
        );
    }
    helper.remove()?;

    let networks = networks
        .into_iter()
        .map(|network| vx_json(&["network", "get", network]))
        .collect::<Result<_>>()?;
    let run = Run {
        machines,
        networks,
        disks,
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
    for disk in &run.disks {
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
                helper.read(device, |output| repository.verify_disk(&manifest, output))?;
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
        disks.extend(run.disks.into_iter().map(|disk| (name.clone(), disk.id)));
    }
    Ok(disks)
}
