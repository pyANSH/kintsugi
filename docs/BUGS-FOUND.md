# Bugs found in our own code

Each entry says what was wrong, how it showed, and what fixed it. In brackets is the test that keeps it away. Most of
these tests were also run against the code before the fix, and failed there. That older code is not in this repository.

Three things found them: the simulator, attacks on one part at a time, and ordinary tests. The simulator found no bug in
Raft or the engine. Those had been found before, by the attacks and by the tests in `crates/core/tests`. What the long
hunts did find were mistakes in the simulator itself and in its checkers. After those were repaired, a hunt of 25
minutes on 10 threads went through 1,124,561 universes, 8,687 hours of simulated time, and no rule was broken.

## Raft

- **A healthy cluster could elect for ever.** A leader that hears no majority for an election timeout steps down. With a
  heartbeat interval longer than half of that timeout, a leader without any fault gave up before the answers came. Terms
  went up, and nothing was ever decided. `Raft::new` now limits the interval to half the timeout.
  [`no_choice_of_timers_keeps_a_healthy_cluster_electing`]
- **A replaced leader could answer a read with old data.** A leader numbers its messages in rounds that start again with
  each term, and a read waits until a majority has answered a later round. A follower that refused a message from an
  earlier term answered with its new term and the old round number. If that node led again, the answer confirmed a round
  that it had not even sent yet. A refusal of an old term now carries round 0, which confirms nothing.
  [`a_refusal_of_an_old_term_does_not_confirm_a_read_of_the_new_one`]
- **A slow link never got a snapshot through.** The leader sent another copy after every election timeout, and it
  dropped the log behind each new snapshot. If the transfer took longer than that, the follower received only outdated
  copies. The wait now doubles with each copy, and the leader keeps the entries that a follower still needs, up to a
  limit. [`one_snapshot_is_enough_however_slow_the_link_and_however_often_the_leader_compacts`,
  `a_snapshot_that_outlasts_its_leader_still_counts`]
- **The first repair of that had a bug too.** The doubled wait had no limit and was remembered. After some lost
  snapshots, a cluster that needed this follower stood still for a long time. The wait now ends at eight election
  timeouts. [`the_wait_after_many_lost_snapshots_is_bounded`,
  `a_long_pause_does_not_make_the_next_lost_snapshot_expensive`]
- **A disk that had lost data was never filled again.** The leader refused to go back behind what the follower had once
  confirmed, so the two disagreed for ever. The leader now forgets the old confirmation and starts over.
  [`a_disk_that_lost_what_it_promised_is_filled_again`]
- **One surplus entry cost a whole term of traffic.** Where two logs differed, the leader went back to the start of the
  term: 1,002 entries were sent for the 2 that were missing. It now tries the last entry of the shared term first.
  [`one_surplus_entry_does_not_cost_the_whole_term_before_it`]

## Engine

- **A worker without the job could be told to go ahead.** The answer to "may I begin this step?" got lost, the run was
  cancelled, and the repeated question got the stored answer: yes. The worker could then pay for a cancelled run. An
  answer that lets a worker act now counts only while its lease stands.
  [`a_repeated_begin_is_not_let_go_after_a_cancel`, `a_repeated_permission_ends_with_its_lease`]
- **A late answer settled the wrong attempt.** A person who says "no, that mail did not go out" means one attempt. The
  signal named only the step, so a slow second "no" could settle the next attempt, which did go out. The signal now
  names the attempt, and is accepted only while that one is in doubt. [`an_answer_settles_only_the_attempt_it_is_about`]
- **An old submission could run twice.** When a closed run was dropped to save memory, its key was forgotten with it,
  and the same submission started a second run. A key now outlives its run by a week.
  [`a_key_names_its_run_long_after_the_run_was_dropped`]
- **A run with many sub-agents pushed out its own root.** Closed sub-agents and submissions shared one limit. They are
  counted apart now. [`a_wide_tree_pushes_out_neither_its_root_nor_other_submissions`]
- **Some runs never got their turn.** Workers got the oldest ready run, so one that kept crashing its worker, or took
  many short naps, was always first. The queue is now in the order in which runs became ready.
  [`runs_that_keep_crashing_their_workers_do_not_starve_the_others`,
  `a_run_that_naps_all_the_time_does_not_starve_the_others`]
- **A `budget` signal could get lost.** It raised the budget, but did not reach a run that was waiting for a signal of
  that name. The first repair still lost one that came before the wait. [`an_awaited_budget_signal_is_delivered`,
  `a_budget_signal_that_comes_before_the_await_is_kept`]
- **A jump of the clock made requests count twice.** Clients were forgotten after some idle time. When a clock was wrong
  or the machine had slept, that was all of them at once, and a repeated request was applied again. The newest 1,000
  clients are now remembered however long they are idle. [`a_jump_in_time_does_not_apply_a_request_twice`]
- **A leader whose clock was late stopped all timers.** Engine time never goes back, so no lease ended until the late
  clock had caught up. The first repair added the largest difference ever seen, and jumped ahead for good when the clock
  was put right. Now `HostClock` goes on from the engine's time at normal speed.
  [`a_leader_whose_clock_is_late_does_not_stop_the_leases`,
  `a_clock_that_is_put_right_neither_stops_time_nor_makes_it_jump`]

## The cluster on real machines

- **A node that had lost its disk could vote again.** If the first `kin up` was cut short, the next one still took every
  empty folder for a new node. A node without its memory that votes can undo what was acknowledged. All data folders are
  now made before the first node starts, and an empty one after that is a lost disk.
  [`a_node_without_its_disk_stays_out_even_if_the_first_start_was_cut_short`,
  `data_of_a_node_that_ran_counts_without_the_mark_of_a_finished_start`]
- **Connections that said nothing shut everybody else out.** They used up all file descriptors, and then the node could
  not write its snapshot and ended. Silent connections are now closed after a few seconds.
  [`silent_connections_do_not_shut_everybody_else_out`]
- **A step that was too large ran for ever.** The journal refused it, the worker gave up its lease, and the next worker
  did the same again. What the run had reserved was never given back. The step now fails, and the agent can clean up.
  [`what_is_too_large_for_the_journal_fails_and_the_money_comes_back`,
  `a_run_with_a_note_in_its_journal_can_be_taken_over`]
- **A frozen minority blocked the commands.** `kin submit` asked the nodes one after another and ran out of time at a
  frozen one. [`commands_work_while_a_minority_is_frozen`]
- **An unanswered `kin submit` could not be repeated safely.** It did not say which key it had made up, so trying again
  meant a second run. It now prints the key. [`a_submission_without_an_answer_can_be_repeated_safely`]
- **A used key hid another job.** `kin submit` said "was there already" even if the key belonged to a different job.
  That is an error now. [`a_key_that_names_another_job_is_refused`]
- **`kin up` and `kin down` got in each other's way.** Two at once could fail, or leave processes that nobody knew of.
  They now take turns. [`two_starts_at_once_make_one_cluster`, `a_start_during_a_stop_loses_track_of_nobody`]
- **`kin up` left half a cluster behind** if a port was taken, and could move into the ports of another cluster. It now
  looks at all ports before it starts anything.
  [`a_taken_port_is_named_before_anything_starts_and_another_can_be_chosen`,
  `a_cluster_does_not_move_into_the_ports_of_another`]
- **Processes that should have gone stayed.** A ledger with a full disk went on without being able to write, a process
  that was just dying counted as running, and a killed `kin torture` left its processes behind.
  [`a_ledger_that_cannot_write_ends_and_the_next_start_replaces_it`, `a_process_that_was_dying_is_replaced`,
  `torture_takes_its_processes_along`]
- **A lost leader could stop a cluster with much state for minutes.** Each question about the status of a node hashed
  its whole state, on the one task that also runs Raft. Without a leader everybody asks everybody, so heartbeats and
  votes came too late, again and again. The digest is now made only for those who ask for it, on another thread.
  Snapshots are written there too. [`a_large_log_is_folded_early_and_a_large_state_holds_nobody_up`,
  `the_log_goes_on_while_a_snapshot_is_written`]
- **A list of large runs could cost a leader its place.** A question about runs was answered with a copy of them, made
  on the one task that also runs Raft. With 400 runs of 700 KB, four `kin runs --limit 2000` at once kept that task busy
  for up to 0.7 s, and the followers elected another leader. The answer now shares the runs with the state, and two more
  threads turn it into JSON. A list also ends after 8 MiB, and the client asks for the rest. Now the leader stays, also
  with twelve lists at once, and its own status never took longer than 31 ms.
  [`a_leader_goes_on_while_it_lists_large_runs`, `a_long_list_ends_early_and_goes_on_where_it_ended`,
  `what_was_found_shares_the_runs_and_stays_as_it_was`]
- **Two nodes could write in one folder.** A node that was told to stop gave up its pid file and the lock of its folder,
  and only then waited for the thread that still wrote a snapshot. With a slow disk or a large state, `kin up` started
  the next node meanwhile. Both used the same temporary file, and the new node ended when the old one took it away. Now
  the thread that writes the snapshot shares the lock, the pid file is held until the process has ended, and a node
  that stops leaves its snapshot unfinished. [`a_node_keeps_its_locks_for_as_long_as_it_can_write`,
  `a_directory_is_in_use_until_its_snapshot_is_written`]
- **A power cut could take the whole folder of a new store.** The name of a new folder is in the folder above it, and
  that one needs an fsync too. Only the last folder of the path got it. For the local store in `~/.local/share/kintsugi`
  that was the folder `store`, but not `kintsugi` itself. So a power cut soon after the first start could, on some file
  systems, remove everything that had been acknowledged. Now a store syncs all folders above it before it takes its
  first entry. We found this while we made the check for a forgotten fsync, and have not seen it happen.
  [`a_new_folder_is_durable_with_those_above_it`]
- **Large requests filled the memory.** The log was folded into a snapshot every 10,000 entries, however large they
  were, so it could grow to gigabytes. Now bytes count as well.
  [`a_large_log_is_folded_early_and_a_large_state_holds_nobody_up`, `bytes_are_counted_from_the_newest_snapshot`]
- **`kin down` could kill strangers.** If the cluster ran in a container that shares the folder, the number in the pid
  file was that of somebody else outside. The file now says where its number is valid.
  [`processes_in_another_container_are_not_mistaken_for_ours`]
- **`kin up` brought back the wrong worker.** After a crash, a worker that had used a real model was replaced by one
  with canned answers, and those went into the journals of real runs. The folder now remembers which model the workers
  use. [`workers_come_back_as_they_were_and_change_when_told`]
- **A worker could get lost.** One `kin up` deleted a stale pid file while a process of another one, just killed, was
  about to lock it. That process then ran on behind a file without a name.
  [`whoever_claims_a_pid_file_can_be_found_by_it`]
- **A clock that was wrong for a second freed submission keys.** Those of dropped runs were forgotten after a week, and
  repeating such a submission booked again. The newest 10,000 keys are now kept whatever the clock says.
  [`a_jump_in_time_does_not_free_a_key`]
- **Half a request kept its connection for ever**, and 512 of them blocked the API. The body now has a time limit like
  the head. [`half_a_request_does_not_keep_its_place`]
- **Idle workers waited more than 20 s for a frozen leader** that could not answer them. A request for work now ends
  after 2 s, and the next one finds the new leader. [`idle_workers_soon_leave_a_leader_that_is_frozen`]
- **The id of the cluster was readable by everybody on the machine**, and at that time it was enough to write into the
  log. [`files_are_for_the_owner_only`]
- **Whoever listened on the port of a dead node was given the token and the id of the cluster.** Any user of the machine
  can do that after a `kill -9`. The node that led sent the id, `kin status` sent the token, and with one of them a
  stranger could write into the log. A false answer was believed as well: a listener could say that a job was submitted,
  or a payment made. Requests, answers and connections between nodes now carry a proof that the sender knows the token,
  and never the token itself. [`whoever_listens_for_a_dead_node_is_not_given_the_token`,
  `the_id_of_the_cluster_does_not_make_a_peer`, `a_stranger_is_not_taken_for_the_ledger`,
  `the_proof_of_another_does_not_count`, `a_request_counts_once_and_only_where_it_was_meant_to_go`]
- **A stranger on the port of one dead node could end all workers.** If the other nodes were down as well for a moment,
  his answer "wrong token" counted for the whole cluster, and a worker that is refused ends. Now all nodes have to say
  it. [`a_stranger_who_turns_us_away_does_not_speak_for_the_cluster`]
- **Every user of the machine could watch and break a cluster while `kin lab` ran.** The page had the secret for its
  buttons in it and was given to everybody, and the stream of all runs had no lock at all. `kin lab` now prints an
  address with a key that is new at each start, and shows nothing without it.
  [`without_the_key_nobody_sees_or_does_anything`]
- **`kin up` promised too much and gave up too late.** It called a start a success although the ledger had refused its
  file, and it kept ports for good on which nobody may listen.
  [`a_ledger_that_refuses_its_file_is_not_called_a_success`, `ports_that_can_never_work_are_not_kept`]
- **`kin up` said that a node which runs does not come up.** A node of another version of `kin`, or with another token,
  turns `kin up` away. It waited 20 s for that node and then quoted its last words, which were fine. It now says at once
  what is wrong, and that `kin down` and then `kin up` help after an update.
  [`a_cluster_that_turns_kin_up_away_is_told_apart_from_one_that_is_down`]
- **A frozen node made `kin up` wait 20 s and say the wrong thing.** After `kill -STOP` it said that the node does not
  come up, with the last line of its log, which was fine. It now says at once that the node is frozen, and which command
  wakes it. [`a_frozen_node_is_told_apart_from_one_that_does_not_come_up`]
- **The page gave people the wrong deadline.** After a clock had been ahead and was put right, a cluster goes on from
  the later time, and its deadlines follow that. The page counted from the clock on the wall. With a clock that had been
  600 s ahead, it said "Decide within 716 s" about a question that is open for 120 s. Each node now tells its time, and
  the page goes by that of the leader. [`a_deadline_is_shown_by_the_clock_that_ends_it`]
- **With nodes of the version before that, the deadline was more than fifty years away.** They do not tell their time,
  and a new `kin lab` took that for the year 1970. For such a node the clock on the wall counts again.
  [`a_node_that_does_not_tell_its_time_goes_by_the_wall`]
- **Commands left people guessing.** `kin submit --wait` said nothing about a paused run and took an outage for a
  failure. `kin show 2` never mentioned that another run had the key `2`. `kin runs | head` panicked.
  [`a_submission_that_waits_says_what_for_and_outlasts_an_outage`, `a_key_that_looks_like_an_id_is_told_apart`,
  `a_reader_who_has_seen_enough_is_no_reason_to_panic`]
- **A healthy cluster seemed to fail.** Without an input, `kin submit trip` made up a trip as the simulator does, and
  there two of ten cost more than the traveller has. Whoever followed the README killed the leader, sent a trip and read
  "insufficient funds". The button of the page did the same next to a real cluster. The trips that both make up can now
  all be paid. The simulator keeps its mix. [`a_trip_without_an_input_can_be_paid`, `a_trip_from_the_page_can_be_paid`]
- **`kin hunt --mutant` named a next command that failed.** It said `kin replay found.json`, but the installed `kin` has
  no planted bugs and refuses such a file. It now prints the whole `cargo` command.
  [`a_planted_bug_is_caught_or_not_in_this_build`]
- **A process ended when nobody read its messages any more.** `println!` and `eprintln!` panic when the other end of the
  pipe is gone. So `kin run .. 2>&1 | head -2` killed its session in the middle of the work, a worker, a node, a lab or
  a torture did not start, and a hunt ended without the file with its find. All of them now go on in silence. `claude`
  wrote its warnings to the same pipe and ended at the first one, so `kin run` now passes them on. Only commands that
  have nothing left to do but print still end there. [`kin_run_goes_on_when_nobody_reads_what_it_says`,
  `a_reader_who_is_gone_does_not_end_what_runs_long`, `a_hunt_goes_on_when_nobody_reads_what_it_says`,
  `torture_takes_its_processes_along`]
- **A worker with `--provider claude` could bill a cloud account.** It took two names of keys out of the environment of
  `claude`, `kin run` took more, and its hook looked for a third set. So `CLAUDE_CODE_USE_BEDROCK` and
  `ANTHROPIC_BASE_URL` reached the `claude` of the worker, and a gateway in the settings of a project got past the hook,
  which on the other hand stopped a session for `CLAUDE_CODE_USE_POWERSHELL_TOOL`. There is one list now, and a worker
  asks `claude` which login it would use before it gives it a question, as `kin run` does before a session.
  [`a_worker_with_claude_uses_the_subscription_or_nothing`, `kin_run_starts_nothing_that_is_not_the_subscription`,
  `what_costs_money_is_told_from_what_sounds_like_it`]
- **That question had no answer sometimes, and the worker went on.** If `claude auth status` took more than 20 s or was
  an unknown command, the worker took the login for a subscription, for as long as it lived. `kin run` may do so, since
  its session then says whether it uses an API key. The answer to a single question does not say that. The worker now
  asks nothing until it knows, and its step says why. It also looks before every question and not only before the first
  one, since a person can log in with something else meanwhile.
  [`a_worker_with_claude_uses_the_subscription_or_nothing`]
- **Another user could send the login of that worker elsewhere.** The worker started `claude` in the shared temporary
  folder, and Claude Code takes settings from the folder it is in, with `--safe-mode` too. A file
  `/tmp/.claude/settings.json` with an `ANTHROPIC_BASE_URL` was enough: a request with the key of the test went to that
  address. `claude` now starts in a folder that only its user can write to.
  [`a_worker_with_claude_uses_the_subscription_or_nothing`, `only_a_folder_that_is_ours_alone_is_our_own`]
- **A gateway in the settings of the user got past that guard too.** `claude auth status` calls the token of a gateway
  a login of the subscription. With `kin run` a hook looks for it, but a worker starts `claude` in safe mode, which has
  no hooks. With an address and a token in the settings, the question went to that address. The worker now leaves the
  settings of the user out. [`a_worker_with_claude_uses_the_subscription_or_nothing`]
- **After an upgrade a running `kin lab` could break a node and not mend it.** It looked for its program under a name
  that now belonged to another file. [`a_lab_whose_program_was_replaced_can_still_mend`]
- **The printed command for an approval could reach another cluster.** `kin --home X submit refund --wait` printed
  `kin signal 3 approve yes`, without the `--home`. Typed like that, it went to run 3 of the default cluster, or of the
  store of Claude Code. The command now always names its cluster.
  [`a_submission_that_waits_says_what_for_and_outlasts_an_outage`]

## Claude Code sessions and the page

- **A lease that had run out still showed.** A sleeping machine does not wake up for a timer, so the first question to
  the local store afterwards saw a lease of the past. The store now looks at the clock before it answers.
  [`a_session_that_overslept_its_lease_goes_on_if_nobody_else_came`]
- **`kin run` could start one session after the other without end.** When a session has ended, `kin run` cuts its
  lease short, so that the next one need not wait. A millisecond was left, and a cluster only notices the end of a
  lease at the next tick of its leader. `kin run` looked before that, took what was left of its own session for a
  stranger at work, and did not count the next start, so `--max-restarts` had no effect. With one machine this took a
  very fast disk. It showed when the tests ran on a disk in memory. The lease now ends at once, and `kin run` waits
  until that has been noticed. [`kin_run_counts_its_restarts_in_a_cluster_too`,
  `kin_run_starts_again_until_the_job_is_closed`]
- **Another user could switch the journal off without a word.** While the store does not answer, a hook leaves it alone,
  and a file in the shared temporary folder said so. Its name had the id of the session, which everybody can read on the
  command line of `kin run`, and nobody asked who had made the file. Somebody who touched it again and again could
  make a session act without a journal, and the next session would have done all of it again. The file is now in a
  folder that counts only if it is no link, belongs to the user, and nobody else can write to it. Without such a
  folder the hook tries the store every time and warns every time. [`nobody_else_can_switch_the_journal_off`,
  `a_hook_without_a_folder_of_its_own_tries_and_warns_every_time`, `only_a_folder_that_is_ours_alone_is_our_own`]
- **`kin run --take` took a job from a session at work.** The right to take the job was meant for the start, but it
  outlasted a wait for an approval, however long that was. Then `kin run` took the job from the session that had been
  asked and had gone on. The first wait of any kind now ends that right.
  [`the_right_to_take_a_job_ends_with_the_first_wait`]
- **One odd variable blinded the hook.** A variable that is not UTF-8 made it panic before it had looked for one that
  costs money. Claude Code goes on after such a failure, so the last guard against an API bill was gone.
  [`a_variable_that_is_not_utf_8_does_not_blind_the_hook`]
- **Two sessions were both told that they had started a job.** They had opened the same new key at the same moment, and
  only the plan of the first one counted. The second is now told that the job exists. There is no test for this one.
- **One yes approved everything that was asked after it.** `job_wait` took the last step of the job for the wait that it
  was asked about, and nothing remembered that the session had been told how it ended. Harmless commands are not
  journalled, so if Claude looked around and then asked for a second approval, it got the first yes at once, and nobody
  was asked. A no came back in the same way after a change of plan, and "wait 30 minutes, look, wait again" did not
  wait. A test even demanded this for times. The job now keeps which session was told, and the next call is a new
  request with a new number. A new session is told once too, and its recap no longer gives the answer away before that.
  [`an_answer_approves_only_what_was_asked`, `the_next_session_gets_the_answer_too_and_also_once`,
  `an_answer_counts_once_next_to_the_hooks_too`, `kin_run_brings_an_answer_to_the_next_session_once`,
  `waits_survive_and_an_answer_counts_once`]
- **An open `job_wait` could miss its answer.** It looked at the last step of the job. If a subagent acted right after
  the answer had come, that was another step, and the call stayed open for the rest of its 280 seconds and then said
  that the job was still waiting. It now looks at the step that it waits for.
  [`an_answer_counts_once_next_to_the_hooks_too`]
- **A yes was lost when the person also wrote it in the chat.** With the hooks and `kin mcp` in one session, Claude
  asks for approval and ends its turn. The person approves with the command and writes "I said yes, go on". If Claude
  then calls `job_open`, as the text about the wait suggests, the hooks refuse that and record what the person wrote.
  This record was now the last step of the job, so `job_wait` asked for a new approval, and could do so each time.
  What the person wrote no longer counts as something that was done after the answer.
  [`an_answer_is_not_lost_when_the_person_says_so_in_the_chat`]
- **Two sessions could have the same handle.** A handle is the number of the job and its epoch, but the epoch of a job
  that waits for a person stays, whoever opens it. A new session of a person that came during the wait was taken for
  the one before it: a command that the old one had finished was not held back, and after the answer `kin mcp` could
  write the new epoch into the file of the old session, so the hooks stopped the new one as if it had lost its job. A
  session that opens a waiting job now gets a handle with a number of its own.
  [`a_session_that_comes_while_the_job_waits_is_not_taken_for_the_last_one`]
- **A finished action could be recorded as failed.** If the store was away when an action ended, its end was lost. If
  the store was back before the message with that action was through, the hook at the end of the message recorded every
  open action as failed, because Claude Code does not say there which one succeeded. The next session is told that it
  may repeat what failed. A hook that cannot record an end now keeps it in a file, and the end of a later message
  brings it. [`an_action_whose_end_got_lost_has_not_failed`]
- **A command that was to be held back could run.** The hook made a file, so that the rest of the message waits too. If
  it could not make that file, it reported a broken journal and let the command go. Now the command is held back in any
  case. [`a_call_is_held_back_even_if_that_cannot_be_noted`]
- **Claude began a job again after an approval.** The first session had done step a and asked for a yes to step b, and
  died. The next one was told that a is finished and that the answer is there. In a test with Haiku 5.5 it did a again:
  it was held back, sent it once more, and by then the answer no longer counted, so the person was asked twice. The
  texts now say that what is finished counts for the goal, and that the answer comes before any other action. After
  that it went right in the one time that we repeated it. This is a model, so it is no proof.
  [`kin_run_brings_an_answer_to_the_next_session_once`]
- **A key that begins with a dash blocked the whole session.** `kin hook --key=-x --settings` printed settings with
  which the hook could not start, and Claude Code takes that for a no to every prompt and call. The value is now joined
  to its option. A key that no job can have is refused at once. [`a_key_that_looks_like_an_option_works`]
- **A job with the key `job 2, lane 1` was taken for a part of job 2.** Actions side by side go to runs with such keys.
  The first one in job 2 took the other job from its session, for a year. Such a key is now refused.
  [`a_job_cannot_have_the_key_of_a_lane`]
- **An action could still be recorded as failed on a full disk.** The file with the ends that the journal did not take
  was in the temporary folder, which is often on the same disk. An end that did not fit was lost, and a half line took
  the next end with it. If the disk had room again before the message was through, both actions were recorded as failed,
  and the next session was allowed to repeat them. Now each end has a file of its own. If the file is there without its
  text, the action is in doubt. The file is deleted when the journal has been told.
  [`an_action_whose_end_could_be_kept_nowhere_is_in_doubt`]
- **An end that had been kept was not looked at.** Only the end of a later message brought it. If the session was
  resumed before that, or said that the job is done, the action was recorded as one that nobody knows the outcome of.
  [`an_end_that_was_kept_counts_before_an_action_is_given_up_as_unknown`]
- **A session stopped itself on a full disk.** After a minute without an action, the next hook takes the lease again and
  writes the new epoch into the file of the session. If only that failed, every later hook found an epoch that it did
  not know, and ended the session with "Another session has taken over this job". The same happened to a session that
  was resumed. The hook now makes sure that there is room before it takes the lease.
  [`a_session_does_not_take_its_job_from_itself_when_the_disk_is_full`,
  `a_session_that_goes_on_with_a_full_disk_keeps_its_job`]
- **A session could stop itself because the store was slow.** If the time of a hook was up just after it had asked for a
  new lease, the store still gave the lease, but the new epoch never came into the file of the session. The next hook
  took it for the epoch of somebody else and ended the session. Now the lease has a name, and the hook writes the name
  and the epoch down before it asks. [`a_session_knows_a_lease_that_it_took_without_saying_so`]
- **The first long result of a job in a cluster was not safe from a power cut.** Such a result is a file in the folder
  `jobs/results`, and the journal names it. If `jobs` was new too, its name in the folder of the cluster got no fsync.
  The check for a forgotten fsync found it: in a debug build `kin mcp` panicked. We have not seen a file get lost.
  [`a_long_result_is_durable_with_the_folders_above_it`]
- **A session did four finished commands again, in one line.** The guard compared whole calls only. In a measurement
  with Haiku 5.5, the new session had been told that lines 1 to 4 were finished. It wrote them once more, as
  `./append line-1 && ./append line-2 && ..`, and no such call was in the journal. Now the hook takes a command apart
  and compares the pieces. To test the guard alone, we cut out of the prompt what the earlier session had done. With
  the old guard 11 of 12 sessions wrote lines twice, with the new one 1 of 58: Claude was told that the command had
  succeeded, and sent it again all the same. The text now says that it would happen a second time, and none of the next
  54 sessions did that. `tests/e2e-claude.sh blind` repeats this. [`a_repetition_in_other_words_is_held_back_too`,
  `a_command_is_known_again_in_other_words`]
- **A job under two keys was done twice.** With the tools, a session made up a key of its own and crashed. The next one
  had the right key, so it started a new job, and read of the other one only in the answer. When we repeated that, 5 of
  12 sessions wrote lines twice, and 7 noticed it and stopped. Now the first `job_open` with a new key starts nothing if
  another session has left a job open in the same folder, and asks whether that is the one. Then 10 of 12 went on with
  the right job, 2 stopped and asked, and no line was written twice.
  [`a_session_is_asked_before_it_starts_a_second_job_in_a_folder`]
- **A session gave up although the command was allowed.** It might only call `./append`. It tried that with an `echo`
  behind it and by its full path, both were refused, and it ended as blocked without a try of the plain command.
  `kin run` now tells each session the rules from `--allowedTools`. [`a_session_is_told_what_it_may_call`]
- **A job that was to go on alone took itself for the chat.** The goal said that the chat does lines 1 and 2, and that
  the rest goes on alone. The unattended session read this too. In one of 10 jobs it did the other four lines and then
  closed the job as failed, because they had not been its part. In another it stopped twice before all was done, so the
  job took three sessions. No line was written twice. Now the prompt says that this session is the one that goes on
  alone, and in the next 21 jobs one session did all that was left. [`a_session_that_goes_on_alone_is_told_so`]
- **Messages stayed invisible after going back in time.** The page remembered the highest message it had shown and drew
  only newer ones, but after a jump back the numbers are lower. A jump now clears that memory. There is no test for this
  one.
- **The page could not be built with `CARGO_TARGET_DIR` set.** `web/build.mjs` looked only into `target` and ended with
  a stack trace. Tests that use the file were skipped or failed. All of them now look where `cargo` puts it, and if it
  is missing, the build says in one line which command makes it.
  [`without the lab, one line says where it should be and which command makes it`]

## The simulator and its checkers

A checker that cries wolf is a bug too. Each of the first four was a violation in the correct build, and each history is
kept in `crates/sim/scenarios`.

- **The log checker looked at the write cache.** A lone leader writes the first entry of its term, loses power before
  the entry is on the disk, and uses the same term again for something else. That is allowed, since nobody was told. The
  checker now looks at what is on the disk. [`first-write-of-a-lone-leader-is-lost`]
- **A short crash was not counted as a fault.** The watch looks every half second. A crash and a restart in between went
  unseen, and the cluster was blamed for being late. Every op that changes something now counts.
  [`a-crash-between-two-looks-is-a-fault-too`]
- **A leader of a term that was over was held to newer decisions.** Votes that arrive late can make a leader of term 13
  after the leader of term 14 has decided an entry. Raft allows that, because nobody listens to the old term. The
  checker now remembers the term in which an entry was decided. It took 482,547 universes to see this once.
  [`a-late-vote-crowns-a-leader-of-an-older-term`]
- **The checker was less patient than an agent.** At the pace of the lab, a model step may need 163 seconds until its
  eight attempts are used up, but after 60 seconds without progress the run counted as stuck. It took 810,630 universes.
  [`a-step-that-fails-seven-times-is-not-stuck`, `a_step_may_use_up_its_attempts_before_the_run_counts_as_stuck`]
- **A disk could not keep a write that nobody was told about.** After a power cut, a real disk may have all of the last
  write although the news of it was lost. The simulated one always lost at least a part, so this was never tried.
  [`a_torn_write_leaves_a_clean_prefix`]
- **The opponent did not do some things that happen in real life.** Three guards of the core could be taken away, and no
  hunt noticed. No vote ever arrived so late that its candidate already stood in a later term, where it could make a
  second leader. Every signal was called `approve`, so a signal of any name could have passed for an approval. A worker
  that vanished hardly ever came back while its own old call to the mail service was still on its way. The opponent now
  does all three. The first two had no unit test either.
  [`the_opponents_reach_the_dark_corners`, `a_late_vote_does_not_count_in_a_later_term`,
  `a_signal_of_another_name_is_no_approval`]
- **Some paths of the engine were never taken.** Every budget of tokens was large enough for any run, no person ever
  settled a mail in doubt, and nobody asked for the list of runs. Now some universes have small budgets, and in some,
  workers ask a person instead of the mail service. A run that has its answer and still waits breaks a rule, and there
  is a rule for the list. [`the_opponents_reach_the_dark_corners`, `a_run_that_has_its_answer_is_not_excused`,
  `a_list_shows_the_newest_run_that_was_acknowledged`]
- **Lost submissions were looked for only at the end.** Hunts in the page and replays stop earlier and missed them. The
  check now runs all the time.
- **A cluster without a leader broke no rule.** Only runs that were in the engine could count as stuck. If no node ever
  won an election, no submission got that far. A hunt then hung in its first universe, or ran out of time and called
  0 universes a success. Now a leader, and an answer to every submission, are due like everything else. A universe has a
  limit of time in which all its work has to be done, and a hunt without a finished universe fails.
  [`a_cluster_that_never_has_a_leader_is_stuck`, `a_submission_without_an_answer_is_not_forgotten`,
  `work_that_goes_on_for_ever_is_stuck_too`, `a_hunt_that_saw_nothing_is_no_success`]
- **The checker did not see most thefts of a lease.** When a worker asked for work, the checker took the run it had last
  as given back, even if another worker had that run by now. So it missed the usual thief, a worker that wakes up and
  wants its old run back. It also believed what the engine said about the end of a lease, so a heartbeat that was
  acknowledged but did not count went unnoticed. The checker now has its own record of what each worker was promised.
  [`a_worker_that_lost_its_run_cannot_give_it_back_for_another`, `a_lease_lasts_as_long_as_was_promised`]
- **Nobody compared the journal with what was reported.** A signal of another name could pass for an approval, a "no"
  could be stored as "yes", half of a model answer or the result of a whole run could be lost, and a sub-agent that had
  failed could count as a success. No rule was broken by any of this. The checker now brings a small model of each run
  forward from the log and compares the two. [`a_run_holds_what_was_reported_and_nothing_else`,
  `a_wait_ends_with_the_signal_it_was_for`, `nobody_waits_for_a_signal_that_is_there`,
  `a_worker_hears_what_was_answered_about_its_step_in_doubt`,
  `a_parent_hears_what_became_of_its_children_in_their_order`, `what_is_over_stays_as_it_is`]
- **Several promises were kept by the code, but not checked.** An answer could have gone to the wrong caller. A command
  under an old epoch could have had an effect, unless it began a step. A timeout could have ended too early, and a
  worker could have got an agent that it cannot run. There are rules for all of them now.
  [`an_answer_belongs_to_the_request`, `an_old_epoch_changes_nothing`, `a_wait_lasts_as_long_as_was_asked_for`,
  `a_worker_gets_only_what_it_can_run`]
- **Nobody looked at the answers to repeated requests.** A worker repeats a request until it hears something. If its run
  went to somebody else in the meantime, the old answer, "go ahead", must not reach it any more. The core takes care of
  that, but the rule about who may go on skipped all repeated requests. So this guard could be taken away, and no hunt
  noticed. The rule now covers them, and a hunt finds the missing guard. [`a_repeated_permission_ends_with_the_lease`]
- **Two tests passed without the code that they were about.** One says that a repeated request keeps a client from
  being forgotten. But it had so few clients that only one was forgotten, and that was another one. The other says that
  the results of sub-agents stay while their parent is open. It had only two sub-agents, and up to 1,000 stay in any
  case. Both guards could be taken away. [`idle_sessions_go_at_the_same_log_entry_everywhere`,
  `a_parent_gets_the_results_of_more_children_than_are_kept`]
- **Work had to go on only after everything was repaired.** A cluster that needs all of its nodes for a majority looked
  healthy. Now the work also has to go on while a minority is down or cut off, and about every fourth universe ends like
  that. [`a_minority_that_stays_down_is_no_excuse`, `work_goes_on_while_a_minority_is_down_and_links_are_cut`]
- **The real node could have sent before it had written, and nothing would have shown it.** The simulator tests the
  order "write, fsync, send" in its own loop. The node and the local store have loops of their own. With the messages
  sent first in the node, which is the planted bug AckBeforeFsync, the unit tests, those of the storage, the cluster and
  `kin up`, and one minute of `kin torture` passed. Raft now hands out the messages, the committed entries and the reads
  only when the host says that the rest is written, and that ends its access to what it had to write. The wrong order
  does not compile any more, in any of the three loops. [the second example of `Ready`, which must not compile]
- **A missing fsync showed nowhere.** Without the fsync of the log the same tests passed, since a killed process does
  not lose what the system still has in memory. In a debug build the storage now panics if it calls something durable
  that was written, renamed or created without an fsync. We took out each fsync of the storage and of the first `kin up`
  that the promise depends on, eight and four, and the tests noticed every one. This check sees only that
  our own function for it was called. Another test makes sure that each of these functions asks the system.
  [`a_forgotten_fsync_is_noticed`, `the_system_is_asked_for_each_fsync`]
- **The guards in the loop of the node had no tests of their own.** The simulated node has the same ones, but in other
  code. There are four tests now. A leader that was replaced must not answer its callers with what the new leader
  decided, and it must tell them that it does not lead. A read has to wait for what was decided before it. A snapshot
  from the leader has to replace the state. After a failed write nobody gets an answer.
  [`a_leader_that_was_replaced_answers_nobody_with_what_the_new_one_decided`,
  `a_read_waits_for_what_was_decided_before_it`, `a_snapshot_from_the_leader_replaces_the_state`,
  `a_node_whose_disk_fails_ends_without_an_answer`]

## Planted bugs

The same hunter has to find twelve bugs that we planted. This is from 20 hunts for each, on one thread, with the first
seeds 1, 1001, 2001 and so on up to 19001. The scenario is the smallest that was found, and it is in
`crates/sim/scenarios`. `python3 tests/faults.py --mutants` measures it again.

| planted bug | universes, mean and most | hunt and shrink | ops, nodes, workers, runs | breaks |
|---|---|---|---|---|
| CommitOldTerm | 17, 58 | 4.1 s | 11, 3, 1, 2 | `leader_completeness` |
| ForgetVote | 6, 21 | 2.4 s | 2, 5, 0, 0 | `election_safety` |
| AckBeforeFsync | 2, 7 | 0.2 s | 0, 3, 0, 0 | `durability` |
| TruncateAlways | 2, 4 | 1.7 s | 1, 3, 0, 1 | `durability` |
| StaleReads | 9, 33 | 1.0 s | 1, 3, 0, 1 | `read_linearizability` |
| NoFencing | 9, 20 | 2.1 s | 1, 1, 2, 1 | `go_ahead` |
| NoDedup | 1, 3 | 0.3 s | 1, 1, 0, 1 | `submit_once` |
| SnapshotDropsSessions | 3, 10 | 1.8 s | 2, 1, 1, 1 | `state_machine_safety` |
| EffectBeforeIntent | 13, 40 | 2.1 s | 1, 1, 1, 1 | `effect_once` |
| BlindRetry | 10, 35 | 1.0 s | 1, 1, 4, 1 | `effect_once` |
| ProbeWithoutFence | 53, 105 | 3.3 s | 1, 5, 5, 2 | `effect_once` |
| FreshKeyOnRetry | 4, 7 | 1.9 s | 1, 1, 1, 1 | `effect_once` |

The first hunter struck at random and never found CommitOldTerm in 3,000 universes. That bug needs the history of figure
8 of the Raft paper, so now about one opponent in ten works towards it.

## What the hunter does not see

`tests/faults.py` has 160 other faults. Each takes one condition or one value out of the core: who may vote, what counts
as decided, what a snapshot holds, which epoch may act, which signal ends a wait. The list is not complete, and most of
what only saves messages or time is not in it. Each fault is switched on alone, for a hunt of up to one minute on
4 threads, which is about 20,000 universes, and for the tests of the core and the simulator.

- **The hunt finds 85.** 71 of them take no more than 100 universes, and three take more than 8,000. With one more the
  hunt hangs in its first universe.
- **Only tests find 72.** So a clean hunt is strong evidence, but no proof.
- **Nobody finds three, and we think that they do no harm.** A node grants a pre-vote to a candidate whose term is
  over. Then the candidate is refused in the real vote. Or a node grants a real vote to such a candidate. The answer
  carries the newer term, and the vote is kept for that term like any other. Or a node forgets for a moment that the
  snapshot it just got covers its log. The next write puts that right, and nobody looks at it before.

When we wrote this list, nobody saw 20 more of its faults. All of them have a test now:

- `what_cannot_be_true_changes_nothing` (five of them) and `an_answer_to_an_old_term_does_not_count`
- `late_answers_do_not_count_in_the_next_campaign` (three)
- `a_late_message_does_not_take_back_what_is_decided` and `a_lost_disk_does_not_take_back_what_is_decided`
- `a_batch_holds_at_least_one_entry` and `only_applied_state_can_be_compacted`
- `idle_sessions_go_at_the_same_log_entry_everywhere` (two)
- `an_at_most_once_step_is_settled_before_it_runs_again`
- `a_worker_waits_only_for_answers_about_the_attempt_in_doubt` (two)
- `the_key_of_a_child_is_free_for_clients` and `a_parent_gets_the_results_of_more_children_than_are_kept`

Why the hunt does not see those 72:

- **Seven need a rare coincidence.** These are the dangerous ones. A node votes for a candidate with an older log,
  which the round of pre-votes stops as well. An answer to an earlier term of a leader counts in a later one. A leader
  that lost its office goes on sending entries. A late snapshot drops newer entries, or a late message makes a node
  forget what is decided, and then an old snapshot can do the same. A read is confirmed by answers that left before it
  came, or by a refusal, which is the second bug on this page.
- **23 break no rule.** They cost time or traffic, another guard does the same work, or a number is wrong that no rule
  looks at. A leader without heartbeats is one of them: it is replaced all the time, but the work goes on.
- **42 are about things that never happen in the simulator:**
  - The engine drops old closed runs, sub-agents, submission keys and client sessions to save memory. It keeps 1,000
    or more of each, and no universe is that large.
  - A worker reports a step again that is finished, settles one that is not in doubt, waits for an answer about another
    one, or shortens its own lease. The workers of the simulator do not make such mistakes.
  - An agent contradicts its journal. The agents of the simulator never change their minds.
  - A node loses its disk, finds a hole in its log, or gets messages that no correct node sends.
  - The program around the core drops the log for a wrong snapshot, or sets the size of a batch to zero.
  - A client uses the key of a sub-agent, or a parent starts no sub-agents at all.

`python3 tests/faults.py` prints the whole table. With 8 threads it takes about 80 minutes. It ends with an error if a
result is not the expected one. With `--quick` it only checks that every fault can still be planted, which CI does for
every change.

The hunter runs Raft and the engine as they are, but not the node around them. What remains unproven there:

- **An fsync that is not carried out.** We check that the node asks for it. If the system or the disk says "done" and
  does not do it, acknowledged data can be lost. No test cuts the power of a real machine.
- **A write that goes past `files.rs`.** The check for a forgotten fsync sees only what goes through that file.
- **The loops of the node and of the local store.** The compiler keeps them from sending first and writing later, but
  not from saying "written" without having written. The tests of the loop have a few histories written by hand, and
  `kin torture` tries only what happens to happen on one machine. Neither can repeat a run from its seed.
- **The network, the workers and the ledger of a real cluster.** They are other code than in the simulator.
