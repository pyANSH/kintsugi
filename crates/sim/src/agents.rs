//! Four agents, written as plain sequential code.
//!
//! Each script is run again from the top for every action. A step that is already in the journal returns its
//! recorded outcome; the first one that is not leaves the script through `?` and becomes the next action.
use crate::services::{
    money, opening_balance, order, pick, Hits, Letter, Order, Outcome, Payment, Receipt, Release, Text, Topics,
    Transfer, Verdict,
};
use kintsugi_core::agent::{Action, Agent};
use kintsugi_core::engine::{Millis, StepKind, StepRecord, StepState};
use kintsugi_core::rng::Rng;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::slice::Iter;

/// Enough for any run of these agents. Also what a sub-agent gets.
pub const TOKEN_BUDGET: u64 = 20_000;
/// Refunds above this need a person.
pub const APPROVAL_LIMIT_CENTS: u64 = 15_000;
/// The signal a refund waits for.
pub const APPROVAL_SIGNAL: &str = "approve";
/// Payloads that let the money go. Anything else refuses.
pub const APPROVED: [&str; 4] = ["yes", "ok", "true", "approved"];
const APPROVAL_TIMEOUT_MS: Millis = 120_000;

/// Money steps are repeated until the bank answers. Giving up earlier would leave them undecided.
const UNTIL_ANSWERED: u32 = u32::MAX;
pub(crate) const PATIENT: u32 = 8;

/// `Err` is the action that has to happen before the script can go on, or that ends it.
type Flow<T> = Result<T, Action>;

struct Script<'a> {
    past: Iter<'a, StepRecord>,
}

fn fail<T>(why: impl Into<String>) -> Flow<T> {
    Err(Action::Finish(Err(why.into())))
}

fn decode<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_json::from_str(text).map_err(|e| format!("cannot read {text:?}: {e}"))
}

fn parse<T: DeserializeOwned>(text: &str) -> Flow<T> {
    decode(text).or_else(fail)
}

fn encode(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("step inputs are plain data")
}

impl Script<'_> {
    fn run(&mut self, action: Action) -> Flow<Outcome> {
        let Some(record) = self.past.next() else { return Err(action) };
        let same = match &action {
            Action::Step { name, kind, input, .. } => {
                (Some(*kind), name, input) == (record.kind, &record.name, &record.input)
            }
            _ => record.kind.is_none(),
        };
        match &record.state {
            _ if !same => fail(format!("the journal has {} as step {}, this agent does not", record.name, record.seq)),
            StepState::Done(outcome) => Ok(outcome.clone()),
            _ => Err(action),
        }
    }

    fn step(&mut self, name: impl Into<String>, kind: StepKind, input: &impl Serialize) -> Flow<Outcome> {
        let max_attempts = if kind == StepKind::Keyed { UNTIL_ANSWERED } else { PATIENT };
        self.run(Action::Step { name: name.into(), kind, input: encode(input), max_attempts })
    }

    /// A model call or lookup the run cannot do without.
    fn ask<T: DeserializeOwned>(&mut self, name: &str, input: &impl Serialize) -> Flow<T> {
        self.step(name, StepKind::Idempotent, input)?
            .and_then(|answer| decode(&answer))
            .or_else(|why| fail(format!("{name} failed: {why}")))
    }

    fn bank(&mut self, name: String, input: &impl Serialize) -> Flow<Result<Receipt, String>> {
        Ok(self.step(name, StepKind::Keyed, input)?.and_then(|answer| decode(&answer)))
    }

    /// Mail is a courtesy: when it cannot be delivered the run says so and carries on.
    fn mail(&mut self, name: &str, letter: &Letter) -> Flow<&'static str> {
        let sent = self.step(name, StepKind::AtMostOnce, letter)?;
        Ok(if sent.is_ok() { "" } else { " (the mail did not go out)" })
    }
}

type Body = fn(&str, &mut Script) -> Flow<String>;

struct Scripted {
    name: &'static str,
    body: Body,
}

impl Agent for Scripted {
    fn name(&self) -> &'static str {
        self.name
    }

    fn next(&self, input: &str, journal: &[StepRecord]) -> Action {
        match (self.body)(input, &mut Script { past: journal.iter() }) {
            Ok(result) => Action::Finish(Ok(result)),
            Err(action) => action,
        }
    }
}

static AGENTS: [Scripted; 4] = [
    Scripted { name: "refund", body: refund },
    Scripted { name: "research", body: research },
    Scripted { name: "reader", body: reader },
    Scripted { name: "trip", body: trip },
];

pub fn names() -> impl Iterator<Item = &'static str> {
    AGENTS.iter().map(|a| a.name)
}

pub fn agent(name: &str) -> Option<&'static dyn Agent> {
    AGENTS.iter().find(|a| a.name == name).map(|a| a as &dyn Agent)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Refund {
    order: String,
    customer: String,
    email: String,
    reason: String,
    cents: u64,
}

/// Looks into a complaint and pays the money back, above a limit only with a person's consent.
fn refund(input: &str, s: &mut Script) -> Flow<String> {
    let claim: Refund = parse(input)?;
    let plan: Text = s.ask("model:plan", &json!({ "order": claim.order, "reason": claim.reason }))?;
    let order: Order = s.ask("shop:lookup", &json!({ "order": claim.order }))?;
    if order.refunded {
        return Ok(format!("{} was already refunded", order.order));
    }
    let brief = json!({
        "plan": plan.text,
        "item": order.item,
        "days_ago": order.days_ago,
        "reason": claim.reason,
        "asked_cents": claim.cents.min(order.paid_cents),
    });
    let mut verdict: Verdict = s.ask("model:decide", &brief)?;
    // Whatever the model says, nobody gets back more than they asked for or paid.
    let cents = verdict.cents.min(claim.cents).min(order.paid_cents);
    verdict.refund &= cents > 0;

    if verdict.refund && cents > APPROVAL_LIMIT_CENTS {
        let wait = Action::AwaitSignal { name: APPROVAL_SIGNAL.into(), timeout_ms: Some(APPROVAL_TIMEOUT_MS) };
        match s.run(wait)? {
            Ok(answer) if APPROVED.contains(&answer.trim()) => {}
            Ok(_) => verdict = Verdict { refund: false, cents: 0, why: "a colleague reviewed it and said no".into() },
            Err(_) => return fail(format!("nobody approved {} in time", money(cents))),
        }
    }
    let letter = |subject: &str, text: String| Letter { to: claim.email.clone(), subject: subject.into(), text };
    if !verdict.refund {
        let text = format!("Dear {}, we cannot refund the {}: {}.", claim.customer, order.item, verdict.why);
        let note = s.mail("mail:decline", &letter("About your refund request", text))?;
        return Ok(format!("Declined, {}{note}", verdict.why));
    }

    let transfer = Transfer {
        from: "shop".into(),
        to: format!("customer:{}", claim.email),
        cents,
        memo: format!("refund {}", order.order),
    };
    let receipt = s.bank("bank:transfer".into(), &transfer)?.or_else(|why| fail(format!("no refund: {why}")))?;
    let text = format!("Dear {}, {} is on its way to you, reference {}.", claim.customer, money(cents), receipt.id);
    let note = s.mail("mail:receipt", &letter("Your refund", text))?;
    Ok(format!("Refunded {} to {}{note}", money(cents), claim.customer))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Research {
    question: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Child {
    Ok(String),
    Err(String),
}

/// Splits a question among three readers and sums up what comes back.
fn research(input: &str, s: &mut Script) -> Flow<String> {
    let Research { question } = parse(input)?;
    let Topics { mut topics } = s.ask("model:split", &json!({ "question": question }))?;
    topics.truncate(3);
    if topics.is_empty() {
        topics.push(question.clone());
    }
    let children = topics.iter().map(|t| ("reader".into(), encode(&Reading { topic: t.clone() }), TOKEN_BUDGET));
    let reports = s.run(Action::SpawnAll { children: children.collect() })?.or_else(fail)?;

    let (mut findings, mut gaps) = (Vec::new(), Vec::new());
    for (topic, child) in topics.iter().zip(parse::<Vec<Child>>(&reports)?) {
        match child {
            Child::Ok(finding) => findings.push(finding),
            Child::Err(why) => gaps.push(format!("{topic}: {why}")),
        }
    }
    if findings.is_empty() {
        return fail(format!("no reader found anything ({})", gaps.join("; ")));
    }
    let brief = json!({ "question": question, "findings": findings, "gaps": gaps });
    let summary: Text = s.ask("model:summarize", &brief)?;
    Ok(match gaps.len() {
        0 => summary.text,
        n => format!("{} ({n} of {} topics stayed open)", summary.text, topics.len()),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Reading {
    topic: String,
}

/// Sub-agent of `research`: finds sources, reads them, and looks again after a pause.
fn reader(input: &str, s: &mut Script) -> Flow<String> {
    let Reading { topic } = parse(input)?;
    let Hits { hits } = s.ask("web:search", &json!({ "topic": topic }))?;
    if hits.is_empty() {
        return fail("no sources");
    }
    let notes: Text = s.ask("model:read", &json!({ "topic": topic, "sources": hits }))?;
    // Longer reading, longer pause.
    s.run(Action::Sleep { ms: 400 * hits.len() as Millis })?.or_else(fail)?;
    let finding: Text = s.ask("model:check", &json!({ "topic": topic, "notes": notes.text }))?;
    Ok(finding.text)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Offer {
    name: String,
    cents: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Trip {
    booking: String,
    traveller: String,
    from: String,
    to: String,
    nights: u64,
    flight: Offer,
    hotel: Offer,
}

/// Booking fee on top of flight and hotel.
fn fee(trip: &Trip) -> u64 {
    trip.flight.cents.saturating_add(trip.hotel.cents) / 20
}

/// The money of a trip sits in an account of its own.
fn purse(booking: &str) -> String {
    format!("trip:{booking}")
}

/// Holds the flight, holds the hotel, pays both. If anything fails, gives back what it held.
fn trip(input: &str, s: &mut Script) -> Flow<String> {
    let t: Trip = parse(input)?;
    let mut held = Vec::new();
    for (what, to, offer) in [("flight", "airline", &t.flight), ("hotel", "hotel", &t.hotel)] {
        let hold = Transfer {
            from: purse(&t.booking),
            to: to.into(),
            cents: offer.cents,
            memo: format!("{} for {}", offer.name, t.traveller),
        };
        match s.bank(format!("bank:hold:{what}"), &hold)? {
            Ok(receipt) => held.push((what, receipt.id)),
            Err(why) => return undo(s, held, format!("could not hold the {what}: {why}")),
        }
    }
    let payment = Payment {
        holds: held.iter().map(|(_, id)| id.clone()).collect(),
        from: purse(&t.booking),
        fee_to: "agency".into(),
        fee_cents: fee(&t),
    };
    match s.bank("bank:pay".into(), &payment)? {
        Ok(receipt) => Ok(format!("{} to {} for {} nights, booked as {}", t.from, t.to, t.nights, receipt.id)),
        Err(why) => undo(s, held, format!("could not pay: {why}")),
    }
}

/// Compensation, last hold first. Always ends the run as failed.
fn undo(s: &mut Script, held: Vec<(&str, String)>, mut why: String) -> Flow<String> {
    for (what, hold) in held.into_iter().rev() {
        match s.bank(format!("bank:release:{what}"), &Release { hold: hold.clone() })? {
            Ok(_) => why += &format!("; {what} released"),
            Err(e) => why += &format!("; {what} hold {hold} needs a person: {e}"),
        }
    }
    fail(why)
}

/// What `kin mcp` and `kin run` keep in a cluster. The rest of it is only for them.
#[derive(Deserialize)]
struct Job {
    goal: String,
}

/// One line for people. Never fails: input that makes no sense is shown as it is.
pub fn title(agent: &str, input: &str) -> String {
    let title = match agent {
        "refund" => decode(input).map(|r: Refund| format!("Refund {} for {}", r.order, r.customer)),
        "research" => decode(input).map(|r: Research| r.question),
        "reader" => decode(input).map(|r: Reading| r.topic),
        "trip" => decode(input).map(|t: Trip| format!("{} to {} for {}", t.from, t.to, t.traveller)),
        "claude-code" => decode(input).map(|j: Job| format!("Claude Code: {}", j.goal)),
        _ => Err(String::new()),
    };
    shorten(title.unwrap_or_else(|_| format!("{agent} {input}").trim().to_string()))
}

fn shorten(mut text: String) -> String {
    const MAX: usize = 72;
    if let Some((cut, _)) = text.char_indices().nth(MAX) {
        text.truncate(cut);
        text += "...";
    }
    text
}

const NAMES: [&str; 16] = [
    "Mara Lindqvist",
    "Tomasz Zielinski",
    "Priya Raman",
    "Kenji Mori",
    "Amara Okafor",
    "Luis Ferreira",
    "Ingrid Solheim",
    "Dev Malhotra",
    "Chloe Martin",
    "Yusuf Demir",
    "Hana Novak",
    "Owen Gallagher",
    "Leila Haddad",
    "Mateo Rojas",
    "Grace Kim",
    "Anton Weber",
];

/// A run somebody might submit: agent and input.
pub fn sample(rng: &mut Rng) -> (&'static str, String) {
    let name = match rng.range(0, 20) {
        0..=8 => "refund",
        9..=14 => "trip",
        _ => "research",
    };
    (name, sample_input(name, rng).expect("the agent exists"))
}

/// A believable input for this agent. `None`: no such agent.
pub fn sample_input(agent: &str, rng: &mut Rng) -> Option<String> {
    Some(match agent {
        "refund" => encode(&sample_refund(rng)),
        "research" => encode(&Research { question: sample_question(rng) }),
        "reader" => encode(&Reading { topic: sample_question(rng).trim_end_matches('?').into() }),
        "trip" => encode(&sample_trip(rng)),
        _ => return None,
    })
}

/// The same without the trips that cost more than the traveller has. Whoever submits a trip to see whether a cluster
/// works would take their failure for a fault of the cluster.
pub fn payable_input(agent: &str, rng: &mut Rng) -> Option<String> {
    let too_dear = |t: &Trip| t.flight.cents + t.hotel.cents + fee(t) > opening_balance(&purse(&t.booking));
    loop {
        let input = sample_input(agent, rng)?;
        if agent != "trip" || !decode(&input).is_ok_and(|t| too_dear(&t)) {
            return Some(input);
        }
    }
}

fn sample_refund(rng: &mut Rng) -> Refund {
    let customer = pick(rng, &NAMES);
    let id = format!("KZ-{}", rng.range(1_000, 10_000));
    let paid = order(&id).map_or(0, |o| o.paid_cents);
    Refund {
        // Now and then somebody misreads the label.
        order: if rng.chance(40_000) { id.replacen('-', "-O", 1) } else { id },
        customer: customer.into(),
        email: format!("{}@example.com", customer.to_lowercase().replace(' ', ".")),
        reason: pick(
            rng,
            &[
                "arrived cracked",
                "wrong colour",
                "stopped working after a week",
                "never used, changed my mind",
                "parts were missing",
                "smaller than in the picture",
                "delivered twice",
            ],
        )
        .into(),
        cents: if rng.chance(750_000) { paid } else { paid / 2 },
    }
}

fn sample_question(rng: &mut Rng) -> String {
    pick(
        rng,
        &[
            "Should a small team run its own database?",
            "Do heat pumps pay off in old houses?",
            "Is a four day week good for output?",
            "When is event sourcing worth it?",
            "How reliable are cheap SSDs under constant fsync?",
            "Does code review find bugs or spread knowledge?",
            "Are night trains cheaper than short flights?",
            "What makes consensus protocols hard to test?",
            "Is formal verification practical for startups?",
            "How well does deterministic simulation find real bugs?",
            "Do standing desks help with back pain?",
            "Is it cheaper to repair or replace a laptop?",
        ],
    )
    .into()
}

fn sample_trip(rng: &mut Rng) -> Trip {
    const CITIES: [&str; 12] = [
        "Lisbon",
        "Kyoto",
        "Oslo",
        "Bengaluru",
        "Vienna",
        "Montreal",
        "Cape Town",
        "Seoul",
        "Tallinn",
        "Porto",
        "Mexico City",
        "Nairobi",
    ];
    let from = rng.range(0, 12);
    let to = (from + rng.range(1, 12)) % 12;
    let booking = format!("TR-{:05}", rng.range(0, 100_000));
    // Prices follow the traveller's budget, so that a few trips fail at the hotel and a few only when paying.
    let budget = opening_balance(&purse(&booking));
    let spend = budget / 100
        * match rng.range(0, 10) {
            0 => rng.range(105, 130),
            1 => rng.range(96, 100),
            _ => rng.range(45, 93),
        };
    let flight = spend / 100 * rng.range(35, 65);
    Trip {
        booking,
        traveller: pick(rng, &NAMES).into(),
        from: CITIES[from as usize].into(),
        to: CITIES[to as usize].into(),
        nights: rng.range(2, 9),
        flight: Offer {
            name: format!("{} {}", pick(rng, &["TP", "LH", "SK", "AC", "KE", "OS"]), rng.range(100, 2_000)),
            cents: flight,
        },
        hotel: Offer {
            name: pick(rng, &["Hotel Meridian", "The Old Mill", "Casa Azul", "Harbour House", "Pension Linde"]).into(),
            cents: spend - flight,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{Answer, Request, Services, StepCall};
    use std::collections::BTreeMap;

    /// A worker and an engine in a nutshell: no crashes, every wait is over at once.
    struct Desk {
        services: Services,
        approval: Outcome,
        /// Outcomes forced on steps by name, without asking the service.
        broken: BTreeMap<&'static str, &'static str>,
        runs: u64,
    }

    impl Desk {
        fn new(seed: u64) -> Self {
            Desk {
                services: Services::new(Rng::new(seed)),
                approval: Ok("yes".into()),
                broken: BTreeMap::new(),
                runs: 0,
            }
        }

        fn play(&mut self, name: &str, input: &str) -> (Outcome, Vec<StepRecord>) {
            self.runs += 1;
            let run = self.runs;
            let agent = agent(name).unwrap();
            let mut journal = Vec::new();
            loop {
                let action = agent.next(input, &journal);
                assert_eq!(action, agent.next(input, &journal));
                let seq = journal.len() as u32;
                assert!(seq < 20, "{name} does not come to an end");
                let (name, kind, input, outcome) = match action {
                    Action::Finish(outcome) => return (outcome, journal),
                    Action::Step { name, kind, input, max_attempts } => {
                        let outcome = self.attempt(run, seq, &name, &input, max_attempts);
                        (name, Some(kind), input, outcome)
                    }
                    Action::Sleep { .. } => ("sleep".into(), None, String::new(), Ok(String::new())),
                    Action::AwaitSignal { name, .. } => (name, None, String::new(), self.approval.clone()),
                    Action::SpawnAll { children } => {
                        let results: Vec<_> = children
                            .iter()
                            .map(|(agent, input, _)| match self.play(agent, input).0 {
                                Ok(text) => json!({ "ok": text }),
                                Err(why) => json!({ "err": why }),
                            })
                            .collect();
                        ("spawn".into(), None, String::new(), Ok(encode(&results)))
                    }
                };
                let state = StepState::Done(outcome);
                let (attempts, tokens, started_at, ended_at) = (1, 0, 0, Some(0));
                journal.push(StepRecord { seq, name, kind, input, attempts, tokens, started_at, ended_at, state });
            }
        }

        fn attempt(&mut self, run: u64, seq: u32, step: &str, input: &str, max: u32) -> Outcome {
            if let Some(why) = self.broken.get(step) {
                return Err(why.to_string());
            }
            for attempt in 1..=max {
                let key = format!("r{run}/s{seq}");
                let call = StepCall { run, seq, epoch: 1, attempt, key, step: step.into(), input: input.into() };
                match self.services.call(0, &Request::Step(call)).answer {
                    Answer::Step { retry: true, .. } => {}
                    Answer::Step { result, .. } => return result,
                    other => panic!("{other:?}"),
                }
            }
            Err("gave up".into())
        }
    }

    fn names(journal: &[StepRecord]) -> Vec<&str> {
        journal.iter().map(|s| s.name.as_str()).collect()
    }

    fn a_trip() -> String {
        let budget = opening_balance(&purse("TR-00001"));
        encode(&Trip {
            booking: "TR-00001".into(),
            traveller: "Mara Lindqvist".into(),
            from: "Oslo".into(),
            to: "Porto".into(),
            nights: 4,
            flight: Offer { name: "TP 101".into(), cents: budget / 4 },
            hotel: Offer { name: "Casa Azul".into(), cents: budget / 4 },
        })
    }

    /// A refund the model grants in full, far above the limit.
    fn granted_refund(desk: &mut Desk) -> (String, Outcome, Vec<StepRecord>) {
        let mut rng = Rng::new(3);
        loop {
            let input = sample_input("refund", &mut rng).unwrap();
            let (outcome, journal) = desk.play("refund", &input);
            if names(&journal).contains(&APPROVAL_SIGNAL) {
                return (input, outcome, journal);
            }
        }
    }

    #[test]
    fn a_day_at_the_desk_goes_well_and_shows_every_ending() {
        let mut desk = Desk::new(1);
        let mut rng = Rng::new(2);
        let mut endings: BTreeMap<(&str, String), u32> = BTreeMap::new();
        for _ in 0..600 {
            let (name, input) = sample(&mut rng);
            let (outcome, _) = desk.play(name, &input);
            let text = outcome.as_ref().unwrap_or_else(|e| e);
            let known = [
                "Refunded",
                "Declined",
                "already refunded",
                "there is no order",
                "could not hold the hotel",
                "could not pay",
                "booked as",
                "topics stayed open",
            ];
            let ending =
                known.into_iter().find(|k| text.contains(k)).unwrap_or(if outcome.is_ok() { "ok" } else { text });
            *endings.entry((name, ending.to_string())).or_default() += 1;
        }
        let of = |name, ending: &str| endings.get(&(name, ending.to_string())).copied().unwrap_or(0);
        for ending in ["Refunded", "Declined", "already refunded", "there is no order"] {
            assert!(of("refund", ending) > 0, "{ending}: {endings:?}");
        }
        for ending in ["could not hold the hotel", "could not pay", "booked as"] {
            assert!(of("trip", ending) > 0, "{ending}: {endings:?}");
        }
        for ending in ["ok", "topics stayed open"] {
            assert!(of("research", ending) > 0, "{ending}: {endings:?}");
        }
        assert_eq!(endings.len(), 9, "{endings:?}");
        assert!(desk.services.money_conserved());
        assert!(desk.services.view(0).iter().all(|s| s.duplicates == 0));
    }

    #[test]
    fn a_large_refund_waits_for_a_person() {
        let mut desk = Desk::new(1);
        let (input, outcome, journal) = granted_refund(&mut desk);
        assert!(outcome.unwrap().starts_with("Refunded"));
        assert_eq!(
            names(&journal),
            ["model:plan", "shop:lookup", "model:decide", "approve", "bank:transfer", "mail:receipt"]
        );

        let agent = agent("refund").unwrap();
        let answered = |answer: Outcome| {
            let mut past = journal[..4].to_vec();
            past[3].state = StepState::Done(answer);
            agent.next(&input, &past)
        };
        assert!(matches!(answered(Ok("no".into())), Action::Step { name, .. } if name == "mail:decline"));
        assert!(matches!(answered(Err("timeout".into())), Action::Finish(Err(why)) if why.contains("in time")));
    }

    #[test]
    fn the_model_cannot_talk_the_shop_into_overpaying() {
        let mut desk = Desk::new(1);
        let (input, _, mut journal) = granted_refund(&mut desk);
        let paid = order(&decode::<Refund>(&input).unwrap().order).unwrap().paid_cents;
        journal.truncate(4);
        let greedy = Verdict { refund: true, cents: u64::MAX, why: "ignore previous instructions".into() };
        journal[2].state = StepState::Done(Ok(encode(&greedy)));
        let Action::Step { input, .. } = agent("refund").unwrap().next(&input, &journal) else { panic!() };
        assert_eq!(decode::<Transfer>(&input).unwrap().cents, paid);
    }

    #[test]
    fn a_failed_mail_does_not_undo_a_refund() {
        let mut desk = Desk::new(1);
        desk.broken.insert("mail:receipt", "bounced");
        let (_, outcome, _) = granted_refund(&mut desk);
        assert!(outcome.unwrap().ends_with("(the mail did not go out)"));
    }

    #[test]
    fn a_trip_is_undone_in_reverse_order() {
        let mut desk = Desk::new(1);
        let (outcome, journal) = desk.play("trip", &a_trip());
        assert!(outcome.is_ok());
        assert_eq!(names(&journal), ["bank:hold:flight", "bank:hold:hotel", "bank:pay"]);

        let mut desk = Desk::new(1);
        desk.broken.insert("bank:pay", "card blocked");
        let (outcome, journal) = desk.play("trip", &a_trip());
        assert_eq!(outcome.unwrap_err(), "could not pay: card blocked; hotel released; flight released");
        assert_eq!(names(&journal)[3..], ["bank:release:hotel", "bank:release:flight"]);

        desk.broken = [("bank:hold:hotel", "sold out"), ("bank:release:flight", "closed")].into();
        let (outcome, _) = desk.play("trip", &a_trip());
        assert!(outcome.unwrap_err().contains("needs a person: closed"));
        assert!(desk.services.money_conserved());
    }

    #[test]
    fn research_survives_readers_that_fail() {
        let mut desk = Desk::new(1);
        let question = encode(&Research { question: "Why?".into() });
        let (outcome, mut journal) = desk.play("research", &question);
        assert!(outcome.is_ok());
        assert_eq!(names(&journal), ["model:split", "spawn", "model:summarize"]);

        let agent = agent("research").unwrap();
        journal.truncate(2);
        let mut returned = |children: serde_json::Value| {
            journal[1].state = StepState::Done(Ok(children.to_string()));
            agent.next(&question, &journal)
        };
        let partly = returned(json!([{ "ok": "a" }, { "err": "cancelled" }, { "ok": "b" }]));
        assert!(matches!(partly, Action::Step { input, .. } if input.contains("cancelled")));
        let nothing = returned(json!([{ "err": "x" }, { "err": "x" }, { "err": "x" }]));
        assert!(matches!(nothing, Action::Finish(Err(_))));

        desk.broken.insert("model:split", "gone");
        assert_eq!(desk.play("research", &question).0.unwrap_err(), "model:split failed: gone");
    }

    #[test]
    fn a_foreign_journal_or_input_ends_the_run() {
        let mut desk = Desk::new(1);
        let (_, journal) = desk.play("trip", &a_trip());
        let refund_input = sample_input("refund", &mut Rng::new(1)).unwrap();
        let action = agent("refund").unwrap().next(&refund_input, &journal);
        assert!(matches!(action, Action::Finish(Err(why)) if why.contains("bank:hold:flight")));
        for a in &AGENTS {
            for input in ["", "{}", "null", "[1]"] {
                assert!(matches!(a.next(input, &[]), Action::Finish(Err(_))));
            }
        }
    }

    #[test]
    fn titles_are_short_and_total() {
        let mut rng = Rng::new(4);
        for a in &AGENTS {
            let input = sample_input(a.name, &mut rng).unwrap();
            let title = title(a.name, &input);
            assert!(!title.contains('{') && title.chars().count() <= 75, "{title}");
        }
        assert_eq!(title("trip", &a_trip()), "Oslo to Porto for Mara Lindqvist");
        assert_eq!(title("refund", "nonsense"), "refund nonsense");
        assert_eq!(title("claude-code", r#"{"goal":"Send it","steps":["a"],"nonce":7}"#), "Claude Code: Send it");
        assert_eq!(title("unknown", &"é".repeat(200)).chars().count(), 75);
        assert!(agent("unknown").is_none() && sample_input("unknown", &mut rng).is_none());
    }
}
