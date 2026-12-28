# Kintsugi: design

A runtime for AI agents that heals. Agents run on it as journalled steps in a replicated log. Kill any worker, any
minority of nodes, cut the network, pull the power in the middle of a write: runs continue where they were, finished
steps are never repeated, model calls already journalled are never paid for again, and money moves once.

Kintsugi is the craft of mending broken porcelain with gold: the repair stays visible. In the lab every node is a bowl.
Kill it and it shatters. Restart it and it comes back with one more gold seam.

## Parts

| Crate | What it is | IO |
|---|---|---|
| `core` | Raft, the agent engine, the agent trait | none, no clock, no randomness of its own |
| `sim` | network, disks, workers, services, clients, faults, checkers, hunter, shrinker | none |
| `wasm` | the lab: many universes, rewind, fork; one JSON call in, JSON out | none |
| `node` | the real thing, binary `kin`: TCP, files, fsync, HTTP, MCP, workers, torture test | all of it |
| `web/` | the lab page, one self-contained HTML file | browser |

One rule makes this work: `core` does no IO, so **the Raft and the engine tested in the simulator are the ones that run
for real.** That is true for `core` and for the agents only. What is around them exists twice: the loop that does what
Raft asks for, the disk, the network, the workers and the services. A hunt says nothing about the real ones. They have
tests of their own in `crates/node`, and `kin torture`.

## Guarantees, and what they cost

1. An acknowledged submission is never lost while a majority of disks survive.
2. A finished step is immutable and never executed again.
3. `Keyed` steps take effect exactly once, because the service deduplicates on a key that is stable across attempts.
4. `AtMostOnce` steps take effect at most once. If the worker vanishes between intent and outcome the step is *in
   doubt*. The next worker calls the service's `fence(key, epoch)`: from then on the service refuses that step from
   older epochs, and it says whether the old attempt happened. Asking without fencing is not enough: the old worker may
   be frozen, not dead, and act later. A service that can do neither needs a person; the run can then wait until
   somebody sends the signal `resolve:<seq>:<attempt>`.
5. `Idempotent` steps (model calls) may run twice if a crash hits between the answer and its journalling. The tokens of
   the first answer are then lost. The simulator counts them as `tokens_respent`; a real cluster cannot know them.
6. Reads are linearizable (ReadIndex: the leader confirms a majority after the read arrived).
7. Leases only make takeover quick. Safety never depends on clocks; it depends on epochs.

"Exactly once" is never claimed for a service that offers neither keys nor fencing.

## Raft

Pre-vote, leader election, log replication with fast backtracking, commit only for entries of the current term, Noop on
election, ReadIndex, snapshots and compaction, leader steps down when it has not heard a majority for an election
timeout (check-quorum). A cluster has 1, 3, 5 or 7 nodes for as long as it exists: changing that live is not
implemented.

`Ready` is the boundary with the host, and it has two halves. `writes()` is what has to be on disk: snapshot, entries,
hard state. `written()` is how the host says that it is there, and only that hands out the rest: messages, the installed
snapshot, entries to apply, reads. After those comes `advance`. The call uses up the `Ready`, so a host that sends first
and writes later does not compile. This holds for all three hosts: the simulator, the node and the local store. It
cannot stop a host that calls `written()` without having written. `AckBeforeFsync` lives in the simulator and gets its
messages through a function that exists only with the feature `mutants`.

## Engine

Single deterministic `apply`. `BTreeMap` everywhere, no floats, no hashing with random state. Total: malformed or
hostile commands produce a reply, never a panic. Engine clock = max of all `now` seen. The host stamps with
`HostClock`: from what the engine has seen it goes on at normal speed, whatever its own clock says.

- **Sessions.** Last `seq` and reply per client. Same `seq`: stored reply, nothing applied; but if that reply let a
  worker act and its lease is over, `Fenced`. Lower: `StaleSeq`. Beyond the newest 1000, sessions idle for over an hour
  of engine time are dropped, always at the same log position on every replica. Time alone drops none, since it may
  jump.
- **Submission keys** outlive their runs by 7 days, and the newest 10,000 of them by any time, for the same reason.
- **Poll.** The run that has been ready longest, id as tie-break, among those of the agents the worker names (none:
  all). Grants lease, `epoch += 1`. A worker that polls again while its lease on a run is live gives that run back to
  Ready (it forgot, so it must have restarted).
- **Claim.** A poll for one named run: granted if it is Ready or held by the same worker. `Fenced` if another worker's
  lease stands, if it is over, or if it is not at the epoch given. `Parked` if it waits or is paused. A refused claim
  changes nothing.
- **Lease expiry** on `apply` of anything whose `now` has reached `until`: a `Started` step of kind `AtMostOnce` becomes
  `InDoubt`; other started steps stay `Started` and will be begun again; run becomes Ready; `takeovers` counts when the
  run is next assigned.
- **StepBegin.** Checks epoch, then journal: finished with the same name, kind and input: `Recorded`. Different:
  `Diverged` and the run fails. `InDoubt`: `InDoubt{key}`. Open step with a different seq, or a gap in seq: `Diverged`.
  An `AtMostOnce` step begun twice under one lease: the run goes back to Ready, reply `Parked`, and the step is settled
  under the next epoch. Otherwise journal the intent, `attempts += 1`, `Proceed`. Key is `r{run}/s{seq}`. A model step
  (`name` starts with `model:`) when the budget is used up: run becomes `Paused`, reply `Parked`.
- **StepEnd.** Epoch and Started state checked. `Err` with `retry_ms`: Backoff, run Waiting, reply `Parked`.
- **Waits** journal the step, release the lease, reply `Parked`, or `Recorded` when already satisfied (signal in the
  mailbox).
- **Finish** closes the run, and wakes the parent if no other child is open. **Cancel** closes the run and all its
  descendants. A later command from their workers is `Fenced`.

## Simulator

Event queue ordered by `(time, sequence number)`; one seeded `Rng` split per subsystem. `World: Clone`, so a checkpoint
is a clone and a fork is a clone. Actors: nodes (Raft, engine, disk), workers, clients and services. All of them talk
through the same network with latency, loss, duplication and reordering; only calls to services are never duplicated. A
nemesis disturbs them, and all it can do is emit `Op`s.

Simulated disk: writes sit in a cache until fsync completes; a crash drops them, or keeps a torn prefix that recovery
has to detect, or all of them although nobody was told. Workers hold no state that survives a crash, though one that
is started again may be told which run it had last. A paused worker resumes in the middle of what it was doing.

Agents in `crates/sim/src/agents.rs`, all as pure `Agent` functions:

- `refund`: model plans, look up order, model decides, over the limit a person approves (signal `approve`), bank
  transfer (Keyed), mail (AtMostOnce), finish.
- `research`: model splits the question, SpawnAll of up to three `reader` sub-agents, model writes the summary.
- `trip`: hold flight (Keyed), hold hotel (Keyed), pay (Keyed); a failure releases what was held, in reverse order.
- `reader`: search (Idempotent), model, sleep, model.

Model answers come from the service's own random stream, so asking twice gives different answers. That is what makes a
missing journal visible.

### Rules checked, all the time

The log and the nodes:

- `election_safety` one leader per term. `log_matching`. `leader_completeness`. `state_machine_safety` same digest at
  the same applied index on all nodes. `durability` acknowledged commits exist on a majority of disks.

What clients and workers are told:

- `read_linearizability` every read reflects each write acknowledged before it began.
- `submit_once` one run per key, and it is the job that was submitted; an acknowledged submit is never lost.
- `own_answer` whoever asks gets the answer that the log gave to this very request.
- `right_agent` a worker gets only runs of agents that it can run.

What a run holds. The checker brings a small model of each run forward from the commands in the log and the answers to
them, and compares the run with it (`crates/sim/src/check/runs.rs`):

- `recorded_as_told` the journal has the steps that were begun and nothing else. A finished step holds what its worker
  reported, the payload of a signal of that name that was sent to this run, or what became of its sub-agents, in the
  order in which they were asked for. A run ends with the result that was reported.
- `journal_immutable` a finished step stays as it is, and so does the end of a run.
- `effect_once` at most one effect per (run, step) at bank and mail. `effect_recorded` an effect's journalled result is
  the one the service gave. `money_conserved`.
- `request_once` a repeated request does nothing twice, and gets the same answer as the first time, unless the worker
  has lost the run since. No signal gets lost: the run keeps exactly those that were sent and not delivered yet, and
  does not wait for one that it has.
- `budget_kept` a run counts the tokens that were reported. It pauses when its budget is used up, and not before.
- `no_orphans` a run neither goes on nor ends while one of its sub-agents is open.

Who may act, and when:

- `go_ahead` a command from a worker counts only while that worker holds the run, and only then does the answer to a
  repeated request let it go on. `epoch_monotonic`.
- `lease_exclusive` a run stays with its worker for as long as the worker was promised, and changes hands only then.
- `timers_fire` and `sleep_lasts` a sleep, a timeout and the pause before the next attempt end when they are due,
  neither later nor earlier.

That work gets done:

- `convergence` once no fault is in the way any more, there is a leader, every submission gets its answer and all runs
  end, within a bound, and something gets done all the time until then. A minority that is down or cut off is no excuse,
  as long as one worker is up that can run everything. Once everybody is back, all nodes agree.

### Hunter

`kin hunt` runs random scenarios on eight threads (`--threads`), checks, and shrinks a failure by delta debugging over
ops, then over load, workers, nodes and times. Output: a `Scenario` as JSON that the lab can open and `kin replay` can
play. `crates/core/src/mutants.rs` has twelve bugs that can be planted, for `kin hunt --mutant` in a build with
`--features mutants`. The tests demand that the hunter finds each of them and that the correct build survives. The page
runs the same hunter in slices.
`tests/faults.py` takes 131 more safeguards out of a copy of the code, one at a time, and shows which of them the
hunter finds, which only a test finds, and which nobody finds.

- Every seed has its own mix of faults and hardly ever all of them (swarm testing), since one kind of fault can hide
  what another would show.
- Some bugs need a coincidence that chance does not bring. So most opponents watch the world and wait for a moment:
  a step that begins, a new leader, a vote that can be held back, a voter whom two candidates ask, an old entry that
  spreads without one of the new term (figure 8 of the Raft paper). They do not know which bug is
  planted, and the correct build faces the same ones.
- When the faults are over, about every fourth universe has to finish its work while a minority of the nodes stays down,
  with a single worker. The others come back after that.
- A hunt that has not played a single universe to its end is no success, and says so.
- The lowest seed that breaks a rule wins, so the answer does not depend on the number of threads.
- `crates/sim/scenarios` has the shrunk history of every mutant, and of every violation in the correct build. A
  test plays all. What was found is in [BUGS-FOUND.md](BUGS-FOUND.md).

## Lab (wasm)

Exports `kz_alloc(len) -> ptr`, `kz_free(ptr, len)`, `kz_call(ptr, len) -> u64` (`ptr << 32 | len` of the reply). JSON
in, JSON out, no wasm-bindgen. Every reply is `{"ok":..}` or `{"err":"text"}`. Calls:

| call | does |
|---|---|
| `{"call":"open","scenario":{..}}` | drops everything, opens universe 0 |
| `{"call":"advance","us":n}` | moves the shown universe on; at its recorded end it makes new history |
| `{"call":"view"}` | `View` of the shown universe at the cursor |
| `{"call":"act","op":{..}}` | does an op now; if the cursor is in the past, forks first |
| `{"call":"seek","at":t}` | moves the cursor, at most to the recorded end |
| `{"call":"fork"}` | copies the shown universe at the cursor and shows the copy |
| `{"call":"show","universe":id}` | switches; the cursor keeps its time if it can |
| `{"call":"tree"}` | `[{id, parent, forked_at, end, violations, ops:[TimedOp], marks:[{at,kind}]}]` |
| `{"call":"set_mutants","mutants":[..]}` | reopens universe 0 with these and the same seed |
| `{"call":"hunt","mutant":m,"seeds":n,"from":s,"budget":us}` | hunts, returns the shrunk `Scenario` and the violation, or none. With a `budget` of simulated time it may answer `{"going":universes}`; the same call again goes on |
| `{"call":"export"}` | the shown history as a `Scenario` |
| `{"call":"digest"}` | fingerprint of the shown history up to the cursor |

Rewinding restores the nearest checkpoint and replays the recorded ops. Checkpoints thin out with age to bound memory.

## Node

`kin node|worker|ledger|up|down|status|submit|runs|show|signal|torture|hunt|replay|mcp|hook|run|lab`. Storage:
append-only segments with length and CRC-32C per write, fsync, torn-tail recovery, snapshot written to a temporary file
then renamed. All of that goes through `files.rs`: in a debug build, and so in all tests, it panics if something is
called durable that was written, renamed or created without an fsync. Peers over TCP with length-prefixed postcard
frames. Clients over HTTP JSON; `GET /v1/live` streams `View` by server-sent events.

- `kin up` makes the data folders of a new cluster before its first node starts, and never again. An empty folder is
  from then on a lost disk, and its node does not vote. `up` and `down` take turns in a folder: only one of them runs at
  a time.
- `kin up` remembers how many workers there are and who answers their model steps. A plain `kin up` brings back what was
  there. Told something else, it replaces the workers that run.
- One task per node owns Raft and the engine, so nothing slow may run there. Snapshots and digests are made from a copy
  of the state on another thread; the copy shares all runs that do not change. The answer to a query shares its runs in
  the same way. That task takes them once the read is confirmed, and at most two other threads turn answers into JSON.
- A list of runs ends after 8 MiB or 1,000 runs, and the client asks for the rest. Each part is linearizable, but the
  later parts show a later moment. A single run is always sent whole. A `kin` that is older than this does not ask for
  the rest: it shows only the first part of a list of large runs.
- A node that is told to stop ends without waiting for a snapshot that it is writing. Its pid file and the lock of its
  folder are held until none of its threads can write any more. `kin down` kills a process that has not ended after 5 s.
- A snapshot is due after 10,000 entries, or after 64 MiB of log, or if half of the last snapshot is more than that,
  after that many bytes.
- What `kin up` writes is for its owner only: the token of the cluster, and logs and journals with all that the runs
  say.
- Nodes and the ledger want proof that a caller knows the token, also because step keys repeat in every cluster. **The
  token never travels**, since any user of the machine can listen on the port of a dead node. A request has an
  HMAC-SHA-256 with the token as the key, over who is meant (one node, or the ledger), method, path, a hash of the body,
  the time and a random number. It counts once, only there, and for a minute, so the clocks of two machines may differ
  by that much. The answer has one too, over that of the request. Without it a listener could play the leader, or hand
  out work.
- The two ends of a connection between nodes prove the same to each other before the first message, with a random number
  from each side and the ids of both nodes. The id of the cluster is only a name.
- `authorization: Bearer <token>` works too, for people with `curl`. It shows the token to whoever listens there, so use
  it only while the node lives.
- **Nothing is encrypted**, and messages between nodes have no proof of their own after the first frames. Whoever takes
  the port of a dead node can read the requests that come in, though not answer them, and can pass one on to the real
  node if that is back within the minute. Whoever can change what is on the network can do more. So a node refuses a
  peer address that other machines can reach, unless it is told `--trusted-network`.
- A request has at most 1 MiB. A step fails if its input takes more than half of that, or its answer nearly all of it,
  and the agent decides what that means: `trip` gives back what it held. The journal has a note in place of such an
  input.
- A peer or a client that says nothing is dropped after a few seconds, also in the middle of a request, so neither a cut
  network nor idle connections hold up a node for longer.
- The ledger ends when it cannot write, like a node, and the next `kin up` replaces it.

`kin torture` starts real processes, runs a workload against a ledger in a process of its own, kills nodes, workers
and the ledger with `kill -9` and freezes nodes and workers at random, and then audits the ledger line by line.

`kin lab` serves the lab page. Next to a cluster of `kin up` the page opens on that cluster instead of the simulation,
and the same gestures do real things: breaking a bowl is `kill -9` of the node, mending starts it again, freezing a
worker is SIGSTOP and waking it SIGCONT. A cut is `POST /v1/refuse` on every node that is up: a list of nodes whose
frames it throws away, both ways, until the next list or a restart. The page sends the `Op`s of the simulator to
`POST /v1/act`; whatever has no real counterpart is refused there and not offered by the page.

- Only processes that `kin up` started from this folder are signalled. The locked pid file proves that somebody lives,
  and names its pid, its start time, and the container and the boot of the machine in which these two mean anything.
- Other users of the machine can reach the port too. So the page, the stream and the actions want a key, which is new at
  each start and is in the address that `kin lab` prints. Without it there is only a short page that says so. The key is
  not in a cookie, since cookies go to all ports of a machine, and `Referrer-Policy` keeps it from other pages. It is in
  the history of your browser, and if another program opens the address for you, on the command line of that for a
  moment.
- An action also needs an `Origin` that equals the `Host`, and everything a `Host` that is this machine.
- Without a cluster the page is only the simulation, and needs no key.
- `/v1/act` answers 409 if a thing was not done, and 504 if nobody knows: a wish without an answer in time may be in the
  log of a leader and count later. The page never calls that a failure.
- A page of an earlier `kin lab` has a key that is of no use any more. It notices when the stream turns it away, and
  loads itself again, which shows where to find the new address.
- The page shows a burst slowly, entry by entry and step by step, in the order of the logs. It is then a few seconds
  behind, and says so.

## Claude Code on a subscription

No API key is needed anywhere. Claude Code is the agent and the worker at once. Two ways to journal what it does,
into the same kind of job:

- **Hooks**, `kin hook`, which `kin run` hands to `claude` in a settings file. Every tool call with an effect is a step
  of kind `AtMostOnce`: the intent before it, the outcome after it. The model does nothing for it, so it costs no
  request. The next session finds a recap in its context. A call that an earlier session made already, or died in, is
  held back once, since only the model can tell a blind repetition from a wanted one. The hook never keeps a session
  waiting for a store that is away. Subagents act side by side, but a run has one open step; so an action that begins
  while another is under way goes to a lane, a run of its own that is claimed together with the job.
- **Tools**, `kin mcp` (stdio): `claude mcp add kintsugi -- kin mcp`. The model names its steps and says what may be
  repeated.

Both use a local single-node store, one folder that survives reboots, or with `--home` a cluster. All projects of a
machine share it, so a job knows its goal and its folder, and a key that belongs to work in another folder is refused
before the job is taken. `kin run` takes a job from a living session only with `--take`. A person's session can ask for
more after `JOB DONE`: the journal has a note of both, and the job is closed when anybody else opens it.

The tools are few and have short descriptions, since they sit in the model's context:

| tool | does |
|---|---|
| `job_open {key, goal?, steps?}` | starts the job, which needs a goal, or resumes it: returns finished steps with their results, the step in doubt, and what is next. Same key, same job |
| `step_begin {job, name, input, kind?}` | records the intent. Answers "go", "already done" with the result, or "in doubt": check first |
| `step_end {job, step, ok, result?, next?}` | records the outcome, and begins the next step in the same request |
| `step_resolve {job, step, happened, result?}` | settles a step in doubt after checking the real world |
| `job_wait {job, for}` | waits for a person's approval or a time; survives restarts. Each session gets an answer once, and its next call is a new wait |
| `job_close {job, result, ok?, skip?}` | ends the job; `skip` if planned steps were not done |
| `jobs {}` | open jobs, for a fresh session that lost its memory |

The MCP server holds the lease and renews it while the session lives. When the process dies, the lease runs out after a
minute. `job_open` for the same key does not wait for that: it takes over at once, with a higher epoch, so an old
session that wakes up is fenced. Results over 4 KiB go to a file, and the journal keeps the beginning, the path and a
checksum.

`kin run --key K [--max-restarts N] -- "<goal>"` drives `claude -p` headless, on the login the CLI already has, and
starts it again after a crash until the job is closed. It never needs `ANTHROPIC_API_KEY`. It removes this and every
other variable that makes Claude Code use a key, a cloud or a gateway from the child's environment, so a forgotten one
cannot turn subscription work into API billing. Its hook looks for the same variables, which settings can bring back. A
worker with `--provider claude` removes them too, and leaves the settings of the user out. When the usage limit is
reached `kin run` stops, keeps the job open and says so, and the next start resumes; with `--wait` it waits and goes on
by itself.

`tests/e2e-claude.sh` tests this with real Claude Code on the subscription: jobs whose side effects are counted, the
session and `kin` killed with `kill -9` in the middle, and a new session. It fails unless every effect happened once and
the job is closed. A second session is not always cheaper than starting over; [CLAUDE-CODE.md](CLAUDE-CODE.md) has the
numbers.
