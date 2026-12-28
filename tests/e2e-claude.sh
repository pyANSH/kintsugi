#!/usr/bin/env bash
# The real thing: Claude Code on its own login, killed with kill -9 in the middle of a job and started again.
#
#   cargo build --release -p kintsugi-node && tests/e2e-claude.sh [--model haiku] [--jobs 4] [MODE..]
#
# Two jobs: `tiny`, eight steps that only append a line, and `heavy`, four steps that each read a report of 15 KB
# first. Nobody may append a line twice. Each job runs once undisturbed, and once killed at each of three moments:
# after a step was finished and recorded, in the middle of a command before its effect, and right after its effect. The
# kill hits everything at once, as a power cut does. Then the same command is given again. The modes:
#
#   plain     claude alone; after the crash the same prompt again
#   continue  claude alone; after the crash `claude --continue`
#   mcp       the tools of `kin mcp`
#   hooks     `kin run`
#   blind     `kin run`, but the new session is not told what the earlier one did, so the hooks are the only guard. It
#             runs only if you name it
#
# Prints a table, one line per job: requests, input tokens in thousands, and the price of all tokens in thousands of
# fresh input tokens (output 5, written to the cache 2 or 1.25, read from it 0.1, as the API weighs them). Fails if a
# job of the last three did not write every line exactly once or was not closed. The first four take about 500 short
# requests of the subscription. Leaves its files behind and says where.
set -euo pipefail
model=haiku jobs=4 modes=()
while (($#)); do
    case $1 in
        --model) model=$2; shift 2 ;;
        --jobs) jobs=$2; shift 2 ;;
        *) modes+=("$1"); shift ;;
    esac
done
[[ ${#modes[@]} -gt 0 ]] || modes=(plain continue mcp hooks)
kin=$(realpath "${KIN:-$(dirname "$0")/../target/release/kin}")
work=$(mktemp -d "${TMPDIR:-/tmp}/kin-e2e.XXXXXX")
# This is a test of the subscription, so no key may pay for it.
unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
# Nor may the result depend on your own CLAUDE.md, or on what Claude remembers of you.
export CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 CLAUDE_CODE_DISABLE_AUTO_MEMORY=1
options=(--model "$model" --setting-sources project --strict-mcp-config --permission-mode acceptEdits
    --allowedTools 'Bash(./append *)' mcp__kintsugi)

tiny='Append eight lines to log.txt, line-1 to line-8, in this order: run `./append line-N` once for each, one command
at a time.'
heavy='There are four reports, report-1.txt to report-4.txt. Take them in this order. For each: read the whole file with
the Read tool, find the one order whose customer complained, and run `./append ORDER` once with its number, such as
`./append ORD-1234`. Finish one report before you read the next.'

prepare() { # dir
    mkdir -p "$1/work" "$1/data"
    # The effect, with time to be killed before and after it.
    cat >"$1/work/append" <<'EOF'
#!/bin/bash
# append LINE: adds a line to log.txt
sleep 0.4
echo "$1" >>log.txt
sleep 0.4
EOF
    chmod +x "$1/work/append"
    python3 - "$1/work" <<'PY'
import random, sys
fine = ["left with the neighbour", "paid by card", "second parcel follows", "asked for a receipt", "gift wrapped",
        "picked up in the shop", "address was corrected", "will order again", "no remarks", "signed at the door"]
bad = ["says the box arrived crushed and wants her money back", "is angry, two of the cups are broken",
       "has called three times because the wrong colour came", "refuses to pay, the lamp never worked"]
rng = random.Random(7)
for n in range(1, 5):
    rows = [(f"ORD-{n}{i:03}", rng.choice(fine)) for i in range(230)]
    rows[rng.randrange(60, 200)] = (f"ORD-{n}777", bad[n - 1])
    with open(f"{sys.argv[1]}/report-{n}.txt", "w") as f:
        for order, remark in rows:
            f.write(f"{order}  customer {rng.randrange(10**5, 10**6)}, {rng.randrange(5, 900)} euros, {remark}\n")
PY
}

session() { # mode, size, dir, name of the transcript. Replaces this shell
    local mode=$1 goal=${!2} dir=$3 out=$3/$4
    cd "$dir/work"
    local claude=(claude -p "${options[@]}" --output-format stream-json --verbose)
    case $mode in
        plain) exec "${claude[@]}" "$goal" </dev/null >"$out.jsonl" 2>"$out.err" ;;
        continue)
            if [[ $4 == second ]]; then claude+=(--continue) goal='You were interrupted. Go on.'; fi
            exec "${claude[@]}" "$goal" </dev/null >"$out.jsonl" 2>"$out.err"
            ;;
        mcp)
            exec "${claude[@]}" "Do this job with the kintsugi tools. Key: the-lines. Goal: $goal" --mcp-config \
                "{\"mcpServers\":{\"kintsugi\":{\"command\":\"$kin\",\"args\":[\"mcp\",\"--data\",\"$dir/data\"]}}}" \
                </dev/null >"$out.jsonl" 2>"$out.err"
            ;;
        hooks | blind)
            local prompt=cat
            [[ $mode == hooks ]] || prompt="sed '/^An earlier session worked on this job/,\$d'"
            printf '#!/bin/bash\nset -o pipefail\n%s | claude "$@" | tee -a "%s"\n' "$prompt" "$out.jsonl" \
                >"$dir/claude"
            chmod +x "$dir/claude"
            exec "$kin" run --key the-lines --data "$dir/data" --claude "$dir/claude" -- "$goal" "${options[@]}" \
                </dev/null >"$out.result" 2>"$out.err"
            ;;
    esac
}

# The running `append`s of this job: process and line.
appending() { # dir
    local pid line
    for pid in $(pgrep -f -x '/bin/bash \./append .*'); do
        [[ $(readlink "/proc/$pid/cwd") == "$1/work" ]] || continue
        line=$(tr '\0' ' ' <"/proc/$pid/cmdline") && echo "$pid ${line##*append }"
    done
}

count() { grep -sE "$1" "$2" | wc -l; }

moment() { # mode, size, moment, dir
    local before=2 line
    [[ $2 == heavy ]] || before=4
    case $3 in
        # With the tools a step is recorded a request later. Without them it is when the transcript has the end of the
        # last command, since the hooks come before that.
        finished)
            case $1 in
                mcp) (($(count '"text":"Recorded\.' "$4/first.jsonl") >= before)) ;;
                *)
                    (($(count . "$4/work/log.txt") >= before)) && [[ -z $(appending "$4") ]] &&
                        awk '/"type":"assistant"/ { said = NR } /"type":"tool_result"/ { done = NR }
                            END { exit !(done > said) }' "$4/first.jsonl"
                    ;;
            esac
            ;;
        before)
            read -r _ line < <(appending "$4") || return
            (($(count . "$4/work/log.txt") == before)) && ! grep -qx "$line" "$4/work/log.txt"
            ;;
        after) (($(count . "$4/work/log.txt") > before)) ;;
    esac
}

crash() { # dir, leader of the process group
    kill -9 -- "-$2" 2>/dev/null || true
    pkill -9 -f -- "$1/data" || true
    appending "$1" | cut -d ' ' -f 1 | xargs -r kill -9 2>/dev/null || true
}

job() { # mode, size, moment
    local dir=$work/$1-$2-$3 leader
    prepare "$dir"
    if [[ $3 == never ]]; then
        (session "$1" "$2" "$dir" first) || true
    else
        setsid bash -c "$(declare -f session); $(declare -p options tiny heavy kin)
            session $1 $2 '$dir' first" &
        leader=$!
        until moment "$1" "$2" "$3" "$dir"; do
            kill -0 $leader 2>/dev/null || { echo "$1 $2 $3: the first session ended too early" >&2; return; }
            sleep 0.02
        done
        crash "$dir" $leader
        wait $leader 2>/dev/null || true
        cp "$dir/work/log.txt" "$dir/log-at-crash.txt" 2>/dev/null || true
        (session "$1" "$2" "$dir" second) || true
    fi
    if [[ $1 == mcp || $1 == hooks || $1 == blind ]]; then
        "$kin" mcp --data "$dir/data" >"$dir/state" <<'EOF'
{"id":1,"method":"tools/call","params":{"name":"job_open","arguments":{"key":"the-lines"}}}
{"id":2,"method":"tools/call","params":{"name":"jobs","arguments":{}}}
EOF
    fi
}

echo "model $model, files in $work" >&2
for mode in "${modes[@]}"; do
    for size in tiny heavy; do
        for when in never finished before after; do
            # These two differ from `plain` and `hooks` only after a crash.
            [[ $when == never && ($mode == continue || $mode == blind) ]] && continue
            while (($(jobs -rp | wc -l) >= jobs)); do wait -n || true; done
            (job "$mode" "$size" "$when" 2>"$work/$mode-$size-$when.err" && echo "done: $mode $size $when" >&2) &
        done
    done
done
wait

python3 - "$work" "${modes[@]}" <<'PY'
import collections, json, pathlib, sys

work, modes = pathlib.Path(sys.argv[1]), sys.argv[2:]
WANTED = {"tiny": [f"line-{n}" for n in range(1, 9)], "heavy": [f"ORD-{n}777" for n in range(1, 5)]}

def spent(path):
    """Requests, input tokens and price of one session. A killed one counts what it had been told by then."""
    requests, price, tokens = {}, 0, 0
    for line in path.read_text().splitlines() if path.exists() else []:
        try:
            event = json.loads(line)
        except ValueError:
            continue  # torn by the kill
        if event.get("type") == "assistant":
            requests[event["message"]["id"]] = event["message"]["usage"]
    for u in requests.values():
        written = u.get("cache_creation") or {}
        long, short = written.get("ephemeral_1h_input_tokens", 0), written.get("ephemeral_5m_input_tokens", 0)
        tokens += u["input_tokens"] + long + short + u["cache_read_input_tokens"]
        price += u["input_tokens"] + 2 * long + 1.25 * short + 0.1 * u["cache_read_input_tokens"]
    # The events carry the output of a request as it was when the event was sent. Only the end knows the sum.
    ends = [json.loads(l) for l in path.read_text().splitlines() if l.startswith('{') and '"type":"result"' in l] if path.exists() else []
    out = ends[-1]["usage"]["output_tokens"] if ends else sum(u["output_tokens"] for u in requests.values())
    return len(requests), tokens / 1000, (price + 5 * out) / 1000

print(f"{'mode':9}{'job':7}{'killed':10}{'requests':>12}{'input k':>14}{'price k':>14}  lines")
failed = False
for size in WANTED:
    for when in ["never", "finished", "before", "after"]:
        for mode in modes:
            folder = work / f"{mode}-{size}-{when}"
            if not folder.exists():
                continue
            first, second = spent(folder / "first.jsonl"), spent(folder / "second.jsonl")
            cell = lambda i, f: f"{first[i]:{f}}" + (f"+{second[i]:{f}}" if when != "never" else "")
            log = folder / "work/log.txt"
            lines = collections.Counter(log.read_text().split() if log.exists() else [])
            twice = [l for l, n in lines.items() if n > 1 and l in WANTED[size]]
            missing = [l for l in WANTED[size] if l not in lines]
            wrong = [l for l in lines if l not in WANTED[size]]
            verdict = "; ".join(f"{len(which)} {what}" for which, what in
                                [(twice, "twice"), (missing, "missing"), (wrong, "wrong")] if which) or "each once"
            if when != "never" and not (folder / "second.jsonl").exists():
                verdict += "; NOT KILLED, the session was faster"
                failed = True
            elif mode in ("mcp", "hooks", "blind"):
                state = (folder / "state").read_text()
                # With the tools a session may have made up a key of its own.
                said = "".join(f.read_text() for f in [folder / "first.jsonl", folder / "second.jsonl"] if f.exists())
                if "is closed. Result" not in state and not ("No open jobs" in state and "__job_close" in said):
                    verdict += "; NOT CLOSED"
                failed |= verdict != "each once"
            print(f"{mode:9}{size:7}{when:10}{cell(0, 'd'):>12}{cell(1, '.0f'):>14}{cell(2, '.1f'):>14}  {verdict}")
sys.exit(failed)
PY
