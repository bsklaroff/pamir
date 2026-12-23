//! The tests' own records, standing in for a role's: pods, each with a spec,
//! in a state of `imbl`'s maps. The system tests include this file too.

use std::{
    error::Error, fmt::Write as _, fs, marker::PhantomData, os::unix::fs::PermissionsExt,
    path::Path, sync::mpsc,
};

use imbl::OrdMap;
use pamir_database::{
    BoxError, Database, Migration, OpenError, Opened, Record, Records, Settings, Snapshot, Write,
};
use pamir_service_lifecycle::TestThreads;
use prost::Message;

/// A pod, the tests' one kind of record.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Pod {
    #[prost(string, tag = "1")]
    pub(crate) id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub(crate) spec: Vec<u8>,
}

impl Record for Pod {
    type Key = String;
    const KINDS: &'static [&'static str] = &["pod"];

    fn key(&self) -> String {
        self.id.clone()
    }

    /// A key that begins `stray:` is placed in a kind that `KINDS` does not
    /// name, as a role's mistake would place it.
    fn place(key: &String) -> (&'static str, String) {
        if key.starts_with("stray:") {
            return ("stray", key.clone());
        }
        ("pod", key.clone())
    }

    fn encode(&self) -> Vec<u8> {
        self.encode_to_vec()
    }

    fn decode(_kind: &str, _key: &str, value: &[u8]) -> Result<Pod, BoxError> {
        Ok(<Pod as Message>::decode(value)?)
    }
}

/// The state that the tests' decisions read: each pod by its id, with the
/// number of the commit that last wrote it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct State {
    pub(crate) pods: OrdMap<String, (u64, Pod)>,
}

/// A change the tests store.
pub(crate) enum Change {
    /// A pod with this spec, refused if a pod has its id.
    Add(String, Vec<u8>),
    /// Removes a pod, refused if none has the id.
    Remove(String),
    /// Holds the thread while it decides, until the test lets go, as a sync
    /// that takes long holds it. It writes nothing.
    Hold(mpsc::Receiver<()>),
}

/// The name and migrations that a test store opens under.
pub(crate) trait Schema: 'static {
    const NAME: &'static str = "test";
    const MIGRATIONS: &'static [Migration];
}

/// The tests' records, under the schema `S`.
pub(crate) struct Test<S>(PhantomData<S>);

impl<S: Schema> Records for Test<S> {
    const NAME: &'static str = S::NAME;
    const MIGRATIONS: &'static [Migration] = S::MIGRATIONS;
    type Record = Pod;
    type State = State;
    type Change = Change;
    type Stored = ();
    type Refusal = &'static str;

    fn decide(state: &State, change: Change) -> Result<((), Vec<Write<Pod>>), &'static str> {
        match change {
            Change::Add(id, spec) => {
                if state.pods.contains_key(&id) {
                    return Err("a pod has that id");
                }
                Ok(((), vec![Write::Put(Pod { id, spec })]))
            }
            Change::Remove(id) => {
                if !state.pods.contains_key(&id) {
                    return Err("no pod has that id");
                }
                Ok(((), vec![Write::Remove(id)]))
            }
            Change::Hold(held) => {
                let _ = held.recv();
                Ok(((), Vec::new()))
            }
        }
    }

    fn apply(state: &mut State, write: &Write<Pod>, commit: u64) {
        match write {
            Write::Put(pod) => {
                state.pods.insert(pod.id.clone(), (commit, pod.clone()));
            }
            Write::Remove(id) => {
                state.pods.remove(id);
            }
        }
    }
}

/// The schema of most tests: one migration, with no function.
pub(crate) struct Pods;

impl Schema for Pods {
    const MIGRATIONS: &'static [Migration] = &[Migration::new("20261213120000_pods", [1; 32])];
}

/// Opens a database on the test's threads.
pub(crate) async fn open<S: Schema>(
    threads: &TestThreads,
    settings: Settings,
) -> Result<(Database<Test<S>>, Opened), OpenError> {
    Database::<Test<S>>::open(threads, "test-db", settings).await
}

/// A snapshot's pods, each with the commit that last wrote it, and the
/// snapshot's commit.
pub(crate) fn pods(snapshot: &Snapshot<State>) -> String {
    let pods: Vec<_> = snapshot
        .state()
        .pods
        .iter()
        .map(|(id, (commit, _))| format!("{id}@{commit}"))
        .collect();
    format!("commit {}: [{}]", snapshot.commit(), pods.join(", "))
}

/// The names in a directory, each with its mode, in order.
pub(crate) fn listing(directory: &Path) -> Result<String, Box<dyn Error>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let mode = entry.metadata()?.permissions().mode();
        entries.push((entry.file_name(), mode & 0o7777));
    }
    entries.sort();
    let mut listed = String::new();
    for (name, mode) in entries {
        writeln!(listed, "{} {mode:04o}", name.to_string_lossy())?;
    }
    Ok(listed)
}
