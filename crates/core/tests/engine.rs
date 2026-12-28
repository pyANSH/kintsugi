//! The engine's promises: first one test per promise, then a random walk that checks all of them after
//! every command, and last the proof that each deliberately broken engine is caught.
use kintsugi_core::engine::*;
use kintsugi_core::mutants::Mutants;
use kintsugi_core::rng::Rng;
use std::collections::{BTreeMap, BTreeSet};

const LEASE: Millis = 1_000;

/// An engine with a clock and one-shot clients, so a test reads as a list of commands.
struct Lab {
    engine: Engine,
    now: Millis,
    client: ClientId,
}

impl Lab {
    fn new(mutants: Mutants) -> Lab {
        Lab { engine: Engine::with_mutants(mutants), now: 0, client: 1_000 }
    }

    /// Every command comes from a client of its own, so dedup stays out of the way.
    fn cmd(&mut self, cmd: Command) -> Reply {
        self.client += 1;
        self.send(self.client, 1, cmd)
    }

    fn send(&mut self, client: ClientId, seq: u64, cmd: Command) -> Reply {
        self.engine.apply(&Envelope { client, seq, now: self.now, cmd })
    }

    fn tick(&mut self, ms: Millis) {
        self.now += ms;
        self.engine.apply(&Envelope { client: 0, seq: 0, now: self.now, cmd: Command::Tick });
    }

    fn submit(&mut self, key: &str, token_budget: u64) -> RunId {
        self.submit_for("a", key, token_budget)
    }

    fn submit_for(&mut self, agent: &str, key: &str, token_budget: u64) -> RunId {
        match self.cmd(Command::Submit {
            key: key.into(),
            agent: agent.into(),
            input: "i".into(),
            token_budget,
        }) {
            Reply::Submitted { run, .. } => run,
            other => panic!("{other:?}"),
        }
    }

    fn poll(&mut self, worker: WorkerId) -> Option<Assignment> {
        self.poll_for(worker, &[])
    }

    fn poll_for(&mut self, worker: WorkerId, agents: &[&str]) -> Option<Assignment> {
        match self.cmd(Command::Poll { worker, agents: names(agents), lease_ms: LEASE }) {
            Reply::Assigned(a) => a.map(|a| *a),
            other => panic!("{other:?}"),
        }
    }

    /// The epoch under which the worker gets the run, or the refusal.
    fn claim(&mut self, run: RunId, worker: WorkerId, epoch: Option<Epoch>) -> Result<Epoch, Reply> {
        match self.cmd(Command::Claim { run, worker, epoch, lease_ms: LEASE }) {
            Reply::Assigned(Some(a)) => {
                assert_eq!((a.run, a.lease_until), (run, self.now + LEASE));
                Ok(a.epoch)
            }
            refusal => Err(refusal),
        }
    }

    /// The run and epoch worker 1 gets.
    fn lease(&mut self) -> (RunId, Epoch) {
        let a = self.poll(1).expect("a ready run");
        (a.run, a.epoch)
    }

    fn begin(&mut self, (run, epoch): (RunId, Epoch), seq: u32, name: &str, kind: StepKind) -> Reply {
        self.cmd(Command::StepBegin { run, epoch, seq, name: name.into(), kind, input: "x".into() })
    }

    fn end(&mut self, (run, epoch): (RunId, Epoch), seq: u32, result: Result<&str, &str>) -> Reply {
        let result = text(result);
        self.cmd(Command::StepEnd { run, epoch, seq, result, tokens: 10, retry_ms: None })
    }

    fn fail(&mut self, (run, epoch): (RunId, Epoch), seq: u32, retry_ms: Millis) -> Reply {
        let result = Err("no".into());
        self.cmd(Command::StepEnd { run, epoch, seq, result, tokens: 10, retry_ms: Some(retry_ms) })
    }

    fn resolve(
        &mut self,
        (run, epoch): (RunId, Epoch),
        seq: u32,
        happened: Option<Result<&str, &str>>,
    ) -> Reply {
        self.cmd(Command::StepResolve { run, epoch, seq, happened: happened.map(text) })
    }

    fn await_signal(
        &mut self,
        (run, epoch): (RunId, Epoch),
        seq: u32,
        name: &str,
        timeout_ms: Option<Millis>,
    ) -> Reply {
        self.cmd(Command::AwaitSignal { run, epoch, seq, name: name.into(), timeout_ms })
    }

    fn signal(&mut self, run: RunId, name: &str, payload: &str) -> Reply {
        self.cmd(Command::Signal { run, name: name.into(), payload: payload.into() })
    }

    fn spawn(&mut self, (run, epoch): (RunId, Epoch), seq: u32, n: usize) -> Reply {
        let children = (0..n).map(|i| ("child".into(), format!("q{i}"), 100)).collect();
        self.cmd(Command::SpawnAll { run, epoch, seq, children })
    }

    fn finish(&mut self, (run, epoch): (RunId, Epoch), result: Result<&str, &str>) -> Reply {
        self.cmd(Command::Finish { run, epoch, result: text(result) })
    }

    fn cancel(&mut self, run: RunId) -> Reply {
        self.cmd(Command::Cancel { run, reason: "stop".into() })
    }

    fn run(&self, id: RunId) -> &Run {
        self.engine.run(id).expect("run exists")
    }

    fn step(&self, id: RunId, seq: usize) -> &StepRecord {
        &self.run(id).journal[seq]
    }

    fn stats(&self) -> Stats {
        match self.engine.query(&Query::Stats) {
            QueryReply::Stats(s) => s,
            other => panic!("{other:?}"),
        }
    }
}

fn names(agents: &[&str]) -> Vec<String> {
    agents.iter().map(|&a| a.to_owned()).collect()
}

fn text(r: Result<&str, &str>) -> Result<String, String> {
    r.map(str::to_owned).map_err(str::to_owned)
}

fn recorded(r: Result<&str, &str>) -> Reply {
    Reply::Recorded(text(r))
}

fn proceed(attempt: u32, key: &str) -> Reply {
    Reply::Proceed { attempt, key: key.into() }
}

fn lab() -> Lab {
    Lab::new(Mutants::NONE)
}

use StepKind::{AtMostOnce, Idempotent, Keyed};

// ---- runs, leases, epochs ----

#[test]
fn a_run_from_submit_to_finish() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let w = l.lease();
    assert_eq!(w, (id, 1));
    assert_eq!(l.begin(w, 0, "model:plan", Idempotent), proceed(1, "r1/s0"));
    assert_eq!(l.end(w, 0, Ok("plan")), Reply::Ok);
    assert_eq!(l.begin(w, 0, "model:plan", Idempotent), recorded(Ok("plan")));
    assert_eq!(l.begin(w, 1, "pay", Keyed), proceed(1, "r1/s1"));
    assert_eq!(l.end(w, 1, Err("broke")), Reply::Ok);
    assert_eq!(l.finish(w, Ok("bye")), Reply::Ok);
    assert_eq!(l.run(id).status, RunStatus::Done(Ok("bye".into())));
    assert_eq!(l.run(id).tokens_used, 20);
    assert_eq!((l.stats().done, l.stats().tokens_used), (1, 20));
    assert!(l.poll(1).is_none());
}

#[test]
fn a_key_names_one_run_for_every_client() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let again =
        Command::Submit { key: "k".into(), agent: "other".into(), input: "other".into(), token_budget: 9 };
    assert_eq!(l.cmd(again), Reply::Submitted { run: id, existing: true });
    assert_eq!(l.engine.runs().count(), 1);
    assert_eq!(
        l.engine.query(&Query::RunByKey("k".into())),
        QueryReply::Run(Some(Box::new(l.run(id).clone())))
    );
    assert_eq!(l.engine.query(&Query::RunByKey("z".into())), QueryReply::Run(None));
}

#[test]
fn polls_hand_out_the_oldest_ready_run_and_queries_list_the_newest() {
    let mut l = lab();
    let ids: Vec<_> = ["a", "b", "c"].iter().map(|k| l.submit(k, 1)).collect();
    assert_eq!((1..=3).map(|w| l.poll(w).unwrap().run).collect::<Vec<_>>(), ids);
    let list = |limit, before| {
        let QueryReply::Runs(runs) = l.engine.query(&Query::Runs { limit, before }) else { panic!() };
        runs.iter().map(|r| r.id).collect::<Vec<_>>()
    };
    assert_eq!(list(2, None), [ids[2], ids[1]]);
    assert_eq!(list(2, Some(ids[1])), [ids[0]]);
    assert_eq!(list(2, Some(ids[0])), []);
}

/// A host turns it into an answer on another thread, while the engine goes on.
#[test]
fn what_was_found_shares_the_runs_and_stays_as_it_was() {
    let mut l = lab();
    let id = l.submit("a", 1);
    let queries = [Query::Run(id), Query::RunByKey("a".into()), Query::Runs { limit: 9, before: None }, Query::Stats];
    let found = queries.each_ref().map(|q| l.engine.look_up(q));
    // `Found` is written like the reply, whatever the format.
    let answers = |l: &Lab| queries.each_ref().map(|q| postcard::to_allocvec(&l.engine.query(q)).unwrap());
    let then = answers(&l);
    let Found::Run(Some(run)) = &found[0] else { panic!() };
    assert!(std::ptr::eq(&**run, l.engine.run(id).unwrap()), "it is a copy");
    l.poll(1).unwrap();
    assert_eq!(found.each_ref().map(|f| postcard::to_allocvec(f).unwrap()), then);
    assert_ne!(answers(&l), then);
}

#[test]
fn runs_that_keep_crashing_their_workers_do_not_starve_the_others() {
    let mut l = lab();
    let poison = [l.submit("p1", 1), l.submit("p2", 1)];
    let good = l.submit("good", 1);
    l.tick(1);
    // Each poll takes back what that worker was running when it crashed.
    assert_eq!([1, 2].map(|w| l.poll(w).unwrap().run), poison);
    l.tick(1);
    assert_eq!(l.poll(1).unwrap().run, good);
    assert_eq!(l.poll(2).unwrap().run, poison[0], "back in the queue ahead of the one just lost");
}

#[test]
fn a_run_that_naps_all_the_time_does_not_starve_the_others() {
    let mut l = lab();
    let ids = [l.submit("a", 1), l.submit("b", 1), l.submit("c", 1)];
    let mut turns = Vec::new();
    for turn in 0..9 {
        let (run, epoch) = l.lease();
        turns.push(run);
        let nap = Command::Sleep { run, epoch, seq: turn / 3, ms: 5 };
        assert_eq!(l.cmd(nap), Reply::Parked);
        l.tick(5);
    }
    assert_eq!(turns, ids.repeat(3));
}

#[test]
fn a_lease_ends_at_its_deadline_and_heartbeats_move_it() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let w = l.lease();
    l.tick(LEASE - 1);
    assert_eq!(l.cmd(Command::Heartbeat { run: id, epoch: 1, lease_ms: LEASE }), Reply::Ok);
    assert_eq!(l.engine.next_deadline(), Some(2 * LEASE - 1));
    // A shorter request never shortens the lease.
    assert_eq!(l.cmd(Command::Heartbeat { run: id, epoch: 1, lease_ms: 0 }), Reply::Ok);
    assert_eq!(l.engine.next_deadline(), Some(2 * LEASE - 1));
    l.tick(LEASE);
    assert_eq!(l.run(id).status, RunStatus::Ready);
    assert_eq!(l.engine.next_deadline(), None);
    // The worker is late, even though nobody else has the run yet.
    assert_eq!(l.end(w, 0, Ok("late")), Reply::Fenced { current: 1 });
    assert_eq!(l.stats().takeovers, 0);
    assert_eq!(l.poll(2).unwrap().epoch, 2);
    assert_eq!((l.stats().takeovers, l.stats().fenced), (1, 1));
}

#[test]
fn a_worker_that_polls_again_has_forgotten_its_run() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let old = l.lease();
    assert_eq!(l.begin(old, 0, "mail", AtMostOnce), proceed(1, "r1/s0"));
    let new = l.lease();
    assert_eq!(new, (id, 2));
    assert_eq!(l.step(id, 0).state, StepState::InDoubt { epoch: 1 });
    assert_eq!(l.end(old, 0, Ok("sent")), Reply::Fenced { current: 2 });
    assert_eq!(l.stats().leased, 1);
}

#[test]
fn a_worker_gets_only_what_it_can_run() {
    let mut l = lab();
    let [a, b, c] = ["a", "b", "c"].map(|agent| l.submit_for(agent, agent, 1));
    let b2 = l.submit_for("b", "b2", 1);
    assert_eq!(l.poll_for(1, &["x", ""]), None);
    assert_eq!(l.poll_for(1, &["c", "b"]).unwrap().run, b, "the oldest of those it names");
    assert_eq!(l.poll_for(2, &["b", "b"]).unwrap().run, b2);
    assert_eq!(l.poll_for(3, &["b"]), None);
    assert!(l.engine.ready().eq([("a", 1), ("c", 1)]));

    // What it had goes back into the queue, also when it cannot run that any more.
    l.tick(1);
    assert_eq!(l.poll_for(1, &["c"]).unwrap().run, c);
    assert_eq!(l.run(b).status, RunStatus::Ready);
    assert_eq!([4, 5].map(|w| l.poll(w).unwrap().run), [a, b], "no list means any");
    assert_eq!(l.engine.ready().count(), 0);
}

// ---- claims ----

#[test]
fn a_claim_gets_the_run_it_names_and_leaves_the_others_alone() {
    let mut l = lab();
    let [first, id, last] = ["a", "b", "c"].map(|k| l.submit(k, 1));
    assert_eq!(l.claim(id, 1, None), Ok(1));
    assert_eq!(l.engine.leased_by(1), Some(id));
    for other in [first, last] {
        assert_eq!((l.run(other).epoch, &l.run(other).status), (0, &RunStatus::Ready));
    }
    assert_eq!(l.stats().takeovers, 0);
    assert_eq!([2, 3].map(|w| l.poll(w).unwrap().run), [first, last]);
}

#[test]
fn a_worker_that_claims_its_own_run_has_forgotten_it() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let old = (id, l.claim(id, 1, None).unwrap());
    assert_eq!(l.begin(old, 0, "mail", AtMostOnce), proceed(1, "r1/s0"));
    // It restarted, or somebody who knows that it is gone speaks in its name.
    let new = (id, l.claim(id, 1, Some(1)).unwrap());
    assert_eq!((new, l.stats().takeovers), ((id, 2), 1));
    assert_eq!(l.step(id, 0).state, StepState::InDoubt { epoch: 1 });

    // Nothing the old epoch says counts any more.
    let fenced = Reply::Fenced { current: 2 };
    let before = l.run(id).clone();
    assert_eq!(l.cmd(Command::Heartbeat { run: id, epoch: 1, lease_ms: 9 * LEASE }), fenced);
    assert_eq!(l.begin(old, 0, "mail", AtMostOnce), fenced);
    assert_eq!(l.end(old, 0, Ok("sent")), fenced);
    assert_eq!(l.resolve(old, 0, None), fenced);
    assert_eq!(l.finish(old, Ok("done")), fenced);
    assert_eq!(l.claim(id, 1, Some(1)), Err(fenced));
    assert_eq!(l.run(id), &before);
    assert_eq!(l.resolve(new, 0, Some(Ok("sent"))), Reply::Ok);
    assert_eq!(l.finish(new, Ok("done")), Reply::Ok);
}

#[test]
fn a_claim_respects_the_lease_of_another_worker() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let holder = l.lease();
    let before = l.engine.clone();
    for epoch in [None, Some(1), Some(0)] {
        assert_eq!(l.claim(id, 2, epoch), Err(Reply::Fenced { current: 1 }));
    }
    assert!(l.engine.runs().eq(before.runs()));
    assert_eq!(l.end(holder, 0, Ok("")), Reply::NotFound, "still the holder");
    l.now = LEASE;
    assert_eq!(l.claim(id, 2, Some(1)), Ok(2), "the lease is over");
    assert_eq!(l.stats().takeovers, 1);
    assert_eq!(l.finish(holder, Ok("")), Reply::Fenced { current: 2 });
}

#[test]
fn a_claim_does_not_wake_a_run_that_waits() {
    let mut l = lab();
    let id = l.submit("k", 0);
    type Wait = fn(&mut Lab, (RunId, Epoch)) -> Reply;
    let waits: [Wait; 5] = [
        |l, w| l.cmd(Command::Sleep { run: w.0, epoch: w.1, seq: 0, ms: 1 }),
        |l, w| l.await_signal(w, 1, "approve", Some(1)),
        |l, w| {
            l.begin(w, 2, "lookup", Idempotent);
            l.fail(w, 2, 1)
        },
        |l, w| {
            l.begin(w, 2, "lookup", Idempotent);
            l.end(w, 2, Ok(""));
            l.spawn(w, 3, 1)
        },
        |l, w| l.begin(w, 4, "model:x", Idempotent),
    ];
    for wait in waits {
        let epoch = l.claim(id, 1, None).unwrap();
        assert_eq!(wait(&mut l, (id, epoch)), Reply::Parked);
        let before = l.run(id).clone();
        assert_eq!(l.claim(id, 1, None), Err(Reply::Parked));
        assert_eq!(l.claim(id, 1, Some(epoch)), Err(Reply::Parked));
        assert_eq!(l.claim(id, 1, Some(epoch + 1)), Err(Reply::Fenced { current: epoch }));
        assert_eq!(l.run(id), &before);
        if let Some(child) = l.poll_for(2, &["child"]) {
            l.finish((child.run, child.epoch), Ok(""));
        }
        l.tick(1);
    }
    assert_eq!(l.run(id).status, RunStatus::Paused);
}

#[test]
fn a_claim_on_a_run_that_is_over_or_unknown_is_refused() {
    let mut l = lab();
    let [done, cancelled] = ["a", "b"].map(|k| l.submit(k, 1));
    let w = l.lease();
    l.finish(w, Ok("done"));
    l.cancel(cancelled);
    assert_eq!(l.claim(done, 1, None), Err(Reply::Fenced { current: 1 }));
    assert_eq!(l.claim(cancelled, 1, Some(0)), Err(Reply::Fenced { current: 0 }));
    for id in [0, 3, u64::MAX] {
        assert_eq!(l.claim(id, 1, None), Err(Reply::NotFound));
    }
}

#[test]
fn a_worker_holds_one_run_and_loses_it_only_to_a_claim_that_is_granted() {
    let mut l = lab();
    let [mine, free, taken] = ["a", "b", "c"].map(|k| l.submit(k, 1));
    assert_eq!((l.claim(mine, 1, None), l.claim(taken, 2, None)), (Ok(1), Ok(1)));
    assert_eq!(l.claim(taken, 1, None), Err(Reply::Fenced { current: 1 }));
    assert_eq!(l.claim(99, 1, None), Err(Reply::NotFound));
    assert_eq!(l.engine.leased_by(1), Some(mine));
    assert_eq!(l.claim(free, 1, None), Ok(1));
    assert_eq!(l.engine.leased_by(1), Some(free));
    assert_eq!(l.run(mine).status, RunStatus::Ready);
}

#[test]
fn a_repeated_claim_gets_its_first_answer_while_the_lease_stands() {
    let mut l = lab();
    let run = l.submit("k", 1);
    let claim = Command::Claim { run, worker: 1, epoch: Some(0), lease_ms: LEASE };
    let first = l.send(7, 1, claim.clone());
    assert!(matches!(first, Reply::Assigned(Some(_))));
    assert_eq!(l.send(7, 1, claim.clone()), first);
    assert_eq!(l.claim(run, 1, None), Ok(2));
    assert_eq!(l.send(7, 1, claim), Reply::Fenced { current: 2 });
}

// ---- zombies and doubt ----

#[test]
fn a_zombie_is_refused_before_and_after_the_new_worker_begins_the_step() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let zombie = l.lease();
    l.begin(zombie, 0, "model:x", Idempotent);
    l.tick(LEASE);
    let a = l.poll(2).unwrap();
    let new = (a.run, a.epoch);

    assert_eq!(l.end(zombie, 0, Ok("old")), Reply::Fenced { current: 2 });
    // The new worker did not begin this attempt, so it has nothing to end either.
    assert_eq!(l.end(new, 0, Ok("guess")), Reply::NotFound);
    assert_eq!(l.step(id, 0).state, StepState::Started { epoch: 1 });

    assert_eq!(l.begin(new, 0, "model:x", Idempotent), proceed(2, "r1/s0"));
    assert_eq!(l.end(zombie, 0, Ok("old")), Reply::Fenced { current: 2 });
    assert_eq!(l.finish(zombie, Ok("old")), Reply::Fenced { current: 2 });
    assert_eq!(l.end(new, 0, Ok("new")), Reply::Ok);
    assert_eq!(l.end(zombie, 0, Ok("old")), Reply::Fenced { current: 2 });
    assert_eq!(l.end(new, 0, Ok("newer")), recorded(Ok("new")));
    assert_eq!(l.step(id, 0).state, StepState::Done(Ok("new".into())));
}

#[test]
fn an_at_most_once_step_is_settled_before_it_runs_again() {
    for happened in [Some(Ok("sent")), None] {
        let mut l = lab();
        let id = l.submit("k", 100);
        let w = l.lease();
        l.begin(w, 0, "mail", AtMostOnce);
        // The attempt may still be under way, and a fence only stops older epochs.
        assert_eq!(l.resolve(w, 0, happened), Reply::NotFound);
        l.tick(LEASE);
        let w = l.lease();
        let doubt = Reply::InDoubt { key: "r1/s0".into() };
        assert_eq!(l.begin(w, 0, "mail", AtMostOnce), doubt);
        assert_eq!(l.end(w, 0, Ok("sent?")), doubt);
        assert_eq!(l.resolve(w, 0, happened), Reply::Ok);
        let next = l.begin(w, 0, "mail", AtMostOnce);
        if happened.is_some() {
            assert_eq!(next, recorded(Ok("sent")));
            assert_eq!(l.resolve(w, 0, None), recorded(Ok("sent")));
        } else {
            assert_eq!(next, proceed(2, "r1/s0"));
            assert_eq!(l.step(id, 0).state, StepState::Started { epoch: 2 });
        }
    }
}

#[test]
fn beginning_twice_under_one_lease() {
    // Safe kinds go ahead with the same key.
    for kind in [Idempotent, Keyed] {
        let mut l = lab();
        l.submit("k", 100);
        let w = l.lease();
        assert_eq!(l.begin(w, 0, "s", kind), proceed(1, "r1/s0"));
        assert_eq!(l.begin(w, 0, "s", kind), proceed(2, "r1/s0"));
    }
    // An at-most-once step may be under way, and a fence only stops older epochs: settle it under the next.
    let mut l = lab();
    let id = l.submit("k", 100);
    let w = l.lease();
    assert_eq!(l.begin(w, 0, "mail", AtMostOnce), proceed(1, "r1/s0"));
    assert_eq!(l.begin(w, 0, "mail", AtMostOnce), Reply::Parked);
    assert_eq!(l.run(id).status, RunStatus::Ready);
    let next = l.lease();
    assert_eq!(next.1, 2);
    assert_eq!(l.begin(next, 0, "mail", AtMostOnce), Reply::InDoubt { key: "r1/s0".into() });
    assert_eq!(l.stats().takeovers, 0, "it was handed back, not taken");
}

#[test]
fn a_retried_begin_gets_its_first_answer() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let w = l.lease();
    let begin = Command::StepBegin {
        run: id,
        epoch: w.1,
        seq: 0,
        name: "m".into(),
        kind: AtMostOnce,
        input: "".into(),
    };
    assert_eq!(l.send(7, 1, begin.clone()), proceed(1, "r1/s0"));
    assert_eq!(l.send(7, 1, begin), proceed(1, "r1/s0"));
    assert_eq!(l.step(id, 0).attempts, 1);
}

#[test]
fn a_repeated_begin_is_not_let_go_after_a_cancel() {
    for kind in [Idempotent, Keyed, AtMostOnce] {
        let mut l = lab();
        let id = l.submit("k", 100);
        let (run, epoch) = l.lease();
        let begin = Command::StepBegin { run, epoch, seq: 0, name: "s".into(), kind, input: "x".into() };
        // The reply is lost, and the cancel comes before the repeat.
        assert_eq!(l.send(7, 1, begin.clone()), proceed(1, "r1/s0"));
        assert_eq!(l.engine.session_reply(7, 1), Some(&proceed(1, "r1/s0")));
        assert_eq!(l.cancel(id), Reply::Ok);
        assert_eq!(l.engine.session_reply(7, 1), None);
        let before = l.run(id).clone();
        assert_eq!(l.send(7, 1, begin), Reply::Fenced { current: 1 });
        assert_eq!(*l.run(id), before);
        assert_eq!((l.stats().fenced, l.stats().deduped), (1, 0));
    }
}

#[test]
fn a_repeated_permission_ends_with_its_lease() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let poll = Command::Poll { worker: 1, agents: vec![], lease_ms: LEASE };
    let Reply::Assigned(Some(a)) = l.send(6, 1, poll.clone()) else { panic!() };
    assert_eq!(l.send(6, 1, poll.clone()), Reply::Assigned(Some(a)), "still good");
    let begin = |epoch| Command::StepBegin {
        run: id,
        epoch,
        seq: 0,
        name: "fax".into(),
        kind: AtMostOnce,
        input: "x".into(),
    };
    assert_eq!(l.send(7, 1, begin(1)), proceed(1, "r1/s0"));
    let beat = Command::Heartbeat { run: id, epoch: 1, lease_ms: 0 };
    assert_eq!(l.send(9, 1, beat.clone()), Reply::Ok);
    // Late by the clock alone; nobody has taken over.
    l.now = LEASE;
    assert_eq!(l.send(7, 1, begin(1)), Reply::Fenced { current: 1 });

    let w = l.lease();
    assert_eq!(l.send(8, 1, begin(2)), Reply::InDoubt { key: "r1/s0".into() });
    l.await_signal(w, 0, "resolve:0", None);
    l.signal(id, "resolve:0", "no");
    let w = l.lease();
    l.resolve(w, 0, None);
    assert_eq!(l.begin(w, 0, "fax", AtMostOnce), proceed(2, "r1/s0"));
    assert_eq!(l.end(w, 0, Ok("sent")), Reply::Ok);
    // Every lost permission is repeated after the step is done.
    assert_eq!(l.send(6, 1, poll), Reply::Fenced { current: 3 });
    assert_eq!(l.send(7, 1, begin(1)), Reply::Fenced { current: 3 });
    assert_eq!(l.send(8, 1, begin(2)), Reply::Fenced { current: 3 });
    assert_eq!(l.send(9, 1, beat), Reply::Fenced { current: 3 });
}

#[test]
fn a_repeated_report_keeps_its_answer_after_the_lease() {
    let mut l = lab();
    l.submit("k", 100);
    let w = l.lease();
    l.begin(w, 0, "pay", Keyed);
    let end =
        Command::StepEnd { run: w.0, epoch: w.1, seq: 0, result: text(Ok("")), tokens: 1, retry_ms: None };
    assert_eq!(l.send(7, 1, end.clone()), Reply::Ok);
    l.tick(LEASE);
    // It says what happened, not what may be done.
    assert_eq!(l.send(7, 1, end), Reply::Ok);
}

#[test]
fn a_person_settles_what_no_service_can() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let w = l.lease();
    assert_eq!(l.signal(id, "resolve:0", "early"), Reply::NotFound, "nothing to settle yet");
    l.begin(w, 0, "fax", AtMostOnce);
    l.tick(LEASE);
    let w = l.lease();
    assert_eq!(l.await_signal(w, 0, "resolve:0", None), Reply::Parked);
    assert_eq!(l.engine.next_deadline(), None);
    l.signal(id, "other", "");
    assert_eq!(l.run(id).status, RunStatus::Waiting);
    l.signal(id, "resolve:0", "it arrived");
    // The worker that learns the answer dies; the next one can still ask.
    for _ in 0..2 {
        let w = l.lease();
        assert_eq!(l.begin(w, 0, "fax", AtMostOnce), Reply::InDoubt { key: "r1/s0".into() });
        assert_eq!(l.await_signal(w, 0, "resolve:0", None), recorded(Ok("it arrived")));
    }
    let w = l.lease();
    assert_eq!(l.resolve(w, 0, Some(Ok("arrived"))), Reply::Ok);
    assert_eq!(l.step(id, 0).state, StepState::Done(Ok("arrived".into())));
    assert_eq!(l.run(id).mailbox.keys().collect::<Vec<_>>(), ["other"]);
}

#[test]
fn an_answer_settles_only_the_attempt_it_is_about() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let w = l.lease();
    l.begin(w, 0, "fax", AtMostOnce);
    let w = l.lease();
    assert_eq!(resolve_signal(l.step(id, 0)), "resolve:0:1");
    l.await_signal(w, 0, "resolve:0", None);
    // Two people say the same. The second answer is slow.
    assert_eq!(l.signal(id, "resolve:0", "no"), Reply::Ok);
    let w = l.lease();
    l.resolve(w, 0, None);
    assert_eq!(l.signal(id, "resolve:0", "no"), Reply::NotFound, "settled already");
    assert_eq!(l.begin(w, 0, "fax", AtMostOnce), proceed(2, "r1/s0"));
    // This time the fax went out before the worker died.
    let w = l.lease();
    assert_eq!(l.await_signal(w, 0, "resolve:0", None), Reply::Parked);
    for late in ["resolve:0", "resolve:0:1", "resolve:0:3", "resolve:1:2"] {
        assert_eq!(l.signal(id, late, "no"), Reply::NotFound, "{late}");
    }
    assert_eq!((l.run(id).status.clone(), l.run(id).mailbox.len()), (RunStatus::Waiting, 0));

    let about = resolve_signal(l.step(id, 0));
    assert_eq!(about, "resolve:0:2");
    assert_eq!(l.signal(id, &about, "it arrived"), Reply::Ok);
    let w = l.lease();
    for name in ["resolve:0", "resolve:0:2"] {
        assert_eq!(l.await_signal(w, 0, name, None), recorded(Ok("it arrived")));
    }
    assert_eq!(l.resolve(w, 0, Some(Ok("arrived"))), Reply::Ok);
    assert!(l.run(id).mailbox.is_empty());
}

/// Such a worker follows another history than the journal.
#[test]
fn a_worker_waits_only_for_answers_about_the_attempt_in_doubt() {
    for name in ["resolve:0:1", "resolve:0:3", "resolve:1"] {
        let mut l = lab();
        l.submit("k", 100);
        let w = l.lease();
        l.begin(w, 0, "fax", AtMostOnce);
        let w = l.lease();
        l.resolve(w, 0, None);
        assert_eq!(l.begin(w, 0, "fax", AtMostOnce), proceed(2, "r1/s0"));
        let w = l.lease();
        let reply = l.await_signal(w, 0, name, None);
        assert!(matches!(reply, Reply::Diverged(_)), "{name}: {reply:?}");
    }
}

#[test]
fn an_answer_that_was_accepted_is_not_lost() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let w = l.lease();
    l.begin(w, 0, "fax", AtMostOnce);
    // The worker is dead, but its lease is not, so "no" could still become untrue. Not accepted.
    l.tick(LEASE / 2);
    assert_eq!(l.signal(id, "resolve:0", "it arrived"), Reply::NotFound);
    l.tick(LEASE);
    // In doubt, and nobody has asked yet.
    assert_eq!(l.signal(id, "resolve:0", "it arrived"), Reply::Ok);
    let w = l.lease();
    assert_eq!(l.await_signal(w, 0, "resolve:0", None), recorded(Ok("it arrived")));
}

// ---- determinism of agents ----

#[test]
fn an_agent_that_contradicts_its_journal_fails() {
    type Offence = fn(&mut Lab, (RunId, Epoch)) -> Reply;
    let offences: [(&str, Offence); 8] = [
        ("other name", |l, w| l.begin(w, 0, "b", Keyed)),
        ("other kind", |l, w| l.begin(w, 0, "a", Idempotent)),
        ("a wait instead", |l, w| l.cmd(Command::Sleep { run: w.0, epoch: w.1, seq: 0, ms: 1 })),
        ("gap", |l, w| l.begin(w, 2, "c", Keyed)),
        ("huge gap", |l, w| l.begin(w, u32::MAX, "c", Keyed)),
        ("next step while one is open", |l, w| {
            l.begin(w, 1, "b", Keyed);
            l.begin(w, 2, "c", Keyed)
        }),
        ("finish while a step is open", |l, w| {
            l.begin(w, 1, "b", Keyed);
            l.finish(w, Ok(""))
        }),
        ("other input", |l, w| {
            let input = "y".into();
            l.cmd(Command::StepBegin { run: w.0, epoch: w.1, seq: 0, name: "a".into(), kind: Keyed, input })
        }),
    ];
    for (what, offence) in offences {
        let mut l = lab();
        let id = l.submit("k", 1);
        let w = l.lease();
        l.begin(w, 0, "a", Keyed);
        l.end(w, 0, Ok(""));
        let Reply::Diverged(why) = offence(&mut l, w) else { panic!("{what} was accepted") };
        assert_eq!(l.run(id).status, RunStatus::Done(Err(why)), "{what}");
        assert_eq!(l.stats().failed, 1);
    }
}

#[test]
fn finished_waits_replay_like_any_step() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let w = l.lease();
    assert_eq!(l.cmd(Command::Sleep { run: id, epoch: w.1, seq: 0, ms: 50 }), Reply::Parked);
    assert_eq!(l.engine.next_deadline(), Some(50));
    l.tick(49);
    assert!(l.poll(1).is_none());
    l.tick(1);
    let w = l.lease();
    assert_eq!(l.cmd(Command::Sleep { run: id, epoch: w.1, seq: 0, ms: 50 }), recorded(Ok("")));
    assert_eq!(l.stats().takeovers, 0, "waiting is not dying");
}

// ---- retries ----

#[test]
fn a_failed_attempt_backs_off_and_runs_again_with_the_same_key() {
    let mut l = lab();
    let id = l.submit("k", 100);
    let w = l.lease();
    l.begin(w, 0, "pay", Keyed);
    assert_eq!(l.fail(w, 0, 30), Reply::Parked);
    assert_eq!(l.step(id, 0).state, StepState::Backoff { until: 30, error: "no".into() });
    assert_eq!(l.begin(w, 0, "pay", Keyed), Reply::Fenced { current: 1 });
    l.tick(30);
    let w = l.lease();
    assert_eq!(l.end(w, 0, Ok("")), Reply::NotFound, "not begun yet");
    assert_eq!(l.begin(w, 0, "pay", Keyed), proceed(2, "r1/s0"));
    assert_eq!(l.end(w, 0, Ok("paid")), Reply::Ok);
    assert_eq!((l.step(id, 0).tokens, l.run(id).tokens_used), (20, 20));
}

// ---- signals ----

#[test]
fn signals_early_twice_and_too_late() {
    let mut l = lab();
    let id = l.submit("k", 1);
    // Early and twice: both are kept, in order.
    l.signal(id, "approve", "one");
    l.signal(id, "approve", "two");
    let w = l.lease();
    assert_eq!(l.await_signal(w, 0, "approve", None), recorded(Ok("one")));
    assert_eq!(l.await_signal(w, 1, "approve", None), recorded(Ok("two")));
    assert!(l.run(id).mailbox.is_empty());
    assert_eq!(l.await_signal(w, 2, "approve", None), Reply::Parked);
    l.signal(id, "approve", "three");
    let w = l.lease();
    // Replaying the journal does not consume anything.
    l.signal(id, "approve", "four");
    assert_eq!(l.await_signal(w, 2, "approve", None), recorded(Ok("three")));
    assert_eq!(l.run(id).mailbox["approve"], ["four"]);

    l.finish(w, Ok(""));
    let closed = l.run(id).clone();
    assert_eq!(l.signal(id, "approve", "late"), Reply::Fenced { current: 2 });
    assert_eq!(l.signal(id, "budget", "5"), Reply::Fenced { current: 2 });
    assert_eq!(l.signal(99, "approve", ""), Reply::NotFound);
    assert_eq!(*l.run(id), closed);
}

#[test]
fn a_signal_of_another_name_is_no_approval() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let early = ["note", "approve ", "Approve", "", "signal:approve"];
    early.iter().for_each(|name| assert_eq!(l.signal(id, name, "yes"), Reply::Ok));
    let w = l.lease();
    assert_eq!(l.await_signal(w, 0, "approve", None), Reply::Parked);
    // While it waits, too. Each is kept under its own name.
    for name in ["note", "budget", "signal:approve"] {
        assert_eq!(l.signal(id, name, "yes"), Reply::Ok);
        assert_eq!(l.run(id).status, RunStatus::Waiting, "{name}");
        assert!(matches!(l.step(id, 0).state, StepState::AwaitingSignal { .. }), "{name}");
    }
    assert_eq!(l.run(id).mailbox["note"], ["yes", "yes"]);
    assert_eq!(l.signal(id, "approve", "no"), Reply::Ok);
    assert_eq!(l.step(id, 0).state, StepState::Done(Ok("no".into())));
    let kept = ["", "Approve", "approve ", "budget", "note", "signal:approve"];
    assert_eq!(l.run(id).mailbox.keys().collect::<Vec<_>>(), kept);
}

#[test]
fn a_signal_races_a_timeout() {
    for (at, want) in [(99, Ok("yes")), (100, Err("timeout"))] {
        let mut l = lab();
        let id = l.submit("k", 1);
        let w = l.lease();
        assert_eq!(l.await_signal(w, 0, "approve", Some(100)), Reply::Parked);
        l.now = at;
        assert_eq!(l.signal(id, "approve", "yes"), Reply::Ok);
        assert_eq!(l.step(id, 0).state, StepState::Done(text(want)));
        assert_eq!(l.run(id).mailbox.contains_key("approve"), want.is_err(), "the loser is kept");
        l.tick(200);
        assert_eq!(l.step(id, 0).state, StepState::Done(text(want)));
    }
}

// ---- budget ----

#[test]
fn a_run_out_of_tokens_pauses_until_it_gets_more() {
    let mut l = lab();
    let id = l.submit("k", 10);
    let w = l.lease();
    l.begin(w, 0, "model:a", Idempotent);
    l.end(w, 0, Ok(""));
    assert_eq!(l.begin(w, 1, "lookup", Idempotent), proceed(1, "r1/s1"), "only model steps cost tokens");
    l.end(w, 1, Ok(""));
    assert_eq!(l.begin(w, 2, "model:b", Idempotent), Reply::Parked);
    assert_eq!((l.run(id).status.clone(), l.run(id).journal.len()), (RunStatus::Paused, 2));
    assert_eq!(l.engine.next_deadline(), None);
    // Used 20 of 10. Not a number, not enough, enough.
    l.signal(id, "budget", "lots");
    l.signal(id, "budget", "10");
    assert_eq!(l.run(id).status, RunStatus::Paused);
    l.signal(id, "budget", " 5 ");
    assert_eq!(l.run(id).status, RunStatus::Ready);
    let a = l.poll(1).unwrap();
    assert_eq!(a.tokens_left, 5);
    assert_eq!(l.begin((id, a.epoch), 2, "model:b", Idempotent), proceed(1, "r1/s2"));
    assert_eq!(l.begin((id, a.epoch), 1, "lookup", Idempotent), recorded(Ok("")));
}

#[test]
fn an_awaited_budget_signal_is_delivered() {
    for payload in ["500", "plenty"] {
        let mut l = lab();
        let id = l.submit("k", 100);
        let w = l.lease();
        assert_eq!(l.await_signal(w, 0, "budget", None), Reply::Parked);
        assert_eq!(l.signal(id, "budget", payload), Reply::Ok);
        assert_eq!(l.run(id).status, RunStatus::Ready);
        assert_eq!(l.step(id, 0).state, StepState::Done(Ok(payload.into())));
        assert_eq!(l.run(id).token_budget, if payload == "500" { 600 } else { 100 });
        assert!(l.run(id).mailbox.is_empty());
    }
}

#[test]
fn a_budget_signal_that_comes_before_the_await_is_kept() {
    let mut l = lab();
    let id = l.submit("k", 10);
    let w = l.lease();
    assert_eq!(l.signal(id, "budget", "500"), Reply::Ok);
    assert_eq!(l.run(id).token_budget, 510);
    assert_eq!(l.await_signal(w, 0, "budget", None), recorded(Ok("500")));
    assert_eq!(l.run(id).token_budget, 510, "delivery adds nothing");

    // Neither is it lost on a run that it wakes from its pause.
    l.cmd(Command::StepBegin {
        run: id,
        epoch: 1,
        seq: 1,
        name: "model:a".into(),
        kind: Idempotent,
        input: "".into(),
    });
    l.cmd(Command::StepEnd { run: id, epoch: 1, seq: 1, result: Ok("".into()), tokens: 510, retry_ms: None });
    assert_eq!(l.begin(w, 2, "model:b", Idempotent), Reply::Parked);
    assert_eq!(l.signal(id, "budget", "7"), Reply::Ok);
    let w = l.lease();
    assert_eq!(l.await_signal(w, 2, "budget", None), recorded(Ok("7")));
}

// ---- trees ----

#[test]
fn a_parent_wakes_when_its_last_child_closes() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let w = l.lease();
    assert_eq!(l.spawn(w, 0, 3), Reply::Parked);
    let kids: Vec<_> = (1..=3).map(|w| l.poll(w).unwrap()).map(|a| (a.run, a.epoch)).collect();
    assert_eq!(l.run(kids[0].0).parent, Some(id));
    // Out of order, one of each ending.
    l.finish(kids[2], Err("li\nne"));
    l.cancel(kids[1].0);
    assert_eq!(l.run(id).status, RunStatus::Waiting);
    l.finish(kids[0], Ok("say \"hi\" \\ é"));
    assert_eq!(l.run(id).status, RunStatus::Ready);
    let json = r#"[{"ok":"say \"hi\" \\ é"},{"err":"cancelled: stop"},{"err":"li\u000ane"}]"#;
    let w = l.lease();
    assert_eq!(l.spawn(w, 0, 3), recorded(Ok(json)));
    assert_eq!(l.engine.runs().count(), 4, "replaying does not spawn again");
}

#[test]
fn a_child_that_ends_at_once_still_finds_its_parent_waiting() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let parent = l.lease();
    let spawn =
        Command::SpawnAll { run: id, epoch: parent.1, seq: 0, children: vec![("c".into(), "".into(), 0)] };
    assert_eq!(l.send(7, 1, spawn.clone()), Reply::Parked);
    let child = l.poll(2).unwrap();
    l.finish((child.run, child.epoch), Ok("fast"));
    // The parent's worker never saw the reply and asks again, after the child is long done.
    assert_eq!(l.send(7, 1, spawn), Reply::Parked);
    let w = l.lease();
    assert_eq!(l.spawn(w, 1, 0), Reply::Parked, "waiting for nobody");
    let w = l.lease();
    assert_eq!(l.spawn(w, 1, 0), recorded(Ok("[]")));
    assert_eq!(l.step(id, 0).state, StepState::Done(Ok(r#"[{"ok":"fast"}]"#.into())));
}

#[test]
fn cancel_takes_the_whole_tree_and_nothing_else() {
    let mut l = lab();
    let root = l.submit("root", 1);
    let w = l.lease();
    l.spawn(w, 0, 2);
    let mid = l.lease();
    l.spawn(mid, 0, 2);
    let done = l.lease();
    l.finish(done, Ok("ok"));
    let leaf = l.lease();
    l.begin(leaf, 0, "mail", AtMostOnce);
    let other = l.submit("other", 1);

    assert_eq!(l.cancel(root), Reply::Ok);
    let open: Vec<_> = l.engine.runs().filter(|r| r.ended_at.is_none()).map(|r| r.id).collect();
    assert_eq!(open, [other]);
    assert_eq!(l.run(done.0).status, RunStatus::Done(Ok("ok".into())));
    assert_eq!(l.end(leaf, 0, Ok("sent")), Reply::Fenced { current: 1 });
    assert_eq!(l.cancel(root), Reply::Fenced { current: 1 });
    assert_eq!(l.cancel(99), Reply::NotFound);
    assert_eq!((l.stats().cancelled, l.stats().done), (4, 1));
    assert_eq!(l.engine.next_deadline(), None);
}

#[test]
fn a_very_deep_tree_can_be_cancelled() {
    let mut l = lab();
    let root = l.submit("root", 1);
    for _ in 0..20_000 {
        let w = l.lease();
        l.spawn(w, 0, 1);
    }
    assert_eq!(l.cancel(root), Reply::Ok);
    assert_eq!(l.stats().cancelled, 20_001);
    assert_eq!(l.engine.runs().count(), RETAINED_RUNS + 1);
    assert!(l.engine.run(root).is_some(), "the root outlives its tree");
}

// ---- sessions ----

#[test]
fn a_session_answers_repeats_and_refuses_older_requests() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let yes = Command::Signal { run: id, name: "s".into(), payload: "yes".into() };
    assert_eq!(l.send(7, 1, yes.clone()), Reply::Ok);
    assert_eq!(l.send(7, 1, yes.clone()), Reply::Ok);
    assert_eq!(l.run(id).mailbox["s"].len(), 1);
    assert_eq!(l.stats().deduped, 1);
    assert_eq!(l.send(7, 2, Command::Cancel { run: 99, reason: "".into() }), Reply::NotFound);
    assert_eq!(l.send(7, 1, yes.clone()), Reply::StaleSeq);
    assert_eq!(l.engine.session_reply(7, 2), Some(&Reply::NotFound));
    assert_eq!(l.engine.session_reply(7, 1), None);
    // The leader itself has no session.
    l.send(0, 1, yes.clone());
    l.send(0, 1, yes);
    assert_eq!(l.run(id).mailbox["s"].len(), 3);
}

/// A leader with a wrong clock, or a machine that slept, may add hours between a request and its repetition.
#[test]
fn a_jump_in_time_does_not_apply_a_request_twice() {
    let mut l = lab();
    let id = l.submit("k", 1);
    let signal = Command::Signal { run: id, name: "approve".into(), payload: "yes".into() };
    assert_eq!(l.send(7, 1, signal.clone()), Reply::Ok);
    l.tick(9 * SESSION_IDLE_MS);
    assert_eq!(l.send(7, 1, signal), Reply::Ok);
    assert_eq!(l.run(id).mailbox["approve"], ["yes"]);
}

#[test]
fn idle_sessions_go_at_the_same_log_entry_everywhere() {
    let mut l = lab();
    let idle = Command::Cancel { run: 99, reason: "".into() };
    for client in 7..10 + RETAINED_SESSIONS as u64 {
        l.send(client, 1, idle.clone());
    }
    l.tick(SESSION_IDLE_MS);
    assert!(l.engine.session_reply(7, 1).is_some(), "an hour is not over an hour");
    l.send(8, 1, idle.clone()); // A repeat keeps the session alive.
    l.send(9, 2, idle); // And so does a new request.
    let mut restored: Engine =
        postcard::from_bytes(&postcard::to_allocvec(&l.engine.for_snapshot()).unwrap()).unwrap();
    l.tick(1);
    assert_eq!([7, 10, 11, 12].map(|client| l.engine.session_reply(client, 1).is_some()), [false, false, false, true]);
    assert!(l.engine.session_reply(8, 1).is_some());
    assert!(l.engine.session_reply(9, 2).is_some());
    restored.apply(&Envelope { client: 0, seq: 0, now: l.now, cmd: Command::Tick });
    assert_eq!(restored.digest(), l.engine.digest());
    // A clock that jumps back changes nothing.
    restored.apply(&Envelope { client: 0, seq: 0, now: 3, cmd: Command::Tick });
    assert_eq!(restored.clock(), l.now);
    assert_eq!(restored, l.engine);
}

// ---- hostile numbers, memory ----

#[test]
fn extreme_numbers_saturate() {
    const MAX: u64 = u64::MAX;
    let mut l = lab();
    let id = l.submit("k", MAX);
    l.signal(id, "budget", &MAX.to_string());
    assert_eq!(l.run(id).token_budget, MAX);
    l.now = 5;
    let poll = Command::Poll { worker: MAX, agents: vec![], lease_ms: MAX };
    assert!(matches!(l.cmd(poll), Reply::Assigned(Some(_))));
    assert_eq!(l.engine.next_deadline(), Some(MAX));
    for seq in 0..2 {
        assert_eq!(l.begin((id, 1), seq, "lookup", Idempotent), proceed(1, &format!("r1/s{seq}")));
        let result = Ok("".into());
        l.cmd(Command::StepEnd { run: id, epoch: 1, seq, result, tokens: MAX, retry_ms: Some(MAX) });
    }
    assert_eq!((l.run(id).tokens_used, l.stats().tokens_used), (MAX, MAX));
    // Nothing is left of MAX, so the run pauses. And at the end of time every wait is over at once.
    assert_eq!(l.begin((id, 1), 2, "model:x", Idempotent), Reply::Parked);
    let other = l.submit("other", 1);
    l.now = MAX;
    let w = l.lease();
    assert_eq!(w.0, other);
    assert_eq!(l.cmd(Command::Sleep { run: other, epoch: 1, seq: 0, ms: MAX }), Reply::Fenced { current: 1 });
    assert_eq!(l.cmd(Command::Heartbeat { run: MAX, epoch: MAX, lease_ms: MAX }), Reply::NotFound);
}

#[test]
fn old_closed_runs_are_dropped_but_never_under_an_open_parent() {
    let mut l = lab();
    let parent = l.submit("parent", 1);
    let w = l.lease();
    l.spawn(w, 0, 2);
    let first = l.lease();
    l.finish(first, Ok("kept"));
    let second = l.poll(99).unwrap();
    let keep_alive = Command::Heartbeat { run: second.run, epoch: second.epoch, lease_ms: Millis::MAX };
    l.cmd(keep_alive);

    for i in 0..RETAINED_RUNS + 5 {
        l.submit(&format!("k{i}"), 1);
        l.now += 1;
        let w = l.lease();
        l.finish(w, Ok(""));
    }
    assert_eq!(l.engine.runs().count(), RETAINED_RUNS + 3);
    assert_eq!(l.run(first.0).status, RunStatus::Done(Ok("kept".into())));
    assert_eq!(l.engine.query(&Query::RunByKey("k4".into())), QueryReply::Run(None));
    assert_eq!(l.stats().done, RETAINED_RUNS as u64 + 6, "the count outlives the runs");

    // Once the parent is over its children are ordinary closed runs, and `first` is the oldest of all.
    l.cancel(parent);
    assert!(l.engine.run(first.0).is_some());
    l.submit("wide", 1);
    let w = l.lease();
    l.spawn(w, 0, RETAINED_RUNS - 1);
    l.cancel(w.0);
    assert!(l.engine.run(first.0).is_none());
    assert!(l.engine.run(second.run).is_some());
    assert_eq!(l.finish(first, Ok("")), Reply::NotFound);
}

#[test]
fn a_wide_tree_pushes_out_neither_its_root_nor_other_submissions() {
    let mut l = lab();
    let order = l.submit("order", 1);
    let w = l.lease();
    l.finish(w, Ok("paid"));
    let wide = l.submit("wide", 1);
    let w = l.lease();
    l.spawn(w, 0, 2 * RETAINED_RUNS);
    l.cancel(wide);
    assert_eq!(l.run(order).status, RunStatus::Done(Ok("paid".into())));
    assert_eq!(l.run(wide).status, RunStatus::Cancelled("stop".into()));
    assert_eq!(l.engine.runs().count(), RETAINED_RUNS + 2);
}

#[test]
fn a_parent_gets_the_results_of_more_children_than_are_kept() {
    let mut l = lab();
    let parent = l.submit("wide", 1);
    let w = l.lease();
    l.spawn(w, 0, RETAINED_RUNS + 2);
    for _ in 0..RETAINED_RUNS + 2 {
        let child = l.lease();
        l.finish(child, Ok("paid"));
    }
    let StepState::Done(Ok(results)) = &l.step(parent, 0).state else { panic!("the parent still waits") };
    assert_eq!(results.matches(r#"{"ok":"paid"}"#).count(), RETAINED_RUNS + 2);
}

#[test]
fn the_key_of_a_child_is_free_for_clients() {
    let mut l = lab();
    l.submit("k", 1);
    let w = l.lease();
    l.spawn(w, 0, 1);
    let child = l.engine.runs().last().unwrap().clone();
    assert_eq!(l.engine.query(&Query::RunByKey(child.key.clone())), QueryReply::Run(None));
    assert_ne!(l.submit(&child.key, 1), child.id);
}

#[test]
fn a_key_names_its_run_long_after_the_run_was_dropped() {
    let mut l = lab();
    let order = l.submit("order", 1);
    let w = l.lease();
    l.finish(w, Ok("paid"));
    for i in 0..RETAINED_RUNS + RETAINED_KEYS {
        l.submit(&format!("k{i}"), 1);
        l.now += 1;
        let w = l.lease();
        l.finish(w, Ok(""));
    }
    assert!(l.engine.run(order).is_none());
    assert_eq!(l.engine.query(&Query::RunByKey("order".into())), QueryReply::Run(None));
    assert_eq!(l.submit("order", 1), order);

    // The memory is part of the state, and ends at the same log entry everywhere.
    l.tick(KEY_MEMORY_MS - l.now);
    l.engine = postcard::from_bytes(&postcard::to_allocvec(&l.engine.for_snapshot()).unwrap()).unwrap();
    assert_eq!(l.submit("order", 1), order);
    l.tick(1);
    assert_ne!(l.submit("order", 1), order);
    // It was one too many. This one is as old.
    assert_eq!(l.submit("k0", 1), order + 1);
}

/// The clock of a leader is eight days ahead for a moment.
#[test]
fn a_jump_in_time_does_not_free_a_key() {
    let mut l = lab();
    let order = l.submit("order", 1);
    for i in 0..RETAINED_RUNS {
        l.submit(&format!("k{i}"), 1);
    }
    for _ in 0..=RETAINED_RUNS {
        let w = l.lease();
        l.finish(w, Ok("paid"));
    }
    assert!(l.engine.run(order).is_none());
    l.tick(8 * 24 * 60 * 60 * 1000);
    assert_eq!(l.submit("order", 1), order);
}

// ---- random walk ----

const NAMES: [&str; 4] = ["model:a", "pay", "mail", "resolve:1"];
const KINDS: [StepKind; 3] = [Idempotent, Keyed, AtMostOnce];
const SIGNALS: [&str; 6] = ["approve", "budget", "resolve:0", "resolve:1", "resolve:0:1", "resolve:0:2"];

fn pick<T: Clone>(rng: &mut Rng, from: &[T]) -> T {
    from[rng.range(0, from.len() as u64) as usize].clone()
}

/// Mostly small, sometimes the edge of the type.
fn number(rng: &mut Rng, usual: u64) -> u64 {
    match rng.range(0, 40) {
        0 => 0,
        1 => u64::MAX,
        2 => rng.next_u64(),
        _ => rng.range(1, usual + 1),
    }
}

fn outcome(rng: &mut Rng) -> Result<String, String> {
    let text = format!("v{}", rng.range(0, 1000));
    if rng.chance(700_000) {
        Ok(text)
    } else {
        Err(text)
    }
}

/// Half of the time what a sensible worker would do next with this run, otherwise anything at all.
fn random_command(rng: &mut Rng, engine: &Engine, workers: u64) -> Command {
    let runs: Vec<&Run> = engine.runs().collect();
    let leased: Vec<&Run> =
        runs.iter().copied().filter(|r| matches!(r.status, RunStatus::Leased { .. })).collect();
    let target = if !leased.is_empty() && rng.chance(800_000) {
        Some(pick(rng, &leased))
    } else if runs.is_empty() {
        None
    } else {
        Some(pick(rng, &runs))
    };
    let run = target.map_or(rng.range(0, 3), |r| r.id);
    let last = target.and_then(|r| r.journal.last());
    let epoch = match (target, rng.range(0, 10)) {
        (Some(r), 0) => r.epoch.wrapping_sub(1),
        (Some(r), 1) => r.epoch.wrapping_add(1),
        (Some(r), _) => r.epoch,
        (None, _) => rng.next_u64(),
    };

    if rng.chance(500_000) {
        // Carry the journal on.
        match last {
            Some(s) if matches!(s.state, StepState::Started { .. }) && rng.chance(850_000) => {
                let retry_ms = rng.chance(500_000).then(|| number(rng, 30));
                return Command::StepEnd {
                    run,
                    epoch,
                    seq: s.seq,
                    result: outcome(rng),
                    tokens: number(rng, 9),
                    retry_ms,
                };
            }
            Some(StepRecord { seq, state: StepState::InDoubt { .. }, .. }) if rng.chance(600_000) => {
                if rng.chance(300_000) {
                    return Command::AwaitSignal {
                        run,
                        epoch,
                        seq: *seq,
                        name: format!("resolve:{seq}"),
                        timeout_ms: None,
                    };
                }
                let happened = rng.chance(500_000).then(|| outcome(rng));
                return Command::StepResolve { run, epoch, seq: *seq, happened };
            }
            Some(StepRecord { seq, name, kind: Some(kind), input, .. }) if rng.chance(500_000) => {
                return Command::StepBegin {
                    run,
                    epoch,
                    seq: *seq,
                    name: name.clone(),
                    kind: *kind,
                    input: input.clone(),
                };
            }
            _ => {}
        }
    }

    let len = target.map_or(0, |r| r.journal.len()) as u32;
    let seq = match rng.range(0, 60) {
        0 => rng.next_u64() as u32,
        1 => len + 1,
        2..=4 => len.saturating_sub(1),
        _ => len,
    };
    let ms = number(rng, 40);
    match rng.range(0, 26) {
        0..=2 => Command::Submit {
            key: format!("k{}", rng.range(0, 12)),
            agent: pick(rng, &["a", "b"]).into(),
            input: String::new(),
            token_budget: number(rng, 60),
        },
        3..=8 => {
            let agents = names(pick(rng, &[&[][..], &["a", "b", "c"], &["c", "a"], &["b", "b"], &["nobody"]]));
            Command::Poll { worker: rng.range(1, workers + 1), agents, lease_ms: number(rng, 60) }
        }
        9 => {
            let epoch = rng.chance(500_000).then_some(epoch);
            Command::Claim { run, worker: rng.range(1, workers + 1), epoch, lease_ms: number(rng, 60) }
        }
        10 => Command::Heartbeat { run, epoch, lease_ms: ms },
        11..=15 => {
            let i = rng.range(0, 3) as usize;
            Command::StepBegin {
                run,
                epoch,
                seq,
                name: NAMES[i].into(),
                kind: KINDS[i],
                input: String::new(),
            }
        }
        16 => Command::StepEnd { run, epoch, seq, result: outcome(rng), tokens: ms, retry_ms: None },
        17 => Command::StepResolve { run, epoch, seq, happened: None },
        18 => Command::Sleep { run, epoch, seq, ms },
        19 => {
            let timeout_ms = rng.chance(500_000).then_some(ms);
            Command::AwaitSignal { run, epoch, seq, name: pick(rng, &SIGNALS).into(), timeout_ms }
        }
        20 => {
            let n = rng.range(0, 4);
            Command::SpawnAll {
                run,
                epoch,
                seq,
                children: (0..n).map(|i| ("c".into(), i.to_string(), 20)).collect(),
            }
        }
        21 => Command::Finish { run, epoch, result: outcome(rng) },
        22..=23 => Command::Signal { run, name: pick(rng, &SIGNALS).into(), payload: ms.to_string() },
        24 if rng.chance(300_000) => Command::Cancel { run, reason: "why".into() },
        _ => Command::Tick,
    }
}

macro_rules! ensure {
    ($cond:expr, $($why:tt)*) => {
        if !$cond {
            return Err(format!($($why)*));
        }
    };
}

fn closed(run: &Run) -> bool {
    matches!(run.status, RunStatus::Done(_) | RunStatus::Cancelled(_))
}

/// Does the run hold a person's answer about the very attempt that is in doubt, and no other?
fn answered(run: &Run) -> bool {
    let answers: Vec<_> = run.mailbox.keys().filter(|name| name.starts_with("resolve:")).collect();
    let doubt = run.journal.last().filter(|s| matches!(s.state, StepState::InDoubt { .. }));
    doubt.is_some_and(|step| answers == [&resolve_signal(step)])
}

/// What must hold in every state the engine can be in.
fn check_state(engine: &Engine) -> Result<(), String> {
    let mut holders = BTreeSet::new();
    let mut deadlines = Vec::new();
    for run in engine.runs() {
        let id = run.id;
        ensure!(closed(run) == run.ended_at.is_some(), "run {id}: end time and status disagree");
        for (i, step) in run.journal.iter().enumerate() {
            let done = matches!(step.state, StepState::Done(_));
            ensure!(step.seq as usize == i, "run {id}: step {i} is numbered {}", step.seq);
            ensure!(done == step.ended_at.is_some(), "run {id}: step {i} end time and state disagree");
            ensure!(done || i + 1 == run.journal.len(), "run {id}: step {i} is open but not the last");
        }
        let open = run.journal.last().map(|s| &s.state).filter(|s| !matches!(s, StepState::Done(_)));
        match &run.status {
            RunStatus::Leased { worker, until } => {
                ensure!(holders.insert(*worker), "worker {worker} holds two runs");
                ensure!(engine.leased_by(*worker) == Some(id), "worker {worker} holds {id} and is not known to");
                deadlines.push(*until);
                match open {
                    None | Some(StepState::Backoff { .. }) => {}
                    Some(StepState::Started { epoch }) => {
                        ensure!(*epoch <= run.epoch, "run {id}: step from the future")
                    }
                    // Otherwise the fence would not stop the attempt in doubt.
                    Some(StepState::InDoubt { epoch }) => {
                        ensure!(*epoch < run.epoch, "run {id}: doubt about itself")
                    }
                    Some(wait) => return Err(format!("run {id}: leased during {wait:?}")),
                }
            }
            RunStatus::Waiting => match open {
                Some(StepState::Backoff { until, .. } | StepState::Sleeping { until }) => {
                    deadlines.push(*until)
                }
                Some(StepState::AwaitingSignal { name, until }) => {
                    ensure!(!run.mailbox.contains_key(name), "run {id}: waits for a signal it has");
                    deadlines.extend(until);
                }
                Some(StepState::AwaitingChildren { runs }) => {
                    let all_closed = runs.iter().all(|c| engine.run(*c).is_none_or(closed));
                    ensure!(!all_closed, "run {id}: sleeps though all its children are closed");
                    ensure!(runs.iter().all(|c| engine.run(*c).is_some()), "run {id}: lost a child");
                }
                Some(StepState::InDoubt { .. }) => {
                    ensure!(!answered(run), "run {id}: waits for an answer it has")
                }
                other => return Err(format!("run {id}: waits for {other:?}")),
            },
            RunStatus::Ready | RunStatus::Paused => ensure!(
                matches!(
                    open,
                    None | Some(
                        StepState::Started { .. } | StepState::InDoubt { .. } | StepState::Backoff { .. }
                    )
                ),
                "run {id}: {:?} during a wait",
                run.status
            ),
            RunStatus::Done(_) | RunStatus::Cancelled(_) => {}
        }
        ensure!(
            closed(run) || run.mailbox.keys().all(|name| !name.starts_with("resolve:")) || answered(run),
            "run {id}: keeps an answer to nothing: {:?}",
            run.mailbox
        );
        if let Some(parent) = run.parent.and_then(|p| engine.run(p)).filter(|_| !closed(run)) {
            let awaited = matches!(parent.journal.last().map(|s| &s.state),
                Some(StepState::AwaitingChildren { runs }) if runs.contains(&id));
            ensure!(awaited && !closed(parent), "run {id}: its parent went on without it");
        }
    }
    ensure!(engine.next_deadline() == deadlines.iter().min().copied(), "next_deadline is wrong");
    let mut ready: BTreeMap<&str, usize> = BTreeMap::new();
    for run in engine.runs().filter(|r| r.status == RunStatus::Ready) {
        *ready.entry(&run.agent).or_default() += 1;
    }
    ensure!(engine.ready().eq(ready), "the count of ready runs is wrong");
    Ok(())
}

fn refused(cmd: &Command, reply: &Reply) -> bool {
    matches!(
        (cmd, reply),
        (_, Reply::Fenced { .. } | Reply::NotFound) | (Command::Claim { .. }, Reply::Parked)
    )
}

/// Nobody is told to act without a lease, however old the request and however often it was repeated.
fn check_permission(after: &Engine, cmd: &Command, reply: &Reply) -> Result<(), String> {
    let (run, epoch) = match (cmd, reply) {
        (_, Reply::Assigned(Some(a))) => (a.run, a.epoch),
        (Command::StepBegin { run, epoch, .. }, Reply::Proceed { .. } | Reply::InDoubt { .. })
        | (Command::Heartbeat { run, epoch, .. }, Reply::Ok) => (*run, *epoch),
        _ => return Ok(()),
    };
    let holds =
        after.run(run).is_some_and(|r| r.epoch == epoch && matches!(r.status, RunStatus::Leased { .. }));
    ensure!(holds, "run {run}: epoch {epoch} is not the holder, yet was told {reply:?}");
    Ok(())
}

/// What one command may and may not do.
fn check_change(before: &Engine, after: &Engine, cmd: &Command, reply: &Reply) -> Result<(), String> {
    ensure!(!refused(cmd, reply) || before.runs().eq(after.runs()), "{reply:?}, yet something changed");
    for old in before.runs() {
        let id = old.id;
        let Some(new) = after.run(id) else {
            return Err(format!("run {id} vanished"));
        };
        ensure!(!closed(old) || new == old, "closed run {id} changed");
        for (a, b) in old.journal.iter().zip(&new.journal) {
            ensure!(
                !matches!(a.state, StepState::Done(_)) || a == b,
                "run {id}: finished step {} changed",
                a.seq
            );
        }
        ensure!(new.journal.len() >= old.journal.len(), "run {id}: the journal shrank");
        ensure!(new.tokens_used >= old.tokens_used, "run {id}: tokens came back");
        let granted = matches!(reply, Reply::Assigned(Some(a)) if a.run == id && a.epoch == new.epoch);
        ensure!(
            new.epoch == old.epoch + u64::from(granted),
            "run {id}: epoch {} -> {}",
            old.epoch,
            new.epoch
        );
    }
    let worker_epoch = match cmd {
        Command::Heartbeat { run, epoch, .. }
        | Command::StepBegin { run, epoch, .. }
        | Command::StepEnd { run, epoch, .. }
        | Command::StepResolve { run, epoch, .. }
        | Command::Sleep { run, epoch, .. }
        | Command::AwaitSignal { run, epoch, .. }
        | Command::SpawnAll { run, epoch, .. }
        | Command::Finish { run, epoch, .. } => Some((*run, *epoch)),
        _ => None,
    };
    if let Some((run, epoch)) = worker_epoch {
        let holds = before.run(run).is_some_and(|r| {
            r.epoch == epoch && matches!(r.status, RunStatus::Leased { until, .. } if until > after.clock())
        });
        ensure!(holds || refused(cmd, reply), "run {run}: epoch {epoch} is not the holder, yet got {reply:?}");
    }
    Ok(())
}

/// May this claim be granted?
fn is_free(before: &Engine, run: RunId, worker: WorkerId, epoch: Option<Epoch>) -> bool {
    before.run(run).is_some_and(|r| {
        let free = match r.status {
            RunStatus::Ready => true,
            RunStatus::Leased { worker: holder, .. } => holder == worker,
            _ => false,
        };
        free && epoch.is_none_or(|e| e == r.epoch)
    })
}

/// Since when each ready run has been so, as seen from outside.
#[derive(Default)]
struct Queue(BTreeMap<RunId, Millis>);

impl Queue {
    fn follow(&mut self, engine: &Engine) {
        let ready = engine.runs().filter(|r| r.status == RunStatus::Ready);
        self.0 = ready.map(|r| (r.id, self.since(r.id, engine))).collect();
    }

    /// A run not seen ready so far has become so just now.
    fn since(&self, id: RunId, engine: &Engine) -> Millis {
        self.0.get(&id).copied().unwrap_or(engine.clock())
    }

    /// Whoever has been ready longest is served first, among those the worker can run.
    fn check_turn(&self, after: &Engine, agents: &[String], got: Option<RunId>) -> Result<(), String> {
        let turn = |id| (self.since(id, after), id);
        let can_run = |r: &Run| agents.is_empty() || agents.contains(&r.agent);
        ensure!(got.is_none_or(|id| after.run(id).is_some_and(can_run)), "{got:?} is not for {agents:?}");
        let ready = after.runs().filter(|r| r.status == RunStatus::Ready && can_run(r));
        let left = ready.map(|r| turn(r.id)).min();
        match (got, left) {
            (Some(id), Some(left)) => ensure!(turn(id) < left, "run {} was ready before {id}", left.1),
            (None, Some((_, id))) => return Err(format!("run {id} is ready but was not handed out")),
            _ => {}
        }
        Ok(())
    }
}

/// One random history. `Err` says which promise broke.
fn walk(seed: u64, mutants: Mutants) -> Result<BTreeSet<&'static str>, String> {
    let mut rng = Rng::new(seed);
    let mut engine = Engine::with_mutants(mutants);
    let mut log: Vec<(Envelope, Reply)> = Vec::new();
    let mut seqs: BTreeMap<ClientId, u64> = BTreeMap::new();
    let mut now = 0;
    // At-most-once steps told to proceed, whose attempt nobody has accounted for.
    let mut under_way: BTreeSet<(RunId, u32)> = BTreeSet::new();
    let mut queue = Queue::default();
    let mut seen = BTreeSet::new();
    let steps = rng.range(20, 160);
    let snapshot_at = rng.range(0, steps);
    let mut restored = None;

    for i in 0..steps {
        if i == snapshot_at {
            let bytes = postcard::to_allocvec(&engine.for_snapshot()).map_err(|e| e.to_string())?;
            restored = Some(postcard::from_bytes::<Engine>(&bytes).map_err(|e| e.to_string())?);
        }
        now += rng.range(0, 12);
        if rng.chance(2_000) {
            now = now.saturating_add(number(&mut rng, 2 * SESSION_IDLE_MS)).min(u64::MAX - 10_000);
        }
        let skewed = if rng.chance(50_000) { now / 2 } else { now };
        let repeats = !log.is_empty() && rng.chance(100_000);
        let env = if repeats {
            // The network repeats something, recent or old.
            let back = rng.range(1, log.len().min(8) as u64 + 1) as usize;
            Envelope { now: skewed, ..log[log.len() - back].0.clone() }
        } else {
            let client = rng.range(0, 5);
            let seq = seqs.entry(client).or_insert(0);
            *seq += 1;
            Envelope { client, seq: *seq, now: skewed, cmd: random_command(&mut rng, &engine, 3) }
        };

        let known = engine.session_reply(env.client, env.seq).cloned().filter(|_| env.client != 0);
        // Time passes first; what is left is the work of the command itself.
        let mut before = engine.clone();
        before.apply(&Envelope { client: 0, seq: 0, now: env.now, cmd: Command::Tick });
        check_change(&engine, &before, &Command::Tick, &Reply::Ok)?;
        queue.follow(&before);

        let reply = engine.apply(&env);
        check_state(&engine).map_err(|e| format!("{e}, after {:?}", env.cmd))?;
        check_permission(&engine, &env.cmd, &reply)?;
        if known.is_some() || reply == Reply::StaleSeq {
            // Only a permission that ran out this very moment is answered differently.
            let lapsed = before.session_reply(env.client, env.seq).is_none() && refused(&env.cmd, &reply);
            ensure!(known.is_none_or(|k| k == reply) || lapsed, "a repeated request got another answer");
            ensure!(before.runs().eq(engine.runs()), "a repeated request was applied again");
        } else {
            check_change(&before, &engine, &env.cmd, &reply)?;
            if let (Command::Poll { agents, .. }, Reply::Assigned(got)) = (&env.cmd, &reply) {
                queue.check_turn(&engine, agents, got.as_ref().map(|a| a.run))?;
            }
            match (&env.cmd, &reply) {
                (Command::Claim { run, worker, epoch, .. }, _) if !repeats => {
                    let granted = matches!(&reply, Reply::Assigned(Some(a)) if a.run == *run);
                    let due = is_free(&before, *run, *worker, *epoch);
                    ensure!(granted == due, "{:?} was answered {reply:?}", env.cmd);
                }
                (Command::StepBegin { run, seq, kind: AtMostOnce, .. }, Reply::Proceed { .. }) => {
                    ensure!(under_way.insert((*run, *seq)), "run {run}: step {seq} was let go twice");
                }
                (Command::StepResolve { run, seq, .. }, Reply::Ok)
                | (Command::StepEnd { run, seq, .. }, Reply::Ok | Reply::Parked) => {
                    under_way.remove(&(*run, *seq));
                }
                _ => {}
            }
            seen.insert(label(&env.cmd, &reply));
        }
        queue.follow(&engine);
        log.push((env, reply));
    }

    let replay = |engine: &mut Engine, from: u64| -> Result<(), String> {
        for (i, (env, reply)) in log.iter().enumerate().skip(from as usize) {
            ensure!(engine.apply(env) == *reply, "entry {i} got another answer the second time");
        }
        Ok(())
    };
    let mut again = Engine::with_mutants(mutants);
    replay(&mut again, 0)?;
    ensure!(again == engine && again.digest() == engine.digest(), "replay differs");
    let mut restored = restored.ok_or("no snapshot was taken")?;
    replay(&mut restored, snapshot_at)?;
    ensure!(restored == engine && restored.digest() == engine.digest(), "snapshot plus suffix differs");
    Ok(seen)
}

/// Command and answer in two words, to prove that the walk gets around.
fn label(cmd: &Command, reply: &Reply) -> &'static str {
    match (cmd, reply) {
        (Command::Submit { .. }, Reply::Submitted { existing: true, .. }) => "key known",
        (Command::Poll { .. }, Reply::Assigned(Some(_))) => "assigned",
        (Command::Claim { .. }, Reply::Assigned(Some(_))) => "claimed",
        (Command::Claim { .. }, Reply::Parked) => "claimed too early",
        (Command::Claim { .. }, Reply::Fenced { .. }) => "claimed in vain",
        (Command::StepBegin { .. }, Reply::Proceed { attempt: 2.., .. }) => "begun again",
        (Command::StepBegin { .. }, Reply::Recorded(_)) => "replayed",
        (Command::StepBegin { name, .. }, Reply::Parked) if name.starts_with("model:") => "paused",
        (Command::StepBegin { .. }, Reply::Parked) => "begun twice",
        (Command::StepBegin { .. }, Reply::InDoubt { .. }) => "in doubt",
        (Command::StepEnd { .. }, Reply::Ok) => "ended",
        (Command::StepEnd { .. }, Reply::Parked) => "backed off",
        (Command::StepEnd { .. }, Reply::Fenced { .. }) => "fenced",
        (Command::StepResolve { happened: Some(_), .. }, Reply::Ok) => "happened",
        (Command::StepResolve { happened: None, .. }, Reply::Ok) => "never happened",
        (Command::AwaitSignal { .. }, Reply::Recorded(Ok(_))) => "signal there",
        (Command::AwaitSignal { .. }, Reply::Parked) => "signal awaited",
        (Command::SpawnAll { .. }, Reply::Parked) => "spawned",
        (Command::Finish { .. }, Reply::Ok) => "finished",
        (Command::Cancel { .. }, Reply::Ok) => "cancelled",
        (_, Reply::Diverged(_)) => "diverged",
        _ => "other",
    }
}

#[test]
fn random_histories_keep_every_promise() {
    let mut seen = BTreeSet::new();
    for seed in 0..5_000 {
        seen.extend(walk(seed, Mutants::NONE).unwrap_or_else(|why| panic!("seed {seed}: {why}")));
    }
    assert_eq!(seen.len(), 22, "the walk no longer reaches everything: {seen:?}");
}

// ---- broken on purpose ----

#[cfg(feature = "mutants")]
mod mutants {
    use super::*;
    use kintsugi_core::mutants::Mutant;

    fn with(m: Mutant) -> Mutants {
        Mutants::NONE.with(m)
    }

    #[test]
    fn the_random_walk_catches_each_of_them() {
        for (mutant, symptoms) in [
            (Mutant::NoFencing, &["is not the holder"][..]),
            (Mutant::NoDedup, &["a repeated request"]),
            (
                Mutant::SnapshotDropsSessions,
                &["another answer the second time", "snapshot plus suffix differs"],
            ),
            (Mutant::BlindRetry, &["was let go twice"]),
        ] {
            let why = (0..500).find_map(|seed| walk(seed, with(mutant)).err());
            let why = why.unwrap_or_else(|| panic!("{mutant:?} survived"));
            assert!(
                symptoms.iter().any(|s| why.contains(s)),
                "{mutant:?} was caught for another reason: {why}"
            );
        }
    }

    #[test]
    fn no_fencing_lets_a_zombie_rewrite_history() {
        let mut l = Lab::new(with(Mutant::NoFencing));
        let id = l.submit("k", 100);
        let zombie = l.lease();
        l.begin(zombie, 0, "model:x", Idempotent);
        l.tick(LEASE);
        let a = l.poll(2).unwrap();
        l.begin((id, a.epoch), 0, "model:x", Idempotent);
        l.end((id, a.epoch), 0, Ok("new"));
        assert_eq!(l.end(zombie, 0, Ok("old")), Reply::Ok);
        assert_eq!(l.step(id, 0).state, StepState::Done(Ok("old".into())));
    }

    #[test]
    fn no_dedup_applies_a_repeat_again() {
        let mut l = Lab::new(with(Mutant::NoDedup));
        let submit =
            Command::Submit { key: "k".into(), agent: "a".into(), input: "".into(), token_budget: 1 };
        assert_eq!(l.send(7, 1, submit.clone()), Reply::Submitted { run: 1, existing: false });
        assert_eq!(l.send(7, 1, submit), Reply::Submitted { run: 2, existing: false });
    }

    #[test]
    fn a_snapshot_without_sessions_forgets_what_was_applied() {
        let mut l = Lab::new(with(Mutant::SnapshotDropsSessions));
        let id = l.submit("k", 1);
        let signal = Command::Signal { run: id, name: "s".into(), payload: "".into() };
        l.send(7, 1, signal.clone());
        l.engine = l.engine.for_snapshot();
        l.send(7, 1, signal);
        assert_eq!(l.run(id).mailbox["s"].len(), 2);
    }

    #[test]
    fn blind_retry_sends_the_mail_twice() {
        let mut l = Lab::new(with(Mutant::BlindRetry));
        l.submit("k", 1);
        let w = l.lease();
        l.begin(w, 0, "mail", AtMostOnce);
        l.tick(LEASE);
        let w = l.lease();
        assert_eq!(l.begin(w, 0, "mail", AtMostOnce), proceed(2, "r1/s0"));
    }
}
