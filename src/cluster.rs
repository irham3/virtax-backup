//! The cluster as `vx` shows it, and what it takes to make its machines again.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::net::Ipv4Addr;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const PATIENCE: u32 = 60;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Machine {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// The worker it is on.
    pub on: Option<String>,
    /// The phase someone last asked for.
    pub wanted: String,
    pub shape: Shape,
    pub inside: Option<Inside>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Shape {
    pub kind: String,
    pub cpus: u32,
    pub memory: u64,
    pub most: Option<Most>,
    pub devices: Vec<Device>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Most {
    pub cpus: u32,
    pub memory: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Device {
    Block {
        name: String,
        disk: String,
        mount_at: Option<String>,
    },
    Net {
        name: String,
        network: String,
        address: Option<String>,
        egress: Egress,
        #[serde(default)]
        names: Vec<String>,
    },
}

/// `true` lets everything out and `false` nothing.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Egress {
    All(bool),
    Rules(Vec<Rule>),
}

/// A part that this does not know could be what a rule denies, so it is refused.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    action: String,
    to: String,
    protocol: Option<String>,
    #[serde(default)]
    ports: Vec<Ports>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum Ports {
    One(u16),
    Span { from: u16, to: u16 },
}

/// What an `oci` machine runs.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Inside {
    pub command: Vec<String>,
    pub args: Vec<String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub when_it_ends: Option<String>,
    pub stop_signal: Option<String>,
    /// A value is a text, or an object that names a secret.
    pub env: BTreeMap<String, Value>,
    pub env_from: Vec<Value>,
    pub files: Vec<Value>,
    pub services: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Disk {
    pub id: String,
    pub size: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Network {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub range: Option<String>,
    /// What it is connected to outside the cluster.
    #[serde(rename = "extern")]
    pub outside: Option<Value>,
}

impl Network {
    /// Whether virtax refuses the address for a new net. It gives nets the first two addresses of
    /// a range by itself, and still refuses those and the last one when they are asked for.
    fn refuses(&self, address: &str) -> bool {
        let first_and_size = |range: &str| {
            let (first, length) = range.split_once('/')?;
            let size = 1_u32.checked_shl(32_u32.checked_sub(length.parse().ok()?)?)?;
            let first = u32::from(first.parse::<Ipv4Addr>().ok()?) & !(size - 1);
            Some((first, size))
        };
        let range = self.range.as_deref().and_then(first_and_size);
        let Some(((first, size), address)) = range.zip(address.parse::<Ipv4Addr>().ok()) else {
            return false;
        };
        let place = u32::from(address).wrapping_sub(first);
        place < 2 || place == size - 1
    }
}

impl Machine {
    /// Leaves the choice to virtax for the addresses that it would refuse.
    pub fn drop_refused_addresses(&mut self, networks: &[Network]) {
        for device in &mut self.shape.devices {
            if let Device::Net {
                network, address, ..
            } = device
                && let Some(network) = networks.iter().find(|it| it.id == *network)
            {
                address.take_if(|address| network.refuses(address));
            }
        }
    }

    /// The disks by the names of their blocks. The boot disk is the first.
    pub fn disks(&self) -> impl Iterator<Item = &str> {
        self.shape.devices.iter().filter_map(|device| match device {
            Device::Block { disk, .. } => Some(disk.as_str()),
            Device::Net { .. } => None,
        })
    }

    pub fn networks(&self) -> impl Iterator<Item = &str> {
        self.shape.devices.iter().filter_map(|device| match device {
            Device::Net { network, .. } => Some(network.as_str()),
            Device::Block { .. } => None,
        })
    }

    /// Why the machine cannot be made again from its backup alone, if it cannot.
    pub fn needs_a_person(&self) -> Option<&'static str> {
        let inside = self.inside.as_ref()?;
        let secret = inside.env.values().any(|value| !value.is_string());
        if secret || !inside.env_from.is_empty() || !inside.files.is_empty() {
            Some("it uses secrets, which a backup never holds")
        } else if !inside.services.is_empty() {
            Some("it has guest services")
        } else {
            None
        }
    }

    /// The words after `vx` that make this machine of restored disks and networks.
    /// `ids` has the new id of every disk and network by its old one.
    pub fn create_words(&self, ids: &BTreeMap<String, String>) -> Result<Vec<String>> {
        let new = |id: &str| {
            ids.get(id)
                .cloned()
                .with_context(|| format!("{id} of the machine {} was not restored", self.id))
        };
        let boot = self
            .disks()
            .next()
            .context("the machine has no boot disk")?;
        let mut words = Words(vec!["machine".into(), "create".into(), new(boot)?]);
        words.described(&self.name, &self.labels, &self.tags);
        words.flag("--kind", &self.shape.kind);
        words.flag("--cpus", self.shape.cpus);
        words.flag("--memory", self.shape.memory);
        if let Some(most) = &self.shape.most {
            words.flag("--most-cpus", most.cpus);
            words.flag("--most-memory", most.memory);
        }
        for device in &self.shape.devices {
            match device {
                Device::Block { disk, .. } if disk == boot => {}
                Device::Block {
                    name,
                    disk,
                    mount_at,
                } => {
                    let disk = new(disk)?;
                    let mount = mount_at.iter().map(|path| format!(":{path}"));
                    words.flag(
                        "--block",
                        format!("{name}={disk}{}", mount.collect::<String>()),
                    );
                }
                Device::Net {
                    name,
                    network,
                    address,
                    egress,
                    names,
                } => {
                    let network = new(network)?;
                    let address = address.iter().map(|address| format!(":{address}"));
                    words.flag(
                        "--net",
                        format!("{name}={network}{}", address.collect::<String>()),
                    );
                    for known_as in names {
                        words.flag("--known-as", format!("{name}={known_as}"));
                    }
                    for rule in egress.words()? {
                        words.flag("--egress", format!("{name}={rule}"));
                    }
                }
            }
        }
        if let Some(inside) = &self.inside {
            words.inside(inside)?;
        }
        Ok(words.0)
    }
}

impl Egress {
    fn words(&self) -> Result<Vec<String>> {
        Ok(match self {
            Self::All(true) => vec!["all".into()],
            Self::All(false) => vec!["none".into()],
            Self::Rules(rules) => {
                ensure!(!rules.is_empty(), "a net's list of egress rules is empty");
                rules.iter().map(Rule::words).collect()
            }
        })
    }
}

impl Rule {
    fn words(&self) -> String {
        let mut words = format!("{} {}", self.action, self.to);
        if let Some(protocol) = &self.protocol {
            words = format!("{words} {protocol}");
        }
        let ports: Vec<String> = self
            .ports
            .iter()
            .map(|ports| match ports {
                Ports::One(port) => port.to_string(),
                Ports::Span { from, to } => format!("{from}-{to}"),
            })
            .collect();
        if !ports.is_empty() {
            words = format!("{words} {}", ports.join(","));
        }
        words
    }
}

pub struct Words(pub Vec<String>);

impl Words {
    pub fn flag(&mut self, flag: &str, value: impl ToString) {
        self.0.push(format!("{flag}={}", value.to_string()));
    }

    pub fn described(&mut self, name: &str, labels: &BTreeMap<String, String>, tags: &[String]) {
        if !name.is_empty() {
            self.flag("--name", name);
        }
        for (key, value) in labels {
            self.flag("--label", format!("{key}={value}"));
        }
        for tag in tags {
            self.flag("--tag", tag);
        }
    }

    fn inside(&mut self, inside: &Inside) -> Result<()> {
        let settings = [
            ("--workdir", &inside.workdir),
            ("--user", &inside.user),
            ("--when-it-ends", &inside.when_it_ends),
            ("--stop-signal", &inside.stop_signal),
        ];
        for (flag, value) in settings {
            if let Some(value) = value {
                self.flag(flag, value);
            }
        }
        for (name, value) in &inside.env {
            let value = value.as_str().context("a variable's value is a secret")?;
            self.flag("--env", format!("{name}={value}"));
        }
        for word in &inside.command {
            self.flag("--command", word);
        }
        if !inside.args.is_empty() {
            self.0.push("--".into());
            self.0.extend(inside.args.iter().cloned());
        }
        Ok(())
    }
}

/// Runs `vx` and returns what it printed.
pub fn vx<S: AsRef<OsStr>>(words: &[S]) -> Result<String> {
    let shown: Vec<_> = words
        .iter()
        .take(3)
        .map(|word| word.as_ref().to_string_lossy())
        .collect();
    let shown = format!("vx {}", shown.join(" "));
    let output = Command::new("vx")
        .args(words)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {shown}"))?;
    if !output.status.success() {
        // With --json a failure is printed where the answer would be.
        let said = [output.stderr, output.stdout].concat();
        bail!("{shown} failed: {}", String::from_utf8_lossy(&said).trim());
    }
    Ok(String::from_utf8(output.stdout)?)
}

pub fn vx_json<T: DeserializeOwned, S: AsRef<OsStr>>(words: &[S]) -> Result<T> {
    let words = words.iter().map(AsRef::as_ref);
    // The arguments of a machine come after `--`, and --json has to come before it.
    let (mut head, tail): (Vec<&OsStr>, Vec<&OsStr>) = {
        let words: Vec<&OsStr> = words.collect();
        let end = words
            .iter()
            .position(|word| *word == "--")
            .unwrap_or(words.len());
        (words[..end].to_vec(), words[end..].to_vec())
    };
    head.push(OsStr::new("--json"));
    head.extend(tail);
    serde_json::from_str(&vx(&head)?).context("cannot read the answer of vx")
}

/// A disk is refused elsewhere until its worker has let it go, so ask again.
pub fn patiently<T>(mut ask: impl FnMut() -> Result<T>) -> Result<T> {
    let mut tried = 1;
    loop {
        match ask() {
            Err(error) if tried < PATIENCE && error.to_string().contains("let the disk go") => {
                thread::sleep(Duration::from_secs(1));
                tried += 1;
            }
            answer => return answer,
        }
    }
}

pub fn machines_tagged(tag: &str) -> Result<Vec<Machine>> {
    #[derive(Deserialize)]
    struct List {
        machines: Vec<Machine>,
    }
    let list: List = vx_json(&["machine", "list"])?;
    let tagged = |machine: &Machine| machine.tags.iter().any(|has| has == tag);
    Ok(list.machines.into_iter().filter(tagged).collect())
}

pub fn disks_tagged(tag: &str) -> Result<Vec<Disk>> {
    #[derive(Deserialize)]
    struct List {
        disks: Vec<Disk>,
    }
    let list: List = vx_json(&["disk", "list"])?;
    let tagged = |disk: &Disk| disk.tags.iter().any(|has| has == tag);
    Ok(list.disks.into_iter().filter(tagged).collect())
}

/// The id in the answer to a request that made something.
pub fn made<S: AsRef<OsStr>>(words: &[S]) -> Result<String> {
    #[derive(Deserialize)]
    struct Made {
        id: String,
    }
    let made: Made = vx_json(words)?;
    ensure!(!made.id.is_empty(), "vx gave no id");
    Ok(made.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtax_refuses_the_ends_of_a_range() {
        let network: Network =
            serde_json::from_str(r#"{"id": "net_1", "range": "10.77.0.0/24"}"#).unwrap();
        for refused in ["10.77.0.0", "10.77.0.1", "10.77.0.255"] {
            assert!(network.refuses(refused), "{refused}");
        }
        assert!(!network.refuses("10.77.0.2"));
        assert!(!network.refuses("10.77.0.80"));
    }

    #[test]
    fn a_machine_is_made_again_as_it_was() {
        let machine: Machine = serde_json::from_str(
            r#"{
                "id": "mch_1", "name": "web", "labels": {"team": "a b"}, "tags": ["backup"],
                "on": "worker-0", "phase": "running", "wanted": "running",
                "shape": {
                    "cpus": 1, "memory": 536870912, "kind": "oci",
                    "most": {"cpus": 2, "memory": 536870912},
                    "devices": [
                        {"kind": "block", "name": "boot", "disk": "dsk_1"},
                        {"kind": "block", "name": "data", "disk": "dsk_2", "mountAt": "/data"},
                        {"kind": "net", "name": "eth0", "network": "net_1", "address": "10.64.0.2",
                         "names": ["web"], "egress": [
                            {"action": "deny", "to": "0.0.0.0/0", "protocol": "tcp",
                             "ports": [25, {"from": 80, "to": 90}]}]},
                        {"kind": "net", "name": "eth1", "network": "net_1", "egress": false}
                    ]
                },
                "inside": {
                    "command": ["sh"], "args": ["-c", "sleep 1"], "env": {"X": "1=2"},
                    "envFrom": [], "files": [], "services": [],
                    "stopSignal": "INT", "user": "root", "whenItEnds": "restart", "workdir": "/tmp"
                }
            }"#,
        )
        .unwrap();
        assert!(machine.needs_a_person().is_none());

        let ids = [("dsk_1", "dsk_a"), ("dsk_2", "dsk_b"), ("net_1", "net_a")];
        let mut ids: BTreeMap<String, String> = ids
            .map(|(old, new)| (old.to_owned(), new.to_owned()))
            .into();
        assert_eq!(
            machine.create_words(&ids).unwrap(),
            [
                "machine",
                "create",
                "dsk_a",
                "--name=web",
                "--label=team=a b",
                "--tag=backup",
                "--kind=oci",
                "--cpus=1",
                "--memory=536870912",
                "--most-cpus=2",
                "--most-memory=536870912",
                "--block=data=dsk_b:/data",
                "--net=eth0=net_a:10.64.0.2",
                "--known-as=eth0=web",
                "--egress=eth0=deny 0.0.0.0/0 tcp 25,80-90",
                "--net=eth1=net_a",
                "--egress=eth1=none",
                "--workdir=/tmp",
                "--user=root",
                "--when-it-ends=restart",
                "--stop-signal=INT",
                "--env=X=1=2",
                "--command=sh",
                "--",
                "-c",
                "sleep 1",
            ]
        );
        ids.remove("dsk_2");
        assert!(machine.create_words(&ids).is_err());
    }

    #[test]
    fn a_machine_with_a_secret_is_left_to_a_person() {
        let mut machine: Machine = serde_json::from_str(
            r#"{"id": "mch_1", "wanted": "running",
                "shape": {"cpus": 1, "memory": 1, "kind": "oci", "devices": []},
                "inside": {"env": {"KEY": {"store": "sto_1", "name": "KEY"}}}}"#,
        )
        .unwrap();
        assert!(machine.needs_a_person().is_some());
        machine.inside = None;
        assert!(machine.needs_a_person().is_none());
    }
}
