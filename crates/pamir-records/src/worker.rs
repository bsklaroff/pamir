//! The worker role's records, and its state, `decide`, and `apply`. The role
//! keeps the machine's counters, its blocks of addresses and of host ids, the
//! config it was sent, its pods and their specs, and every run it keeps.

use imbl::{OrdMap, OrdSet};
use pamir_database::{BoxError, Decision, Migration, Record, Records, Write};
use prost::Message;

use crate::shared::{
    PodKey,
    schema::{NamespaceConfig, Pod, PodRun, PodSpec, WorkerConfig},
};

mod decide;
mod migrations;
mod rules;

pub use decide::{
    AllDesired, Asked, Effect, INTERRUPTED, LOST, MACHINE_RESTARTED, NO_ADDRESS, NO_IDS, REPLACED,
    RunStart, STOPPED, WorkerChange, WorkerRefusal,
};
pub use rules::{
    StartPlan, is_live, live_run, namespace_status, next_run_removal, pod_status, run_due,
    start_plan, worker_status,
};

/// The worker role's schema, generated from `proto/pamir/records/worker`:
/// `Record`, which names every kind, and the worker role's own messages.
pub use crate::generated::pamir::records::worker as schema;
use schema::{AddressBlock, IdBlock, Machine};

/// The worker role's records: their schema, and how a change to them is
/// decided.
pub struct Worker;

impl Records for Worker {
    const NAME: &'static str = "worker";
    const MIGRATIONS: &'static [Migration] = migrations::MIGRATIONS;
    type Record = WorkerRecord;
    type State = WorkerState;
    type Change = WorkerChange;
    type Stored = Vec<Effect>;
    type Refusal = WorkerRefusal;

    fn decide(state: &WorkerState, change: WorkerChange) -> Decision<Self> {
        decide::decide(state, change)
    }

    fn apply(state: &mut WorkerState, write: &Write<WorkerRecord>, _commit: u64) {
        state.apply(write);
    }
}

/// The key of the one `machine` record.
const MACHINE: &str = "machine";

/// The key of the one `worker_config` record.
const WORKER: &str = "worker";

/// One record of the worker role: a variant for each kind, holding the kind's
/// message, as the schema's `Record` names them.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkerRecord {
    Machine(Machine),
    AddressBlock(AddressBlock),
    NamespaceConfig(NamespaceConfig),
    WorkerConfig(WorkerConfig),
    Pod(Pod),
    PodSpec(PodSpec),
    PodRun(PodRun),
    IdBlock(IdBlock),
}

/// A record's key within the worker role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerKey {
    Machine,
    /// A block of addresses, by its number.
    AddressBlock(u32),
    /// A namespace's config, by the namespace's name.
    NamespaceConfig(String),
    WorkerConfig,
    /// A pod, by its id.
    Pod(String),
    /// A spec, by its id.
    PodSpec(String),
    /// A run, by its number.
    PodRun(u64),
    /// A block of host ids, by its number.
    IdBlock(u32),
}

impl Record for WorkerRecord {
    type Key = WorkerKey;
    const KINDS: &'static [&'static str] = &[
        "machine",
        "address_block",
        "namespace_config",
        "worker_config",
        "pod",
        "pod_spec",
        "pod_run",
        "id_block",
    ];

    fn key(&self) -> WorkerKey {
        match self {
            WorkerRecord::Machine(_) => WorkerKey::Machine,
            WorkerRecord::AddressBlock(block) => WorkerKey::AddressBlock(block.number),
            WorkerRecord::NamespaceConfig(config) => {
                WorkerKey::NamespaceConfig(config.namespace.clone())
            }
            WorkerRecord::WorkerConfig(_) => WorkerKey::WorkerConfig,
            WorkerRecord::Pod(pod) => WorkerKey::Pod(pod.id.clone()),
            WorkerRecord::PodSpec(spec) => WorkerKey::PodSpec(spec.id.clone()),
            WorkerRecord::PodRun(run) => WorkerKey::PodRun(run.number),
            WorkerRecord::IdBlock(block) => WorkerKey::IdBlock(block.number),
        }
    }

    fn place(key: &WorkerKey) -> (&'static str, String) {
        match key {
            WorkerKey::Machine => ("machine", MACHINE.to_owned()),
            WorkerKey::AddressBlock(number) => ("address_block", number.to_string()),
            WorkerKey::NamespaceConfig(namespace) => ("namespace_config", namespace.clone()),
            WorkerKey::WorkerConfig => ("worker_config", WORKER.to_owned()),
            WorkerKey::Pod(id) => ("pod", id.clone()),
            WorkerKey::PodSpec(id) => ("pod_spec", id.clone()),
            WorkerKey::PodRun(number) => ("pod_run", number.to_string()),
            WorkerKey::IdBlock(number) => ("id_block", number.to_string()),
        }
    }

    fn encode(&self) -> Vec<u8> {
        match self {
            WorkerRecord::Machine(machine) => machine.encode_to_vec(),
            WorkerRecord::AddressBlock(block) => block.encode_to_vec(),
            WorkerRecord::NamespaceConfig(config) => config.encode_to_vec(),
            WorkerRecord::WorkerConfig(config) => config.encode_to_vec(),
            WorkerRecord::Pod(pod) => pod.encode_to_vec(),
            WorkerRecord::PodSpec(spec) => spec.encode_to_vec(),
            WorkerRecord::PodRun(run) => run.encode_to_vec(),
            WorkerRecord::IdBlock(block) => block.encode_to_vec(),
        }
    }

    fn decode(kind: &str, _key: &str, value: &[u8]) -> Result<WorkerRecord, BoxError> {
        Ok(match kind {
            "machine" => WorkerRecord::Machine(Machine::decode(value)?),
            "address_block" => WorkerRecord::AddressBlock(AddressBlock::decode(value)?),
            "namespace_config" => WorkerRecord::NamespaceConfig(NamespaceConfig::decode(value)?),
            "worker_config" => WorkerRecord::WorkerConfig(WorkerConfig::decode(value)?),
            "pod" => WorkerRecord::Pod(Pod::decode(value)?),
            "pod_spec" => WorkerRecord::PodSpec(PodSpec::decode(value)?),
            "pod_run" => WorkerRecord::PodRun(PodRun::decode(value)?),
            "id_block" => WorkerRecord::IdBlock(IdBlock::decode(value)?),
            other => return Err(format!("the worker role keeps no kind `{other}`").into()),
        })
    }
}

/// The state that the worker role's decisions read: every record, and the
/// indexes `apply` keeps beside them. Each map is persistent, so a copy costs
/// a pointer.
#[derive(Clone, Debug, Default)]
pub struct WorkerState {
    machine: Machine,
    address_blocks: OrdMap<u32, AddressBlock>,
    namespace_configs: OrdMap<String, NamespaceConfig>,
    worker_config: Option<WorkerConfig>,
    pods: OrdMap<String, Pod>,
    /// The ids of the pods of each name, by the name as [`PodKey::text`] gives
    /// it.
    pods_of_name: OrdMap<String, OrdSet<String>>,
    specs: OrdMap<String, PodSpec>,
    /// The ids of each pod's specs, by the pod's id.
    specs_of_pod: OrdMap<String, OrdSet<String>>,
    runs: OrdMap<u64, PodRun>,
    /// The numbers of each pod's runs, by the pod's id.
    runs_of_pod: OrdMap<String, OrdSet<u64>>,
    /// The pairs that runs hold in each block of addresses, by the block's
    /// number. The runs' records are the only record of them.
    held_pairs: OrdMap<u32, OrdSet<u32>>,
    /// The runs that the retention sweep removes once their time is up, by
    /// their pod's namespace, each by when it ended: every run that
    /// `rules::removable` allows.
    removable_runs: OrdMap<String, OrdSet<Ended>>,
    /// Where each run is in `removable_runs`, by its number.
    removable_places: OrdMap<u64, (String, Ended)>,
    /// Every block of host ids that a namespace holds, by its number.
    id_blocks: OrdMap<u32, IdBlock>,
    /// The number of each namespace's block of host ids, by the namespace.
    id_block_numbers: OrdMap<String, u32>,
    /// The live runs that map each block of host ids, by the block.
    held_id_blocks: OrdMap<u32, OrdSet<u64>>,
}

/// When a run ended, as seconds and nanoseconds, and its number.
pub type Ended = (i64, i32, u64);

impl WorkerState {
    /// The machine's counters and applied settings.
    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    /// Every block of addresses that a namespace holds, by its number.
    pub fn address_blocks(&self) -> &OrdMap<u32, AddressBlock> {
        &self.address_blocks
    }

    /// The config the worker holds of `namespace`.
    pub fn namespace_config(&self, namespace: &str) -> Option<&NamespaceConfig> {
        self.namespace_configs.get(namespace)
    }

    /// The config the worker holds of every namespace, by name.
    pub fn namespace_configs(&self) -> &OrdMap<String, NamespaceConfig> {
        &self.namespace_configs
    }

    /// The worker's config, once the control role has sent one.
    pub fn worker_config(&self) -> Option<&WorkerConfig> {
        self.worker_config.as_ref()
    }

    /// Every pod, by its id.
    pub fn pods(&self) -> &OrdMap<String, Pod> {
        &self.pods
    }

    /// The pod with the id `id`.
    pub fn pod(&self, id: &str) -> Option<&Pod> {
        self.pods.get(id)
    }

    /// The pods with the name `key`: one, and beside it each earlier pod of
    /// the name that is still being removed.
    pub fn pods_named<'state>(
        &'state self,
        key: &PodKey,
    ) -> impl Iterator<Item = &'state Pod> + use<'state> {
        self.pods_of_name
            .get(&key.text())
            .into_iter()
            .flatten()
            .filter_map(|id| self.pods.get(id))
    }

    /// The spec with the id `id`.
    pub fn spec(&self, id: &str) -> Option<&PodSpec> {
        self.specs.get(id)
    }

    /// Every spec of the pod with the id `pod_id`.
    pub fn specs_of(&self, pod_id: &str) -> impl Iterator<Item = &PodSpec> {
        self.specs_of_pod
            .get(pod_id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.specs.get(id))
    }

    /// Every run, by its number.
    pub fn runs(&self) -> &OrdMap<u64, PodRun> {
        &self.runs
    }

    /// The run numbered `number`.
    pub fn run(&self, number: u64) -> Option<&PodRun> {
        self.runs.get(&number)
    }

    /// Every run of the pod with the id `pod_id`, oldest first.
    pub fn runs_of(&self, pod_id: &str) -> impl DoubleEndedIterator<Item = &PodRun> {
        self.runs_of_pod
            .get(pod_id)
            .into_iter()
            .flatten()
            .filter_map(|number| self.runs.get(number))
    }

    /// The latest run of the pod with the id `pod_id`: the one with the highest
    /// number.
    pub fn latest_run(&self, pod_id: &str) -> Option<&PodRun> {
        self.runs_of(pod_id).next_back()
    }

    /// The runs that the retention sweep removes once their time is up, by
    /// their pod's namespace, each by when it ended.
    pub fn removable_runs(&self) -> &OrdMap<String, OrdSet<Ended>> {
        &self.removable_runs
    }

    /// Every block of host ids that a namespace holds, by its number.
    pub fn id_blocks(&self) -> &OrdMap<u32, IdBlock> {
        &self.id_blocks
    }

    /// The number of the block of host ids that `namespace` holds.
    pub fn id_block_of(&self, namespace: &str) -> Option<u32> {
        self.id_block_numbers.get(namespace).copied()
    }

    /// The numbers of the live runs that map the block of host ids numbered
    /// `block`.
    pub fn runs_mapping(&self, block: u32) -> impl Iterator<Item = u64> {
        self.held_id_blocks
            .get(&block)
            .into_iter()
            .flatten()
            .copied()
    }

    /// The pairs that runs hold in the block numbered `block`.
    pub fn held_pairs(&self, block: u32) -> Option<&OrdSet<u32>> {
        self.held_pairs.get(&block)
    }

    /// Takes one write into the state. The indexes follow from the records the
    /// state then holds, so writes may come in any order.
    fn apply(&mut self, write: &Write<WorkerRecord>) {
        match write {
            Write::Put(record) => self.put(record),
            Write::Remove(key) => self.remove(key),
        }
    }

    fn put(&mut self, record: &WorkerRecord) {
        match record {
            WorkerRecord::Machine(machine) => self.machine = machine.clone(),
            WorkerRecord::AddressBlock(block) => {
                self.address_blocks.insert(block.number, block.clone());
            }
            WorkerRecord::NamespaceConfig(config) => {
                self.namespace_configs
                    .insert(config.namespace.clone(), config.clone());
            }
            WorkerRecord::WorkerConfig(config) => self.worker_config = Some(config.clone()),
            WorkerRecord::Pod(pod) => {
                index(
                    &mut self.pods_of_name,
                    &PodKey::of(pod).text(),
                    pod.id.clone(),
                );
                if self.pods.insert(pod.id.clone(), pod.clone()).is_none() {
                    self.place_every_run(&pod.id);
                }
            }
            WorkerRecord::PodSpec(spec) => {
                if let Some(replaced) = self.specs.insert(spec.id.clone(), spec.clone()) {
                    unindex(&mut self.specs_of_pod, &replaced.pod_id, &replaced.id);
                }
                index(&mut self.specs_of_pod, &spec.pod_id, spec.id.clone());
            }
            WorkerRecord::PodRun(run) => {
                if let Some(replaced) = self.runs.insert(run.number, run.clone()) {
                    self.unindex_run(&replaced);
                }
                index(&mut self.runs_of_pod, &run.pod_id, run.number);
                if let Some(address) = &run.address {
                    self.held_pairs
                        .entry(address.block)
                        .or_default()
                        .insert(address.pair);
                }
                if let Some(block) = run.id_block
                    && is_live(run)
                {
                    self.held_id_blocks
                        .entry(block)
                        .or_default()
                        .insert(run.number);
                }
                self.place_run(run.number);
                self.place_latest_runs(&run.pod_id);
            }
            WorkerRecord::IdBlock(block) => {
                if let Some(replaced) = self.id_blocks.insert(block.number, block.clone())
                    && self.id_block_numbers.get(&replaced.namespace) == Some(&block.number)
                {
                    self.id_block_numbers.remove(&replaced.namespace);
                }
                self.id_block_numbers
                    .insert(block.namespace.clone(), block.number);
            }
        }
    }

    fn remove(&mut self, key: &WorkerKey) {
        match key {
            WorkerKey::Machine => self.machine = Machine::default(),
            WorkerKey::AddressBlock(number) => {
                self.address_blocks.remove(number);
            }
            WorkerKey::NamespaceConfig(namespace) => {
                self.namespace_configs.remove(namespace);
            }
            WorkerKey::WorkerConfig => self.worker_config = None,
            WorkerKey::Pod(id) => {
                if let Some(pod) = self.pods.remove(id) {
                    unindex(&mut self.pods_of_name, &PodKey::of(&pod).text(), &pod.id);
                    self.place_every_run(&pod.id);
                }
            }
            WorkerKey::PodSpec(id) => {
                if let Some(spec) = self.specs.remove(id) {
                    unindex(&mut self.specs_of_pod, &spec.pod_id, &spec.id);
                }
            }
            WorkerKey::PodRun(number) => {
                if let Some(run) = self.runs.remove(number) {
                    self.unindex_run(&run);
                    self.unplace_run(run.number);
                    self.place_latest_runs(&run.pod_id);
                }
            }
            WorkerKey::IdBlock(number) => {
                // A namespace that moved to another block in the same change
                // keeps the other.
                if let Some(block) = self.id_blocks.remove(number)
                    && self.id_block_numbers.get(&block.namespace) == Some(number)
                {
                    self.id_block_numbers.remove(&block.namespace);
                }
            }
        }
    }

    /// Puts the run numbered `number` in `removable_runs` where
    /// `rules::removable` allows it, and takes it out where it does not. A
    /// run's place depends on its own record, on whether it is its pod's
    /// latest, and on whether its pod is there, so it is worked out again
    /// whenever one of them changes, and at no other write: a pod may keep
    /// thousands of runs.
    fn place_run(&mut self, number: u64) {
        self.unplace_run(number);
        let Some(run) = self.runs.get(&number) else {
            return;
        };
        if rules::removable(self, run).is_ok()
            && let Some(ended) = run.ended_at
            && let Some(namespace) = self.pod(&run.pod_id).map(|pod| pod.namespace.clone())
        {
            let entry = (ended.seconds, ended.nanos, number);
            self.removable_runs
                .entry(namespace.clone())
                .or_default()
                .insert(entry);
            self.removable_places.insert(number, (namespace, entry));
        }
    }

    /// Places the two latest runs of the pod with the id `pod_id`, after one of
    /// its runs was put or removed: the latest, and the one that was the
    /// latest before it.
    fn place_latest_runs(&mut self, pod_id: &str) {
        let latest: Vec<u64> = self
            .runs_of(pod_id)
            .rev()
            .take(2)
            .map(|run| run.number)
            .collect();
        for number in latest {
            self.place_run(number);
        }
    }

    /// Places every run of the pod with the id `pod_id`, where the pod came
    /// or went.
    fn place_every_run(&mut self, pod_id: &str) {
        let numbers: Vec<u64> = self.runs_of(pod_id).map(|run| run.number).collect();
        for number in numbers {
            self.place_run(number);
        }
    }

    fn unplace_run(&mut self, number: u64) {
        if let Some((namespace, entry)) = self.removable_places.remove(&number)
            && let Some(entries) = self.removable_runs.get_mut(&namespace)
        {
            entries.remove(&entry);
            if entries.is_empty() {
                self.removable_runs.remove(&namespace);
            }
        }
    }

    fn unindex_run(&mut self, run: &PodRun) {
        unindex(&mut self.runs_of_pod, &run.pod_id, &run.number);
        if let Some(block) = run.id_block
            && let Some(held) = self.held_id_blocks.get_mut(&block)
        {
            held.remove(&run.number);
            if held.is_empty() {
                self.held_id_blocks.remove(&block);
            }
        }
        if let Some(address) = &run.address
            && let Some(held) = self.held_pairs.get_mut(&address.block)
        {
            held.remove(&address.pair);
            if held.is_empty() {
                self.held_pairs.remove(&address.block);
            }
        }
    }
}

/// Adds `value` to the set under `owner`.
fn index<T: Clone + Ord>(sets: &mut OrdMap<String, OrdSet<T>>, owner: &str, value: T) {
    sets.entry(owner.to_owned()).or_default().insert(value);
}

/// Takes `value` out of the set under `owner`, and the set with it once empty.
fn unindex<T: Clone + Ord>(sets: &mut OrdMap<String, OrdSet<T>>, owner: &str, value: &T) {
    if let Some(set) = sets.get_mut(owner) {
        set.remove(value);
        if set.is_empty() {
            sets.remove(owner);
        }
    }
}
