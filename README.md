# Kintsugi

[![Tests](https://github.com/pyANSH/kintsugi/actions/workflows/ci.yml/badge.svg)](https://github.com/pyANSH/kintsugi/actions/workflows/ci.yml)

Kintsugi lets a long job of an AI agent survive a crash, a restart or a usage limit, without repeating a finished step.

![Animation: five porcelain bowls, each one a server, hold the same record as painted strokes. The leading bowl breaks to pieces. Another bowl takes the lead and the strokes go on in a new colour. The broken bowl is mended, with gold in its cracks, and gets the strokes that it missed.](docs/media/mend.webp)

Every bowl is a server, and every stroke of paint is an entry in the journal that they share. Break one, and the others
go on. Mend it, and it catches up. Kintsugi is the craft of mending porcelain with gold: the repair stays visible.

## What it does for you

An agent has to send 40 mails. The computer restarts while it sends number 23.

| | Without a journal | With Kintsugi |
|---|---|---|
| Mails 1 to 22 | A new session does not know about them and may send them again | Recorded as finished, with their results. The new session is told not to repeat them |
| Mail 23 | Nobody knows whether it went out | Recorded as *in doubt*. The outbox or the mail service is asked first, and then it is sent or skipped |
| Mails 24 to 40 | You find out by hand where to go on | The same command goes on here |

It works with [Claude Code](https://claude.com/claude-code) on a normal subscription. There is also a cluster with
example agents, in which you can break things, and a page in the browser that shows how it heals.

Claude Code has an answer of its own: `claude --continue` opens the old conversation again. In [our
measurements](docs/CLAUDE-CODE.md#measured) it also did every step exactly once after a crash, and mostly cost less than
Kintsugi. If you are there to type it, it is often enough. Kintsugi adds this: if a session dies, `kin run` starts the
next one without you, and with `--wait` it also goes on after a usage limit. If Claude sends a command again that may
have run already, alone or as a part of a longer one, it is held back once, whatever the model remembers. Only one
session at a time works on a job. Any new session can go on with it, in a cluster also from another machine.

## Try it

You need Linux, `git`, a C compiler and [Rust](https://rustup.rs) 1.91 or newer. All three ways start here:

```sh
git clone https://github.com/pyANSH/kintsugi && cd kintsugi
```

### 1. The page in the browser

This also needs [Node.js](https://nodejs.org), but no packages. Build the page and open `web/dist/kintsugi.html`, a
single file that needs no server.

```sh
rustup target add wasm32-unknown-unknown
cargo build -p kintsugi-wasm --profile wasm --target wasm32-unknown-unknown
node web/build.mjs
```

Tap a bowl to break it, tear the network, freeze a worker, or drag the time line to go back. *Plant a bug* takes a
safeguard out of the code and shows what goes wrong without it.

![The page. On the left are five bowls: one is broken and has a button Mend, two have gold seams, and one is the leader. On the right is a list of agents at work, and the text: Run 11 goes on. Worker 1 lost touch. Worker 2 carries on from step 1. Below is a time line with the moments of each break and repair.](docs/media/lab.webp)

### 2. A real cluster that you may break

Five nodes, three workers, and a bank and mail office that are made up. The answers of the model are made up too, so
this costs nothing and moves no real money.

```sh
cargo install --locked --path crates/node    # puts kin into ~/.cargo/bin
kin up                    # starts 9 processes on this computer
kin submit trip --wait    # books and pays a trip, for example "Porto to Tallinn for 7 nights, booked as t4"
kin status                # which node leads, and the pid of every process
```

Now run `kill -9` with the pid of the node that leads, and send another trip: the others choose a new leader, and this
trip is booked too. `kin up` starts what is missing, and `kin show 1` prints the journal of the first run.

If you have built the page, run `kin lab` in the folder of the repository to see this cluster in the browser. Open the
address that it prints: it ends with a key that is new at each start, and whoever has the key can do all that you can do
there. Breaking a bowl on that page is a real `kill -9`. End `kin lab` with Ctrl-C, and the cluster with `kin down`.

### 3. Claude Code on your subscription

You need Claude Code, logged in, and `kin`, installed as above. No API key is used. First a job that runs alone. This
makes a small command with an effect, and lets Claude call it ten times:

```sh
mkdir -p ~/kin-try && cd ~/kin-try
printf '#!/bin/sh\nsleep 1\necho "$1" >> sent.txt\n' > send && chmod +x send
kin run --key ten-mails -- "Run ./send mail-N once for each N from 1 to 10, one command at a time" \
    --allowedTools 'Bash(./send *)'
```

Stop it in the middle with Ctrl-C and give the last command again. The new session is told which mails are done, and to
look for the effect of one that was under way, here in `sent.txt`. For a real crash, delete `sent.txt` and start a new
job by changing the key to `ten-more`, since a finished job only prints its result again. In the middle, run
`kill -9 -- "-$(pgrep -f 'key ten-more')"` in a second terminal. It kills `kin` and its Claude together, as a power cut
does. The same command then waits up to a minute, to be sure that the old session is gone, and goes on. At a usage limit
`kin run` stops and says when to go on. With `--wait` it goes on by itself.

For a job in a chat, give every session of Claude Code the tools of the journal:

```sh
claude mcp add --scope user kintsugi -- kin mcp
```

Then end a request with "as a durable job with the key chat-1", and after a crash say "continue the job chat-1" in a new
session. [docs/CLAUDE-CODE.md](docs/CLAUDE-CODE.md) has the details: approvals, permissions, costs and limits.

## How it works

This is how a cluster would send the 40 mails. The example agent `refund` sends its one mail in this way, through a mail
service that is made up. [docs/DESIGN.md](docs/DESIGN.md) has the details.

```mermaid
sequenceDiagram
    participant A as Worker A
    participant J as Journal
    participant S as Mail service
    participant B as Worker B
    A->>J: begin step 23 (epoch 1)
    A->>S: send
    Note over A: kill -9
    Note over J: no sign of life from A, so step 23 is in doubt
    B->>J: take over the run (epoch 2)
    J-->>B: 1 to 22 are finished, 23 is in doubt
    B->>S: refuse step 23 from epoch 1. Did it happen?
    S-->>B: yes
    B->>J: step 23 is finished, begin step 24
```

- **Journal.** The intent is on the disk before a step begins, and the result after it. An agent keeps nothing else, so
  another worker can go on from the journal alone.
- **Epochs.** Each time a run gets a new worker, its epoch goes up. A worker that was frozen and wakes up has an old
  epoch and is refused. This does not depend on clocks.
- **Steps in doubt.** If a worker disappears between intent and result, nobody guesses. The service is asked, and it
  refuses the old worker from then on. A real mail service would need a function for that. Without one, a person
  decides. With Claude Code, the next session is told to look, for example into the outbox.
- **Raft.** In a cluster the journal is a replicated log, usually on 3, 5 or 7 nodes. An entry counts when a majority
  has it on disk. Claude Code uses a journal in `~/.local/share/kintsugi`, or in a cluster that `--home` names.

## What it promises, and what that costs

| Promise | Condition and cost |
|---|---|
| What was acknowledged is not lost | As long as a majority of the disks survive. The local folder has one disk |
| A finished step is never executed again | It has to be a step in the journal. Claude can send the same command again: `kin run` holds it back once, says what is finished, and lets it pass if Claude insists |
| A step with a key takes effect exactly once | The service must recognise the key. We promise "exactly once" for no other service |
| A step without a key takes effect at most once | It may have to wait for an answer: from the service, from Claude, or from you. A wrong answer means a step lost or done twice |
| A model answer in the journal is not paid for again | If the crash comes between the answer and the journal, it is asked and paid for again |

With `kin run`, the journal adds typically 10 ms before and 10 ms after each action. Without a crash it adds no requests
to the model, except one if Claude stops without saying that the job is done. After a crash, each command that is held
back costs one. With `kin mcp`, every step is a request, which more than doubled the price of a job of tiny steps. [Here
are the measurements.](docs/CLAUDE-CODE.md#measured)

What it does not do:

- It does not undo anything, and it does not see what happens inside a command.
- It is not needed when Claude only edits code. Git and `claude --continue` are enough there, and often cheaper.
- The agents of the cluster (`refund`, `trip`, `research`, `reader`) are examples. An agent of your own means changing
  the Rust code: there is no plugin system and no library for other languages.
- The nodes of a cluster cannot be changed while it exists, and a node that has lost its disk stays out.
- Nothing is encrypted. Nodes, workers and commands prove to each other that they know the token of the cluster, a file
  that only you can read, so other users of the computer cannot take part. But if a node is dead and one of them takes
  its port, they can read the requests that are still sent there. Keep a cluster on one computer or in a network that
  you trust. The journal is plain text, and a secret on a command line ends up in it.

## How it was tested

The code of Raft and the engine reads no clock and does no input or output by itself. So the same Raft and engine run in
the real cluster and in a simulator that loses messages, tears disk writes, and stops and freezes processes, with every
run repeatable from its seed. The simulator has its own disk, network and workers. Those of the real cluster are other
code, with tests of their own.

- **Tests:** about 400 for the Rust code and 39 for the page, all passing. One more needs `-- --ignored`: it compares
  the WebAssembly with the native build.
- **Hunts:** the last long one went through 1,124,561 random histories, 8,687 simulated hours. No rule was broken.
- **Planted bugs:** we took out twelve safeguards, one at a time. The simulator found every one, after 1 to 53 histories
  on average. Then we took 160 more pieces out of the core. A hunt of one minute found 85 of these faults, and only
  tests found another 72. The last three do no harm, as far as we can tell.
- **Real processes:** ten minutes of `kin torture` killed nodes 311 times and workers 160 times under load, and froze
  180 processes. The audit then matched all 1,075 payments and mails with the journals: none lost, none twice.
- **Real Claude Code:** 144 jobs of four or eight steps that each append a line to a file, with the model Haiku 5.5.
  Some ran undisturbed, the others were killed with `kill -9`: after a step, in the middle of one, or right after its
  effect. In all of them each line was written exactly once. Earlier versions made mistakes here, which the guide
  describes. The raw output is not in the repository.

[docs/BUGS-FOUND.md](docs/BUGS-FOUND.md) lists the bugs that we found in our own code. To repeat the tests:

```sh
cargo test --workspace --release
node --test web/test/*.mjs    # needs the page, built as above
kin hunt --minutes 1          # random histories in the simulator
kin torture --minutes 1       # real processes and kill -9, then an audit
cargo run --release -p kintsugi-node --features mutants -- hunt --mutant BlindRetry    # catches a planted bug
```

`python3 tests/faults.py` repeats the test with the 160 faults. With 8 threads it takes about 80 minutes.

`tests/e2e-claude.sh` repeats the test with real Claude Code. It takes about 500 short requests of your subscription.

## Folders

| Folder | What is in it |
|---|---|
| `crates/core` | Raft, the engine with the journal, and the agent trait |
| `crates/sim` | the simulator, the rules that it checks, the hunter, and the example agents |
| `crates/node` | the program `kin`: storage, network, workers, `kin run` and `kin mcp` |
| `crates/wasm`, `web` | the page: the simulator in WebAssembly, and what draws it |

## Requirements, status and licence

- **Tested** only on Linux on x86-64, with Rust 1.99 and 1.100, Node.js 24 and Claude Code 2.1.355. Older versions may
  work, and so may macOS, but nobody has tried. Windows does not work.
- **Young.** This is version 0.1. The format of the files may still change without a migration, so finish your open jobs
  before you update. All parts of a cluster must have the same version: run `kin down` before an update and `kin up`
  after it. Do not give it money or mails that you cannot afford to check.
- **Licence:** MIT, see [LICENSE](LICENSE). The two fonts in the page have the SIL Open Font License, see
  [web/src/fonts/OFL.txt](web/src/fonts/OFL.txt).
