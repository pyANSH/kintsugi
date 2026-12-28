# Kintsugi with Claude Code

Kintsugi keeps a journal of what Claude Code does to the world. If the session dies, the usage limit hits or the laptop
runs dry, the next session is told what is finished and what was under way, and goes on. It works on your Claude
subscription; no API key is involved. There are two ways to use it:

| | `kin run`, `kin hook` | `kin mcp` |
|---|---|---|
| Who writes the journal | hooks that Claude Code runs before and after each tool call | the model, with tools |
| A step is | one command, file change or MCP call | whatever the model calls a step |
| Extra requests to the model | none without a crash, with [one exception](#measured). After a crash, one per command that is held back | one per step, two if the model does not use `next` |
| Good for | unattended jobs, and any session you start for one job | jobs you ask for in the middle of a session, with a plan, idempotency keys and approvals |

## Unattended: `kin run`

```sh
cargo install --locked --path crates/node    # puts kin into ~/.cargo/bin
kin run --key billing-move -- "Move the 40 customers in customers.csv to the new billing API, with ./move ID for each" \
    --permission-mode acceptEdits --allowedTools 'Bash(./move *)'
```

There is no daemon. The store appears in `~/.local/share/kintsugi` at the first use (`--data` moves it). Everything
after the goal goes to `claude`. Nobody is there to answer questions, so permissions must be given here or in your
settings. `acceptEdits` allows changes to files, but not commands: name those with `--allowedTools`. The session is told
these rules, because the same program by another path, or with an `echo` behind it, may need approval again. If Claude
cannot go on without another permission, `kin run` ends, says which, and the job stays open.

The hooks are handed to `claude` in a settings file of their own, together with any `--settings` of yours. None of your
files is changed. That file is gone when `kin run` ends, with Ctrl-C too. If `kin run` was killed, the next session with
hooks removes it.

`kin run` starts sessions until the job is closed, and prints the result. It gives up after five restarts in a row that
finished no step (`--max-restarts`). Claude closes the job by ending its last message with the line `JOB DONE`, or
`JOB FAILED: why`. If a session ends with neither, it is asked once, and then a new one starts. To go on after a crash
of everything, run the same command again.

All projects of a machine share the store, so a key names one job on the whole machine. `kin run` starts nothing if the
job with this key has another goal or belongs to another folder. That also holds for a job that is closed: the same
command prints its result again, and other work needs another key.

| Exit code | Meaning |
|---|---|
| 0 | the job is closed |
| 1 | the job failed, is still open after the last restart, or cannot go on without you. It says which |
| 75 | usage limit reached, without `--wait`. The job stays open; it says when to run the same command again |
| 130, 143 | stopped by Ctrl-C or SIGTERM, and the session with it. The job stays open |

It removes `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`, `CLAUDE_CODE_USE_BEDROCK` and their relatives from the environment
of `claude`. Before each session it asks `claude auth status`, and starts none if a key or a cloud such as Bedrock would
pay for it. Claude does not say everything there. So the hook that runs before the first request looks for the same
variables, and ends the session if any settings, those of the project too, brought a key, a cloud, or the address or
token of a gateway. So forgotten keys do not turn a subscription job into an API bill. If something has switched the
hooks off, `kin run` stops at the first answer.

If nobody reads its messages any more, as after `kin run .. 2>&1 | head`, the job goes on without them.

### Through a usage limit, without you

With `--wait`, a usage limit does not end `kin run`. It waits and goes on by itself: a minute and a half after the time
that Claude Code names, and every six hours before that, in case the limit is lifted early. If no time is named, or the
limit still stands when it should be over, it asks again after 5, 10, 20, 40, and then every 60 minutes. Waiting makes
no request to the model, and a refusal does not count as a restart.

`--background` does the same in a process of its own, so that you can close the terminal or the chat. It names the file
that it writes to. It does not survive a restart of the computer, but the job does: the same command goes on.

In a session with the tools below you can also say *let this job go on alone*, and Claude runs that command. If a
session has the job open, `kin run` waits until that session has ended, before each session that it starts and after
each approval. With `--take` it takes the job over at once, but only at its own start. The first wait of any kind ends
that right: whoever has the job open after an approval goes on with it.

While it waits it puts up with a store that is away and with a `kin` that was built again. Ctrl-Z stops it like any
program, and it closes the store first, so that other sessions are not locked out.

## What the next session is told

The next session has this in its context before its first request. `kin run` puts the same list into its prompt:

```text
This session goes on with the durable job `billing-move`.
Goal: Move the 40 customers in customers.csv to the new billing API, with ./move ID for each
Finished. Do none of it again, nor what led to it, except what FAILED:
./move 1001  # Move customer 1001: moved, new id c-77
./move 1002  # Move customer 1002: moved, new id c-78
IN DOUBT. How this ended was never recorded, so it may have happened or not:
./move 1003  # Move customer 1003 (begun 1 min ago)
Before anything else, look at what it would have changed: the file, the remote, the outbox. [..]
```

In doubt is also a command that went on in the background, because Claude wanted it so or because it passed its timeout:
the hooks never hear how it ended. If a command failed or is in doubt and had succeeded before, its line says that too.

The text is less than 10 KB, which is the most that Claude Code takes from a hook. The oldest actions are cut first,
what is in doubt has a part of its own, and the whole list goes to a file that the text names. After a compaction the
session gets it again.

If the old session wakes up, for example on a laptop that was asleep, its next action is refused and it ends. The epoch
of the job in the journal decides that, not a clock. What it had started already cannot be called back.

## The same command again

A new session may send what an earlier one sent. That is either a blind repetition or exactly what is wanted: `git push`
after new commits, or the payment once more. The command alone does not show which. So:

| The call | What happens |
|---|---|
| succeeded in an earlier session | held back once: Claude is told so, with the old result. If it sends it again, it runs |
| was under way when an earlier session died, or went on in the background | held back once: Claude is told to look first. If it sends it again, it runs |
| repeats such commands in other words | held back once: Claude is told which of them are finished and which are in doubt. If it sends it again, it runs |
| failed in an earlier session, or was made by this one | runs. This session has it in its context |
| `Write` of the same content to the same file | runs, since that changes nothing |

In other words means: in a chain or a loop, with other quotes, by another path to the program, in `bash -c`, or behind
`sudo` or `timeout`. The hook takes a Bash command apart, without running any of it, and compares the pieces. What only
the shell knows may be anything: `for n in 1 2 3; do ./send $n; done` may repeat `./send 2`. Commands that prepare
something, such as `git add` and `mkdir`, are no reason to ask as long as there is more in the line. The hook does not
look into scripts: `./send-all` is a new command, whatever it calls. A change to a file or a call of an MCP tool is
recognised only if it is the very same.

Refusing for good would break honest repetitions, and letting everything pass would leave the text above as the only
guard. Asking once costs a request, and only when a new session really repeats something. If a message has more calls
after the one that is held back, those wait too, because Claude meant them to happen in this order.

Commands that only look, or that build and test, are neither journalled nor held back: `ls`, `grep`, `git status`,
`cargo test` and some sixty others, as long as every part of the line is one of them, no output goes to a file, and
there is no option such as `git diff --output`, `rg --pre` or `cargo --config`, which can write a file of any name or
start another program. `--repeatable "make test"` adds one of yours. `--tools REGEX` replaces the list of tools, which
is Bash, PowerShell, Write, Edit, NotebookEdit and all MCP tools. The harmless commands are left out in any case.

## A session of your own with the hooks

```sh
claude --settings "$(kin hook --key billing-move --settings)"
```

The first action starts the job, and what you asked for until then becomes the goal. So a question at the start is no
job, unless Claude needs a command for it that is not on the list above. What you ask for later is added at your next
action. After a crash the same line starts a session that knows what was asked and what was done. Nothing is written to
your settings, so other sessions are not affected; to have it in one project always, put the output of
`kin hook --key K --settings` into `.claude/settings.local.json` there. The sessions of `kin run` are not affected by
that either, and a session that you start there with another key has two jobs. Give each piece of work its own key, and
use one session at a time per key: a second one takes the job over, and the first is stopped at its next action.

The job is done when Claude says `JOB DONE`. If you ask for more in the same session, or with `claude --continue`, it
goes on. As soon as another session or `kin run` opens such a job, it is closed for good. What a session does with the
key of a closed job, or of another folder, is not journalled, and you are told so once.

`kin mcp` may be there too. Its `job_wait` then waits for the job of the session. `job_open` with the key of the session
is answered by the hooks: the job is open already, and taking it over would shut the session out from its own job.

## The tools: `kin mcp`

```sh
claude mcp add --scope user kintsugi -- kin mcp
```

To stop Claude Code from asking about each call, allow `mcp__kintsugi` in `/permissions`. Then, in any session:

> Move the 40 customers in customers.csv to the new billing API. Make it a durable job with the key billing-move.

And after a crash, in a new session: *continue the job billing-move*. If you forgot the key: *which jobs are open?* If
the key names a job of another folder with another goal, `job_open` says so and does not take it. If the key is new, but
another session left a job open in this folder, the first `job_open` starts nothing. It names that job, in case it is
the work that Claude was given, and the second call starts the new one.

Claude calls `job_open`, then `step_begin`, acts, and calls `step_end`. With `next` in `step_end` it begins the next
step in the same call, which saves a request. For each step it says what may be done after a crash:

| Kind | Example | After a crash |
|---|---|---|
| `repeatable` | build, test, write a whole file | it is simply run again |
| `keyed` | a payment API that takes an idempotency key | run again with the same key, which the journal hands out; the service recognises it |
| `once` (default) | append, send, push | in doubt: Claude has to look at the real world, then call `step_resolve` |

If there is nothing to look at, such as a mail without an outbox, it should ask you. A wrong answer here is a step lost
or done twice.

For an approval Claude calls `job_wait`, in a session of `kin run` too, and shows you a command such as the following.
`kin run` prints it at once, with what Claude said. The approval is for the job: it gives Claude Code no permission.

```sh
kin signal --data '/home/me/.local/share/kintsugi' 3 approve:5 yes
```

The job waits for days if need be, without a session. `kin run` goes on by itself after your answer; otherwise start a
session and continue the job.

Your answer is for this one request. A session gets it once. If it calls `job_wait` for an approval after that, you are
asked again, under a new number. If the session ends before its next step, the next session gets the same answer, also
once. Waits for a time work in the same way: the next call waits anew.

An old yes must not approve something new, so in doubt you are asked twice. That happens if the call of `job_wait` was
cancelled just as your answer came, or if Claude took another step before it asked for the answer. One gap is left: if
`kin mcp` dies right after an answer and Claude opens the job again without its old handle, that looks like a new
session, which gets the answer once more. The answer names its request, such as `approve:5`, so that Claude can tell.

## In a cluster

The store in a folder dies with its disk. With `--home` the journal is in a cluster of `kin up` instead, and outlives
the loss of any minority of its nodes:

```sh
kin --home ~/cluster up
kin --home ~/cluster run --key billing-move -- "Move the 40 customers .."
claude mcp add kintsugi -- kin --home ~/cluster mcp
```

A running cluster is used only if `--home` or `$KIN_HOME` names it. The files that Claude edits are still on one
machine.

## When it is worth it

Use it when

- steps have effects outside the repository that must not happen twice: sending, paying, publishing, migrating, calling
  APIs
- the job is long enough to meet a usage limit, a reboot or a full context
- it runs unattended, or a person has to approve something in the middle, perhaps tomorrow

Plain Claude Code is enough when

- the work is editing code. Git already shows what is done, and doing an edit again does no harm
- you will be there after the crash. `claude --continue` brings back the whole conversation, often at a lower price than
  a new session with a recap. What it cannot tell you is whether the command that was running when it died took effect,
  and nothing stops a second session from doing the same work
- it is over in a few minutes

## Measured

`tests/e2e-claude.sh` runs real Claude Code on the subscription. *Tiny* is a job of eight steps that each append a line
to a file. *Heavy* has four steps, each with a report of 15 KB to read before it appends a line. Each job runs once
undisturbed and is killed with `kill -9`, `claude` and `kin` together, at three moments: after a step was finished, in
the middle of a command before its effect, and right after its effect but before its end.

Haiku 5.5 with Claude Code 2.1.355 in December 2026, without a personal `CLAUDE.md`. *Price* weighs all tokens as the
API does and counts them in thousands of fresh input tokens: output 5, cache write 2, cache read 0.1. A range is over
nine runs for `kin mcp` and `kin run`, and over two for the others.

| Tiny | no crash: requests | input tokens | price | after a crash: requests | price | lines after a crash |
|---|---|---|---|---|---|---|
| `claude`, then the same prompt | 9 | 307k | 51 to 52 | 9 | 47 to 48 | 4 or 5 of 8 **twice**, every time |
| `claude`, then `claude --continue` | the same | | | 6 to 7 | 26 to 32 | each once |
| `kin mcp` | 20 to 22 | 758k to 850k | 114 to 132 | 12 to 21 | 82 to 151 | each once |
| `kin run` | 9 | 304k to 305k | 47 to 48 | 4 to 12 | 31 to 71 | each once |

| Heavy | no crash: requests | input tokens | price | after a crash: requests | price | lines after a crash |
|---|---|---|---|---|---|---|
| `claude`, then the same prompt | 9 | 434k to 435k | 114 to 116 | 6 to 9 | 102 to 116 | 2 or 3 of 4 **twice**, every time |
| `claude`, then `claude --continue` | the same | | | 5 to 7 | 50 to 73 | each once |
| `kin mcp` | 12 to 20 | 614k to 1,048k | 150 to 199 | 8 to 19 | 91 to 223 | each once |
| `kin run` | 6 to 9 | 293k to 435k | 100 to 115 | 5 to 14 | 58 to 172 | each once |

What this says:

- All 144 jobs of `kin mcp` and `kin run` ended with each line exactly once, and closed. In one of them the script came
  too late to kill the session.
- Without a crash the hooks cost no request, and no more than runs differ by themselves. The exception is a session of
  `kin run` that ends without `JOB DONE`: it is asked once.
- The tools cost a lot when steps are tiny: more than twice the price, although `next` saves requests. In the heavy job
  it is about one and a half times the price. `next` helps less there, since the model must read before it knows the
  next step.
- Resuming is not cheap for jobs this small. A new session has no conversation, looks around first, and may pay more
  than a start from nothing. It pays off when finished steps were expensive, or must not happen twice.
- `claude --continue` did well every time, and mostly cost the least.

**The guard alone.** A new session is told what is finished, and that is mostly enough. `tests/e2e-claude.sh blind` cuts
this out of the prompt, so Claude begins again with the first line, and only the hooks can stop it. All 54 such jobs
ended with each line once: 107 finished commands were held back, and Claude sent none of them again. Before that, the
hook only said that the command had succeeded and how to send it again. Then one session of 58 did so, and a line was
there twice. Now the text says that it would happen a second time.

Earlier runs had more failures, and each led to a change:

- After a crash Claude sent two commands in one message. The first was held back, the second ran, and the order was
  wrong. Claude saw it and asked for a person. Now whatever follows a call that is held back waits too.
- With the tools, a session made up a key of its own, so there were two jobs for the same work. Once three lines were
  done again. Now `job_open` asks before it starts a second job in a folder. In the runs above that was needed six
  times, and each time Claude went on with the right job.
- A session was told that four commands were finished, and ran them again as one chain. No call like that was in the
  journal, so it was not held back. Now the pieces of a command are compared.
- Only `./append` was allowed. A session tried it with an `echo` behind it and by its full path, both were refused, and
  it gave up. Now `kin run` tells it what is allowed.

The raw output of all these runs is not in the repository. `tests/e2e-claude.sh` repeats the measurement.

## How fast the hook is

A hook is a process of its own, twice per action and once per request, so it must be quick. `tests/hook-speed.py`
measured this on a disk whose `fsync` takes 6.5 milliseconds:

| Median, 95th percentile in ms | before an action | after it | a harmless command |
|---|---|---|---|
| `kin run`, store in a folder | 10, 13 | 10, 12 | 2, 3 |
| the same after 300 actions | 11, 13 | 11, 13 | 2, 3 |
| cluster of 3 on this machine | 19, 24 | 20, 24 | 2, 3 |
| your own session, if no other process has the store open | 25, 31 | 25, 31 | 2, 3 |

One `fsync` is most of it: the intent is on the disk before the command starts. In the last case each hook opens the
store by itself, which takes three more. A `kin mcp` in any session of yours keeps it open and saves them.

If the store does not answer within 2 seconds (5 in a cluster, which may be choosing a leader), the call goes on without
a journal. You are told once, and the hook leaves the store alone for 30 seconds at a time. A broken journal never stops
a session, but what the session does meanwhile is missing from the recap. The hook notes this in a folder that only you
can write to, in `$XDG_RUNTIME_DIR` or in the temporary folder. If it cannot have one, it tries the store at every
action, and tells you every time.

## Limits

- **An action in doubt is settled by a look at the real world,** and it is a model that looks. Kintsugi makes sure that
  it is asked, not that it is right.
- **With `kin mcp` the journal has what the model puts into it.** It can act without `step_begin`, call something
  `repeatable` that is not, or open a job under another key than the one you gave. It is asked about that only if it is
  in the same folder as the job that it should have opened.
- The hooks see tool calls. They do not see what a command does inside, or how a command in the background ended.
- Killing `claude` does not always end what it was running, and `kill -9` on `kin run` leaves its `claude` at work; the
  next `kin run` therefore waits until that session has ended, or for a minute after a power cut. In a cluster, a
  session on another machine that has the hooks but not `kin mcp` counts as ended at most a minute after its last
  action.
- Subagents may work side by side under the hooks. With `kin mcp` a job does one step at a time, so they need a job
  each.
- Closing a job is final. Its journal is kept while it is among the last 1000 that ended. Its key stays taken
  after that too, for at least a week from the end and while it is among the next 10,000.
- The store is in plain text and, in a folder, readable by you alone. The hooks put commands and the ends of their
  output into it, so a secret on a command line ends up there. If you name a folder that exists, its own rights stay as
  they are, and others may see the names in it.
- Names and keys: 200 bytes. Goals and inputs: 8 KiB. Results over 4 KiB go to a file next to the store.
- Tested on Linux with Claude Code 2.1.355. macOS should work, Windows does not. All sessions must run the same version
  of `kin`; after an upgrade, end the old ones.
