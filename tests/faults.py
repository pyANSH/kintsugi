#!/usr/bin/env python3
"""Takes the safeguards of the core away, one at a time, and looks who notices: the hunt, a test, or nobody.

  python3 tests/faults.py                 all faults, with a hunt of up to one minute for each
  python3 tests/faults.py old-vote ...    only these
  python3 tests/faults.py --quick         only checks that every fault can still be planted, and that it compiles
  python3 tests/faults.py --mutants       the table of the twelve bugs in crates/core/src/mutants.rs instead

It copies the files that git knows into a folder of its own and plants all faults there at once, each behind a switch
in the environment. So one build is enough. Then it switches on one fault after the other, for a hunt and for the tests
of the core and the simulator. With no fault switched on, everything has to pass. It ends with 1 if a result is not the
expected one. The list is long, but not complete. Most of what only saves messages or time is not in it.

The expected results are for one minute on four threads of a fast desktop, which is some 20,000 universes. On a slow
machine give it more with --seconds.
"""
import argparse
import json
import os
import re
import resource
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Who finds a fault. Many of those that the hunt finds fail a test too.
HUNT, TEST, NOBODY = "the hunt", "a test", "nobody"

ELECTION, RAFT, REPLICATION, LOG = (f"crates/core/src/raft/{f}.rs" for f in ("election", "mod", "replication", "log"))
ENGINE, RUNS, STEPS, TABLE, SESSIONS, CLOCK = (
    f"crates/core/src/engine/{f}.rs" for f in ("mod", "runs", "steps", "table", "sessions", "clock"))

OVER = "        if !is_open(run) {\n            return Err(Reply::Fenced { current: run.epoch });\n        }\n"

# The name, what goes wrong, who finds it, the file, the old and the new text, and for NOBODY why it does no harm.
# In a new text, FAULT stands for "this fault is switched on".
FAULTS = [
    # Elections.
    ("old-vote", "A late vote for an older term counts for the present one", HUNT, ELECTION,
     "granted && term == self.term &&", "granted && (term == self.term || FAULT) &&"),
    ("pre-votes-elect", "Pre-votes count as votes", HUNT, ELECTION,
     "self.votes.clear();\n        let ask =\n            Msg::Vote {",
     "if !FAULT {\n            self.votes.clear();\n        }\n        let ask =\n            Msg::Vote {"),
    ("minority-elects", "One vote less than a majority is enough", HUNT, ELECTION,
     "self.votes.len() < self.quorum()", "self.votes.len() + usize::from(FAULT) < self.quorum()"),
    ("majority-is-all", "A majority is all nodes", HUNT, RAFT,
     "self.cfg.voters.len() / 2 + 1", "self.cfg.voters.len() / if FAULT { 1 } else { 2 } + usize::from(!FAULT)"),
    ("two-votes", "A node votes for everybody who asks in the same term", HUNT, ELECTION,
     "let free = self.voted_for.is_none()", "let free = FAULT || self.voted_for.is_none()"),
    ("own-vote", "A candidate does not save that it voted for itself", HUNT, ELECTION,
     "self.voted_for = Some(self.cfg.id);", "self.voted_for = (!FAULT).then_some(self.cfg.id);"),
    ("vote-kept", "A node that voted once never votes again in a later term", HUNT, ELECTION,
     "            self.voted_for = None;",
     "            if !FAULT {\n                self.voted_for = None;\n            }"),
    ("vote-forgotten", "A node forgets its vote when it hears of the leader of the same term", HUNT, ELECTION,
     "        if term > self.term {\n            self.term = term;",
     "        if term > self.term || FAULT {\n            self.term = term.max(self.term);"),
    ("vote-in-old-term", "A node grants a vote to a candidate of an older term", NOBODY, ELECTION,
     "let granted = term == self.term &&", "let granted = (term == self.term || FAULT) &&",
     "The answer carries the newer term, and the vote is kept for that term like any other. If the candidate stands in "
     "that term, it has a vote that nobody else can get. Its log was as new as the voter's when it asked, and it can "
     "only have lost entries since that were not decided"),
    ("vote-for-old-log", "A node votes for a candidate with an older log", TEST, ELECTION,
     "free && self.is_current(last_index, last_term)",
     "free && (FAULT || self.is_current(last_index, last_term))"),
    ("vote-under-leader", "A node that hears its leader votes for somebody else", TEST, ELECTION,
     "            if self.hears_leader() {", "            if !FAULT && self.hears_leader() {"),
    ("pre-vote-under-leader", "A node that hears its leader encourages others to stand", TEST, ELECTION,
     "!self.hears_leader() &&", "(FAULT || !self.hears_leader()) &&"),
    ("pre-vote-for-old-log", "A pre-vote goes to a candidate with an older log", TEST, ELECTION,
     "self.is_current(last_index, last_term);\n        // A refusal",
     "(FAULT || self.is_current(last_index, last_term));\n        // A refusal"),
    ("pre-vote-in-old-term", "A pre-vote goes to a candidate whose term is over", NOBODY, ELECTION,
     "let granted = term > self.term", "let granted = (term > self.term || FAULT)",
     "A pre-vote promises nothing. The candidate asks for real votes next, which depend on the term. If that is over, "
     "it is refused and hears of the newer one"),
    ("late-pre-vote", "A late pre-vote for an older term counts for the present one", TEST, ELECTION,
     "&& term == self.term + 1 {", "&& (term == self.term + 1 || FAULT) {"),
    ("vote-as-pre-vote", "A late vote counts as a pre-vote for the next term", TEST, ELECTION,
     "self.role == Role::Candidate {", "(self.role == Role::Candidate || FAULT) {"),
    ("late-refusal", "A late refusal of a pre-vote takes a leader out of office", TEST, ELECTION,
     "                self.count_vote(from);\n            }\n        } else if term > self.term {",
     "                self.count_vote(from);\n            }\n        } else if term > self.term || FAULT {"),
    ("refusal-hides-term", "A refused pre-vote does not say that there is a newer term", HUNT, ELECTION,
     "let term = if granted { term } else { self.term };",
     "let term = if granted || FAULT { term } else { self.term };"),
    ("candidate-hears-leader", "A node that stands for election still believes in the old leader", HUNT, ELECTION,
     "self.role = Role::PreCandidate;\n        self.leader = None;",
     "self.role = Role::PreCandidate;\n        if !FAULT {\n            self.leader = None;\n        }"),
    ("same-timeouts", "All nodes wait equally long before they stand for election", HUNT, ELECTION,
     "self.rng.range(ticks, 2 * ticks)", "if FAULT { ticks } else { self.rng.range(ticks, 2 * ticks) }"),
    ("no-heartbeats", "A leader with no news sends nothing", TEST, REPLICATION,
     "p.due |= heartbeat;", "p.due |= heartbeat && !FAULT;"),
    ("rare-heartbeats", "Any pause between heartbeats is allowed, however long", TEST, RAFT,
     "cfg.heartbeat_ticks.clamp(1, cfg.election_ticks / 2)",
     "cfg.heartbeat_ticks.clamp(1, if FAULT { u32::MAX } else { cfg.election_ticks / 2 })"),
    ("deaf-leader", "A leader that hears no majority stays in office", TEST, REPLICATION,
     "if heard + 1 < self.quorum() {", "if heard + 1 < self.quorum() && !FAULT {"),
    ("old-leader-sends", "A leader that lost its office goes on sending entries, now in the name of the new term", TEST,
     ELECTION, "self.peers.clear();", "if !FAULT {\n                self.peers.clear();\n            }"),
    ("dead-leader-heard", "A node believes for ever that the leader it heard last is still there", TEST, ELECTION,
     "self.elapsed < self.cfg.election_ticks)", "(self.elapsed < self.cfg.election_ticks || FAULT))"),
    ("newer-term-ignored", "A leader ignores answers that tell it of a newer term", HUNT, REPLICATION,
     "        if term > self.term {\n", "        if term > self.term && !FAULT {\n"),
    ("torn-term", "After a torn write a node goes back to a term older than its log", TEST, RAFT,
     "newer if newer > saved.term =>", "newer if newer > saved.term && !FAULT =>"),
    # The log and what counts as decided.
    ("own-copy", "A leader counts its own copy before it is on the disk", TEST, REPLICATION,
     "self.majority(self.stable, |p| p.match_index)",
     "self.majority(if FAULT { self.log.last_index() } else { self.stable }, |p| p.match_index)"),
    ("minority-decides", "One copy less than a majority is enough", HUNT, REPLICATION,
     "values[self.quorum() - 1]", "values[(self.quorum() - 1).saturating_sub(usize::from(FAULT))]"),
    ("new-leader-trusts-all", "A new leader takes for granted that all have its log", TEST, REPLICATION,
     "match_index: 0,\n                next,",
     "match_index: if FAULT { next - 1 } else { 0 },\n                next,"),
    ("old-answers-count", "Answers to an earlier term count in this one", TEST, REPLICATION,
     "if term != self.term ||", "if term != self.term && !FAULT ||"),
    ("match-beyond-log", "A follower may confirm more than the leader has", TEST, REPLICATION,
     "if match_index <= self.log.last_index() {", "if match_index <= self.log.last_index() || FAULT {"),
    ("late-answer-lowers", "A late answer takes back what a newer one has confirmed", TEST, REPLICATION,
     "if match_index > peer.match_index {", "if match_index > peer.match_index || FAULT {"),
    ("unsent-answers-count", "An answer to a message that was never sent confirms a read", TEST, REPLICATION,
     "round > self.round {", "(round > self.round && !FAULT) {"),
    ("overtaken-refusal", "A refusal that newer entries have overtaken counts as a lost disk", TEST, REPLICATION,
     "if round <= self.matched_round {", "if round <= self.matched_round && !FAULT {"),
    ("lost-disk-counts", "A follower that lost its disk still counts for what it had", TEST, REPLICATION,
     "self.match_index = 0;", "if !FAULT {\n                self.match_index = 0;\n            }"),
    ("no-first-entry", "A new leader does not write an entry of its own term", HUNT, REPLICATION,
     "self.term_start = self.append(Payload::Noop);",
     "self.term_start = if FAULT { self.log.last_index() } else { self.append(Payload::Noop) };"),
    ("old-leader-followed", "A node still takes entries from the leader of an older term", HUNT, REPLICATION,
     "if term < self.term ||", "if term < self.term && !FAULT ||"),
    ("second-leader-followed", "A leader follows another leader of its own term", TEST, REPLICATION,
     "(term == self.term && self.role == Role::Leader)", "(term == self.term && self.role == Role::Leader && !FAULT)"),
    ("terms-not-compared", "A follower only looks whether it has the entry before, not of which term it is", HUNT,
     REPLICATION, "if prev_index >= base && self.log.term_at(prev_index) != Some(prev_term) {",
     "let known = self.log.term_at(prev_index);\n"
     "        if prev_index >= base && known != Some(prev_term) && !(FAULT && known.is_some()) {"),
    ("one-entry-compared", "A follower compares only the first entry of a message with its log", HUNT, REPLICATION,
     "let news = entries.iter()", "let news = entries.iter().take(if FAULT { 1 } else { usize::MAX })"),
    ("folded-entry-compared", "Entries that a snapshot covers count as a contradiction", TEST, REPLICATION,
     "|e| e.index > base &&", "|e| (e.index > base || FAULT) &&"),
    ("decided-entry-replaced", "A follower lets a leader overwrite a decided entry", TEST, REPLICATION,
     "if index <= self.commit.min(self.log.last_index()) {",
     "if index <= self.commit.min(self.log.last_index()) && !FAULT {"),
    ("commit-beyond-match", "A follower counts entries as decided that it did not compare", HUNT, REPLICATION,
     "commit.min(match_index)", "commit.min(if FAULT { self.log.last_index() } else { match_index })"),
    ("decided-taken-back", "After a late message a follower takes fewer entries for decided than before", TEST,
     REPLICATION, "self.commit = self.commit.max(", "self.commit = if FAULT { 0 } else { self.commit }.max("),
    ("lost-disk-takes-back", "A leader takes fewer entries for decided when a follower has lost its disk", TEST,
     REPLICATION, "if index > self.commit && decided {", "if (index > self.commit || FAULT) && decided {"),
    ("empty-batch", "A leader that is set to send no entry at a time never sends any", TEST, RAFT,
     "cfg.max_batch.clamp(1, ", "cfg.max_batch.clamp(usize::from(!FAULT), "),
    ("tail-not-saved", "Entries that replace others are not written to the disk", HUNT, RAFT,
     "self.stable = self.stable.min(last);",
     "if !FAULT {\n            self.stable = self.stable.min(last);\n        }"),
    ("tail-lost-in-write", "Entries that are replaced during a write are not written again", HUNT, RAFT,
     "f.stable = f.stable.min(last);", "if !FAULT {\n                f.stable = f.stable.min(last);\n            }"),
    ("strangers-count", "Messages from outside the cluster are taken", TEST, RAFT,
     "|| !self.cfg.voters.contains(&from) ||", "|| (!self.cfg.voters.contains(&from) && !FAULT) ||"),
    ("holes-in-message", "A message with holes between its entries is taken", TEST, RAFT,
     "e.index == i && e.term <= *term)", "(e.index == i || FAULT) && e.term <= *term)"),
    ("holes-on-disk", "Entries after a hole on the disk are used", TEST, LOG,
     "entries.truncate(contiguous);", "entries.truncate(if FAULT { entries.len() } else { contiguous });"),
    ("old-entries-on-disk", "Entries on the disk that the snapshot covers hide those after it", TEST, LOG,
     "entries.retain(|e| e.index > start.0);", "entries.retain(|e| e.index > start.0 || FAULT);"),
    # Snapshots.
    ("old-snapshot", "A snapshot that is older than the log's decided part is installed", HUNT, REPLICATION,
     "if index <= self.commit {\n", "if index <= self.commit && !FAULT {\n"),
    ("snapshot-drops-tail", "A snapshot drops newer entries that the follower has confirmed", TEST, REPLICATION,
     "if self.log.term_at(index) != Some(snapshot.last_term) {",
     "if FAULT || self.log.term_at(index) != Some(snapshot.last_term) {"),
    ("snapshot-too-early", "The log is dropped for a snapshot of something that is not applied yet", TEST, RAFT,
     "index <= applied &&", "(index <= applied || FAULT) &&"),
    ("dead-node-keeps-log", "A dead follower keeps the leader from ever shortening its log", TEST, REPLICATION,
     "needed.filter(|i| i + tail >= base)", "needed.filter(|i| FAULT || i + tail >= base)"),
    ("snapshot-goes-back", "An older snapshot takes the place of a newer one", TEST, RAFT,
     "if index > self.log.base() &&", "if (index > self.log.base() || FAULT) &&"),
    ("snapshot-of-other-term", "The log is dropped for a snapshot that does not belong to it", TEST, RAFT,
     "self.log.term_at(index) == Some(snap.last_term) {",
     "(self.log.term_at(index) == Some(snap.last_term) || FAULT) {"),
    ("late-snapshot-refused", "A snapshot that arrives after its leader lost its office is refused", TEST, REPLICATION,
     "        self.follow(from, term);\n        let index",
     "        if !self.follow(from, term) && FAULT {\n            return self.commit;\n        }\n        let index"),
    ("write-forgets-snapshot", "The end of a write hides that a snapshot arrived during it", NOBODY, RAFT,
     "self.stable = self.stable.max(done.stable);",
     "self.stable = if FAULT { done.stable } else { self.stable.max(done.stable) };",
     "The snapshot goes to the disk with the next write in any case. Until then only a leader would look at how much "
     "of its log is on the disk, and a node cannot become one without a write in between"),
    ("snapshot-without-signals", "A snapshot leaves out signals that nobody has waited for yet", HUNT, ENGINE,
     "            copy.sessions = Sessions::default();\n        }\n",
     "            copy.sessions = Sessions::default();\n        }\n        if FAULT {\n"
     "            let ids: Vec<RunId> = copy.table.runs().map(|run| run.id).collect();\n"
     "            for id in ids {\n                if let Some(run) = copy.table.get_mut(id) {\n"
     "                    run.mailbox.clear();\n                }\n            }\n        }\n"),
    ("snapshot-without-timers", "A snapshot leaves out when a wait ends", HUNT, ENGINE,
     "        copy\n    }\n",
     "        if FAULT {\n            let waits = |run: &&Run| run.status == RunStatus::Waiting;\n"
     "            let ids: Vec<RunId> = copy.table.runs().filter(waits).map(|run| run.id).collect();\n"
     "            ids.into_iter().for_each(|id| copy.table.wait(id, None));\n        }\n        copy\n    }\n"),
    ("snapshot-without-clock", "A snapshot leaves out the time", HUNT, ENGINE,
     "let mut copy = self.clone();",
     "let mut copy = self.clone();\n        if FAULT {\n            copy.clock = 0;\n        }"),
    # Reads.
    ("read-with-old-answers", "Answers that were on their way before a read count for it", TEST, REPLICATION,
     "round: self.round + 1, index });", "round: self.round + u64::from(!FAULT), index });"),
    ("read-confirmed-by-refusal", "A refusal in a newer term confirms a read that came later", TEST, RAFT,
     "        if term < self.term {\n            0", "        if term < self.term && !FAULT {\n            0"),
    ("read-of-new-leader", "A new leader answers reads before it knows what is decided", HUNT, REPLICATION,
     "let index = self.commit.max(self.term_start);",
     "let index = if FAULT { self.commit } else { self.commit.max(self.term_start) };"),
    ("read-before-commit", "A read is confirmed before the entry that it waits for is decided", TEST, REPLICATION,
     "&& r.index <= self.commit)", "&& (r.index <= self.commit || FAULT))"),
    ("read-left-behind", "A leader that loses its office keeps the reads it has not answered", TEST, ELECTION,
     "self.dropped_reads.extend(self.reads.drain(..).map(|r| r.ctx));",
     "if !FAULT {\n                self.dropped_reads.extend(self.reads.drain(..).map(|r| r.ctx));\n            }"),
    # Time.
    ("clock-runs-back", "Time in the engine runs back when a slower clock takes over", HUNT, ENGINE,
     "self.clock.max(env.now)", "if FAULT { env.now } else { self.clock.max(env.now) }"),
    ("timers-too-late", "What is due happens only after the command that brought the new time", HUNT, ENGINE,
     "        self.fire_timers();\n",
     "        if !FAULT || env.cmd == Command::Tick {\n            self.fire_timers();\n        }\n"),
    ("slow-clock", "A leader with a slow clock does not go on from the time of the last one", HUNT, CLOCK,
     ".max(wall).max(engine)", ".max(wall).max(if FAULT { 0 } else { engine })"),
    ("clock-stands-still", "A leader with a slow clock stands still at the time of the last one", HUNT, CLOCK,
     "self.last.saturating_add(passed)", "self.last.saturating_add(if FAULT { 0 } else { passed })"),
    # Repeated requests.
    ("late-request", "A request that comes after a newer one of the same client is applied again", HUNT, SESSIONS,
     "if seq > session.seq {", "if seq > session.seq || (FAULT && seq < session.seq) {"),
    ("old-permission", "A repeated request gets its permission again although the lease is over", HUNT, ENGINE,
     "permit.map(|(run, epoch)| self.leased(run, epoch))",
     "permit.filter(|_| !FAULT).map(|(run, epoch)| self.leased(run, epoch))"),
    ("old-doubt", "A repeated request may settle a step in doubt although the lease is over", HUNT, ENGINE,
     "Reply::Proceed { .. } | Reply::InDoubt { .. })\n        |",
     "Reply::Proceed { .. })\n        | (Command::StepBegin { run, epoch, .. }, Reply::InDoubt { .. }) if !FAULT => "
     "Some((*run, *epoch)),\n        (Command::StepBegin { run, epoch, .. }, Reply::Proceed { .. })\n        |"),
    ("old-permission-from-memory", "A repeated request counts as answered although the lease is over", TEST, ENGINE,
     "permit.is_none_or(|(run, epoch)| self", "permit.is_none_or(|(run, epoch)| FAULT || self"),
    ("idle-client-forgotten", "A jump in time makes the engine forget all clients", HUNT, SESSIONS,
     "self.by_age.len() <= RETAINED_SESSIONS {", "(self.by_age.len() <= RETAINED_SESSIONS && !FAULT) {"),
    ("busy-client-forgotten", "Many clients push out one that was there a moment ago", TEST, SESSIONS,
     "if now - last_seen <= SESSION_IDLE_MS ||", "if (now - last_seen <= SESSION_IDLE_MS && !FAULT) ||"),
    ("repeat-not-seen", "A client that only repeats its request is forgotten like one that is gone", TEST, SESSIONS,
     "        self.by_age.insert((now, client));\n        session.last_seen = now;\n        Some(",
     "        let now = if FAULT { session.last_seen } else { now };\n        self.by_age.insert((now, client));\n"
     "        session.last_seen = now;\n        Some("),
    ("first-request-ages", "A client is forgotten an hour after its first request, however busy it is", TEST, SESSIONS,
     "            self.by_age.remove(&(old.last_seen, client));",
     "            if !FAULT {\n                self.by_age.remove(&(old.last_seen, client));\n            }"),
    ("ticks-remembered", "The clock ticks of the leader count as requests of one client", TEST, ENGINE,
     "let has_session = env.client != 0;", "let has_session = env.client != 0 || FAULT;"),
    ("same-input", "A second job with the same input is taken for the first one", HUNT, RUNS,
     "        let run = self.table.insert(None,",
     "        let same = |run: &&Run| run.parent.is_none() && run.agent == agent && run.input == input;\n"
     "        if let Some(run) = self.table.runs().find(same).filter(|_| FAULT) {\n"
     "            return Ok(Reply::Submitted { run: run.id, existing: true });\n        }\n"
     "        let run = self.table.insert(None,"),
    # Epochs and leases.
    ("epoch-stays", "A run keeps its epoch when it changes hands", HUNT, RUNS,
     "run.epoch += 1;", "run.epoch += u64::from(!FAULT);"),
    ("epoch-stays-on-claim", "A worker that claims the run it already has gets it with the same epoch", HUNT, RUNS,
     "        self.take_back_from(worker);\n        self.assign(id, worker, lease_ms)\n",
     "        let again = matches!(run.status, RunStatus::Leased { .. });\n        self.take_back_from(worker);\n"
     "        if let Some(run) = self.table.get_mut(id).filter(|_| again && FAULT) {\n"
     "            run.epoch -= 1;\n        }\n        self.assign(id, worker, lease_ms)\n"),
    ("late-worker-goes-on", "A worker whose lease is over goes on until somebody else has the run", HUNT, RUNS,
     "holder && matches!(run.status, RunStatus::Leased { .. })",
     "holder && (matches!(run.status, RunStatus::Leased { .. }) || (FAULT && run.status == RunStatus::Ready))"),
    ("claim-steals", "A claim takes a run from a worker that still has it", HUNT, RUNS,
     "if holder == worker => {}", "if holder == worker || FAULT => {}"),
    ("claim-wakes", "A claim takes a run out of its sleep", HUNT, RUNS,
     "            RunStatus::Waiting | RunStatus::Paused => return",
     "            RunStatus::Waiting if FAULT => {}\n            RunStatus::Waiting | RunStatus::Paused => return"),
    ("claim-revives", "A claim starts a run again that is over", HUNT, RUNS,
     "RunStatus::Leased { .. } | RunStatus::Done(_) |",
     "RunStatus::Done(_) if FAULT => {}\n            RunStatus::Leased { .. } | RunStatus::Done(_) |"),
    ("refused-claim", "A worker whose claim is refused loses the run that it has", TEST, RUNS,
     "        let run = self.table.get(id).ok_or(Reply::NotFound)?;\n        let fenced",
     "        if FAULT {\n            self.take_back_from(worker);\n        }\n"
     "        let run = self.table.get(id).ok_or(Reply::NotFound)?;\n        let fenced"),
    ("claim-at-any-epoch", "A claim for a certain epoch gets the run at a later one too", TEST, RUNS,
     "if epoch.is_some_and(|epoch| epoch != run.epoch) {",
     "if epoch.is_some_and(|epoch| epoch != run.epoch) && !FAULT {"),
    ("two-runs", "A worker that asks for work keeps the run that it had", HUNT, RUNS,
     "        self.take_back_from(worker);\n        match",
     "        if !FAULT {\n            self.take_back_from(worker);\n        }\n        match"),
    ("heartbeat-ignored", "A heartbeat is acknowledged, but the lease gets no longer", HUNT, RUNS,
     "let until = until.max(wanted);", "let until = if FAULT { until } else { until.max(wanted) };"),
    ("heartbeat-shortens", "A heartbeat with a shorter lease shortens the one that was promised", TEST, RUNS,
     "self.table.lease(id, worker, until);\n        }",
     "self.table.lease(id, worker, if FAULT { wanted } else { until });\n        }"),
    ("lease-for-ever", "The lease of a worker that disappeared never ends", HUNT, TABLE,
     "RunStatus::Leased { worker, until }, Some(until))",
     "RunStatus::Leased { worker, until }, Some(until).filter(|_| !FAULT))"),
    ("old-timer-stays", "The end of the first lease still counts after a heartbeat", HUNT, TABLE,
     "self.timers.remove(&(at, id));", "if !FAULT {\n                self.timers.remove(&(at, id));\n            }"),
    ("old-holder-stays", "A worker that lost a run can still give it back for its new holder", HUNT, TABLE,
     "self.leases.remove(&worker);",
     "if !FAULT {\n                    self.leases.remove(&worker);\n                }"),
    ("still-in-queue", "A run that is handed out stays in the queue", HUNT, TABLE,
     "queue.remove(&(slot.ready_since, id));",
     "if !FAULT {\n                        queue.remove(&(slot.ready_since, id));\n                    }"),
    ("oldest-run-first", "A run that keeps coming back goes before all younger ones", TEST, TABLE,
     "        self.set_status(id, RunStatus::Ready, None);\n",
     "        self.set_status(id, RunStatus::Ready, None);\n"
     "        let now = self.get(id).filter(|_| FAULT).map_or(now, |run| run.created_at);\n"),
    ("wrong-agent", "A worker gets runs that it cannot run", HUNT, TABLE,
     "let first = if agents.is_empty() {", "let first = if agents.is_empty() || FAULT {"),
    # Steps, attempts and doubt.
    ("other-step", "An agent that asks for another step than the journal has may go on", TEST, STEPS,
     "if step.name != name ||", "if (step.name != name && !FAULT) ||"),
    ("other-input", "An agent that repeats a step with another input may go on", TEST, STEPS,
     "|| step.input != input =>", "|| (step.input != input && !FAULT) =>"),
    ("other-kind", "An agent may change its mind about whether a step can be repeated", TEST, STEPS,
     "step.kind != kind", "(step.kind != kind && !FAULT)"),
    ("step-too-early", "The next step may begin before the last one has ended", TEST, STEPS,
     "Some(open) if !matches!", "Some(open) if !FAULT && !matches!"),
    ("step-left-out", "An agent may leave out a step", TEST, STEPS,
     "_ if seq as usize == run.journal.len() =>", "_ if seq as usize == run.journal.len() || FAULT =>"),
    ("finish-too-early", "A run may finish while a step is open", TEST, RUNS,
     "run.journal.last().filter(|s| !matches!(s.state, StepState::Done(_)))",
     "run.journal.last().filter(|s| !matches!(s.state, StepState::Done(_)) && !FAULT)"),
    ("doubt-forgotten", "A step in doubt simply begins again", HUNT, STEPS,
     "Some(StepState::InDoubt { .. }) => return Err(Reply::InDoubt { key }),",
     "Some(StepState::InDoubt { .. }) if !FAULT => return Err(Reply::InDoubt { key }),"),
    ("all-in-doubt", "A step that can be repeated is in doubt too when its worker disappears", HUNT, RUNS,
     "s.kind == Some(StepKind::AtMostOnce) &&", "(s.kind == Some(StepKind::AtMostOnce) || FAULT) &&"),
    ("second-begin", "A worker that begins a step again after its call got no answer may repeat it", HUNT, STEPS,
     "if kind == StepKind::AtMostOnce && !blind =>", "if kind == StepKind::AtMostOnce && !blind && !FAULT =>"),
    ("result-overwritten", "A second report about a step replaces the first", TEST, STEPS,
     "_ if zombie && step.kind.is_some() => {}", "_ if (zombie || FAULT) && step.kind.is_some() => {}"),
    ("end-without-begin", "A worker may end a step that only its predecessor began", TEST, STEPS,
     "if *begun == epoch => {}", "if *begun == epoch || FAULT => {}"),
    ("settled-without-doubt", "A worker may settle a step that is not in doubt", TEST, STEPS,
     "            StepState::InDoubt { .. } => {}\n",
     "            StepState::InDoubt { .. } => {}\n            StepState::Started { .. } if FAULT => {}\n"),
    ("one-key-for-all", "Steps of different runs have the same key at the service", HUNT, STEPS,
     'format!("r{run}/s{seq}")', 'if FAULT { format!("s{seq}") } else { format!("r{run}/s{seq}") }'),
    ("attempts-not-counted", "The number of attempts stays 1", HUNT, STEPS,
     "step.attempts = step.attempts.saturating_add(1);",
     "step.attempts = step.attempts.saturating_add(u32::from(!FAULT));"),
    ("no-pause", "A step that failed is tried again at once", HUNT, STEPS,
     "let until = now.saturating_add(ms);\n", "let until = now.saturating_add(if FAULT { 0 } else { ms });\n"),
    ("no-second-attempt", "A step that asks for another attempt fails for good", HUNT, STEPS,
     "(Err(error), Some(ms)) =>", "(Err(error), Some(ms)) if !FAULT =>"),
    ("half-an-answer", "Half of the answer of the model is lost", HUNT, STEPS,
     "settle(step, result.clone(), now);\n                None",
     "let short = |text: &String| text.chars().take(text.chars().count() / 2).collect();\n"
     '                let half = FAULT && step.name.starts_with("model:");\n'
     "                let result = result.clone().map(|text| if half { short(&text) } else { text });\n"
     "                settle(step, result, now);\n                None"),
    ("result-lost", "The result of a finished run is lost", HUNT, RUNS,
     "self.close(id, RunStatus::Done(result.clone()));",
     "self.close(id, RunStatus::Done(if FAULT { Ok(String::new()) } else { result.clone() }));"),
    # Budgets.
    ("budget-not-kept", "The model is asked although the budget is used up", HUNT, STEPS,
     'if name.starts_with("model:") &&', 'if !FAULT && name.starts_with("model:") &&'),
    ("budget-too-small", "A run is paused before its budget is used up", HUNT, STEPS,
     "run.tokens_used >= run.token_budget {",
     "run.tokens_used.saturating_mul(if FAULT { 2 } else { 1 }) >= run.token_budget {"),
    ("tokens-not-counted", "The tokens of a step do not count for its run", HUNT, STEPS,
     "run.tokens_used = run.tokens_used.saturating_add(tokens);",
     "run.tokens_used = run.tokens_used.saturating_add(if FAULT { 0 } else { tokens });"),
    ("tokens-of-last-attempt", "A step shows only the tokens of its last attempt", TEST, STEPS,
     "step.tokens = step.tokens.saturating_add(tokens);",
     "step.tokens = if FAULT { tokens } else { step.tokens.saturating_add(tokens) };"),
    ("more-tokens-ignored", "The signal `budget` adds nothing", HUNT, RUNS,
     "payload.trim().parse().unwrap_or(0)", "payload.trim().parse().unwrap_or(0) * u64::from(!FAULT)"),
    ("more-tokens-do-not-wake", "A paused run stays paused when it gets more tokens", HUNT, RUNS,
     "if run.status == RunStatus::Paused &&", "if !FAULT && run.status == RunStatus::Paused &&"),
    # Signals, and what a person says about a step in doubt.
    ("any-signal", "A signal of any name ends a wait", HUNT, RUNS,
     "if awaited == name) {", "if awaited == name || FAULT) {"),
    ("no-is-yes", "A refusal is written down as an approval", HUNT, RUNS,
     "settle(step, Ok(payload.to_owned()), now);",
     'settle(step, Ok(if FAULT { "yes" } else { payload }.to_owned()), now);'),
    ("timeout-is-yes", "A wait whose time is up ends like one that got its signal", HUNT, RUNS,
     'Err("timeout".to_owned())', 'if FAULT { Ok(String::new()) } else { Err("timeout".to_owned()) }'),
    ("early-signal-lost", "A signal that nobody waits for yet is acknowledged and lost", HUNT, RUNS,
     "        run.mailbox.entry(name.to_owned()).or_default().push(payload.to_owned());\n",
     "        if !FAULT {\n            run.mailbox.entry(name.to_owned()).or_default().push(payload.to_owned());\n"
     "        }\n"),
    ("early-signal-not-seen", "A run waits for a signal that is already there", HUNT, STEPS,
     "run.mailbox.get_mut(signal)", "run.mailbox.get_mut(signal).filter(|_| !FAULT)"),
    ("signal-counts-twice", "A signal that came early stays and ends the next wait too", HUNT, STEPS,
     "waiting.remove(0);", "if FAULT { waiting[0].clone() } else { waiting.remove(0) };"),
    ("last-signal-first", "Of two early signals the later one is delivered first", HUNT, STEPS,
     "            let payload = ",
     "            if FAULT {\n                waiting.reverse();\n            }\n            let payload = "),
    ("signal-after-end", "A signal to a run that is over is acknowledged", HUNT, RUNS,
     OVER + '        if name',
     OVER.replace('(run)', '(run) && !FAULT') + '        if name'),
    ("answer-about-another-attempt", "What a person says about one attempt settles the next", HUNT, RUNS,
     "(s.seq, s.attempts) == about)", "(s.seq, s.attempts) == about || (FAULT && s.seq == about.0))"),
    ("answer-before-doubt", "A person may answer about an attempt that is still under way", TEST, RUNS,
     "run.journal.last().filter(|s| matches!(s.state, StepState::InDoubt { .. }))",
     "run.journal.last().filter(|s| FAULT || matches!(s.state, StepState::InDoubt { .. }))"),
    ("answer-does-not-wake", "An answer about a step in doubt does not wake the run", HUNT, RUNS,
     "if run.status == RunStatus::Waiting {", "if run.status == RunStatus::Waiting && !FAULT {"),
    ("answer-not-seen", "A run waits for an answer about a step in doubt that is already there", HUNT, STEPS,
     ".and_then(|m| m.first())", ".and_then(|m| m.first()).filter(|_| !FAULT)"),
    ("answer-kept", "An answer about a step in doubt stays after the step is settled", HUNT, STEPS,
     "run.mailbox.remove(&answer);", "if !FAULT {\n            run.mailbox.remove(&answer);\n        }"),
    ("wait-for-old-attempt", "A worker that waits for an answer about an old attempt gets that about the present one",
     TEST, STEPS,
     "attempt.is_none_or(|a| a == step.attempts)", "attempt.is_none_or(|a| FAULT || a == step.attempts)"),
    ("wait-for-other-step", "A worker that waits for an answer about another step gets that about the one in doubt",
     TEST, STEPS, "of == seq &&", "(of == seq || FAULT) &&"),
    ("answer-to-any-attempt", "An answer that names no attempt settles a later one than the first", TEST, RUNS,
     "attempt.unwrap_or(1)",
     "attempt.unwrap_or(if FAULT { run.journal.last().map_or(1, |s| s.attempts) } else { 1 })"),
    # Waits.
    ("sleep-too-long", "A sleep lasts ten times as long", HUNT, STEPS,
     "self.clock.saturating_add(ms)", "self.clock.saturating_add(if FAULT { ms.saturating_mul(10) } else { ms })"),
    ("sleep-too-short", "A sleep is over at once", HUNT, STEPS,
     "            Some(until),\n        )", "            Some(if FAULT { self.clock } else { until }),\n        )"),
    ("timeout-too-early", "A wait gives up after a hundredth of its time", HUNT, STEPS,
     "timeout_ms.map(|ms| now.saturating_add(ms))",
     "timeout_ms.map(|ms| now.saturating_add(if FAULT { ms / 100 } else { ms }))"),
    # Sub-agents and cancel.
    ("first-child-wakes", "The first sub-agent that ends wakes the parent", HUNT, TABLE,
     "(slot.open_children == 0).then_some(parent)", "(slot.open_children == 0 || FAULT).then_some(parent)"),
    ("child-does-not-wake", "The last sub-agent that ends does not wake the parent", HUNT, RUNS,
     "            self.children_closed(parent);\n",
     "            if !FAULT {\n                self.children_closed(parent);\n            }\n"),
    ("no-children", "A parent that starts no sub-agents waits for ever", TEST, STEPS,
     "if children.is_empty() {", "if children.is_empty() && !FAULT {"),
    ("child-order", "A parent gets the results of its sub-agents in the wrong order", HUNT, STEPS,
     "        let results = json_array(runs, ",
     "        let mut runs = runs.clone();\n        if FAULT {\n            runs.reverse();\n        }\n"
     "        let results = json_array(&runs, "),
    ("child-failure-hidden", "A sub-agent that failed counts as a success", HUNT, STEPS,
     'Some(RunStatus::Done(Err(text))) => ("err",',
     'Some(RunStatus::Done(Err(text))) => (if FAULT { "ok" } else { "err" },'),
    ("child-text-not-quoted", "A quote in the result of a sub-agent garbles what its parent gets", TEST, STEPS,
     "'\"' => out.push_str(\"\\\\\\\"\"),", "'\"' if !FAULT => out.push_str(\"\\\\\\\"\"),"),
    ("child-budget", "Sub-agents get no tokens", HUNT, STEPS,
     "agent, input, *budget, now)", "agent, input, if FAULT { 0 } else { *budget }, now)"),
    ("cancel-leaves-children", "A cancelled run leaves its sub-agents at work", HUNT, RUNS,
     "pending.extend_from_slice(self.table.children(id));",
     "if !FAULT {\n                    pending.extend_from_slice(self.table.children(id));\n                }"),
    ("cancel-closed-children", "A cancel changes how sub-agents have ended that were over before", HUNT, RUNS,
     "            if self.table.is_open(id) {", "            if self.table.is_open(id) || FAULT {"),
    ("cancel-after-end", "A cancel changes how a run has ended", HUNT, RUNS,
     OVER + '        let mut',
     '        if !is_open(run) {\n            let fenced = Reply::Fenced { current: run.epoch };\n'
     '            if let Some(run) = self.table.get_mut(id).filter(|_| FAULT) {\n'
     '                run.status = RunStatus::Cancelled(reason.to_owned());\n                return Ok(Reply::Ok);\n'
     '            }\n            return Err(fenced);\n        }\n        let mut'),
    ("child-key", "A client that submits a job with the key of a sub-agent gets the sub-agent", TEST, TABLE,
     "                parent.open_children += 1;\n",
     "                parent.open_children += 1;\n                if FAULT {\n"
     "                    self.by_key.insert(key.clone(), id);\n                }\n"),
    # Lists, and what is forgotten to save memory.
    ("list-begins-again", "The second part of a long list of runs is the first part again", TEST, TABLE,
     "before.unwrap_or(RunId::MAX)", "before.filter(|_| !FAULT).unwrap_or(RunId::MAX)"),
    ("key-forgotten", "The key of a job is forgotten together with the job", TEST, TABLE,
     "self.bare_keys.insert((ended_at, id), slot.run.key.clone());",
     "if FAULT {\n                    self.by_key.remove(&slot.run.key);\n                } else {\n"
     "                    self.bare_keys.insert((ended_at, id), slot.run.key.clone());\n                }"),
    ("keys-forgotten-by-time", "A jump in time makes the engine forget the keys of all old jobs", TEST, TABLE,
     "kept <= RETAINED_KEYS {", "(kept <= RETAINED_KEYS && !FAULT) {"),
    ("keys-forgotten-by-number", "Many new jobs push out the keys of jobs that ended a moment ago", TEST, TABLE,
     "if now - ended_at <= KEY_MEMORY_MS ||", "if (now - ended_at <= KEY_MEMORY_MS && !FAULT) ||"),
    ("results-forgotten", "The results of sub-agents are dropped while the parent still waits for others", TEST, TABLE,
     "                slot.open_children -= 1;\n",
     "                slot.open_children -= 1;\n                if FAULT {\n"
     "                    self.closed_children.insert((now, id));\n                }\n"
     "                let Some(slot) = self.slot(parent) else { return None };\n"),
    ("children-kept", "Finished sub-agents are kept for ever", TEST, TABLE,
     "self.closed_children.insert((*at, *child));",
     "if !FAULT {\n                    self.closed_children.insert((*at, *child));\n                }"),
]

SWITCH = '''
/// Written by tests/faults.py: whether this fault is switched on.
pub fn planted(name: &str) -> bool {
    static ON: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| std::env::var("FAULT").unwrap_or_default());
    *ON == name
}
'''

# `play SECONDS THREADS [MUTANT FIRST_SEED]` hunts and prints what it found as one line of JSON.
PLAYER = '''
use kintsugi_sim::hunt::{on_threads, shrink, Quarry};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mutant = args.get(3).map(|name| serde_json::from_value(name.as_str().into()).expect("a mutant"));
    let from = args.get(4).map_or(1, |n| n.parse().expect("a seed"));
    let limit = std::time::Duration::from_secs(args[1].parse().expect("seconds"));
    let quarry = Quarry { mutant, from, seeds: u64::MAX };
    let report = on_threads(quarry, args[2].parse().expect("threads"), Some(limit), |_| {});
    let rule = report.find.as_ref().map(|find| find.violation.rule.clone());
    // The same number for any number of threads.
    let universes = report.find.as_ref().map_or(report.seeds, |find| find.scenario.seed - from + 1);
    let begin = std::time::Instant::now();
    if let Some(find) = report.find.filter(|_| mutant.is_some()) {
        shrink(find);
    }
    let took = (report.took + begin.elapsed()).as_secs_f64();
    println!("{}", serde_json::json!({ "universes": universes, "rule": rule, "took": took }));
}
'''

# They ask whether the hunter finds the twelve other bugs, in histories of which each fault makes different ones.
SKIP = ["mutants::", "planted_bug", "mutants_are_caught", "a_find_shrinks", "the_answer_depends_neither"]


def plant(folder, faults):
    """Copies the repository and plants the faults. Returns what is wrong with their texts."""
    names = subprocess.run(["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True, text=True).stdout
    texts = {name: (ROOT / name).read_bytes() for name in names.split("\0") if name and (ROOT / name).is_file()}
    edits, wrong = {}, []
    for name, _, _, file, old, new, *_ in faults:
        text = texts[file].decode()
        if text.count(old) != 1:
            wrong.append(f"{name}: its old text is {text.count(old)} times in {file}, not once")
            continue
        begin = text.index(old)
        edits.setdefault(file, []).append((begin, begin + len(old), name, new))
    for file, planned in edits.items():
        text, planned = texts[file].decode(), sorted(planned)
        for (_, end, one, _), (begin, _, other, _) in zip(planned, planned[1:]):
            wrong += [f"{other}: its old text overlaps with that of {one}"] * (end > begin)
        for begin, end, name, new in reversed(planned):
            text = text[:begin] + re.sub(r"\bFAULT\b", f'crate::mutants::planted("{name}")', new) + text[end:]
        texts[file] = text.encode()
    texts["crates/core/src/mutants.rs"] += SWITCH.encode()
    texts["crates/sim/examples/play.rs"] = PLAYER.encode()
    for path in (folder / "crates").rglob("*"):
        if path.is_file() and str(path.relative_to(folder)) not in texts:
            path.unlink()
    for name, content in texts.items():
        path = folder / name
        # What is as it was keeps its date, so that cargo does not build it again.
        if not path.is_file() or path.read_bytes() != content:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
    return wrong


def cargo(folder, *args):
    """Runs cargo in the copy. Returns the programs that it built, each with the folder of its package."""
    command = ["cargo", *args, "--locked", "-p", "kintsugi-core", "-p", "kintsugi-sim", "--message-format", "json"]
    env = {**os.environ, "CARGO_TARGET_DIR": str(folder / "target")}
    run = subprocess.run(command, cwd=folder, env=env, stdout=subprocess.PIPE, text=True)
    messages = [json.loads(line) for line in run.stdout.splitlines() if line.startswith("{")]
    if run.returncode:
        errors = [m["message"]["rendered"] for m in messages if m["reason"] == "compiler-message"]
        sys.exit("".join(errors) + "The copy with the faults does not compile.")
    return [(m["target"], m["executable"], Path(m["manifest_path"]).parent) for m in messages if m.get("executable")]


class Lab:
    def __init__(self, programs, seconds, threads):
        self.player = next(exe for target, exe, _ in programs if target["name"] == "play")
        self.tests = [(exe, folder) for target, exe, folder in programs if target["name"] != "play"]
        self.seconds, self.threads = seconds, threads

    def hunt(self, fault, *planted):
        """What the hunt says about this fault: universes, broken rule, seconds."""
        command = [self.player, str(self.seconds), str(self.threads), *map(str, planted)]
        env = {**os.environ, "FAULT": fault}
        try:
            run = subprocess.run(command, env=env, capture_output=True, text=True, timeout=self.seconds + 60)
        except subprocess.TimeoutExpired:
            return {"universes": 0, "rule": "it hangs"}
        return json.loads(run.stdout) if run.returncode == 0 else {"universes": 0, "rule": "it panics"}

    def test(self, fault):
        """The tests that fail with this fault."""
        failed, env = [], {**os.environ, "FAULT": fault}
        skip = [arg for name in SKIP for arg in ("--skip", name)]
        for program, folder in self.tests:
            command = [program, "--test-threads", str(self.threads), *skip]
            try:
                run = subprocess.run(command, cwd=folder, env=env, capture_output=True, text=True, timeout=30)
                output, other = run.stdout, "a test that crashes" if run.returncode else None
            except subprocess.TimeoutExpired as late:
                # Without a fault, all of them together take seconds.
                output, other = (late.stdout or b"").decode(), "a test that hangs"
            names = re.findall(r"^test (\S+)(?: - .*)? \.\.\. FAILED$", output, re.M)
            failed += [name.split("::")[-1] for name in names] or [other] * bool(other)
            if other == "a test that hangs":
                break
        return failed


def judge(lab, faults, at_once):
    """Tries every fault and prints the table. True if all is as expected."""
    # One queue for the hunts, which need all their threads, and one for the tests.
    with ThreadPoolExecutor(at_once) as hunters, ThreadPoolExecutor(at_once) as testers:
        clean = hunters.submit(lab.hunt, ""), testers.submit(lab.test, "")
        jobs = [(f, hunters.submit(lab.hunt, f[0]), testers.submit(lab.test, f[0])) for f in faults]
        hunt, failed = (job.result() for job in clean)
        good = not hunt["rule"] and hunt["universes"] > 0 and not failed
        print(f"Without a fault: {hunt['universes']} universes, {hunt['rule'] or 'no rule was broken'}. "
              f"Tests that fail: {', '.join(failed) or 'none'}.\n")
        print("| fault | what goes wrong | the hunt | tests that fail | found by |\n|---|---|---|---|---|", flush=True)
        found = {HUNT: 0, TEST: 0, NOBODY: 0}
        for (name, what, expected, *_), hunt, failed in jobs:
            hunt, failed = hunt.result(), failed.result()
            who = HUNT if hunt["rule"] else TEST if failed else NOBODY
            found[who] += 1
            good &= who == expected
            seen = f"`{hunt['rule']}`, {hunt['universes']}" if hunt["rule"] else f"nothing, {hunt['universes']}"
            tests = f"`{failed[0]}`" + (f" and {len(failed) - 1} more" if len(failed) > 1 else "") if failed else ""
            surprise = "" if who == expected else f", **expected {expected}**"
            print(f"| {name} | {what} | {seen} | {tests} | {who}{surprise} |", flush=True)
    print(f"\n{len(faults)} faults: the hunt found {found[HUNT]}, only tests found {found[TEST]}, "
          f"nobody found {found[NOBODY]}.")
    for name, _, expected, *_, why in (f for f in faults if len(f) > 6):
        print(f"- {name}: {why}")
    return good


def measure_mutants(lab, hunts):
    """The table of the twelve planted bugs, from this many hunts for each, on one thread."""
    at_once, lab.threads = lab.threads, 1
    print("| planted bug | universes, mean and most | hunt and shrink | ops, nodes, workers, runs | breaks |")
    print("|---|---|---|---|---|")
    good = True
    # The scenarios are the smallest finds, and a test knows which rule each of them breaks.
    breaks = dict(re.findall(r'\(Mutant::(\w+), "(\w+)"\)', (ROOT / "crates/sim/tests/hunt.rs").read_text()))
    for name in breaks:
        with ThreadPoolExecutor(at_once) as hunters:
            finds = list(hunters.map(lambda n: lab.hunt("", name, 1 + 1000 * n), range(hunts)))
        good &= all(find["rule"] for find in finds)
        seen, took = [find["universes"] for find in finds], [find.get("took", 0) for find in finds]
        s = json.loads((ROOT / f"crates/sim/scenarios/{name}.json").read_text())
        size = f"{len(s['ops'])}, {s['nodes']}, {s['workers']}, {s['load']}"
        print(f"| {name} | {sum(seen) / hunts:.0f}, {max(seen)} | {sum(took) / hunts:.1f} s | {size} | "
              f"`{breaks[name]}` |", flush=True)
    return good


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("faults", nargs="*", help="only these")
    parser.add_argument("--quick", action="store_true", help="only check the texts and compile")
    parser.add_argument("--mutants", action="store_true", help="measure the twelve planted bugs")
    parser.add_argument("--seconds", type=int, default=60, help="length of a hunt [60]")
    parser.add_argument("--threads", type=int, default=4, help="for each hunt and each run of the tests [4]")
    parser.add_argument("--at-once", type=int, default=max(1, (os.cpu_count() or 1) // 8), help="faults at once")
    parser.add_argument("--folder", type=Path, default=ROOT / "target/faults", help="for the copy [target/faults]")
    args = parser.parse_args()
    if unknown := set(args.faults) - {f[0] for f in FAULTS}:
        parser.error(f"no such fault: {', '.join(sorted(unknown))}")

    folder = args.folder.resolve()
    if wrong := plant(folder, FAULTS):
        sys.exit("\n".join(wrong))
    if args.quick:
        cargo(folder, "check", "--examples")
        print(f"All {len(FAULTS)} faults can be planted, and the copy compiles.")
        return
    lab = Lab(cargo(folder, "test", "--no-run", "--release"), args.seconds, args.threads)
    # With some faults a test fills the memory without end. It has to fail then, and not to stop the whole computer.
    # This counts only memory that can be written to. A test with many threads reserves far more addresses than it uses.
    resource.setrlimit(resource.RLIMIT_DATA, (4 << 30, 4 << 30))
    if args.mutants:
        good = measure_mutants(lab, 20)
    else:
        good = judge(lab, [f for f in FAULTS if not args.faults or f[0] in args.faults], args.at_once)
    sys.exit(not good)


if __name__ == "__main__":
    main()
