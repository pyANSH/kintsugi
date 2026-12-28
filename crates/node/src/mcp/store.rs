//! Where the jobs of Claude Code are: in a folder of this machine, or in a running cluster.
use crate::client::Client;
use crate::cluster::{self, Home};
use crate::local::{self, random, Closer, Local};
use crate::Result;
use kintsugi_core::engine::{Command, Epoch, Millis, Query, QueryReply, Reply, Run, RunId, RunStatus, WorkerId};
use std::path::{Path, PathBuf};

/// Runs of the cluster to look through for open jobs, newest first.
const LISTED: u32 = 2000;

/// What the options of a command say about it. Every process of a session has to find the same store.
#[derive(Clone, Debug)]
pub enum Place {
    Folder(PathBuf),
    Cluster(Home),
}

impl Place {
    /// `data` is the more specific of the two: `KIN_HOME` may name a cluster for everything else.
    pub fn new(data: Option<PathBuf>, home: Option<&Home>) -> std::io::Result<Place> {
        Ok(match (data, home) {
            (None, Some(home)) => Place::Cluster(Home(std::path::absolute(&home.0)?)),
            (data, _) => Place::Folder(std::path::absolute(data.unwrap_or_else(local::default_dir))?),
        })
    }

    /// For what is not in the store: long results, and which session has which job.
    pub fn files(&self) -> PathBuf {
        match self {
            Place::Folder(dir) => dir.clone(),
            Place::Cluster(home) => home.0.join("jobs"),
        }
    }

    /// The same place as options of `kin`.
    pub fn options(&self) -> Result<[String; 2]> {
        let (option, path) = match self {
            Place::Folder(dir) => ("--data", dir),
            Place::Cluster(home) => ("--home", &home.0),
        };
        Ok([option.to_owned(), path.to_str().ok_or("the path of the store is not UTF-8")?.to_owned()])
    }

    /// What a person types to answer a job that waits. The place is always named: a cluster and a folder on the same
    /// machine have runs of the same numbers.
    pub fn signal_command(&self, run: RunId, signal: &str) -> String {
        format!("kin signal {} {run} {signal} yes", self.in_a_shell())
    }

    /// The same place as options in a command line.
    pub fn in_a_shell(&self) -> String {
        let (option, path) = match self {
            Place::Folder(dir) => ("--data", dir),
            Place::Cluster(home) => ("--home", &home.0),
        };
        format!("{option} {}", quoted(path))
    }
}

/// For a shell.
pub fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// One user of the store.
pub struct Store {
    pub place: Place,
    via: Via,
}

enum Via {
    Local(Local),
    Cluster(Box<Client>),
}

impl Store {
    pub fn open(place: Place) -> Result<Store> {
        let via = match &place {
            Place::Folder(dir) => Via::Local(Local::new(dir)?),
            Place::Cluster(home) => {
                Via::Cluster(Box::new(Client::new(&home.load()?, &cluster::token(&home.token())?)))
            }
        };
        Ok(Store { place, via })
    }

    /// Takes effect once, however often it has to be sent.
    pub async fn apply(&mut self, cmd: Command) -> Result<Reply> {
        Ok(match &mut self.via {
            Via::Local(local) => local.apply(cmd).await?,
            Via::Cluster(client) => client.call(cmd).await?,
        })
    }

    pub async fn run(&mut self, id: RunId) -> Result<Option<Run>> {
        self.one(Query::Run(id)).await
    }

    pub async fn run_by_key(&mut self, key: &str) -> Result<Option<Run>> {
        self.one(Query::RunByKey(key.to_owned())).await
    }

    async fn one(&mut self, query: Query) -> Result<Option<Run>> {
        let reply = match &mut self.via {
            Via::Local(local) => local.query(query).await?,
            Via::Cluster(client) => client.query(&query).await?,
        };
        match reply {
            QueryReply::Run(run) => Ok(run.map(|run| *run)),
            other => Err(format!("unexpected answer {other:?}").into()),
        }
    }

    /// Newest first.
    pub async fn open_runs(&mut self) -> Result<Vec<Run>> {
        match &mut self.via {
            Via::Local(local) => Ok(local.open_runs().await?),
            Via::Cluster(client) => {
                let mut runs = client.runs(LISTED).await?;
                runs.retain(|run| run.ended_at.is_none());
                Ok(runs)
            }
        }
    }

    /// Takes the lease of this very run, from its present holder if there is one, and returns the run under its
    /// new epoch. `None` if it is not to be had: closed, waiting, unknown, or no longer at `epoch`, if given.
    pub async fn claim(&mut self, id: RunId, epoch: Option<Epoch>, lease_ms: Millis) -> Result<Option<Run>> {
        self.claim_as(random()?, id, epoch, lease_ms).await
    }

    /// The same, with this name for the lease if nobody holds it now. Each lease needs a name of its own.
    pub async fn claim_as(
        &mut self,
        name: WorkerId,
        id: RunId,
        epoch: Option<Epoch>,
        lease_ms: Millis,
    ) -> Result<Option<Run>> {
        loop {
            let worker = match self.run(id).await?.map(|run| run.status) {
                Some(RunStatus::Leased { worker, .. }) => worker, // to the engine, the holder has restarted
                Some(RunStatus::Ready) => name,
                _ => return Ok(None),
            };
            let reply = self.apply(Command::Claim { run: id, worker, epoch, lease_ms }).await?;
            let run = self.run(id).await?;
            match reply {
                Reply::Assigned(Some(a)) if run.as_ref().is_some_and(|run| run.epoch == a.epoch) => return Ok(run),
                // Somebody else was quicker. Without an epoch, take it from them.
                Reply::Assigned(_) | Reply::Fenced { .. } if epoch.is_none() => {}
                _ => return Ok(None),
            }
        }
    }

    pub fn files(&self) -> PathBuf {
        self.place.files()
    }

    /// For a store in a folder, which one process serves to all.
    pub fn closer(&self) -> Option<Closer> {
        match &self.via {
            Via::Local(local) => Some(local.closer()),
            Via::Cluster(_) => None,
        }
    }

    #[cfg(test)]
    pub fn local(&mut self) -> &mut Local {
        match &mut self.via {
            Via::Local(local) => local,
            Via::Cluster(_) => panic!("not a local store"),
        }
    }
}

/// For tests and tools that know the folder.
impl TryFrom<&Path> for Store {
    type Error = crate::Error;

    fn try_from(dir: &Path) -> Result<Store> {
        Store::open(Place::new(Some(dir.to_owned()), None)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_claim_gets_the_run_it_names_and_leaves_the_others_alone() {
        let dir = std::env::temp_dir().join(format!("kin-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut one, mut two) = (Store::try_from(&*dir).unwrap(), Store::try_from(&*dir).unwrap());
        for key in ["a", "b", "c", "d"] {
            let submit =
                Command::Submit { key: key.into(), agent: "a".into(), input: String::new(), token_budget: 1 };
            one.apply(submit).await.unwrap();
        }
        let epoch = |run: Option<Run>| run.map(|r| r.epoch);
        assert_eq!(epoch(one.claim(3, Some(0), 60_000).await.unwrap()), Some(1));
        assert_eq!(epoch(two.claim(3, None, 60_000).await.unwrap()), Some(2), "from its holder");
        assert_eq!(epoch(one.claim(3, Some(1), 60_000).await.unwrap()), None, "not from somebody it does not know");
        assert_eq!(epoch(one.claim(9, None, 60_000).await.unwrap()), None);
        for run in one.open_runs().await.unwrap() {
            assert_eq!(matches!(run.status, RunStatus::Leased { .. }), run.id == 3, "{run:?}");
            assert_eq!(run.epoch, if run.id == 3 { 2 } else { 0 });
        }

        assert_eq!(epoch(one.claim(1, None, 1).await.unwrap()), Some(1));
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(two.run(1).await.unwrap().unwrap().status, RunStatus::Ready, "its lease ran out");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_command_for_an_approval_names_the_place_and_survives_a_shell() {
        let folder = Place::new(Some("/it's here".into()), Some(&Home("/c".into()))).unwrap();
        assert_eq!(folder.signal_command(3, "approve:5"), r"kin signal --data '/it'\''s here' 3 approve:5 yes");
        let cluster = Place::new(None, Some(&Home("/c".into()))).unwrap();
        assert_eq!(cluster.signal_command(3, "approve:5"), "kin signal --home '/c' 3 approve:5 yes");
        // Even the default is named. Without a name `kin signal` cannot know which run 3 is meant.
        let default = Place::new(None, None).unwrap().signal_command(3, "approve:5");
        assert!(default.contains(" --data '/"), "{default}");
    }
}
